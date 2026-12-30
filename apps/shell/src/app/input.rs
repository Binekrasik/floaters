//! Keyboard, pointer and accessibility events, routed to the surface they belong to.

use super::{Shell, SurfaceRole};
use crate::{
    runtime::{
        ShellContext, SurfaceId,
        input::{KeyEvent, PointerButton, PointerEvent},
    },
    ui::a11y::A11yTarget,
};
use accesskit::Action as A11yAction;
use floaters_ipc::WindowAction;

impl Shell {
    pub(crate) fn surface_focused(
        &mut self,
        surface: SurfaceId,
        focused: bool,
        cx: &mut ShellContext<'_>,
    ) {
        if focused {
            return;
        }
        let Some(role) = self.surface_roles.get(&surface).copied() else {
            return;
        };
        match role {
            SurfaceRole::Start(session) => {
                let current = self.start.as_ref().is_some_and(|start| start.id == session);
                if current && self.menus.is_empty() {
                    self.close_start(cx);
                }
            }
            SurfaceRole::Menu(id) => {
                let leaf = self.menus.len().saturating_sub(1);
                if self.menu_level(id) == Some(leaf) {
                    self.close_menu_level(0, cx);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn handle_key(
        &mut self,
        surface: SurfaceId,
        event: &KeyEvent,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(role) = self.surface_roles.get(&surface).copied() else {
            return;
        };
        match role {
            SurfaceRole::Sound(id) => self.sound_key(id, event, cx),
            // The other surfaces act on presses alone.
            _ if !event.widget.pressed => {}
            SurfaceRole::Taskbar(display) => self.taskbar_key_down(display, event, cx),
            SurfaceRole::Start(session) => {
                if self.start.as_ref().is_some_and(|s| s.id == session) {
                    self.start_key(event, cx);
                }
            }
            SurfaceRole::Menu(id) => {
                if let Some(level) = self.menu_level(id) {
                    self.menu_key(level, event, cx);
                }
            }
            SurfaceRole::Picker(session)
                if self.picker.as_ref().is_some_and(|p| p.session == session) =>
            {
                self.picker_key(event, cx);
            }
            SurfaceRole::TrayDrawer(id)
                if self
                    .tray
                    .drawer
                    .as_ref()
                    .is_some_and(|drawer| drawer.id == id) =>
            {
                self.tray_drawer_key(event, cx);
            }
            _ => {}
        }
    }

    pub(crate) fn handle_pointer(
        &mut self,
        surface: SurfaceId,
        event: PointerEvent,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(role) = self.surface_roles.get(&surface).copied() else {
            return;
        };
        match role {
            SurfaceRole::Taskbar(display) => self.taskbar_pointer(display, event, cx),
            SurfaceRole::Start(session) => {
                if self.start.as_ref().is_some_and(|s| s.id == session) {
                    self.start_pointer(event, cx);
                }
            }
            SurfaceRole::Menu(id) => {
                if let Some(level) = self.menu_level(id) {
                    self.menu_pointer(level, event, cx);
                }
            }
            SurfaceRole::Picker(session)
                if self.picker.as_ref().is_some_and(|p| p.session == session) =>
            {
                self.picker_pointer_event(event, cx);
            }
            SurfaceRole::TrayDrawer(id)
                if self
                    .tray
                    .drawer
                    .as_ref()
                    .is_some_and(|drawer| drawer.id == id) =>
            {
                self.tray_drawer_pointer(event, cx);
            }
            SurfaceRole::Sound(id) => self.sound_pointer(id, event, cx),
            _ => {}
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per accessible control and action"
    )]
    pub(crate) fn handle_a11y_action(
        &mut self,
        surface: SurfaceId,
        target: A11yTarget,
        action: A11yAction,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(role) = self.surface_roles.get(&surface).copied() else {
            return;
        };
        match (role, target, action) {
            (SurfaceRole::Taskbar(display), A11yTarget::TaskbarStart, A11yAction::Click) => {
                self.toggle_start(display, false, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TaskbarSearch, A11yAction::Click) => {
                self.toggle_start(display, true, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TaskbarApp(key), A11yAction::Click) => {
                self.group_click(display, &key, cx);
            }
            (
                SurfaceRole::Taskbar(display),
                A11yTarget::TaskbarApp(key),
                A11yAction::ShowContextMenu,
            ) => {
                self.open_group_menu(display, &key, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::Taskbar, A11yAction::ShowContextMenu) => {
                self.taskbar_context_menu(display, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TaskbarOverflow, A11yAction::Click) => {
                self.open_overflow_menu(display, cx);
            }
            (SurfaceRole::Taskbar(_), A11yTarget::TaskbarShowDesktop, A11yAction::Click) => {
                self.close_start(cx);
                self.dismiss_all_popups(cx);
                self.window_action(WindowAction::ShowDesktop, None, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TrayChevron, A11yAction::Click) => {
                self.toggle_tray_drawer(display, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TaskbarSound, A11yAction::Click) => {
                self.toggle_sound_panel(display, false, cx);
            }
            (SurfaceRole::Sound(_), A11yTarget::SoundMute(device), A11yAction::Click) => {
                self.sound_mute_a11y(device);
            }
            (SurfaceRole::Sound(_), A11yTarget::SoundSlider(device), action) => {
                self.sound_slider_a11y(device, action, cx);
            }
            (SurfaceRole::Sound(_), A11yTarget::SoundApps(device), A11yAction::Click) => {
                self.show_sound_apps(device, false, cx);
            }
            (SurfaceRole::Sound(_), A11yTarget::SoundBack, A11yAction::Click) => {
                self.leave_sound_apps(false, cx);
            }
            (SurfaceRole::Sound(_), A11yTarget::SoundAppMute(device, app), A11yAction::Click) => {
                self.toggle_app_mute(device, &app, cx);
            }
            (SurfaceRole::Sound(_), A11yTarget::SoundAppSlider(device, app), action) => {
                self.sound_app_slider_a11y(device, &app, action, cx);
            }
            (SurfaceRole::Taskbar(display), A11yTarget::TrayItem(address), A11yAction::Click) => {
                self.tray_a11y(display, &address, PointerButton::Left, cx);
            }
            (
                SurfaceRole::Taskbar(display),
                A11yTarget::TrayItem(address),
                A11yAction::ShowContextMenu,
            ) => {
                self.tray_a11y(display, &address, PointerButton::Right, cx);
            }
            (SurfaceRole::TrayDrawer(_), A11yTarget::TrayItem(address), action) => {
                let button = if action == A11yAction::ShowContextMenu {
                    PointerButton::Right
                } else {
                    PointerButton::Left
                };
                if let Some(display) = self.tray.drawer.as_ref().map(|drawer| drawer.display) {
                    self.tray_a11y(display, &address, button, cx);
                }
            }
            (SurfaceRole::Menu(_), A11yTarget::MenuRow { menu_id, index }, A11yAction::Click) => {
                if let Some(level) = self.menu_level(menu_id) {
                    self.menu_activate(level, index, cx);
                }
            }
            (SurfaceRole::Menu(_), A11yTarget::MenuRow { menu_id, index }, A11yAction::Expand) => {
                if let Some(level) = self.menu_level(menu_id) {
                    self.menu_open_submenu(level, index, cx);
                }
            }
            (SurfaceRole::Picker(_), A11yTarget::PickerCard(index), A11yAction::Click) => {
                self.picker_activate(index, cx);
            }
            (SurfaceRole::Picker(_), A11yTarget::PickerClose(index), A11yAction::Click) => {
                self.picker_close_window(index, cx);
            }
            (SurfaceRole::Start(_), A11yTarget::StartSearch, A11yAction::Click) => {
                self.start_focus_search(cx);
            }
            (SurfaceRole::Start(_), A11yTarget::StartClearQuery, A11yAction::Click) => {
                self.start_clear_query(cx);
            }
            (SurfaceRole::Start(_), A11yTarget::StartTab(tab), A11yAction::Click) => {
                self.start_tab(tab, cx);
            }
            (
                SurfaceRole::Start(_),
                A11yTarget::StartApp { index, selection },
                A11yAction::Click,
            ) => {
                self.start_click_app(index, selection, cx);
            }
            (
                SurfaceRole::Start(_),
                A11yTarget::StartApp { index, .. },
                A11yAction::ShowContextMenu,
            ) => {
                self.start_a11y_app_menu(index, cx);
            }
            (
                SurfaceRole::Start(_),
                A11yTarget::StartTile { desktop_id, .. },
                A11yAction::Click,
            ) => {
                self.launch_from_start(&desktop_id, cx);
            }
            (
                SurfaceRole::Start(_),
                A11yTarget::StartTile { tile, .. },
                A11yAction::ShowContextMenu,
            ) => {
                self.start_a11y_tile_menu(tile, cx);
            }
            _ => {}
        }
    }
}
