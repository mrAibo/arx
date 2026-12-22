use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BrowserRoute {
    Unhandled,
    #[cfg(target_os = "linux")]
    OpenFilesystems,
    TreeFilterBackspace,
    SwitchPane,
    MoveUp,
    MoveDown,
    PageUp,
    PageDown,
    MoveFirst,
    MoveLast,
    InspectFocusedEntry,
    BeginRecursiveSearch,
    BeginFilter,
    MeasureDirectoryChildren,
    ActivateEntry,
    OpenParent,
    Refresh,
    SwapPanes,
    BeginRename,
    FileAttributes,
    FileInfo,
    SyncOtherPane,
    HistoryBack,
    ResizePanelLeft,
    ResizePanelRight,
    ToggleTabSwitcher,
    ToggleHistory,
    OpenSubshell,
    BeginGoTo,
    ToggleHidden,
    InvertSelection,
    BeginGlob,
    UserMenuOrSort,
    PageWithBat,
    CopyPathToClipboard,
    SaveWorkspace,
    ToggleTransferCenter,
    TreeClose,
    CloseInfrastructure,
    TogglePanelMode,
    TreeFilterChar(char),
    BeginCommand,
    SwitchTabNumber(usize),
    NewTab,
    CloseTab,
    PreviousTab,
    NextTab,
}

pub(super) fn classify(state: &AppState, key: KeyEvent) -> BrowserRoute {
    use BrowserRoute::*;

    #[cfg(target_os = "linux")]
    if key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::ALT) {
        return OpenFilesystems;
    }

    if key.code == KeyCode::Backspace && state.show_tree {
        return TreeFilterBackspace;
    }

    // The tree filter is a text field: letters are typed, not commands.
    if let KeyCode::Char(c) = key.code
        && state.show_tree
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return TreeFilterChar(c);
    }

    match key.code {
        KeyCode::Tab => SwitchPane,
        KeyCode::PageUp => PageUp,
        KeyCode::PageDown => PageDown,
        KeyCode::Home => MoveFirst,
        KeyCode::End => MoveLast,
        // Before plain Down, which would swallow it.
        KeyCode::Down if key.modifiers.contains(KeyModifiers::ALT) => HistoryBack,
        KeyCode::Up | KeyCode::Char('k') => MoveUp,
        KeyCode::Down | KeyCode::Char('j') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            MoveDown
        }
        KeyCode::Char(' ') if key.modifiers.contains(KeyModifiers::CONTROL) => InspectFocusedEntry,
        KeyCode::Char('/') if key.modifiers.contains(KeyModifiers::ALT) => BeginRecursiveSearch,
        KeyCode::Char('/') => BeginFilter,
        KeyCode::Enter
            if key.modifiers.contains(KeyModifiers::ALT)
                && key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            MeasureDirectoryChildren
        }
        KeyCode::Enter => ActivateEntry,
        KeyCode::Backspace => OpenParent,
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => Refresh,
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => SwapPanes,
        KeyCode::F(6) if key.modifiers.contains(KeyModifiers::SHIFT) => BeginRename,
        KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => FileAttributes,
        KeyCode::Char('i') if key.modifiers.contains(KeyModifiers::CONTROL) => FileInfo,
        KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::ALT) => SyncOtherPane,
        KeyCode::Left
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            ResizePanelLeft
        }
        KeyCode::Right
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            ResizePanelRight
        }
        KeyCode::Char('`') if key.modifiers.contains(KeyModifiers::ALT) => ToggleTabSwitcher,
        KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::ALT) => ToggleHistory,
        KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => OpenSubshell,
        KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => BeginGoTo,
        KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::CONTROL) => ToggleHidden,
        KeyCode::Char('*') => InvertSelection,
        KeyCode::Char('+') => BeginGlob,
        KeyCode::F(2) => UserMenuOrSort,
        KeyCode::F(3) if key.modifiers.contains(KeyModifiers::SHIFT) => PageWithBat,
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => CopyPathToClipboard,
        // #214: plain Ctrl+S only — Shift must not fall through to save.
        KeyCode::Char('s')
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            SaveWorkspace
        }
        KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => ToggleTransferCenter,
        KeyCode::Esc if state.show_tree => TreeClose,
        KeyCode::Esc if state.show_infra => CloseInfrastructure,
        // #212 authoritative route: Alt+T must remain panel-mode toggle even
        // while Smart Tree is open. Tree filter text owns only non-Control
        // characters that are not an explicit higher-priority browser route.
        KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::ALT) => TogglePanelMode,
        KeyCode::Char(c) if state.show_tree && !key.modifiers.contains(KeyModifiers::CONTROL) => {
            TreeFilterChar(c)
        }
        KeyCode::Char(':') => BeginCommand,
        KeyCode::Char(c)
            if key.modifiers.contains(KeyModifiers::ALT) && ('1'..='9').contains(&c) =>
        {
            SwitchTabNumber((c as u8 - b'1') as usize)
        }
        KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => NewTab,
        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => CloseTab,
        KeyCode::Left
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && !state.active_pane().tabs.is_empty() =>
        {
            PreviousTab
        }
        KeyCode::Right
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && state.active_pane().tabs.len() >= 2 =>
        {
            NextTab
        }
        _ => Unhandled,
    }
}

