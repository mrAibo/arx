use super::*;

/// The exact S3 rows an action applies to: the selection, or the focused row.
///
/// Selection remembers names, and S3 can hold an object and a folder with the
/// same name. Such a pair is refused rather than guessed.
pub(super) fn s3_rows<'a>(
    selected: &[String],
    focused: Option<&'a ListedEntry>,
    listed: &[&'a ListedEntry],
) -> Result<Vec<&'a ListedEntry>, String> {
    if selected.is_empty() {
        return focused
            .map(|row| vec![row])
            .ok_or_else(|| "Select an S3 object or folder first".into());
    }
    selected
        .iter()
        .map(|name| {
            let mut rows = listed.iter().filter(|row| row.entry.name == *name);
            match (rows.next(), rows.next()) {
                (Some(row), None) => Ok(*row),
                (None, _) => Err(format!("{name} is no longer listed; review the selection")),
                _ => Err(format!(
                    "{name} is both a file and a folder here; unselect it and use it on its own"
                )),
            }
        })
        .collect()
}

/// Download: the listed identity is the sole authority for bucket and key;
/// the display name is never used to address S3.
fn build_s3_download_spec(
    s3_listed: &ListedEntry,
    local_dir: &std::path::Path,
) -> Result<arx::transfer::S3TransferSpec, String> {
    let local = |object: &arx::vfs::s3::S3ObjectRef| {
        let basename = object.key.rsplit('/').next().unwrap_or(&object.key);
        arx::transfer::s3_download_local_name(object, basename)
            .map(|name| local_dir.join(name))
            .map_err(|e| e.to_string())
    };
    match &s3_listed.identity {
        EntryIdentity::S3Object(source) => Ok(arx::transfer::S3TransferSpec::DownloadOne {
            source: source.clone(),
            local_destination: local(source)?,
        }),
        EntryIdentity::S3Prefix(source) => Ok(arx::transfer::S3TransferSpec::DownloadTree {
            source: source.clone(),
            local_destination: local(&arx::vfs::s3::S3ObjectRef {
                target: source.target.clone(),
                bucket: source.bucket.clone(),
                key: source
                    .prefix
                    .strip_suffix('/')
                    .unwrap_or(&source.prefix)
                    .into(),
            })?,
        }),
        _ => Err("Open a bucket and pick files or folders to copy".into()),
    }
}

/// Upload: one spec per named file or folder into the folder the S3 pane shows, which may
/// be empty. Nothing is built unless every name can be uploaded.
fn build_s3_upload_specs(
    registry: &ProviderRegistry,
    destination: &Location,
    local_dir: &std::path::Path,
    names: &[String],
    local_rows: &[&ListedEntry],
) -> Result<Vec<arx::transfer::S3TransferSpec>, String> {
    let Location::S3 {
        target,
        bucket,
        prefix,
    } = destination
    else {
        return Err("S3 upload requires an S3 destination".into());
    };
    let bucket = match (bucket, registry.s3_target_binding(target)) {
        (Some(bucket), _) => bucket.clone(),
        (None, Some(arx::vfs::S3TargetBinding::BucketBound(bucket))) => bucket,
        (None, _) => return Err("Open a bucket to copy into".into()),
    };
    names
        .iter()
        .map(|name| {
            let row = local_rows
                .iter()
                .find(|row| row.entry.name == *name)
                .ok_or_else(|| format!("{name} is no longer listed; review the selection"))?;
            let destination =
                arx::transfer::s3_upload_destination_ref(target, &bucket, prefix, name)
                    .map_err(|e| e.to_string())?;
            let local_source = local_dir.join(name);
            Ok(if row.entry.kind == EntryKind::Directory {
                arx::transfer::S3TransferSpec::UploadTree {
                    local_source,
                    destination: arx::vfs::s3::S3PrefixRef {
                        target: destination.target,
                        bucket: destination.bucket,
                        prefix: destination.key + "/",
                    },
                }
            } else {
                arx::transfer::S3TransferSpec::UploadOne {
                    local_source,
                    destination,
                }
            })
        })
        .collect()
}

