//! Taskbars: one per output, kept in step with the outputs and the desktop.

use super::{Mode, Panel, Shell, SurfaceRole};
use crate::{
    model::{groups, preferences::TaskbarScope},
    runtime::{
        DisplayId, LayerAnchor, LayerKeyboard, LayerSpec, ShellContext, ShellLayer, TimerAction,
        service::Request,
    },
    status::Section,
    switcher::OverlaySlot,
    taskbar,
    taskbar::TaskbarState,
    ui::{layout, layout::BarOptions},
};
use floaters_ipc::Snapshot;
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
use thornyui::Rect;

const MAX_PANELS: usize = 16;
/// Retry cadence for taskbar layouts the compositor has not applied.
const PUBLISH_RETRY: Duration = Duration::from_millis(250);

impl Shell {
    fn needs_publish_retry(&self) -> bool {
        !self.pending_launches.is_empty()
            || self
                .panels
                .values()
                .any(|panel| panel.width == 0 || panel.sent.is_none())
    }

    pub(super) fn ensure_publish_retry(&mut self, cx: &mut ShellContext<'_>) {
        if self.publish_retry_timer.is_none() && self.needs_publish_retry() {
            self.publish_retry_timer =
                Some(cx.schedule_after(PUBLISH_RETRY, TimerAction::PublishRetry));
        }
    }

    /// Preferred taskbar density from user settings.
    pub(crate) const fn bar_density(&self) -> layout::BarDensity {
        if self.preferences.compact_taskbar {
            layout::BarDensity::Compact
        } else {
            layout::BarDensity::Regular
        }
    }

