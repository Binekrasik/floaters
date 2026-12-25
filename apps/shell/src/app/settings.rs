//! Applying settings changes.

use super::Shell;
use crate::{
    model::{locale::Locale, preferences, preferences::Preferences},
    runtime::{DisplayId, ShellContext, SurfaceId},
};
use thornyui::Theme;

impl Shell {
    /// Adopts `preferences` from a valid outside edit, without writing them back.
    pub(super) fn replace_preferences(
        &mut self,
        preferences: Preferences,
        cx: &mut ShellContext<'_>,
    ) {
        self.preferences = preferences;
        // Menus and tile edits hold positions in the old arrangement.
        self.dismiss_all_popups(cx);
        self.start_preferences_replaced();
        self.after_preferences_change(cx);
    }

    /// Applies `edit` and, if it changed something, saves and refreshes everything derived.
    pub(crate) fn edit_preferences(
        &mut self,
        edit: impl FnOnce(&mut Preferences),
        cx: &mut ShellContext<'_>,
    ) {
        let mut edited = self.preferences.clone();
        edit(&mut edited);
        if edited == self.preferences {
            return;
        }
        let text = match preferences::to_text(&edited) {
            Ok(text) => text,
            Err(error) => {
                self.show_error(format!("Could not change settings: {error:#}"), cx);
                return;
            }
        };
        self.preferences = edited;
        self.requests.save_preferences(text);
        self.after_preferences_change(cx);
    }

    fn after_preferences_change(&mut self, cx: &mut ShellContext<'_>) {
        if !self.locale.is_for(&self.preferences.language) {
            self.locale = Locale::resolve(&self.preferences.language);
        }
        self.theme = Theme::new(self.preferences.theme_options(self.locale.direction));
        self.requests
            .check_network(self.preferences.network_check.clone());
        self.wallpaper_generation = self.wallpaper_generation.saturating_add(1);
        if self.preferences.reduced_motion {
            for panel in self.panels.values_mut() {
                panel.ui.anim.snap_all();
            }
        }
        let desired_height = self.bar_density().height();
        let to_resize: Vec<(DisplayId, SurfaceId, u32)> = self
            .panels
            .iter_mut()
            .filter_map(|(&display, panel)| {
                (panel.requested_height != desired_height).then(|| {
                    let previous = panel.requested_height;
                    panel.requested_height = desired_height;
                    (display, panel.surface, previous)
                })
            })
            .collect();
        if !to_resize.is_empty() {
            self.close_start(cx);
            // The menu that changed the height stays open, moved along with the bar's edge.
            self.hide_bar_tooltip(cx);
            self.close_picker(cx);
            for (display, surface, previous) in to_resize {
                let dy = i64::from(previous) - i64::from(desired_height);
                self.shift_menus(display, dy, cx);
                cx.resize_layer(
                    surface,
                    (0, desired_height),
                    i32::try_from(desired_height).unwrap_or(44),
                );
            }
        }
        self.refresh_clock(cx);
        self.refresh_panels(cx);
        self.refresh_wallpapers(cx);
        cx.mark_all_dirty();
    }
}