fn build_archive_copy_spec(
    src_loc: &Location,
    dst_loc: &Location,
    focused: &ListedEntry,
) -> Result<arx::transfer::ArchiveTransferSpec, String> {
    let (Location::Archive { .. }, Location::Local(destination)) = (src_loc, dst_loc) else {
        return Err("Archive copy requires an Archive source and Local destination".into());
    };
    let EntryIdentity::ArchiveMember(source) = &focused.identity else {
        return Err("Archive copy requires an exact focused member identity".into());
    };
    if focused.entry.kind != EntryKind::File {
        return Err("Archive copy supports one regular file only".into());
    }
    arx::vfs::validate_child_name(&focused.entry.name)
        .map_err(|_| "Archive member cannot be represented as one safe local filename")?;
    Ok(arx::transfer::ArchiveTransferSpec {
        source: source.clone(),
        local_destination: destination.join(&focused.entry.name),
    })
}

/// S3: one spec, and so one job, per file or folder. Empty without S3.
fn build_s3_specs(
    registry: &ProviderRegistry,
    (source, destination): (&Location, &Location),
    selected: &[String],
    names: &[String],
    focused_listed: Option<&ListedEntry>,
    active_listed: &[&ListedEntry],
) -> Result<Vec<arx::transfer::S3TransferSpec>, String> {
    match (source, destination) {
        (Location::S3 { .. }, Location::Local(dir)) => {
            s3_rows(selected, focused_listed, active_listed)?
                .into_iter()
                .map(|row| build_s3_download_spec(row, dir))
                .collect()
        }
        (Location::Local(dir), Location::S3 { .. }) => {
            build_s3_upload_specs(registry, destination, dir, names, active_listed)
        }
        // The executor puts the bare name into its temporary folder.
        (Location::S3 { .. }, Location::Sftp { .. }) => {
            s3_rows(selected, focused_listed, active_listed)?
                .into_iter()
                .map(|row| build_s3_download_spec(row, "".as_ref()))
                .collect()
        }
        (Location::Sftp { .. }, Location::S3 { .. }) => {
            build_s3_upload_specs(registry, destination, "".as_ref(), names, active_listed)
        }
        (Location::S3 { .. }, _) | (_, Location::S3 { .. }) => {
            Err("S3 copies to and from local folders and SSH servers only".into())
        }
        _ => Ok(Vec::new()),
    }
}

fn queue_transfers(
    state: &mut AppState,
    sync: &SyncUiRuntime,
    request: arx::transfer::TransferRequest,
    s3_specs: Vec<arx::transfer::S3TransferSpec>,
    names: Vec<String>,
    verb: &str,
) {
    let work: Vec<_> = if s3_specs.is_empty() {
        vec![(request, names)]
    } else {
        s3_specs
            .into_iter()
            .zip(names)
            .map(|(spec, name)| {
                let mut request = request.clone();
                request.s3_spec = Some(spec);
                (request, vec![name])
            })
            .collect()
    };
    let count = work.len();
    let mut queued = String::new();
    for (request, names) in work {
        let id = arx::transfer::TransferPlanner::plan(request)
            .map_err(|e| e.to_string())
            .and_then(|plan| {
                sync.transfers
                    .enqueue(plan, names)
                    .map_err(|e| e.to_string())
            });
        match id {
            Ok(id) => queued = id,
            Err(message) => {
                state.message = Some(message);
                return;
            }
        }
    }
    state.jobs = sync.jobs.snapshot();
    state.message = Some(match count {
        1 => format!("{verb} queued ({queued})"),
        _ => format!("{verb} queued ({count} items)"),
    });
    state.clear_selection();
}