    /// The snapshot output at this display's position, the mapping panels and overlays share.
    pub(crate) fn find_display_output<'a>(
        snapshot: &'a Snapshot,
        display: DisplayId,
        cx: &ShellContext<'_>,
    ) -> Option<&'a floaters_ipc::Output> {
        let origin = cx.display(display)?.origin;
        snapshot
            .outputs
            .iter()
            .find(|output| output.geometry[0] == origin.0 && output.geometry[1] == origin.1)
    }

    /// The display showing the snapshot `output`, when both are known.
    pub(crate) fn display_of_output(
        &self,
        output: u32,
        cx: &ShellContext<'_>,
    ) -> Option<DisplayId> {
        cx.displays()
            .iter()
            .map(|display| display.id)
            .find(|display| {
                Self::find_display_output(&self.snapshot, *display, cx)
                    .is_some_and(|candidate| candidate.id == output)
            })
    }

    /// Output-local work area of `display`.
    pub(crate) fn work_area(&self, display: DisplayId, cx: &ShellContext<'_>) -> Option<Rect> {
        let output = Self::find_display_output(&self.snapshot, display, cx)?;
        let [x, y, ox, oy] = [
            output.work_area[0] - output.geometry[0],
            output.work_area[1] - output.geometry[1],
            output.work_area[2],
            output.work_area[3],
        ];
        Some(Rect::new(
            u32::try_from(x).ok()?,
            u32::try_from(y).ok()?,
            u32::try_from(ox).ok()?,
            u32::try_from(oy).ok()?,
        ))
    }

    /// Output size of `display`, in logical pixels.
    pub(crate) fn output_size(
        &self,
        display: DisplayId,
        cx: &ShellContext<'_>,
    ) -> Option<(u32, u32)> {
        let output = Self::find_display_output(&self.snapshot, display, cx)?;
        Some((
            u32::try_from(output.geometry[2]).ok()?,
            u32::try_from(output.geometry[3]).ok()?,
        ))
    }

    /// Opens a panel on each display not served yet. New `DisplayId`s mean a new output.
    pub(crate) fn reconcile_displays(&mut self, cx: &mut ShellContext<'_>) {
        let displays: Vec<_> = cx.displays().to_vec();
        let connected: HashSet<_> = displays.iter().map(|display| display.id).collect();
        let removed: Vec<_> = self
            .panels
            .keys()
            .filter(|id| !connected.contains(id))
            .copied()
            .collect();
        for display in removed {
            if let Some(panel) = self.panels.remove(&display) {
                self.surface_roles.remove(&panel.surface);
                cx.close_layer(panel.surface);
            }
            if let Some(wallpaper) = self.wallpapers.remove(&display) {
                self.surface_roles.remove(&wallpaper);
                cx.close_layer(wallpaper);
            }
            self.wallpaper_images.remove(&display);
        }
        let removed_overlays: Vec<_> = self
            .switcher_overlays
            .keys()
            .filter(|(display, _)| !connected.contains(display))
            .copied()
            .collect();
        for key in removed_overlays {
            if let Some(overlay) = self.switcher_overlays.remove(&key) {
                self.surface_roles.remove(&overlay.surface);
                cx.close_layer(overlay.surface);
            }
        }
        if self
            .start
            .as_ref()
            .is_some_and(|start| !connected.contains(&start.display))
        {
            self.close_start(cx);
        }
        let popup_display = self.popup_display();
        if popup_display.is_some_and(|display| !connected.contains(&display)) {
            self.dismiss_all_popups(cx);
        }
        self.served_displays
            .retain(|served| connected.contains(served));
        for display in displays {
            let id = display.id;
            if self.served_displays.len() < MAX_PANELS && self.served_displays.insert(id) {
                if self.mode == Mode::Full {
                    self.open_panel(id, cx);
                    self.open_wallpaper(id, cx);
                }
                self.open_switcher_overlay(id, OverlaySlot::Primary, cx);
                self.open_switcher_overlay(id, OverlaySlot::ReverseForecast, cx);
            }
        }
    }

    fn open_panel(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let density = self.bar_density();
        let height = density.height();
        let surface = cx.open_layer(LayerSpec {
            display,
            namespace: "floaters-taskbar".to_owned(),
            layer: ShellLayer::Top,
            anchor: LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
            size: (0, height),
            exclusive_zone: i32::try_from(height).unwrap_or(44),
            margin: (0, 0, 0, 0),
            keyboard: LayerKeyboard::OnDemand,
            input_region: None,
            title: self.strings().a11y_taskbar.clone(),
            a11y: true,
            has_effects: true,
            has_session_name: false,
        });
        self.surface_roles
            .insert(surface, SurfaceRole::Taskbar(display));
        self.panels.insert(
            display,
            Panel {
                surface,
                width: 0,
                height: 0,
                requested_height: height,
                sent: None,
                groups: Vec::new(),
                bar: layout::bar_layout(
                    0,
                    0,
                    BarOptions {
                        density,
                        ..BarOptions::default()
                    },
                ),
                keyboard: None,
                output: None,
                scale: 1.0,
                clock_width: 0,
                ui: TaskbarState::default(),
            },
        );
        self.refresh_panels(cx);
    }

    /// The width the clock takes at `density`.
    pub(super) fn follow_clock_width(
        &mut self,
        density: layout::BarDensity,
        cx: &mut ShellContext<'_>,
    ) -> u32 {
        self.clock_width
            .follow(&self.theme, &self.clock, density, cx.text_mut())
    }

    /// Recomputes every panel's groups and layout from the current state and republishes.
    pub(crate) fn refresh_panels(&mut self, cx: &mut ShellContext<'_>) {
        let pending: HashSet<String> = self.pending_launches.keys().cloned().collect();
        let preferred_density = self.bar_density();
        let reduced_motion = self.preferences.reduced_motion;
        let start_open = self.start.is_some();
        let now = Instant::now();
        let (tray, tray_drawer) = self.tray_contents();
        let displays: Vec<DisplayId> = self.panels.keys().copied().collect();
        for display in displays {
            let output_id =
                Self::find_display_output(&self.snapshot, display, cx).map(|output| output.id);
            let density = self
                .panels
                .get(&display)
                .map_or(preferred_density, |panel| panel.density(preferred_density));
            let clock_width = self.follow_clock_width(density, cx);
            let mut arrange = |section| {
                crate::status::arrange(
                    &self.theme,
                    &self.locale.strings,
                    &self.status,
                    section,
                    density,
                    cx.text_mut(),
                )
            };
            let sound = arrange(Section::Sound);
            let system = arrange(Section::System);
            let groups = groups::build(&groups::GroupSource {
                snapshot: &self.snapshot,
                catalog: &self.catalog,
                pins: &self.preferences.taskbar_pins,
                // An output not yet in the snapshot shows no windows rather than every window.
                output: match self.preferences.taskbar_scope {
                    TaskbarScope::Output => Some(output_id.unwrap_or(u32::MAX)),
                    TaskbarScope::All => None,
                },
                pending: &pending,
            });
            let options = BarOptions {
                direction: self.locale.direction,
                clock_width,
                density,
                tray_icons: tray.len(),
                tray_drawer,
                sound_width: sound.width,
                system_width: system.width,
            };
            let theme = self.surface_theme_for_output(output_id, "floaters-taskbar");
            let Some(panel) = self.panels.get_mut(&display) else {
                continue;
            };
            let bar = layout::bar_layout(panel.width, groups.len(), options);
            panel.output = output_id;
            panel.clock_width = clock_width;
            panel.groups = groups;
            panel.bar = bar;
            panel.ui.anim.sync(taskbar::anim::SyncInput {
                groups: &panel.groups,
                bar: &panel.bar,
                tray: &tray,
                sound: &sound,
                system: &system,
                snapshot: &self.snapshot,
                theme: &theme,
                density,
                width: panel.width,
                start_open,
                reduced_motion,
                now,
            });
            cx.mark_dirty(panel.surface);
        }
        self.queue_icons_in_use(cx);
        self.publish_taskbars(cx);
    }

    /// Sends each mapped panel's layout when it differs from the one last sent.
    pub(super) fn publish_taskbars(&mut self, cx: &mut ShellContext<'_>) {
        for (display, panel) in &mut self.panels {
            if panel.width == 0 {
                continue;
            }
            let Some(output) = Self::find_display_output(&self.snapshot, *display, cx) else {
                continue;
            };
            let groups = &panel.groups;
            let layout = layout::published_layout(
                &panel.bar,
                self.snapshot.workspace,
                groups.len(),
                |index| {
                    groups
                        .get(index)
                        .map_or_else(Vec::new, |group| group.windows.clone())
                },
            );
            if panel.sent.as_ref() == Some(&layout) {
                continue;
            }
            panel.sent = Some(layout.clone());
            let request = Request::Taskbar {
                panel: u64::from(*display),
                output: output.id,
                layout,
            };
            if self.requests.submit(request).is_err() {
                panel.sent = None;
            }
        }
        self.ensure_publish_retry(cx);
    }

    /// Whether rounded corners and shadow margins can be used on this compositor.
    pub(crate) fn shaped_panels(&self) -> bool {
        self.has_contract() && self.snapshot.shell.shaped_regions
    }
}

/// Whether two window lists match on every field the shell renders or routes on (all except `geometry`).
pub(super) fn windows_chrome_equal(a: &[floaters_ipc::Window], b: &[floaters_ipc::Window]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(lhs, rhs)| {
            let floaters_ipc::Window {
                id,
                title,
                app_id,
                workspace,
                output,
                geometry: _,
                minimized,
                placement,
                always_on_top,
                icon_name,
                icon_path,
                pid,
            } = lhs;
            *id == rhs.id
                && *title == rhs.title
                && *app_id == rhs.app_id
                && *workspace == rhs.workspace
                && *output == rhs.output
                && *minimized == rhs.minimized
                && *placement == rhs.placement
                && *always_on_top == rhs.always_on_top
                && *icon_name == rhs.icon_name
                && *icon_path == rhs.icon_path
                && *pid == rhs.pid
        })
}

/// Whether two scale factors draw the same.
pub(super) fn same_scale(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.001
}
