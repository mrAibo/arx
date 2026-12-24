//! Press real keys, then look at the real files.
//!
//! Every test goes through the production input dispatcher, job queue and
//! response handlers; only the terminal itself is replaced.

use super::*;
use crossterm::event::{KeyEvent, MouseEvent};
use ratatui::backend::TestBackend;
use std::fs;
use std::path::Path;
use std::time::Duration;

struct Ui {
    dir: tempfile::TempDir,
    runtime: TuiRuntime,
    state: AppState,
    left: Vec<ListedEntry>,
    right: Vec<ListedEntry>,
    mouse_ui: MouseUiState,
    keys: KeyRouter,
    session: TuiTerminalSession,
}

impl Ui {
    /// ARX with `left/` and `right/` open; a path ending in `/` is a directory,
    /// any other file contains its own path.
    async fn new(paths: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for path in ["left/", "right/"].iter().chain(paths) {
            let full = dir.path().join(path);
            if path.ends_with('/') {
                fs::create_dir_all(full).unwrap();
            } else {
                fs::create_dir_all(full.parent().unwrap()).unwrap();
                fs::write(full, path).unwrap();
            }
        }
        let mut state = AppState::default();
        state.left.location = Location::Local(dir.path().join("left"));
        state.right.location = Location::Local(dir.path().join("right"));
        let runtime = TuiRuntime::new(&mut state, &arx::config::ArxConfig::default());
        schedule_pane_load(&runtime.pane_loader, &mut state, Pane::Left);
        schedule_pane_load(&runtime.pane_loader, &mut state, Pane::Right);
        let mut ui = Self {
            dir,
            runtime,
            state,
            left: Vec::new(),
            right: Vec::new(),
            mouse_ui: MouseUiState::default(),
            keys: KeyRouter::new(arx::input::Keymap::default()),
            session: TuiTerminalSession::detached(),
        };
        ui.settle().await;
        ui
    }

    /// Both panes at `location` with fixed rows and nothing loaded behind them.
    async fn at(location: Location, names: &[&str]) -> Self {
        let mut ui = Self::new(&[]).await;
        ui.state.left.location = location.clone();
        ui.state.right.location = location;
        ui.left = names
            .iter()
            .map(|name| ListedEntry {
                entry: Entry {
                    name: (*name).into(),
                    kind: EntryKind::File,
                    size: Some(1),
                    modified_unix_ms: None,
                },
                identity: EntryIdentity::Other,
            })
            .collect();
        ui
    }

    /// Let loads, effects and jobs finish: a few quiet ticks with no job left.
    async fn settle(&mut self) {
        let work = async {
            let mut quiet = 0;
            while quiet < 4 {
                let event = self.runtime.next_event().await;
                let busy = |job: &arx::jobs::Job| {
                    !job.status.is_terminal() && job.status != arx::jobs::JobStatus::Paused
                };
                if matches!(event, RuntimeEvent::Tick)
                    && self.state.pending_effects.is_empty()
                    && self.state.pending_pane_loads.is_empty()
                    && !self.runtime.job_manager.snapshot().iter().any(busy)
                {
                    quiet += 1;
                } else {
                    quiet = 0;
                }
                apply_runtime_event(
                    event,
                    &self.runtime,
                    &mut self.state,
                    &mut self.left,
                    &mut self.right,
                );
            }
        };
        tokio::time::timeout(Duration::from_secs(20), work)
            .await
            .expect("ARX did not become idle");
    }

    async fn input(&mut self, event: Event) {
        let (parent, more) = (virtual_parent_entry(), load_more_entry());
        let state = &self.state;
        let rows = |entries, pane, location| {
            apply_filter_with_parent_and_continuation(
                entries,
                &state.filter,
                location,
                &state.registry,
                &parent,
                &more,
                state.pane_listing_continuations.get(&pane),
            )
        };
        let left = rows(&self.left, Pane::Left, &state.left.location);
        let right = rows(&self.right, Pane::Right, &state.right.location);
        self.state.left.cursor = self.state.left.cursor.min(left.len().saturating_sub(1));
        self.state.right.cursor = self.state.right.cursor.min(right.len().saturating_sub(1));
        let left_entries: Vec<&Entry> = left.iter().map(VisiblePaneRow::entry).collect();
        let right_entries: Vec<&Entry> = right.iter().map(VisiblePaneRow::entry).collect();
        self.mouse_ui.frame_area = Some(Rect::new(0, 0, 120, 20));
        input_dispatch::handle_event(
            event,
            &mut self.state,
            &mut self.mouse_ui,
            &left,
            &right,
            &left_entries,
            &right_entries,
            &self.runtime.workspace_scanner,
            &self.runtime.sync,
            &self.runtime.effect_dispatcher,
            &self.runtime.pane_loader,
            &mut self.session,
            None,
            &mut self.keys,
        )
        .await
        .unwrap();
    }