pub(super) fn handle_action(
    state: &mut AppState,
    action: &Action,
    focused: Option<&Entry>,
    focused_listed: Option<&ListedEntry>,
    active_listed: &[&ListedEntry],
    sync: &SyncUiRuntime,
) -> bool {
    match action {
        Action::Copy => {
            let selected_names: Vec<String> = state
                .selection_names(state.active, &state.active_pane().location)
                .map(|names| names.iter().cloned().collect())
                .unwrap_or_default();
            let mut names: Vec<String> = if selected_names.is_empty() {
                focused
                    .map(|entry| vec![entry.name.clone()])
                    .unwrap_or_default()
            } else {
                selected_names.clone()
            };
            if names.is_empty() {
                state.message = Some("Select a file or directory to copy".into());
                return true;
            }
            let src_loc = state.active_pane().location.clone();
            let dst_loc = state.other_pane().location.clone();
            let src_provider = src_loc.provider_id();
            let dst_provider = dst_loc.provider_id();
            // PACK Q1: capability truth from the exact Locations.
            let src_caps = state
                .registry
                .capabilities_for_location(&src_loc)
                .unwrap_or_default();
            let dst_caps = state
                .registry
                .capabilities_for_location(&dst_loc)
                .unwrap_or_default();
            // Archive -> Local extraction: one exact focused member only.
            let archive_spec: Option<arx::transfer::ArchiveTransferSpec> =
                if src_provider == ProviderId::Archive || dst_provider == ProviderId::Archive {
                    if !selected_names.is_empty() {
                        state.message = Some("Archive copy supports the focused file only".into());
                        return true;
                    }
                    let Some(source) = focused_listed else {
                        state.message = Some("Focus an archive file to copy".into());
                        return true;
                    };
                    match build_archive_copy_spec(&src_loc, &dst_loc, source) {
                        Ok(spec) => {
                            names = vec![source.entry.name.clone()];
                            Some(spec)
                        }
                        Err(message) => {
                            state.message = Some(message);
                            return true;
                        }
                    }
                } else {
                    None
                };

            let s3_specs = match build_s3_specs(
                &state.registry,
                (&src_loc, &dst_loc),
                &selected_names,
                &names,
                focused_listed,
                active_listed,
            ) {
                Ok(specs) => specs,
                Err(message) => {
                    state.message = Some(message);
                    return true;
                }
            };

            // WebDAV transfer: resolve one or many roots only from CURRENT
            // real rows of the ACTIVE source pane. Multi-selection is frozen as
            // one sequential Batch; the passive pane contributes Location only.
            let webdav_spec: Option<arx::transfer::WebDavTransferSpec> =
                if src_provider == ProviderId::WebDAV || dst_provider == ProviderId::WebDAV {
                    match arx::transfer::webdav_batch::prepare_webdav_copy_batch(
                        &src_loc,
                        &dst_loc,
                        &selected_names,
                        focused_listed,
                        active_listed,
                    ) {
                        Ok((spec, queue_names)) => {
                            names = queue_names;
                            Some(spec)
                        }
                        Err(msg) => {
                            state.message = Some(msg);
                            return true;
                        }
                    }
                } else {
                    None
                };

            let mut executors =
                arx::transfer::probe::local_executors(arx::transfer::probe::detect_local_tools());
            executors.s3 = !s3_specs.is_empty();
            let folder = |spec: &arx::transfer::S3TransferSpec| {
                use arx::transfer::S3TransferSpec::{DownloadTree, UploadTree};
                matches!(spec, UploadTree { .. } | DownloadTree { .. })
            };
            let over_ssh = src_provider == ProviderId::Sftp || dst_provider == ProviderId::Sftp;
            if over_ssh && !executors.rsync && s3_specs.iter().any(folder) {
                state.message = Some("Copying folders over SSH needs rsync".into());
                return true;
            }
            if webdav_spec.is_some() {
                executors.webdav = true;
            }
            let request = arx::transfer::TransferRequest {
                source: src_loc.clone(),
                destination: dst_loc.clone(),
                source_provider: src_provider,
                destination_provider: dst_provider,
                source_capabilities: src_caps,
                destination_capabilities: dst_caps,
                intent: arx::transfer::TransferIntent::Copy,
                executors,
                delete_extraneous: false,
                s3_spec: None,
                webdav_spec,
                archive_spec,
            };
            queue_transfers(state, sync, request, s3_specs, names, "Copy");
            true
        }
        Action::Move => {
            let selected_names: Vec<String> = state
                .selection_names(state.active, &state.active_pane().location)
                .map(|names| names.iter().cloned().collect())
                .unwrap_or_default();
            let mut names: Vec<String> = if selected_names.is_empty() {
                focused
                    .map(|entry| vec![entry.name.clone()])
                    .unwrap_or_default()
            } else {
                selected_names.clone()
            };
            if names.is_empty() {
                state.message = Some("Select a file or directory to move".into());
                return true;
            }

            let src_loc = state.active_pane().location.clone();
            let dst_loc = state.other_pane().location.clone();
            let src_provider = src_loc.provider_id();
            let dst_provider = dst_loc.provider_id();

            let s3_specs = match build_s3_specs(
                &state.registry,
                (&src_loc, &dst_loc),
                &selected_names,
                &names,
                focused_listed,
                active_listed,
            ) {
                Ok(specs) => specs,
                Err(message) => {
                    state.message = Some(message);
                    return true;
                }
            };

            // F6 WebDAV Move freezes source identity ONLY from current ACTIVE
            // listed rows. The passive pane contributes Location only. Any mixed
            // Local/WebDAV shape remains fail-closed in this slice.
            let webdav_spec: Option<arx::transfer::WebDavTransferSpec> =
                if src_provider == ProviderId::WebDAV || dst_provider == ProviderId::WebDAV {
                    if src_provider != ProviderId::WebDAV || dst_provider != ProviderId::WebDAV {
                        state.message = Some(
                            "WebDAV move currently requires WebDAV source and destination panes"
                                .into(),
                        );
                        return true;
                    }
                    match arx::transfer::webdav_move::prepare_webdav_move_tree(
                        &src_loc,
                        &dst_loc,
                        &selected_names,
                        focused_listed,
                        active_listed,
                    ) {
                        Ok((spec, queue_name)) => {
                            names = vec![queue_name];
                            Some(spec)
                        }
                        Err(msg) => {
                            state.message = Some(msg);
                            return true;
                        }
                    }
                } else {
                    None
                };

            // PACK Q1: capability truth from the exact Locations.
            let src_caps = state
                .registry
                .capabilities_for_location(&src_loc)
                .unwrap_or_default();
            let dst_caps = state
                .registry
                .capabilities_for_location(&dst_loc)
                .unwrap_or_default();
            let mut executors =
                arx::transfer::probe::local_executors(arx::transfer::probe::detect_local_tools());
            executors.s3 = !s3_specs.is_empty();
            if webdav_spec.is_some() {
                executors.webdav = true;
            }
            let request = arx::transfer::TransferRequest {
                source: src_loc.clone(),
                destination: dst_loc.clone(),
                source_provider: src_provider,
                destination_provider: dst_provider,
                source_capabilities: src_caps,
                destination_capabilities: dst_caps,
                intent: arx::transfer::TransferIntent::Move,
                executors,
                delete_extraneous: false,
                archive_spec: None,
                s3_spec: None,
                webdav_spec,
            };
            let over_ssh = src_provider == ProviderId::Sftp || dst_provider == ProviderId::Sftp;
            if over_ssh && !request.executors.rsync {
                state.message = Some("Moving over SSH needs rsync; use copy (F5) instead".into());
                return true;
            }
            queue_transfers(state, sync, request, s3_specs, names, "Move");
            true
        }
        _ => false,
    }
}

