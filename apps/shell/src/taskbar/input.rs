//! What taskbar input does, decided from the current snapshot at the moment it happens.

use crate::{
    app::{BarTarget, Shell},
    model::groups::{GroupKey, TaskGroup},
    runtime::{DisplayId, ShellContext, service::Request},
    status::audio::Device,
};
use floaters_ipc::{ShellShortcut, Snapshot, WindowAction};

/// What clicking a group does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClickOutcome {
    Launch,
    Activate(u64),
    Minimize(u64),
    OpenPicker,
}

/// The interaction table's click rule, applied to the group as it is now.
pub(crate) fn click_outcome(group: &TaskGroup, snapshot: &Snapshot) -> ClickOutcome {
    match group.windows.as_slice() {
        [] => ClickOutcome::Launch,
        [window] => {
            let minimized = snapshot
                .windows
                .iter()
                .find(|candidate| candidate.id == *window)
                .is_none_or(|candidate| candidate.minimized);
            if snapshot.focused == Some(*window) && !minimized {
                ClickOutcome::Minimize(*window)
            } else {
                ClickOutcome::Activate(*window)
            }
        }
        _ => ClickOutcome::OpenPicker,
    }
}

/// The first group a pointer `x` sits before, in reading order.
///
/// Taskbar pins flow right to left in a right-to-left language, so the side that counts as
/// "before" a button's midpoint flips with the direction.
pub(crate) fn pin_before(rtl: bool, x: f32, slot: &crate::ui::layout::AppSlot) -> bool {
    let midpoint = thornyui::geometry::coordinate(slot.rect.x + slot.rect.width / 2);
    if rtl { x > midpoint } else { x < midpoint }
}

impl Shell {
    /// The group with `key` on `display`, if its panel still shows one.
    pub(crate) fn group(&self, display: DisplayId, key: &GroupKey) -> Option<&TaskGroup> {
        self.panels
            .get(&display)?
            .groups
            .iter()
            .find(|group| group.key == *key)
    }

    /// Runs the interaction table's click on `key`'s group.
    pub(crate) fn group_click(
        &mut self,
        display: DisplayId,
        key: &GroupKey,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(group) = self.group(display, key).cloned() else {
            return;
        };
        // Whatever the click does next takes over from Start.
        self.close_start(cx);
        match click_outcome(&group, &self.snapshot) {
            ClickOutcome::Launch => {
                if let Some(desktop_id) = group.desktop_id {
                    self.launch_desktop(&desktop_id, cx);
                }
            }
            ClickOutcome::Activate(window) => {
                self.dismiss_all_popups(cx);
                self.window_action(WindowAction::Activate, Some(window), cx);
            }
            ClickOutcome::Minimize(window) => {
                self.dismiss_all_popups(cx);
                self.window_action(WindowAction::Minimize, Some(window), cx);
            }
            ClickOutcome::OpenPicker => self.open_picker(display, key.clone(), true, cx),
        }
    }

    /// Launches `desktop_id`, showing a bounded pending indicator on its button.
    pub(crate) fn launch_desktop(&mut self, desktop_id: &str, cx: &mut ShellContext<'_>) {
        self.dismiss_all_popups(cx);
        let Some(application) = self.catalog.find(desktop_id) else {
            let message = self.strings().no_longer_installed.clone();
            self.show_error(message, cx);
            return;
        };
        let name = application.name.clone();
        let command = application.target.command();
        let desktop_id = desktop_id.to_owned();
        let Some(id) = self.next_launch_id() else {
            let message = self.strings().busy.clone();
            self.show_error(message, cx);
            return;
        };
        let request = Request::Launch {
            id,
            name: name.clone(),
            command,
        };
        if self.requests.submit(request).is_err() {
            let message = format!("{name}: {}", self.strings().busy);
            self.show_error(message, cx);
            return;
        }
        self.note_launch(desktop_id);
        self.refresh_panels(cx);
    }

    /// Launches another instance of `key`'s application when its entry allows that.
    pub(crate) fn group_new_instance(
        &mut self,
        display: DisplayId,
        key: &GroupKey,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(desktop_id) = self
            .group(display, key)
            .and_then(|group| group.desktop_id.clone())
        else {
            return;
        };
        let permitted = self
            .catalog
            .find(&desktop_id)
            .is_some_and(|application| !application.single_main_window);
        if permitted {
            self.launch_desktop(&desktop_id, cx);
        }
    }

    pub(crate) fn toggle_taskbar_pin(&mut self, desktop_id: &str, cx: &mut ShellContext<'_>) {
        let desktop_id = desktop_id.to_owned();
        self.edit_preferences(
            move |preferences| {
                if let Some(index) = preferences
                    .taskbar_pins
                    .iter()
                    .position(|pin| *pin == desktop_id)
                {
                    preferences.taskbar_pins.remove(index);
                } else if preferences.taskbar_pins.len() < crate::model::preferences::MAX_PINS {
                    preferences.taskbar_pins.push(desktop_id);
                }
            },
            cx,
        );
    }