    async fn chord(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        self.input(Event::Key(KeyEvent::new(code, modifiers))).await;
    }

    async fn key(&mut self, code: KeyCode) {
        self.chord(code, KeyModifiers::NONE).await;
    }

    async fn ctrl(&mut self, letter: char) {
        self.chord(KeyCode::Char(letter), KeyModifiers::CONTROL)
            .await;
    }

    async fn text(&mut self, text: &str) {
        for letter in text.chars() {
            self.key(KeyCode::Char(letter)).await;
        }
    }

    async fn mouse(&mut self, kind: MouseEventKind, column: u16, row: u16, shift: bool) {
        self.input(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: if shift {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            },
        }))
        .await;
    }

    /// Draw one frame as the event loop does and return the screen, line by line.
    fn screen(&mut self) -> Vec<String> {
        let names = |entries: &[ListedEntry]| -> Vec<Entry> {
            std::iter::once(virtual_parent_entry())
                .chain(entries.iter().map(|listed| listed.entry.clone()))
                .collect()
        };
        let (left, right) = (names(&self.left), names(&self.right));
        let mut lists: [ListState; 4] = Default::default();
        lists[0].select(Some(self.state.left.cursor));
        lists[1].select(Some(self.state.right.cursor));
        let [left_list, right_list, left_split, right_split] = &mut lists;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 20)).unwrap();
        let message = self.state.message.clone();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &mut self.state,
                    &self.mouse_ui,
                    left.len(),
                    right.len(),
                    &left.iter().collect::<Vec<_>>(),
                    &right.iter().collect::<Vec<_>>(),
                    left_list,
                    right_list,
                    left_split,
                    right_split,
                    &self.keys,
                    None,
                    false,
                    message.as_deref(),
                    &self.runtime.sync,
                )
            })
            .unwrap();
        self.state.left.list_offset = left_list.offset();
        self.state.right.list_offset = right_list.offset();
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .chunks(buffer.area.width as usize)
            .map(|line| line.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    fn path(&self, path: &str) -> std::path::PathBuf {
        self.dir.path().join(path)
    }

    /// Sorted names in a directory.
    fn ls(&self, path: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.path(path))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn read(&self, path: impl AsRef<Path>) -> String {
        fs::read_to_string(self.dir.path().join(path)).unwrap()
    }

    fn message(&self) -> &str {
        self.state.message.as_deref().unwrap_or_default()
    }

    fn selected(&self) -> usize {
        self.state
            .selection_count(Pane::Left, &self.state.left.location)
    }
}

// ---- local file operations ------------------------------------------------

#[tokio::test]
async fn f7_and_rename_work_in_the_active_pane() {
    let mut ui = Ui::new(&["left/same.txt", "right/same.txt"]).await;
    ui.key(KeyCode::Tab).await;

    ui.key(KeyCode::F(7)).await;
    ui.text("it's new").await;
    ui.key(KeyCode::Enter).await;
    ui.settle().await;
    assert_eq!(ui.ls("right"), ["it's new", "same.txt"]);

    ui.key(KeyCode::End).await;
    ui.chord(KeyCode::F(6), KeyModifiers::SHIFT).await;
    assert_eq!(ui.state.cmd, "same.txt");
    ui.text(".old").await;
    ui.key(KeyCode::Enter).await;
    ui.settle().await;
    assert_eq!(ui.ls("right"), ["it's new", "same.txt.old"]);
    assert_eq!(ui.ls("left"), ["same.txt"], "the other pane is untouched");
}