// ── #214 §13: browser legacy collision validation (real classifier, no copy) ──

fn arx_location(path: &str) -> arx::vfs::Location {
    arx::vfs::Location::Local(std::path::PathBuf::from(path))
}

/// Conservative representative Browser states used to probe the real legacy
/// classifier. Conditional claims (tree text keys, Esc while overlays open,
/// Ctrl+Left/Right with tabs) must be exposed.
fn representative_states() -> Vec<AppState> {
    let mut states = Vec::new();

    // 1) default browser state
    states.push(AppState::default());

    // 2) Smart Tree active
    states.push(AppState {
        show_tree: true,
        ..AppState::default()
    });

    // 3) Infrastructure active
    states.push(AppState {
        show_infra: true,
        ..AppState::default()
    });

    // 4) active pane with one tab
    #[allow(clippy::field_reassign_with_default)]
    let mut one_tab = AppState::default();
    one_tab.left.tabs = vec![(arx_location("/tmp"), 0)];
    states.push(one_tab);

    // 5) active pane with two tabs
    #[allow(clippy::field_reassign_with_default)]
    let mut two_tabs = AppState::default();
    two_tabs.left.tabs = vec![(arx_location("/tmp"), 0), (arx_location("/home"), 0)];
    states.push(two_tabs);

    states
}

fn to_key_event(stroke: arx::input::KeyStroke) -> crossterm::event::KeyEvent {
    // Real terminals deliver Ctrl+letter as the LOWERCASE char with CONTROL.
    // The config parser normalizes to uppercase, so probe with lowercase when
    // CONTROL is present to mirror genuine key events.
    let code = match (
        stroke.code,
        stroke.modifiers.contains(KeyModifiers::CONTROL),
    ) {
        (KeyCode::Char(c), true) => KeyCode::Char(c.to_ascii_lowercase()),
        (code, _) => code,
    };
    crossterm::event::KeyEvent::new(code, stroke.modifiers)
}