    /// Puts `replacement` where the missing pin `missing` was, or removes `missing` when
    /// `replacement` is already pinned elsewhere.
    pub(crate) fn replace_taskbar_pin(
        &mut self,
        missing: String,
        replacement: String,
        cx: &mut ShellContext<'_>,
    ) {
        self.edit_preferences(
            move |preferences| {
                let pins = &mut preferences.taskbar_pins;
                let Some(index) = pins.iter().position(|pin| *pin == missing) else {
                    return;
                };
                if pins.contains(&replacement) {
                    pins.remove(index);
                } else {
                    pins[index] = replacement;
                }
            },
            cx,
        );
    }

    /// Whether `desktop_id` is pinned to the taskbar.
    pub(crate) fn pinned_to_taskbar(&self, desktop_id: &str) -> bool {
        self.preferences
            .taskbar_pins
            .iter()
            .any(|pin| pin == desktop_id)
    }

    /// Moves a pinned button to `target` among the pins, keeping the others in order.
    pub(crate) fn move_pin(
        &mut self,
        desktop_id: String,
        target: usize,
        cx: &mut ShellContext<'_>,
    ) {
        self.edit_preferences(
            move |preferences| {
                let Some(current) = preferences
                    .taskbar_pins
                    .iter()
                    .position(|pin| *pin == desktop_id)
                else {
                    return;
                };
                let pin = preferences.taskbar_pins.remove(current);
                let target = target.min(preferences.taskbar_pins.len());
                preferences.taskbar_pins.insert(target, pin);
            },
            cx,
        );
    }

    /// Runs a compositor shortcut on its output.
    pub(crate) fn run_shortcut(
        &mut self,
        shortcut: ShellShortcut,
        output: Option<u32>,
        cx: &mut ShellContext<'_>,
    ) {
        let exact = output.and_then(|output| self.display_of_output(output, cx));
        if let ShellShortcut::WindowMenu { window, x, y } = shortcut {
            // The point is relative to that output, so no other display will do.
            if let Some(display) = exact {
                self.open_window_menu(display, window, (x, y), cx);
            }
            return;
        }
        match shortcut {
            ShellShortcut::VolumeUp => return self.volume_key_pressed(true, exact, cx),
            ShellShortcut::VolumeDown => return self.volume_key_pressed(false, exact, cx),
            ShellShortcut::VolumeReleased => return self.volume_key_released(cx),
            ShellShortcut::VolumeMute => return self.toggle_mute(Device::Sink, exact),
            ShellShortcut::MicrophoneMute => return self.toggle_mute(Device::Source, exact),
            _ => {}
        }
        let Some(display) = exact.or_else(|| self.panels.keys().next().copied()) else {
            return;
        };
        match shortcut {
            ShellShortcut::Start => self.toggle_start(display, false, cx),
            ShellShortcut::Taskbar => self.enter_taskbar_navigation(display, cx),
            ShellShortcut::ActivateApp { index } => {
                let key = self
                    .panels
                    .get(&display)
                    .and_then(|panel| panel.groups.get(usize::from(index)))
                    .map(|group| group.key.clone());
                if let Some(key) = key {
                    self.group_click(display, &key, cx);
                }
            }
            ShellShortcut::WindowMenu { .. }
            | ShellShortcut::VolumeUp
            | ShellShortcut::VolumeDown
            | ShellShortcut::VolumeReleased
            | ShellShortcut::VolumeMute
            | ShellShortcut::MicrophoneMute => {}
        }
    }

    /// Focuses the first taskbar button for keyboard navigation; repeating leaves navigation.
    pub(crate) fn enter_taskbar_navigation(
        &mut self,
        display: DisplayId,
        cx: &mut ShellContext<'_>,
    ) {
        if self
            .panels
            .get(&display)
            .is_some_and(|panel| panel.keyboard.is_some())
        {
            self.leave_taskbar_navigation(display, cx);
            return;
        }
        self.dismiss_all_popups(cx);
        let Some(panel) = self.panels.get_mut(&display) else {
            return;
        };
        panel.keyboard = Some(BarTarget::Start);
        let surface = panel.surface;
        cx.set_keyboard_focus(surface, true);
        cx.mark_dirty(surface);
    }

    /// Ends taskbar navigation and returns focus to the previously active application.
    pub(crate) fn leave_taskbar_navigation(
        &mut self,
        display: DisplayId,
        cx: &mut ShellContext<'_>,
    ) {
        if let Some(panel) = self.panels.get_mut(&display) {
            panel.keyboard = None;
            let surface = panel.surface;
            cx.set_keyboard_focus(surface, false);
            cx.mark_dirty(surface);
        }
    }