#[tokio::test]
async fn f6_moves_but_never_replaces_a_file() {
    let mut ui = Ui::new(&["left/a.txt", "left/b.txt", "right/a.txt"]).await;
    ui.key(KeyCode::Down).await;
    ui.key(KeyCode::F(6)).await;
    ui.settle().await;
    assert_eq!(ui.read("left/a.txt"), "left/a.txt");
    assert_eq!(ui.read("right/a.txt"), "right/a.txt");
    ui.ctrl('j').await;
    let screen = ui.screen().join("\n");
    assert!(screen.contains("already exists"), "{screen}");
    ui.ctrl('j').await;

    ui.key(KeyCode::End).await;
    ui.key(KeyCode::F(6)).await;
    ui.settle().await;
    assert_eq!(ui.ls("left"), ["a.txt"]);
    assert_eq!(ui.read("right/b.txt"), "left/b.txt");
}

#[tokio::test]
async fn f5_keeps_a_backup_of_the_file_it_replaces() {
    let mut ui = Ui::new(&["left/a.txt", "right/a.txt"]).await;
    ui.key(KeyCode::Down).await;
    ui.key(KeyCode::F(5)).await;
    ui.settle().await;
    let names = ui.ls("right");
    assert_eq!(names.len(), 2, "{names:?}");
    assert_eq!(ui.read("right/a.txt"), "left/a.txt");
    assert_eq!(ui.read(Path::new("right").join(&names[1])), "right/a.txt");
}

#[tokio::test]
async fn f5_refuses_to_copy_a_directory_into_itself() {
    let mut ui = Ui::new(&["left/d/file"]).await;
    ui.state.right.location = Location::Local(ui.path("left/d"));
    ui.key(KeyCode::Down).await;
    ui.key(KeyCode::F(5)).await;
    ui.settle().await;
    assert_eq!(ui.ls("left/d"), ["file"]);
}

#[tokio::test]
async fn cursor_stays_on_its_file_when_the_list_changes() {
    let mut ui = Ui::new(&["left/b", "left/c"]).await;
    ui.key(KeyCode::End).await;
    fs::write(ui.path("left/a"), "new").unwrap();
    ui.ctrl('r').await;
    ui.settle().await;
    ui.key(KeyCode::F(6)).await;
    ui.settle().await;
    assert_eq!(ui.ls("right"), ["c"]);

    // `c` is gone; the cursor takes the last file, not the one above it.
    ui.key(KeyCode::F(6)).await;
    ui.settle().await;
    assert_eq!(ui.ls("right"), ["b", "c"]);
}

#[tokio::test]
async fn click_in_a_scrolled_list_picks_the_file_under_the_pointer() {
    let names: Vec<String> = (10..60).map(|n| format!("left/f{n}")).collect();
    let mut ui = Ui::new(&names.iter().map(String::as_str).collect::<Vec<_>>()).await;
    ui.key(KeyCode::End).await;
    let screen = ui.screen();
    let row = screen
        .iter()
        .position(|line| line.contains(" f55 "))
        .expect("the end of the list is visible");
    ui.mouse(
        MouseEventKind::Down(MouseButton::Left),
        5,
        row as u16,
        false,
    )
    .await;
    ui.key(KeyCode::F(5)).await;
    ui.settle().await;
    assert_eq!(ui.ls("right"), ["f55"]);
}

#[tokio::test]
async fn pattern_selection_copies_only_matching_files() {
    let mut ui = Ui::new(&["left/a.log", "left/b.txt", "left/c.log"]).await;
    ui.text("+*.log").await;
    ui.key(KeyCode::Enter).await;
    ui.key(KeyCode::F(5)).await;
    ui.settle().await;
    assert_eq!(ui.ls("right"), ["a.log", "c.log"]);
}

#[tokio::test]
async fn archive_of_the_current_directory_opens_and_extracts() {
    let mut ui = Ui::new(&["src/sub/deep.txt"]).await;
    let status = std::process::Command::new("tar")
        .arg("czf")
        .arg(ui.path("left/x.tgz"))
        .arg("-C")
        .arg(ui.path("src"))
        .arg(".")
        .status()
        .unwrap();
    assert!(status.success());
    ui.ctrl('r').await;
    ui.settle().await;
    for _ in ["x.tgz", "sub"] {
        ui.key(KeyCode::End).await;
        ui.key(KeyCode::Enter).await;
        ui.settle().await;
    }
    ui.key(KeyCode::End).await;
    ui.key(KeyCode::F(5)).await;
    ui.settle().await;
    assert_eq!(ui.read("right/deep.txt"), "src/sub/deep.txt");
}