// S3-40/41 F5 wiring: upload spec uses frozen S3ObjectRef, never entry.name.
#[cfg(test)]
mod tests {
    use super::*;
    use arx::transfer::{
        ExecutorAvailability, S3TransferSpec, TransferIntent, TransferMethod, TransferPlanner,
        TransferRequest,
    };
    use arx::vfs::CapabilitySet;

    fn local_row(name: &str, kind: EntryKind) -> ListedEntry {
        ListedEntry {
            entry: Entry {
                name: name.into(),
                kind,
                size: Some(1),
                modified_unix_ms: None,
            },
            identity: EntryIdentity::Other,
        }
    }

    // The destination comes from the S3 pane's folder, not from an object in it.
    #[test]
    fn uploads_go_into_the_open_s3_folder() {
        let registry = ProviderRegistry::new();
        registry.register_s3_targets(
            &arx::config::parse_config(
                "[[s3.targets]]\nid = \"bound\"\nname = \"B\"\nbucket = \"bk\"\n\
                 [[s3.targets]]\nid = \"account\"\nname = \"A\"\n",
            )
            .unwrap()
            .s3
            .targets,
        );
        let rows = [
            local_row("a.txt", EntryKind::File),
            local_row("b.txt", EntryKind::File),
            local_row("sub", EntryKind::Directory),
        ];
        let rows: Vec<&ListedEntry> = rows.iter().collect();
        let build = |target: &str, bucket: Option<&str>, prefix: &str, names: &[&str]| {
            build_s3_upload_specs(
                &registry,
                &Location::S3 {
                    target: target.into(),
                    bucket: bucket.map(Into::into),
                    prefix: prefix.into(),
                },
                &PathBuf::from("/src"),
                &names.iter().map(|n| n.to_string()).collect::<Vec<_>>(),
                &rows,
            )
        };
        let upload = |name: &str, target: &str, key: &str| S3TransferSpec::UploadOne {
            local_source: PathBuf::from("/src").join(name),
            destination: arx::vfs::s3::S3ObjectRef {
                target: target.into(),
                bucket: "bk".into(),
                key: key.into(),
            },
        };
        assert_eq!(
            build("account", Some("bk"), "p", &["a.txt", "b.txt"]).unwrap(),
            [
                upload("a.txt", "account", "p/a.txt"),
                upload("b.txt", "account", "p/b.txt")
            ]
        );
        assert_eq!(
            build("bound", None, "", &["a.txt"]).unwrap(),
            [upload("a.txt", "bound", "a.txt")]
        );
        assert!(build("account", None, "", &["a.txt"]).is_err());
        assert_eq!(
            build("account", Some("bk"), "p", &["sub"]).unwrap(),
            [S3TransferSpec::UploadTree {
                local_source: PathBuf::from("/src/sub"),
                destination: arx::vfs::s3::S3PrefixRef {
                    target: "account".into(),
                    bucket: "bk".into(),
                    prefix: "p/sub/".into(),
                },
            }]
        );
        assert!(build("account", Some("bk"), "", &["gone"]).is_err());
    }

