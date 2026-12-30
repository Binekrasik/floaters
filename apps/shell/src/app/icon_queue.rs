//! Loading icons in the background.

use super::Shell;
use crate::{
    runtime::{BackgroundResult, ShellContext},
    switcher,
    switcher::icons,
    ui::{icon_cache::IconKey, layout},
};
use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};
use thornyui::Image;

/// Application icons kept in memory before the least recently used are forgotten.
pub(super) const MAX_ICONS: usize = 512;

impl Shell {
    /// The icon named `name`, `logical` pixels wide at `scale`.
    pub(crate) fn app_icon(&self, name: &str, logical: u32, scale: f32) -> Arc<Image> {
        Arc::clone(
            self.icon_cache
                .get(&(icons::key(name), physical_icon_size(logical, scale)))
                .unwrap_or(&self.fallback_icon),
        )
    }

    /// Queues icons for `names` at `logical` pixels; arrival marks surfaces dirty.
    pub(crate) fn queue_icons(
        &mut self,
        names: impl IntoIterator<Item = String>,
        logical: u32,
        scale: f32,
        cx: &mut ShellContext<'_>,
    ) {
        let size = physical_icon_size(logical, scale);
        self.queue_sized_icons(names.into_iter().map(|name| (name, size)), cx);
    }

    /// Queues icons given with their physical sizes.
    fn queue_sized_icons(
        &mut self,
        wanted: impl IntoIterator<Item = (String, u32)>,
        cx: &mut ShellContext<'_>,
    ) {
        for (name, size) in wanted {
            let key = (icons::key(&name), size);
            if self.icon_cache.get(&key).is_none() {
                self.icons_to_load.entry(key).or_insert(name);
            }
        }
        self.load_queued_icons(cx);
    }

    /// Names and physical sizes of the icons that stay in use while nothing changes: the
    /// windows' for Alt+Tab at every display's scale, and every taskbar's groups and tray items.
    fn icons_in_use(&self) -> Vec<(String, u32)> {
        let window_sizes: BTreeSet<u32> = self
            .switcher_overlays
            .values()
            .map(|overlay| physical_icon_size(switcher::ICON_SIZE, overlay.scale))
            .collect();
        let mut icons: Vec<_> = self
            .snapshot
            .windows
            .iter()
            .map(|window| icons::window_icon(window, None))
            .flat_map(|icon| window_sizes.iter().map(move |&size| (icon.clone(), size)))
            .collect();
        let preferred_density = self.bar_density();
        for panel in self.panels.values() {
            let group_size =
                physical_icon_size(panel.density(preferred_density).app_icon(), panel.scale);
            icons.extend(
                panel
                    .groups
                    .iter()
                    .map(|group| (group.icon.clone(), group_size)),
            );
            let tray_size = physical_icon_size(layout::TRAY_ICON, panel.scale);
            icons.extend(
                self.tray
                    .icon_names()
                    .map(|name| (name.to_owned(), tray_size)),
            );
        }
        if let Some(panel) = self
            .sound
            .panel_display()
            .and_then(|display| self.panels.get(&display))
        {
            let size = physical_icon_size(crate::sound::APP_ICON, panel.scale);
            icons.extend(self.sound_app_icons().map(|name| (name, size)));
        }
        icons
    }

    /// Queues the icons in use that are not loaded yet.
    pub(super) fn queue_icons_in_use(&mut self, cx: &mut ShellContext<'_>) {
        let icons = self.icons_in_use();
        self.queue_sized_icons(icons, cx);
    }

    /// Runs one loader at a time; a completion starts the next batch.
    pub(super) fn load_queued_icons(&mut self, cx: &mut ShellContext<'_>) {
        if self.icon_loading || self.icons_to_load.is_empty() {
            return;
        }
        self.icon_loading = true;
        let batch: Vec<_> = std::mem::take(&mut self.icons_to_load)
            .into_iter()
            .collect();
        cx.spawn_background(move || {
            let loaded = batch
                .into_iter()
                .map(|((key, size), name)| {
                    let icon = icons::load(&name, size);
                    ((key, size), icon)
                })
                .collect();
            BackgroundResult::Icons(loaded)
        });
    }

    pub(super) fn store_icons(
        &mut self,
        loaded: Vec<(IconKey, Arc<Image>)>,
        cx: &mut ShellContext<'_>,
    ) {
        if loaded.is_empty() {
            return;
        }
        let in_use: HashSet<IconKey> = if self.icon_cache.overflows(loaded.len()) {
            self.icons_in_use()
                .into_iter()
                .map(|(name, size)| (icons::key(&name), size))
                .collect()
        } else {
            HashSet::new()
        };
        for (key, icon) in loaded {
            self.icon_cache.insert(key, icon, &in_use);
        }
        self.icon_generation = self.icon_generation.saturating_add(1);
        self.refresh_switcher_overlays(cx);
        cx.mark_all_dirty();
    }
}

/// The physical pixel size of an icon `logical` pixels wide at `scale`, so icons load at the size
/// they're drawn at and the renderer never resamples them.
fn physical_icon_size(logical: u32, scale: f32) -> u32 {
    thornyui::geometry::physical_side(thornyui::geometry::coordinate(logical), scale.max(1.0))
        .clamp(1, thornyui::images::MAX_ICON_SIZE)
}