/// Reject user Browser overrides whose FIRST stroke is claimed by the real
/// legacy classifier under any representative state. Uses `classify` directly —
/// no duplicate reserved-key table.
pub fn validate_user_browser_bindings(keymap: &arx::input::Keymap) -> Result<(), String> {
    for binding in keymap.bindings() {
        if binding.source != arx::input::BindingSource::User
            || binding.context != InputContext::Browser
        {
            continue;
        }
        let Some(first) = binding.sequence.first().copied() else {
            continue;
        };
        let event = to_key_event(first);
        for state in representative_states().iter() {
            // Paging keys were free before they became built in; an existing user
            // binding for them keeps working because the keymap is asked first.
            if !matches!(
                classify(state, event),
                BrowserRoute::Unhandled
                    | BrowserRoute::PageUp
                    | BrowserRoute::PageDown
                    | BrowserRoute::MoveFirst
                    | BrowserRoute::MoveLast
            ) {
                return Err(format!(
                    "{} conflicts with a built-in browser route for {}",
                    first.label(),
                    binding.action.id().config_name(),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn route(code: KeyCode, modifiers: KeyModifiers) -> BrowserRoute {
        classify(&AppState::default(), key(code, modifiers))
    }

    #[test]
    fn corrected_tab_and_info_routes_are_deterministic() {
        assert_eq!(
            route(KeyCode::Char('t'), KeyModifiers::CONTROL),
            BrowserRoute::NewTab
        );
        assert_eq!(
            route(KeyCode::Char('t'), KeyModifiers::ALT),
            BrowserRoute::TogglePanelMode
        );
        assert_eq!(
            route(KeyCode::Char('i'), KeyModifiers::CONTROL),
            BrowserRoute::FileInfo
        );
    }

    #[test]
    fn corrected_alt_t_precedes_smart_tree_text_filter() {
        let state = AppState {
            show_tree: true,
            ..AppState::default()
        };
        assert_eq!(
            classify(&state, key(KeyCode::Char('t'), KeyModifiers::ALT)),
            BrowserRoute::TogglePanelMode
        );
    }

    #[test]
    fn navigation_keys_are_routed() {
        for (code, expected) in [
            (KeyCode::PageUp, BrowserRoute::PageUp),
            (KeyCode::PageDown, BrowserRoute::PageDown),
            (KeyCode::Home, BrowserRoute::MoveFirst),
            (KeyCode::End, BrowserRoute::MoveLast),
        ] {
            assert_eq!(route(code, KeyModifiers::NONE), expected);
        }
        assert_eq!(
            route(KeyCode::Down, KeyModifiers::ALT),
            BrowserRoute::HistoryBack
        );
    }

    #[test]
    fn tree_filter_accepts_every_plain_character() {
        let state = AppState {
            show_tree: true,
            ..AppState::default()
        };
        for c in "jk/*+:".chars() {
            assert_eq!(
                classify(&state, key(KeyCode::Char(c), KeyModifiers::NONE)),
                BrowserRoute::TreeFilterChar(c)
            );
        }
    }

    #[test]
    fn tree_filter_precedes_generic_browser_routes() {
        let state = AppState {
            show_tree: true,
            ..AppState::default()
        };
        assert_eq!(
            classify(&state, key(KeyCode::Backspace, KeyModifiers::NONE)),
            BrowserRoute::TreeFilterBackspace
        );
        assert_eq!(
            classify(&state, key(KeyCode::Char('z'), KeyModifiers::NONE)),
            BrowserRoute::TreeFilterChar('z')
        );
        assert_eq!(
            classify(&state, key(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            BrowserRoute::Unhandled
        );
        assert_eq!(
            route(KeyCode::Backspace, KeyModifiers::NONE),
            BrowserRoute::OpenParent
        );
    }

    #[test]
    fn alt_digits_carry_zero_based_tab_payloads() {
        for (digit, index) in ('1'..='9').zip(0..) {
            assert_eq!(
                route(KeyCode::Char(digit), KeyModifiers::ALT),
                BrowserRoute::SwitchTabNumber(index)
            );
        }
    }

    #[test]
    fn control_arrows_honor_existing_tab_guards() {
        let mut state = AppState::default();
        assert_eq!(
            classify(&state, key(KeyCode::Left, KeyModifiers::CONTROL)),
            BrowserRoute::Unhandled
        );
        assert_eq!(
            classify(&state, key(KeyCode::Right, KeyModifiers::CONTROL)),
            BrowserRoute::Unhandled
        );

        state.active_pane_mut().new_tab();
        assert_eq!(
            classify(&state, key(KeyCode::Left, KeyModifiers::CONTROL)),
            BrowserRoute::PreviousTab
        );
        assert_eq!(
            classify(&state, key(KeyCode::Right, KeyModifiers::CONTROL)),
            BrowserRoute::Unhandled
        );

        state.active_pane_mut().new_tab();
        assert_eq!(
            classify(&state, key(KeyCode::Right, KeyModifiers::CONTROL)),
            BrowserRoute::NextTab
        );
    }

    #[test]
    fn unknown_and_migrated_keys_have_no_legacy_route() {
        assert_eq!(
            route(KeyCode::F(11), KeyModifiers::NONE),
            BrowserRoute::Unhandled
        );
        for event in [
            key(KeyCode::Char('b'), KeyModifiers::CONTROL),
            key(KeyCode::Char('j'), KeyModifiers::CONTROL),
            key(KeyCode::Char('d'), KeyModifiers::CONTROL),
            key(KeyCode::Char('?'), KeyModifiers::NONE),
        ] {
            assert_eq!(
                classify(&AppState::default(), event),
                BrowserRoute::Unhandled
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_inspector_routes_precede_generic_fallbacks() {
        let state = AppState {
            show_tree: true,
            ..AppState::default()
        };
        assert_eq!(
            classify(&state, key(KeyCode::Char('d'), KeyModifiers::ALT)),
            BrowserRoute::OpenFilesystems
        );
    }

    #[test]
    fn parent_fallback_is_typed_and_has_no_physical_key_matcher() {
        const INPUT_DISPATCH_SOURCE: &str = include_str!("input_dispatch.rs");
        let fallback = INPUT_DISPATCH_SOURCE
            .split_once("KeyResolution::Unhandled => {}")
            .expect("KeyRouter fallback seam")
            .1
            .split_once("\n    Ok(InputDispatchOutcome {")
            .expect("input-dispatch tail seam")
            .0;
        assert!(fallback.contains("match browser_input::classify(state, key) {"));
        assert!(!fallback.contains("match key.code {"));
    }

    #[test]
    fn classifier_does_not_embed_a_second_static_keymap() {
        const SOURCE: &str = include_str!("browser_input.rs");
        let production = SOURCE
            .split_once("#[cfg(test)]")
            .expect("production/test seam")
            .0;
        assert!(!production.contains("fn key_router_owns"));
        assert!(!production.contains("KeyResolution::"));
        assert!(!production.contains("KeyBinding::"));
    }
}