    #[test]
    fn s3_selection_resolves_to_exact_rows() {
        let object = |key: &str, name: &str| ListedEntry {
            identity: EntryIdentity::S3Object(arx::vfs::s3::S3ObjectRef {
                target: "t".into(),
                bucket: "bk".into(),
                key: key.into(),
            }),
            ..local_row(name, EntryKind::File)
        };
        let folder = ListedEntry {
            identity: EntryIdentity::S3Prefix(arx::vfs::s3::S3PrefixRef {
                target: "t".into(),
                bucket: "bk".into(),
                prefix: "p/same/".into(),
            }),
            ..local_row("same", EntryKind::Directory)
        };
        let (one, same) = (object("p/one", "one"), object("p/same", "same"));
        let listed = [&one, &same, &folder];
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();

        assert_eq!(s3_rows(&names(&["one"]), None, &listed).unwrap(), [&one]);
        assert_eq!(s3_rows(&[], Some(&folder), &listed).unwrap(), [&folder]);
        assert!(s3_rows(&names(&["same"]), None, &listed).is_err());
        assert!(s3_rows(&names(&["gone"]), Some(&one), &listed).is_err());
        assert!(matches!(
            build_s3_download_spec(&folder, &PathBuf::from("/dst")).unwrap(),
            S3TransferSpec::DownloadTree { source, local_destination }
                if source.prefix == "p/same/" && local_destination.ends_with("dst/same")
        ));
    }

