use super::*;
use arx::services::{MutationError, MutationService};
use ratatui::{Frame, layout::Rect};

fn s3_delete_target(row: &ListedEntry) -> Result<arx::vfs::RemoteDeleteTarget, String> {
    let path = match &row.identity {
        EntryIdentity::S3Object(object) => object.key.clone(),
        EntryIdentity::S3Prefix(folder) => folder.prefix.clone(),
        _ => return Err("Deleting a bucket is not supported".into()),
    };
    Ok(arx::vfs::RemoteDeleteTarget {
        name: row.entry.name.clone(),
        kind: row.entry.kind,
        path,
    })
}

/// Check every confirmed target again right before the first one is deleted.
async fn check_delete_targets(
    registry: &arx::vfs::ProviderRegistry,
    location: &Location,
    targets: &[arx::vfs::RemoteDeleteTarget],
) -> Result<(), String> {
    let (provider, parent_path) = registry
        .provider_for_location(location)
        .map_err(|e| format!("Cannot access location: {e}"))?;
    let fresh_listing = provider
        .list_async(&parent_path)
        .await
        .map_err(|e| format!("Cannot re-list directory: {e}"))?;
    for target in targets {
        let name = &target.name;
        let Some(entry) = fresh_listing.iter().find(|e| e.name == *name) else {
            return Err(format!(
                "Remote contents changed: '{name}' no longer exists. Review selection."
            ));
        };
        if entry.kind != target.kind {
            return Err(format!(
                "Remote contents changed: '{name}' type changed. Review selection."
            ));
        }
        if entry.kind == EntryKind::Directory {
            let children = provider.list_async(&target.path).await.map_err(|e| {
                format!("Cannot verify that remote directory '{name}' is empty: {e}. Nothing was deleted.")
            })?;
            if !children.is_empty() {
                return Err(format!(
                    "Recursive remote delete is not supported: '{name}' is not empty"
                ));
            }
        }
    }
    Ok(())
}

/// Delete exactly the confirmed keys. Returns how many are gone.
async fn delete_s3_plan(
    registry: &arx::vfs::ProviderRegistry,
    plan: &arx::vfs::RemoteDeletePlan,
    cancel: &std::sync::atomic::AtomicBool,
    mut on_progress: impl FnMut(usize, usize),
) -> (usize, Result<(), String>) {
    let shown = plan.folder_objects.as_deref().unwrap_or_default();
    match registry
        .list_s3_folders_at(&plan.location, &plan.targets)
        .await
    {
        Ok(now) if now == shown => {}
        Ok(_) => {
            let error = "The folder changed after the question. Nothing was deleted.";
            return (0, Err(error.into()));
        }
        Err(e) => {
            let error = format!("Cannot list the S3 folder again: {e}. Nothing was deleted.");
            return (0, Err(error));
        }
    }
    let files = plan.targets.iter().filter(|t| t.kind == EntryKind::File);
    let keys: Vec<String> = files
        .map(|target| target.path.clone())
        .chain(shown.iter().map(|object| object.key.clone()))
        .collect();
    let mut deleted = 0;
    let mut refused = 0;
    for batch in keys.chunks(arx::vfs::s3::S3Provider::DELETE_BATCH) {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        match registry.delete_s3_keys_at(&plan.location, batch).await {
            Ok(failed) => {
                refused += failed;
                deleted += batch.len().saturating_sub(failed);
            }
            Err(error) => return (deleted, Err(error.to_string())),
        }
        on_progress(deleted, keys.len());
    }
    if refused > 0 {
        return (
            deleted,
            Err(format!("S3 refused to delete {refused} object(s)")),
        );
    }
    (deleted, Ok(()))
}

