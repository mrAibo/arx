//! One list for "find text in files" and for the trash.

use arx::app::{AppState, OverlayKind, PickList, PickTarget};
use arx::effect_dispatcher::{EffectDispatcher, EffectLane, EffectScope};
use arx::effects::Effect;
use arx::jobs::{JobEvent, JobKind, JobResult};
use arx::services::{PaneLoadPurpose, PaneLoader};
use arx::vfs::Location;
use arx::vfs::local::{LocalFs, TrashEntry};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState};

use super::quick_actions::display_safe_text;
use super::{SyncUiRuntime, centered_rect, schedule_pane_navigation};

pub(super) fn open(
    state: &mut AppState,
    title: String,
    effect: Effect,
    dispatcher: &EffectDispatcher,
) {
    stop(state, dispatcher);
    let id = dispatcher.dispatch(EffectLane::PickList, EffectScope::Global, effect);
    state.register_effect(EffectLane::PickList, id);
    state.open_overlay(OverlayKind::PickList);
    state.pick_list = Some(PickList {
        title,
        rows: Vec::new(),
        cursor: 0,
        loading: true,
    });
}

fn stop(state: &mut AppState, dispatcher: &EffectDispatcher) {
    if let Some(id) = state.pending_effect(EffectLane::PickList) {
        dispatcher.cancel(id);
    }
}

pub(super) fn handle_key(
    state: &mut AppState,
    key: KeyEvent,
    pane_loader: &PaneLoader,
    sync: &SyncUiRuntime,
    dispatcher: &EffectDispatcher,
) -> bool {
    let Some(list) = state.pick_list.as_mut() else {
        return false;
    };
    let last = list.rows.len().saturating_sub(1);
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => {
            stop(state, dispatcher);
            state.close_overlay(OverlayKind::PickList);
        }
        KeyCode::Up | KeyCode::Char('k') if !control => {
            list.cursor = list.cursor.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') if !control => list.cursor = (list.cursor + 1).min(last),
        KeyCode::PageUp => list.cursor = list.cursor.saturating_sub(10),
        KeyCode::PageDown => list.cursor = (list.cursor + 10).min(last),
        KeyCode::Home => list.cursor = 0,
        KeyCode::End => list.cursor = last,
        KeyCode::Enter => {
            let Some((_, target)) = list.rows.get(list.cursor).cloned() else {
                return true;
            };
            state.close_overlay(OverlayKind::PickList);
            match target {
                PickTarget::Show(path) => {
                    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
                        return true;
                    };
                    state.filter.clear();
                    state.focus_name = Some((
                        Location::Local(dir.to_path_buf()),
                        name.to_string_lossy().into_owned(),
                    ));
                    schedule_pane_navigation(
                        pane_loader,
                        state,
                        state.active,
                        Location::Local(dir.to_path_buf()),
                        PaneLoadPurpose::Navigate {
                            remember_current: true,
                        },
                    );
                }
                PickTarget::Restore(entry) => restore(state, entry, sync),
            }
        }
        _ => {}
    }
    true
}

fn restore(state: &mut AppState, entry: TrashEntry, sync: &SyncUiRuntime) {
    let shown = display_safe_text(&entry.original.to_string_lossy());
    let job = sync.jobs.create_job(
        "restore",
        JobKind::Move,
        format!("Restore {shown}"),
        None,
        entry
            .original
            .parent()
            .map(|dir| Location::Local(dir.into())),
    );
    state.jobs = sync.jobs.snapshot();
    state.message = Some(format!("Restore queued ({})", job.id));
    let (jobs, tx, id) = (sync.jobs.clone(), sync.job_events.clone(), job.id);
    tokio::spawn(async move {
        let _ = jobs.publish_event(&tx, JobEvent::Running { id: id.clone() });
        let result = tokio::task::spawn_blocking(move || LocalFs::restore_trash(&entry)).await;
        let event = match result.map_err(std::io::Error::other).and_then(|done| done) {
            Ok(()) => JobEvent::Completed {
                id,
                result: JobResult::generic(format!("Restored {shown}"), 1),
            },
            Err(error) => JobEvent::Failed {
                id,
                error: error.to_string(),
                result: None,
            },
        };
        let _ = jobs.publish_event(&tx, event);
    });
}

pub(super) fn render(frame: &mut Frame, area: Rect, list: &PickList) {
    let popup = centered_rect(85, 70, area);
    frame.render_widget(Clear, popup);
    let items: Vec<ListItem> = if list.rows.is_empty() {
        let text = if list.loading {
            "Working…"
        } else {
            "Nothing here"
        };
        vec![ListItem::new(text)]
    } else {
        let rows = list.rows.iter();
        rows.map(|(label, _)| ListItem::new(display_safe_text(label)))
            .collect()
    };
    let selected = (!list.rows.is_empty()).then_some(list.cursor);
    frame.render_stateful_widget(
        List::new(items)
            .highlight_symbol("> ")
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {} ", display_safe_text(&list.title)))
                    .border_style(Style::default().fg(Color::Magenta)),
            ),
        popup,
        &mut ListState::default().with_selected(selected),
    );
}