    // Download: source is the frozen ref verbatim — key never reconstructed.
    #[test]
    fn download_spec_preserves_frozen_s3_ref_verbatim() {
        let s3_ref = arx::vfs::s3::S3ObjectRef {
            target: "tgt".into(),
            bucket: "bk".into(),
            key: "deep/existing/key".into(),
        };
        let s3_listed = ListedEntry {
            entry: Entry {
                name: "display-name".into(), // must NOT override the key
                kind: EntryKind::File,
                size: Some(42),
                modified_unix_ms: Some(1),
            },
            identity: EntryIdentity::S3Object(s3_ref.clone()),
        };
        let spec = build_s3_download_spec(&s3_listed, &PathBuf::from("/local/dst")).unwrap();
        let S3TransferSpec::DownloadOne {
            source,
            local_destination,
        } = spec
        else {
            panic!("expected DownloadOne");
        };
        assert_eq!(source.key, "deep/existing/key");
        assert_eq!(source, s3_ref);
        assert_eq!(local_destination, PathBuf::from("/local/dst/key"));
    }

    // Planner selects TransferMethod::S3 when the request carries a frozen spec
    // and executors.s3 == true.
    #[test]
    fn planner_selects_s3_method_for_frozen_copy_request() {
        let s3_ref = arx::vfs::s3::S3ObjectRef {
            target: "tgt".into(),
            bucket: "bk".into(),
            key: "path/file".into(),
        };
        let spec = S3TransferSpec::DownloadOne {
            source: s3_ref.clone(),
            local_destination: PathBuf::from("/dst/file"),
        };
        let request = TransferRequest {
            source: Location::S3 {
                target: "tgt".into(),
                bucket: Some("bk".into()),
                prefix: String::new(),
            },
            destination: Location::Local(PathBuf::from("/dst")),
            source_provider: ProviderId::S3,
            destination_provider: ProviderId::Local,
            source_capabilities: CapabilitySet::NONE,
            destination_capabilities: CapabilitySet::NONE,
            intent: TransferIntent::Copy,
            executors: ExecutorAvailability {
                native: true,
                rsync: false,
                sftp: false,
                s3: true,
                webdav: false,
            },
            delete_extraneous: false,
            archive_spec: None,
            s3_spec: Some(spec),
            webdav_spec: None,
        };
        let plan = TransferPlanner::plan(request).unwrap();
        assert_eq!(plan.method, TransferMethod::S3);
        assert!(plan.s3_spec.is_some());
        assert_eq!(
            plan.s3_spec.unwrap(),
            S3TransferSpec::DownloadOne {
                source: s3_ref,
                local_destination: PathBuf::from("/dst/file")
            }
        );
    }

    #[test]
    fn wrong_s3_identity_is_rejected() {
        let listed = ListedEntry {
            entry: Entry {
                name: "display-name".into(),
                kind: EntryKind::File,
                size: None,
                modified_unix_ms: None,
            },
            identity: EntryIdentity::Other,
        };

        assert_eq!(
            build_s3_download_spec(&listed, &PathBuf::from("/local/dst")),
            Err("Open a bucket and pick files or folders to copy".into())
        );
    }