    /// Runs the button that holds keyboard focus.
    pub(crate) fn taskbar_activate(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let Some(target) = self
            .panels
            .get(&display)
            .and_then(|panel| panel.keyboard.clone())
        else {
            return;
        };
        match target {
            BarTarget::Start => self.toggle_start(display, false, cx),
            BarTarget::Search => self.toggle_start(display, true, cx),
            BarTarget::App(key) => self.group_click(display, &key, cx),
            BarTarget::Overflow => self.open_overflow_menu(display, cx),
            BarTarget::Sound => self.toggle_sound_panel(display, true, cx),
            BarTarget::ShowDesktop => {
                self.dismiss_all_popups(cx);
                self.window_action(WindowAction::ShowDesktop, None, cx);
            }
        }
    }

    /// Moves taskbar keyboard focus `delta` controls, staying within the bar.
    pub(crate) fn taskbar_move_focus(
        &mut self,
        display: DisplayId,
        delta: i32,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(panel) = self.panels.get_mut(&display) else {
            return;
        };
        let targets = bar_targets(panel);
        let Some(current) = panel
            .keyboard
            .as_ref()
            .and_then(|target| targets.iter().position(|candidate| candidate == target))
        else {
            panel.keyboard = targets.first().cloned();
            cx.mark_dirty(panel.surface);
            return;
        };
        let moved = current
            .saturating_add_signed(isize::try_from(delta).unwrap_or(0))
            .min(targets.len().saturating_sub(1));
        panel.keyboard = targets.get(moved).cloned();
        cx.mark_dirty(panel.surface);
    }

    /// Moves taskbar keyboard focus to the first or last control.
    pub(crate) fn taskbar_focus_edge(
        &mut self,
        display: DisplayId,
        end: bool,
        cx: &mut ShellContext<'_>,
    ) {
        if let Some(panel) = self.panels.get_mut(&display) {
            let targets = bar_targets(panel);
            panel.keyboard = if end {
                targets.last().cloned()
            } else {
                targets.first().cloned()
            };
            cx.mark_dirty(panel.surface);
        }
    }
}

/// The focusable taskbar controls in visual order. Of the status area only the sound section has
/// something to open.
fn bar_targets(panel: &crate::app::Panel) -> Vec<BarTarget> {
    let mut targets = Vec::new();
    if panel.bar.start.is_some() {
        targets.push(BarTarget::Start);
    }
    if panel.bar.search.is_some() {
        targets.push(BarTarget::Search);
    }
    targets.extend(
        panel
            .bar
            .apps
            .iter()
            .filter_map(|slot| panel.groups.get(slot.group))
            .map(|group| BarTarget::App(group.key.clone())),
    );
    if panel.bar.overflow.is_some() {
        targets.push(BarTarget::Overflow);
    }
    if panel.bar.sound.is_some() {
        targets.push(BarTarget::Sound);
    }
    if panel.bar.desktop.is_some() {
        targets.push(BarTarget::ShowDesktop);
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::groups::GroupKey;
    use floaters_ipc::{ShellIntegration, Window};

    fn group(windows: &[u64]) -> TaskGroup {
        TaskGroup {
            key: GroupKey::AppId("a".into()),
            desktop_id: Some("a".into()),
            name: "A".into(),
            icon: "a".into(),
            windows: windows.to_vec(),
            pinned: false,
            focused: false,
            pending: false,
            missing_entry: false,
        }
    }

    fn snapshot(focused: Option<u64>, minimized: bool) -> Snapshot {
        Snapshot {
            workspace: 0,
            workspaces: vec![0],
            overview: false,
            animating: false,
            focused,
            windows: vec![Window {
                id: 1,
                title: String::new(),
                app_id: "a".into(),
                workspace: 0,
                output: 1,
                geometry: [0, 0, 1, 1],
                minimized,
                placement: "floating".into(),
                always_on_top: false,
                icon_name: None,
                icon_path: None,
                pid: None,
            }],
            outputs: Vec::new(),
            layers: Vec::new(),
            switcher: None,
            next_switcher: None,
            next_switcher_reverse: None,
            keyboard: floaters_ipc::KeyboardLayouts::default(),
            shell: ShellIntegration::default(),
        }
    }

    #[test]
    fn clicks_follow_the_interaction_table() {
        assert_eq!(
            click_outcome(&group(&[]), &snapshot(None, false)),
            ClickOutcome::Launch
        );
        assert_eq!(
            click_outcome(&group(&[1]), &snapshot(None, false)),
            ClickOutcome::Activate(1)
        );
        assert_eq!(
            click_outcome(&group(&[1]), &snapshot(Some(1), true)),
            ClickOutcome::Activate(1)
        );
        assert_eq!(
            click_outcome(&group(&[1]), &snapshot(Some(1), false)),
            ClickOutcome::Minimize(1)
        );
        assert_eq!(
            click_outcome(&group(&[1, 2]), &snapshot(Some(1), false)),
            ClickOutcome::OpenPicker
        );
    }
}