// ---- jobs -----------------------------------------------------------------

#[tokio::test]
async fn jobs_panel_cancels_and_pauses_the_real_transfer() {
    let mut ui = Ui::new(&["left/a.txt"]).await;
    ui.key(KeyCode::Down).await;

    // The queue has not run yet, so the job is still waiting.
    ui.key(KeyCode::F(5)).await;
    ui.ctrl('j').await;
    assert!(ui.screen().join("\n").contains("transfers [1 "));
    ui.key(KeyCode::Delete).await;
    ui.settle().await;
    assert!(ui.ls("right").is_empty(), "a cancelled copy never starts");
    ui.ctrl('j').await;

    ui.key(KeyCode::F(5)).await;
    ui.ctrl('j').await;
    ui.screen();
    ui.key(KeyCode::Down).await;
    ui.key(KeyCode::Char('p')).await;
    ui.settle().await;
    assert!(ui.ls("right").is_empty(), "a paused copy waits");
    ui.screen();
    ui.key(KeyCode::Char('r')).await;
    ui.settle().await;
    assert_eq!(ui.ls("right"), ["a.txt"]);
}

#[tokio::test]
async fn quit_asks_once_while_a_job_is_running() {
    let mut ui = Ui::new(&["left/a.txt"]).await;
    ui.key(KeyCode::Down).await;
    ui.key(KeyCode::F(5)).await;

    ui.key(KeyCode::F(10)).await;
    assert!(!ui.state.should_quit);
    assert_eq!(ui.message(), QUIT_PROMPT);
    ui.key(KeyCode::Up).await;
    ui.key(KeyCode::F(10)).await;
    assert!(!ui.state.should_quit, "another key withdraws the question");
    ui.key(KeyCode::F(10)).await;
    assert!(ui.state.should_quit);

    ui.state.should_quit = false;
    ui.settle().await;
    ui.key(KeyCode::F(10)).await;
    assert!(ui.state.should_quit, "nothing is running any more");
}

// ---- selection ------------------------------------------------------------

#[tokio::test]
async fn direct_selection_works_on_every_provider() {
    let s3 = Location::S3 {
        target: "acc".into(),
        bucket: Some("bucket".into()),
        prefix: String::new(),
    };
    let sftp = Location::Sftp {
        host: "demo".into(),
        path: "/tmp/work".into(),
    };
    let archive = Location::Archive {
        archive: "/tmp/bundle.tar.gz".into(),
        inner_path: String::new(),
    };
    let local = Location::Local("/tmp/work".into());
    for location in [s3, sftp, archive, local] {
        let mut ui = Ui::at(location.clone(), &["a.txt", "b.txt"]).await;
        ui.text("*").await;
        assert_eq!(ui.selected(), 2, "{location:?}");

        let mut ui = Ui::at(location.clone(), &["a.txt", "b.txt"]).await;
        ui.text("+a*").await;
        ui.key(KeyCode::Enter).await;
        assert_eq!(ui.selected(), 1, "{location:?}");
        assert!(ui.state.filter.is_empty());

        let mut ui = Ui::at(location.clone(), &["a.txt", "b.txt"]).await;
        let row = ui.screen().iter().position(|line| line.contains("a.txt"));
        let drag = MouseEventKind::Drag(MouseButton::Left);
        ui.mouse(drag, 5, row.unwrap() as u16, false).await;
        assert_eq!(ui.selected(), 1, "{location:?}");
    }
}