    #[tokio::test]
    async fn webdav_multi_selection_dispatch_queues_one_job() {
        let registry = ProviderRegistry::new();
        let sync = sync_runtime(registry.clone());
        let mut state = AppState {
            registry,
            ..AppState::default()
        };
        state.left.location = Location::Local(PathBuf::from("/active"));
        state.right.location = Location::WebDav {
            target: "dav".into(),
            path: "/dst/".into(),
        };
        state.active = Pane::Left;
        let scope = state.left.location.clone();
        state.toggle_selection(Pane::Left, &scope, "A.txt");
        state.toggle_selection(Pane::Left, &scope, "B.txt");
        let a = ListedEntry {
            entry: Entry {
                name: "A.txt".into(),
                kind: EntryKind::File,
                size: Some(1),
                modified_unix_ms: None,
            },
            identity: EntryIdentity::Other,
        };
        let b = ListedEntry {
            entry: Entry {
                name: "B.txt".into(),
                kind: EntryKind::File,
                size: Some(1),
                modified_unix_ms: None,
            },
            identity: EntryIdentity::Other,
        };

        assert!(handle_action(
            &mut state,
            &Action::Copy,
            Some(&a.entry),
            Some(&a),
            &[&a, &b],
            &sync,
        ));
        let message = state.message.as_deref().expect("queue confirmation");
        assert!(
            message.starts_with("Copy queued ("),
            "unexpected message: {message}"
        );
        assert_eq!(
            sync.jobs.snapshot().len(),
            1,
            "one batch selection = one job"
        );
    }

    #[tokio::test]
    async fn webdav_move_dispatch_queues_one_transaction_job() {
        let registry = ProviderRegistry::new();
        let sync = sync_runtime(registry.clone());
        let mut state = AppState {
            registry,
            ..AppState::default()
        };
        state.left.location = Location::WebDav {
            target: "src".into(),
            path: "/active/".into(),
        };
        state.right.location = Location::WebDav {
            target: "dst".into(),
            path: "/archive/".into(),
        };
        state.active = Pane::Left;
        let source = ListedEntry {
            entry: Entry {
                name: "tree".into(),
                kind: EntryKind::Directory,
                size: None,
                modified_unix_ms: None,
            },
            identity: EntryIdentity::WebDavCollection(arx::vfs::WebDavCollectionRef {
                target: "src".into(),
                href: "/native/tree%20exact/?rev=4".into(),
            }),
        };

        assert!(handle_action(
            &mut state,
            &Action::Move,
            Some(&source.entry),
            Some(&source),
            &[&source],
            &sync,
        ));
        let message = state.message.as_deref().expect("queue confirmation");
        assert!(
            message.starts_with("Move queued ("),
            "unexpected message: {message}"
        );
        assert_eq!(sync.jobs.snapshot().len(), 1, "one MoveTree = one job");
    }

    fn sync_runtime(registry: ProviderRegistry) -> SyncUiRuntime {
        let jobs = arx::jobs::JobManager::new();
        let (job_events, _job_rx) = mpsc::unbounded_channel();
        let (verification_events, _verification_rx) = mpsc::unbounded_channel();
        let (launch_events, _launch_rx) = mpsc::unbounded_channel();
        SyncUiRuntime {
            controller: WorkspaceSyncController::new(registry.clone()),
            jobs: jobs.clone(),
            job_events: job_events.clone(),
            verification_events,
            launch_events,
            transfers: arx::transfer_queue_runtime::TransferQueueRuntime::new(
                jobs,
                job_events,
                registry,
                arx::transfer_queue::TransferQueueConfig::default(),
            ),
        }
    }

    #[test]
    fn non_transfer_action_returns_false() {
        let registry = ProviderRegistry::new();
        let sync = sync_runtime(registry.clone());
        let mut state = AppState {
            registry,
            ..AppState::default()
        };

        assert!(!handle_action(
            &mut state,
            &Action::Quit,
            None,
            None,
            &[],
            &sync,
        ));
    }
}