fn spawn_s3_delete(
    state: &mut AppState,
    plan: arx::vfs::RemoteDeletePlan,
    sync: &SyncUiRuntime,
    pane_loader: &PaneLoader,
) {
    use arx::jobs::{JobEvent, JobKind, JobResult, Progress};
    let job = sync.jobs.create_job(
        "remote-delete",
        JobKind::Delete,
        format!("Permanent delete {} target(s)", plan.targets.len()),
        Some(plan.location.clone()),
        None,
    );
    state.message = Some(format!("Remote delete queued ({})", job.id));
    state.clear_selection();
    let (registry, pane, loader) = (state.registry.clone(), state.active, pane_loader.clone());
    let (jobs, tx, id) = (sync.jobs.clone(), sync.job_events.clone(), job.id);
    let _ = jobs.publish_event(&tx, JobEvent::Running { id: id.clone() });
    tokio::spawn(async move {
        let (deleted, result) = delete_s3_plan(&registry, &plan, &job.cancel, |done, total| {
            let progress = Progress::Items { done, total }.into();
            let id = id.clone();
            let _ = jobs.publish_event(&tx, JobEvent::Progress { id, progress });
        })
        .await;
        let _ = loader.load(pane, plan.location, PaneLoadPurpose::Refresh);
        let summary = JobResult::generic(format!("{deleted} deleted"), deleted);
        let event = match result {
            Err(error) => JobEvent::Failed {
                id,
                error: format!("{error} ({deleted} deleted)"),
                result: Some(summary),
            },
            Ok(()) if job.cancel.load(std::sync::atomic::Ordering::Relaxed) => {
                JobEvent::Cancelled {
                    id,
                    result: summary,
                }
            }
            Ok(()) => JobEvent::Completed {
                id,
                result: summary,
            },
        };
        let _ = jobs.publish_event(&tx, event);
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_action(
    state: &mut AppState,
    action: &Action,
    focused: Option<&Entry>,
    focused_listed: Option<&ListedEntry>,
    active_entries: &[&Entry],
    active_listed: &[&ListedEntry],
    sync: &SyncUiRuntime,
    pane_loader: &PaneLoader,
    effect_dispatcher: &EffectDispatcher,
) -> bool {
    match action {
        Action::Mkdir => {
            state.pending_quick_action_prompt = None;
            // Freeze the exact Location at prompt start; provider call on Enter.
            state.pending_mkdir_location = Some(state.active_pane().location.clone());
            state.cmd.clear();
            state.cmd_input = true;
        }
        Action::Delete => {
            let names: Vec<String> = state
                .selection_names(state.active, &state.active_pane().location)
                .map(|names| names.iter().cloned().collect())
                .or_else(|| focused.map(|entry| vec![entry.name.clone()]))
                .unwrap_or_default();
            if names.is_empty() {
                state.message = Some("Select a file or directory to delete".into());
                return true;
            }

            if state.active_pane().location.provider_id() == arx::vfs::ProviderId::WebDAV {
                let selected_names: Vec<String> = state
                    .selection_names(state.active, &state.active_pane().location)
                    .map(|names| names.iter().cloned().collect())
                    .unwrap_or_default();
                match arx::services::prepare_webdav_recursive_delete_batch(
                    &state.active_pane().location,
                    &selected_names,
                    focused_listed,
                    active_listed,
                ) {
                    Ok(plan) => {
                        let root_count = plan.sources.len();
                        state.pending_webdav_delete = Some(plan);
                        state.message = Some(if root_count == 1 {
                            "Permanently delete this WebDAV directory tree? Enter to confirm, Escape to cancel"
                                .into()
                        } else {
                            format!(
                                "Permanently delete {root_count} WebDAV directory trees? Enter to confirm, Escape to cancel"
                            )
                        });
                    }
                    Err(error) => state.message = Some(error),
                }
                return true;
            }

            // SFTP: freeze plan for confirmation (no mutation yet)
            if state.active_pane().location.provider_id() == arx::vfs::ProviderId::Sftp {
                let targets: Vec<arx::vfs::RemoteDeleteTarget> = names
                    .iter()
                    .filter_map(|name| {
                        // Resolve real EntryKind from active pane listing
                        let entry = active_entries.iter().find(|e| e.name == *name)?;
                        let path = match &state.active_pane().location {
                            arx::vfs::Location::Sftp { path: p, .. } => {
                                format!("{p}/{name}")
                            }
                            _ => unreachable!(),
                        };
                        Some(arx::vfs::RemoteDeleteTarget {
                            name: name.clone(),
                            kind: entry.kind,
                            path,
                        })
                    })
                    .collect();
                if targets.len() != names.len() {
                    state.message = Some("Selection no longer matches directory contents".into());
                    return true;
                }
                state.pending_delete = Some(arx::vfs::RemoteDeletePlan {
                    location: state.active_pane().location.clone(),
                    targets,
                    folder_objects: Some(Vec::new()),
                    created_at: std::time::Instant::now(),
                });
                state.message =
                    Some("Press Enter to confirm permanent deletion, Escape to cancel".into());
                return true;
            }

            // S3: freeze plan for confirmation (no mutation yet). Keys come from
            // the listed identities, never from display names.
            if state.active_pane().location.provider_id() == arx::vfs::ProviderId::S3 {
                let selected: Vec<String> = state
                    .selection_names(state.active, &state.active_pane().location)
                    .map(|names| names.iter().cloned().collect())
                    .unwrap_or_default();
                match super::transfers::s3_rows(&selected, focused_listed, active_listed).and_then(
                    |rows| {
                        rows.into_iter()
                            .map(s3_delete_target)
                            .collect::<Result<Vec<_>, _>>()
                    },
                ) {
                    Ok(targets) => {
                        let location = state.active_pane().location.clone();
                        let has_folder = targets.iter().any(|t| t.kind == EntryKind::Directory);
                        state.message = Some(if has_folder {
                            // Show the question now and fill in the count, so it
                            // never pops up under the user's next key press.
                            let id = effect_dispatcher.dispatch(
                                EffectLane::DeletePreview,
                                EffectScope::Location(location.clone()),
                                Effect::ListS3DeleteTargets {
                                    location: location.clone(),
                                    targets: targets.clone(),
                                },
                            );
                            state.register_effect(EffectLane::DeletePreview, id);
                            "Counting the objects in the folder, Escape to cancel".into()
                        } else {
                            "Press Enter to confirm permanent deletion, Escape to cancel".into()
                        });
                        state.pending_delete = Some(arx::vfs::RemoteDeletePlan {
                            location,
                            targets,
                            folder_objects: (!has_folder).then(Vec::new),
                            created_at: std::time::Instant::now(),
                        });
                    }
                    Err(error) => state.message = Some(error),
                }
                return true;
            }

            // Local: existing trash path
            let Location::Local(dir) = state.active_pane().location.clone() else {
                state.message = Some("Trash is currently available for local files only".into());
                return true;
            };
            let job = sync.jobs.create_job(
                "trash",
                arx::jobs::JobKind::Delete,
                format!("Trash {}", names.join(", ")),
                Some(Location::Local(dir.clone())),
                None,
            );
            let id = job.id.clone();
            let cancel = job.cancel.clone();
            state.jobs = sync.jobs.snapshot();
            let jobs = sync.jobs.clone();
            let tx = sync.job_events.clone();
            let job_id = id.clone();
            tokio::spawn(async move {
                if !jobs.publish_event(&tx, arx::jobs::JobEvent::Running { id: job_id.clone() }) {
                    return;
                }
                let tx_progress = tx.clone();
                let progress_id = job_id.clone();
                let progress_jobs = jobs.clone();
                let result = MutationService::trash_local(dir, names, cancel, move |progress| {
                    let percent = progress.completed.saturating_mul(100) / progress.total.max(1);
                    let _ = progress_jobs.publish_event(
                        &tx_progress,
                        arx::jobs::JobEvent::Progress {
                            id: progress_id.clone(),
                            progress: arx::jobs::Progress::Percent(percent as u8).into(),
                        },
                    );
                })
                .await;
                match result {
                    Ok(outcome) => {
                        let _ = jobs.publish_event(
                            &tx,
                            arx::jobs::JobEvent::Completed {
                                id: job_id,
                                result: arx::jobs::JobResult::generic(
                                    format!("Trashed {} item(s)", outcome.completed),
                                    outcome.completed,
                                ),
                            },
                        );
                    }
                    Err(MutationError::Cancelled { completed }) => {
                        let _ = jobs.publish_event(
                            &tx,
                            arx::jobs::JobEvent::Cancelled {
                                id: job_id,
                                result: arx::jobs::JobResult::generic(
                                    format!("Cancelled after {completed} item(s)"),
                                    completed,
                                ),
                            },
                        );
                    }
                    Err(error) => {
                        let _ = jobs.publish_event(
                            &tx,
                            arx::jobs::JobEvent::Failed {
                                id: job_id,
                                error: error.to_string(),
                                result: None,
                            },
                        );
                    }
                }
            });
            state.clear_selection();
            state.message = Some(format!("Trash queued ({id})"));
        }
        Action::ConfirmRemoteDelete => {
            if let Some(plan) = state.pending_webdav_delete.take() {
                let provider = match state
                    .registry
                    .webdav_provider_for_mutation(&plan.source.target)
                {
                    Ok(provider) => provider,
                    Err(error) => {
                        state.message = Some(error.to_string());
                        return true;
                    }
                };
                let pane = state.active;
                let location = plan.location.clone();
                let loader = pane_loader.clone();
                let jobs = sync.jobs.clone();
                let tx = sync.job_events.clone();
                let root_count = plan.sources.len();
                let job_description = if root_count == 1 {
                    format!("Delete WebDAV tree {}", plan.presentation_name)
                } else {
                    format!("Delete {root_count} WebDAV trees")
                };
                let job = jobs.create_job(
                    "webdav-recursive-delete",
                    arx::jobs::JobKind::Delete,
                    job_description,
                    Some(location.clone()),
                    None,
                );
                state.jobs = jobs.snapshot();
                let cancel = job.cancel.clone();
                let id = job.id.clone();
                let queued_id = id.clone();
                let _ = jobs.publish_event(&tx, arx::jobs::JobEvent::Running { id: id.clone() });
                tokio::spawn(async move {
                    let progress_jobs = jobs.clone();
                    let progress_tx = tx.clone();
                    let progress_id = id.clone();
                    let result = MutationService::delete_webdav_trees(
                        provider,
                        plan.sources,
                        cancel,
                        move |progress| {
                            let _ = progress_jobs.publish_event(
                                &progress_tx,
                                arx::jobs::JobEvent::Progress {
                                    id: progress_id.clone(),
                                    progress: arx::jobs::Progress::Items {
                                        done: progress.completed,
                                        total: progress.total,
                                    }
                                    .into(),
                                },
                            );
                        },
                    )
                    .await;
                    let mutated = !matches!(
                        &result,
                        Err(arx::services::WebDavDeleteError::PreMutation { .. })
                            | Err(arx::services::WebDavDeleteError::Cancelled { completed: 0, .. })
                    );
                    match result {
                        Ok(outcome) => {
                            let _ = jobs.publish_event(
                                &tx,
                                arx::jobs::JobEvent::Completed {
                                    id: id.clone(),
                                    result: arx::jobs::JobResult::generic(
                                        format!("Deleted {} WebDAV item(s)", outcome.completed),
                                        outcome.completed,
                                    ),
                                },
                            );
                        }
                        Err(arx::services::WebDavDeleteError::Cancelled { completed, total }) => {
                            let _ = jobs.publish_event(
                                &tx,
                                arx::jobs::JobEvent::Cancelled {
                                    id: id.clone(),
                                    result: arx::jobs::JobResult::generic(
                                        format!("Cancelled after {completed} of {total} deleted"),
                                        completed,
                                    ),
                                },
                            );
                        }
                        Err(
                            error @ arx::services::WebDavDeleteError::Partial { completed, .. },
                        )
                        | Err(
                            error @ arx::services::WebDavDeleteError::RecoveryRequired {
                                completed,
                                ..
                            },
                        ) => {
                            let _ = jobs.publish_event(
                                &tx,
                                arx::jobs::JobEvent::Failed {
                                    id: id.clone(),
                                    error: error.to_string(),
                                    result: Some(arx::jobs::JobResult::generic(
                                        error.to_string(),
                                        completed,
                                    )),
                                },
                            );
                        }
                        Err(error) => {
                            let _ = jobs.publish_event(
                                &tx,
                                arx::jobs::JobEvent::Failed {
                                    id: id.clone(),
                                    error: error.to_string(),
                                    result: None,
                                },
                            );
                        }
                    }
                    if mutated {
                        let _ = loader.load(pane, location, PaneLoadPurpose::Refresh);
                    }
                });
                state.message = Some(format!("WebDAV recursive delete queued ({queued_id})"));
                return true;
            }
            if matches!(&state.pending_delete, Some(plan) if plan.folder_objects.is_none()) {
                state.message = Some("Still counting; nothing was deleted yet".into());
                return true;
            }
            let Some(plan) = state.pending_delete.take() else {
                return true;
            };
            if plan.location.provider_id() == arx::vfs::ProviderId::S3 {
                spawn_s3_delete(state, plan, sync, pane_loader);
                return true;
            }
            let registry = state.registry.clone();
            let pane = state.active;
            let loader = pane_loader.clone();
            let location = plan.location.clone();
            let targets = plan.targets;
            let target_count = targets.len();
            let jobs = sync.jobs.clone();
            let tx = sync.job_events.clone();

            let job = jobs.create_job(
                "remote-delete",
                arx::jobs::JobKind::Delete,
                format!("Permanent delete {} target(s)", targets.len()),
                Some(location.clone()),
                None,
            );

            let _ = jobs.publish_event(&tx, arx::jobs::JobEvent::Running { id: job.id.clone() });

            tokio::spawn(async move {
                let mut completed: usize = 0;
                let mut failed: usize = 0;
                let mut cancelled = false;

                // ── Preflight: revalidate all frozen targets ──────────────
                if let Err(error) = check_delete_targets(&registry, &location, &targets).await {
                    let _ = jobs.publish_event(
                        &tx,
                        arx::jobs::JobEvent::Failed {
                            id: job.id.clone(),
                            error,
                            result: None,
                        },
                    );
                    return;
                }
                // ── All targets validated — proceed with deletion ────────

                for target in &targets {
                    if let Some(j) = jobs.get(&job.id)
                        && j.cancel.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        cancelled = true;
                        break;
                    }

                    let result = match target.kind {
                        arx::vfs::EntryKind::Directory => {
                            registry.remove_dir_at(&location, &target.path).await
                        }
                        _ => registry.remove_file_at(&location, &target.path).await,
                    };

                    match result {
                        Ok(()) => completed += 1,
                        Err(_e) => {
                            failed += 1;
                        }
                    }
                }

                // Refresh pane after any physical mutations
                if completed > 0 || failed > 0 {
                    let _ = loader.load(pane, location, PaneLoadPurpose::Refresh);
                }

                if cancelled {
                    let _ = jobs.publish_event(
                        &tx,
                        arx::jobs::JobEvent::Cancelled {
                            id: job.id,
                            result: arx::jobs::JobResult::generic(
                                format!("Cancelled after {completed} deleted, {failed} failed"),
                                completed,
                            ),
                        },
                    );
                } else if failed > 0 {
                    let _ = jobs.publish_event(
                        &tx,
                        arx::jobs::JobEvent::Failed {
                            id: job.id,
                            error: format!("{completed} deleted, {failed} failed"),
                            result: Some(arx::jobs::JobResult::generic(
                                format!("Partial: {completed} deleted, {failed} failed"),
                                completed,
                            )),
                        },
                    );
                } else {
                    let _ = jobs.publish_event(
                        &tx,
                        arx::jobs::JobEvent::Completed {
                            id: job.id,
                            result: arx::jobs::JobResult::generic(
                                format!("{completed} deleted"),
                                completed,
                            ),
                        },
                    );
                }
            });
            state.message = Some(format!("Remote delete: {target_count} target(s) queued"));
        }
        Action::CancelRemoteDelete => {
            state.pending_delete = None;
            state.pending_webdav_delete = None;
            state.message = Some("Remote delete cancelled".into());
        }
        _ => return false,
    }
    true
}

pub(super) fn submit_mkdir(
    state: &mut AppState,
    loc: Location,
    name: String,
    sync: &SyncUiRuntime,
    pane_loader: &PaneLoader,
) -> bool {
    // Validate child name — reject empty, ".", "..", "/", NUL.
    if let Err(e) = arx::vfs::validate_child_name(&name) {
        state.message = Some(e.to_string());
        return true;
    }
    // S3: direct-bypass guard — target root (bucket=None) MUST NOT schedule prefix creation.
    if let Location::S3 { bucket: None, .. } = &loc {
        state.message = Some("mkdir: bucket creation is not supported".into());
        return true;
    }
    let registry = state.registry.clone();
    let name_for_msg = name.clone();
    let pane = state.active;
    let pane_location = loc.clone();
    let loader = pane_loader.clone();
    let job = sync.jobs.create_job(
        "mkdir",
        arx::jobs::JobKind::RemoteCommand,
        format!("mkdir {name}"),
        Some(loc.clone()),
        None,
    );
    state.jobs = sync.jobs.snapshot();
    let jobs = sync.jobs.clone();
    let tx = sync.job_events.clone();
    {
        let jid = job.id.clone();
        let _ = jobs.publish_event(&sync.job_events, arx::jobs::JobEvent::Running { id: jid });
    }
    // Dispatch based on location type
    if let Location::S3 { .. } = &loc {
        // S3: use create_s3_prefix_marker_at
        tokio::spawn(async move {
            let result = registry.create_s3_prefix_marker_at(&loc, &name).await;
            match result {
                Ok(_) => {
                    let _ = jobs.publish_event(
                        &tx,
                        arx::jobs::JobEvent::Completed {
                            id: job.id,
                            result: arx::jobs::JobResult::generic("created", 1),
                        },
                    );
                    let _ = loader.load(pane, pane_location, PaneLoadPurpose::Refresh);
                }
                Err(e) => {
                    let _ = jobs.publish_event(
                        &tx,
                        arx::jobs::JobEvent::Failed {
                            id: job.id,
                            error: e.to_string(),
                            result: None,
                        },
                    );
                }
            }
        });
    } else {
        // Local and SFTP: use mkdir_at
        tokio::spawn(async move {
            let result = registry.mkdir_at(&loc, &name).await;
            match result {
                Ok(()) => {
                    let _ = jobs.publish_event(
                        &tx,
                        arx::jobs::JobEvent::Completed {
                            id: job.id,
                            result: arx::jobs::JobResult::generic("created", 1),
                        },
                    );
                    let _ = loader.load(pane, pane_location, PaneLoadPurpose::Refresh);
                }
                Err(e) => {
                    let _ = jobs.publish_event(
                        &tx,
                        arx::jobs::JobEvent::Failed {
                            id: job.id,
                            error: e.to_string(),
                            result: None,
                        },
                    );
                }
            }
        });
    }
    state.message = Some(format!("mkdir {name_for_msg}…"));
    false
}

pub(super) fn render_confirmation(frame: &mut Frame, area: Rect, state: &AppState) {
    if let Some(plan) = &state.pending_webdav_delete {
        let root_count = plan.sources.len();
        let body = if root_count == 1 {
            format!(
                "PERMANENT WEBDAV TREE DELETE\n\n{}\n\nPermanently delete this WebDAV directory tree?\nNo Trash / Undo  Enter=Confirm  Esc=Cancel",
                plan.presentation_name
            )
        } else {
            let max_show = 10;
            let mut names: Vec<String> = plan
                .presentation_names
                .iter()
                .take(max_show)
                .map(|name| format!("  {name}"))
                .collect();
            if root_count > max_show {
                names.push(format!("  ...and {} more", root_count - max_show));
            }
            format!(
                "PERMANENT WEBDAV TREE DELETE\n\n{root_count} WebDAV directory trees\n{}\n\nPermanently delete {root_count} WebDAV directory trees?\nNo Trash / Undo  Enter=Confirm  Esc=Cancel",
                names.join("\n")
            )
        };
        let height = (body.lines().count() + 2).min(area.height as usize) as u16;
        let popup = centered_rect_lines(60, height.max(9), area);
        frame.render_widget(Clear, popup);
        frame.render_widget(
            ratatui::widgets::Paragraph::new(body).block(
                ratatui::widgets::Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .border_style(Style::default().fg(Color::Red))
                    .title(" Confirm WebDAV Tree Delete "),
            ),
            popup,
        );
        return;
    }
    let Some(plan) = &state.pending_delete else {
        return;
    };

    let file_count = plan
        .targets
        .iter()
        .filter(|t| t.kind == arx::vfs::EntryKind::File)
        .count();
    let symlink_count = plan
        .targets
        .iter()
        .filter(|t| t.kind == arx::vfs::EntryKind::Symlink)
        .count();
    let dir_count = plan
        .targets
        .iter()
        .filter(|t| t.kind == arx::vfs::EntryKind::Directory)
        .count();

    let name_lines: Vec<String> = {
        let max_show = 10;
        let mut names: Vec<String> = plan
            .targets
            .iter()
            .take(max_show)
            .map(|t| format!("  {}", t.name))
            .collect();
        if plan.targets.len() > max_show {
            names.push(format!("  ...and {} more", plan.targets.len() - max_show));
        }
        names
    };

    let breakdown = {
        let mut parts = Vec::new();
        if file_count > 0 {
            parts.push(format!("{file_count} file(s)"));
        }
        if symlink_count > 0 {
            parts.push(format!("{symlink_count} symlink(s)"));
        }
        if dir_count > 0 && plan.location.provider_id() == arx::vfs::ProviderId::S3 {
            parts.push(match &plan.folder_objects {
                Some(objects) => format!(
                    "{dir_count} folder(s) with everything inside: {} object(s), {}",
                    objects.len(),
                    super::format_size(objects.iter().map(|object| object.size).sum()),
                ),
                None => format!("{dir_count} folder(s), counting…"),
            });
        } else if dir_count > 0 {
            parts.push(format!("{dir_count} empty dir(s)"));
        }
        if parts.is_empty() {
            "".into()
        } else {
            parts.join(", ")
        }
    };

    let msg = format!(
        "PERMANENT REMOTE DELETE\n\n{} target(s) at {}\n{}\n\nNo Trash / Undo  Enter=Confirm  Esc=Cancel",
        plan.targets.len(),
        plan.location,
        breakdown,
    );

    // Append name lines
    let body = format!("{msg}\n\n{}", name_lines.join("\n"));

    // ponytail: enough room for msg (6 lines) + 2-separator + name_lines + 2-border
    let height = (name_lines.len() + msg.lines().count() + 4).min(area.height as usize) as u16;
    let popup = centered_rect_lines(60, height.max(8), area);
    frame.render_widget(Clear, popup);
    let p = ratatui::widgets::Paragraph::new(body)
        .block(
            ratatui::widgets::Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .border_style(Style::default().fg(Color::Red))
                .title(" Confirm Remote Delete "),
        )
        .alignment(ratatui::layout::Alignment::Left);
    frame.render_widget(p, popup);
}

#[cfg(test)]
mod tests {
    use super::*;
    use arx::vfs::s3::{S3BucketRef, S3ObjectRef, S3PrefixRef};

    #[test]
    fn s3_delete_uses_the_listed_key() {
        let (target, bucket) = (String::from("t"), String::from("b"));
        let row = |kind, identity| ListedEntry {
            entry: Entry {
                name: "same".into(),
                kind,
                size: Some(0),
                modified_unix_ms: None,
            },
            identity,
        };
        let path = |row: &ListedEntry| s3_delete_target(row).map(|target| target.path);
        let object = row(
            EntryKind::File,
            EntryIdentity::S3Object(S3ObjectRef {
                target: target.clone(),
                bucket: bucket.clone(),
                key: "p/same".into(),
            }),
        );
        let folder = row(
            EntryKind::Directory,
            EntryIdentity::S3Prefix(S3PrefixRef {
                target: target.clone(),
                bucket: bucket.clone(),
                prefix: "p/same/".into(),
            }),
        );
        let whole = row(
            EntryKind::Directory,
            EntryIdentity::S3Bucket(S3BucketRef { target, bucket }),
        );
        assert_eq!(path(&object).unwrap(), "p/same");
        assert_eq!(path(&folder).unwrap(), "p/same/");
        assert!(path(&whole).is_err());
    }
}