#[tokio::test]
async fn text_search_shows_the_found_file() {
    let mut ui = Ui::new(&["left/a", "left/sub/b", "left/sub/needle.txt"]).await;
    ui.chord(KeyCode::Char('f'), KeyModifiers::ALT).await;
    ui.text("SUB/NEEDLE").await;
    ui.key(KeyCode::Enter).await;
    ui.settle().await;
    let list = ui.state.pick_list.as_ref().unwrap();
    assert_eq!(list.rows.len(), 1);
    assert_eq!(list.rows[0].0, "sub/needle.txt:1:left/sub/needle.txt");

    ui.key(KeyCode::Enter).await;
    ui.settle().await;
    let dir = ui.dir.path().join("left/sub");
    assert_eq!(ui.state.left.location, Location::Local(dir));
    assert!(ui.state.pick_list.is_none());
}

#[tokio::test]
async fn s3_folder_delete_cannot_be_confirmed_before_it_is_counted() {
    let mut ui = Ui::new(&["left/a"]).await;
    ui.state.pending_delete = Some(arx::vfs::RemoteDeletePlan {
        location: Location::S3 {
            target: "acc".into(),
            bucket: Some("bucket".into()),
            prefix: String::new(),
        },
        targets: vec![arx::vfs::RemoteDeleteTarget {
            name: "dir".into(),
            kind: EntryKind::Directory,
            path: "dir/".into(),
        }],
        folder_objects: None,
        created_at: std::time::Instant::now(),
    });
    ui.key(KeyCode::Enter).await;
    assert_eq!(ui.message(), "Still counting; nothing was deleted yet");
    assert!(ui.state.pending_delete.is_some());
    assert!(ui.runtime.job_manager.snapshot().is_empty());

    ui.key(KeyCode::Esc).await;
    assert!(ui.state.pending_delete.is_none());
}

// ---- mouse and overlays ---------------------------------------------------

#[tokio::test]
async fn an_open_overlay_shields_the_panes_from_the_mouse() {
    let mut ui = Ui::new(&["left/a", "left/b", "left/c"]).await;
    ui.screen();
    ui.state.open_overlay(OverlayKind::Jobs);
    ui.mouse(MouseEventKind::ScrollDown, 5, 3, false).await;
    ui.mouse(MouseEventKind::Down(MouseButton::Left), 5, 3, true)
        .await;
    ui.mouse(MouseEventKind::Down(MouseButton::Right), 5, 3, false)
        .await;
    assert_eq!(ui.state.left.cursor, 0);
    assert_eq!(ui.selected(), 0);
    assert!(ui.mouse_ui.context_menu.is_none());
    assert_eq!(ui.state.active_overlay(), Some(OverlayKind::Jobs));
}

#[tokio::test]
async fn context_menu_owns_mouse_and_keys_until_escape() {
    let mut ui = Ui::new(&["left/a", "left/b", "left/c"]).await;
    ui.screen();
    ui.mouse(MouseEventKind::Down(MouseButton::Right), 5, 3, false)
        .await;
    assert!(ui.state.show_context_menu);
    let cursor = ui.state.left.cursor;
    ui.mouse(MouseEventKind::ScrollDown, 5, 3, false).await;
    ui.key(KeyCode::End).await;
    ui.key(KeyCode::F(6)).await;
    ui.settle().await;
    assert_eq!(ui.state.left.cursor, cursor);
    assert_eq!(ui.ls("left"), ["a", "b", "c"]);

    ui.key(KeyCode::Esc).await;
    assert!(!ui.state.show_context_menu);
    assert!(ui.mouse_ui.context_menu.is_none());
}

// ---- keys -----------------------------------------------------------------

#[tokio::test]
async fn split_keys_open_resize_and_close() {
    let mut ui = Ui::new(&["left/a"]).await;
    ui.ctrl('x').await;
    assert!(
        !ui.state.left.split,
        "a chord prefix does nothing by itself"
    );
    ui.key(KeyCode::Char('h')).await;
    assert!(ui.state.left.split && !ui.state.left.split_active);
    assert_eq!(
        ui.state.left.split_orientation,
        SplitOrientation::Horizontal
    );

    for _ in 0..30 {
        ui.ctrl('x').await;
        ui.key(KeyCode::Char('[')).await;
    }
    assert_eq!(ui.state.left.split_ratio, arx::app::SPLIT_RATIO_MIN);
    for _ in 0..30 {
        ui.ctrl('x').await;
        ui.key(KeyCode::Char(']')).await;
    }
    assert_eq!(ui.state.left.split_ratio, arx::app::SPLIT_RATIO_MAX);

    ui.ctrl('x').await;
    ui.key(KeyCode::Char('w')).await;
    assert!(!ui.state.left.split);

    // One physical owner: a second handler would toggle it straight back.
    ui.ctrl('\\').await;
    assert!(ui.state.left.split);
    assert_eq!(
        ui.state.left.split_orientation,
        SplitOrientation::Horizontal,
        "reopening remembers the orientation"
    );
}

