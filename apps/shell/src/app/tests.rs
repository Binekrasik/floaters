use super::*;
use floaters_ipc::{ShellIntegration, ShortcutEvent};

fn snapshot_with(shortcuts: Vec<ShortcutEvent>) -> Snapshot {
    Snapshot {
        workspace: 0,
        workspaces: vec![0],
        overview: false,
        animating: false,
        focused: None,
        windows: Vec::new(),
        outputs: Vec::new(),
        layers: Vec::new(),
        switcher: None,
        next_switcher: None,
        next_switcher_reverse: None,
        keyboard: floaters_ipc::KeyboardLayouts::default(),
        shell: ShellIntegration {
            contract: SHELL_CONTRACT,
            shortcuts,
            ..ShellIntegration::default()
        },
    }
}

fn event(sequence: u64) -> ShortcutEvent {
    ShortcutEvent {
        sequence,
        shortcut: ShellShortcut::Start,
        output: Some(1),
    }
}

#[test]
fn shortcuts_before_the_compositor_answered_never_run() {
    let snapshot = snapshot_with(vec![event(1), event(2)]);
    assert_eq!(new_shortcuts(&snapshot, None, false), Vec::new());
}

#[test]
fn only_shortcuts_newer_than_the_last_one_run_and_in_order() {
    let snapshot = snapshot_with(vec![event(1), event(2), event(3)]);
    assert_eq!(new_shortcuts(&snapshot, Some(1), true).len(), 2);
    assert_eq!(new_shortcuts(&snapshot, Some(3), true).len(), 0);
    assert_eq!(new_shortcuts(&snapshot, None, true).len(), 3);
}