#[tokio::test]
async fn tab_panel_and_info_keys_do_what_help_says() {
    let mut ui = Ui::new(&["left/a.txt"]).await;
    ui.ctrl('t').await;
    assert_eq!(ui.state.left.tabs.len(), 1);
    assert_eq!(ui.message(), "Tab 2/2");
    ui.settle().await;
    ui.ctrl('w').await;
    assert!(ui.state.left.tabs.is_empty());
    ui.settle().await;

    ui.chord(KeyCode::Char('t'), KeyModifiers::ALT).await;
    assert_eq!(ui.state.panel_mode, PanelMode::Brief);

    ui.state.left.cursor = 1;
    ui.ctrl('i').await;
    assert!(ui.state.viewer_content.join("\n").contains("a.txt"));
    assert!(!ui.state.show_infra);
}

#[tokio::test]
async fn escape_closes_infrastructure_center() {
    let mut ui = Ui::new(&[]).await;
    ui.state.open_overlay(OverlayKind::Infrastructure);
    ui.key(KeyCode::Esc).await;
    assert_eq!(ui.state.active_overlay(), None);
}

/// The delete question names one server and folder. Nothing on screen may
/// redirect it: not a click, nor whichever pane is active when it is answered.
#[tokio::test]
async fn webdav_delete_stays_on_the_server_it_asked_about() {
    let mut ui = Ui::new(&[]).await;
    // No password is stored for it, so the delete stops before any request.
    ui.state.registry.register_webdav_targets(
        &arx::config::parse_config(
            "[[webdav.targets]]\nid = \"dav\"\nname = \"Dav\"\n\
             url = \"http://127.0.0.1:9/\"\nusername = \"u\"\n",
        )
        .unwrap()
        .webdav
        .targets,
    );
    let dav = Location::WebDav {
        target: "dav".into(),
        path: "/docs/".into(),
    };
    ui.state.left.location = dav;
    ui.left = vec![ListedEntry {
        entry: Entry {
            name: "tree".into(),
            kind: EntryKind::Directory,
            size: None,
            modified_unix_ms: None,
        },
        identity: EntryIdentity::WebDavCollection(arx::vfs::WebDavCollectionRef {
            target: "dav".into(),
            href: "/docs/tree/".into(),
        }),
    }];
    ui.key(KeyCode::Down).await;
    ui.key(KeyCode::F(8)).await;
    assert!(ui.state.pending_webdav_delete.is_some(), "{}", ui.message());

    ui.screen();
    for button in [MouseButton::Left, MouseButton::Right] {
        ui.mouse(MouseEventKind::Down(button), 90, 3, false).await;
    }
    assert_eq!(ui.state.active, Pane::Left);
    assert!(!ui.state.show_context_menu);
    assert!(ui.state.pending_webdav_delete.is_some());

    ui.state.active = Pane::Right;
    ui.state.right.location = Location::WebDav {
        target: "other".into(),
        path: "/docs/".into(),
    };
    ui.key(KeyCode::Enter).await;
    // The refusal names the server that was asked.
    assert!(ui.message().ends_with(": dav"), "{}", ui.message());
}

#[tokio::test]
async fn copy_into_an_empty_s3_bucket_queues_every_selected_file() {
    let mut ui = Ui::new(&["left/a", "left/b", "left/c"]).await;
    ui.state.right.location = Location::S3 {
        target: "none".into(),
        bucket: Some("bucket".into()),
        prefix: String::new(),
    };
    ui.right.clear();
    ui.text("*").await;
    ui.key(KeyCode::F(5)).await;
    assert_eq!(ui.message(), "Copy queued (3 items)");
    assert_eq!(ui.runtime.job_manager.snapshot().len(), 3);
}
