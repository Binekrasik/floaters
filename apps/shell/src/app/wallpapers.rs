//! The wallpaper surface of each output.

use super::{Shell, SurfaceRole};
use crate::{
    model::preferences,
    runtime::{
        BackgroundResult, DisplayId, LayerAnchor, LayerKeyboard, LayerSpec, ShellContext,
        ShellLayer,
    },
    wallpaper,
};

impl Shell {
    pub(super) fn open_wallpaper(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let surface = cx.open_layer(LayerSpec {
            display,
            namespace: "floaters-wallpaper".to_owned(),
            layer: ShellLayer::Background,
            anchor: LayerAnchor::TOP | LayerAnchor::BOTTOM | LayerAnchor::LEFT | LayerAnchor::RIGHT,
            size: (0, 0),
            exclusive_zone: -1,
            margin: (0, 0, 0, 0),
            keyboard: LayerKeyboard::None,
            input_region: Some(Vec::new()),
            title: self.strings().a11y_desktop.clone(),
            a11y: false,
            has_effects: false,
            has_session_name: false,
        });
        self.surface_roles
            .insert(surface, SurfaceRole::Wallpaper(display));
        self.wallpapers.insert(display, surface);
        self.refresh_wallpaper(display, cx);
    }

    /// Restarts the wallpaper decode for every display after a preference change.
    pub(super) fn refresh_wallpapers(&mut self, cx: &mut ShellContext<'_>) {
        let displays: Vec<_> = self.wallpapers.keys().copied().collect();
        for display in displays {
            self.refresh_wallpaper(display, cx);
        }
    }

    /// The wallpaper spec `display` uses, by connector name when known.
    pub(crate) fn wallpaper_spec(&self, display: DisplayId) -> preferences::WallpaperSpec {
        let output_name = self.panels.get(&display).and_then(|panel| {
            let output_id = panel.output?;
            self.snapshot
                .outputs
                .iter()
                .find(|output| output.id == output_id)
                .map(|output| output.name.as_str())
        });
        output_name
            .and_then(|name| self.preferences.wallpaper_outputs.get(name))
            .unwrap_or(&self.preferences.wallpaper)
            .clone()
    }

    /// Decodes this display's image off-thread. Superseded results are dropped by generation.
    fn refresh_wallpaper(&mut self, display: DisplayId, cx: &mut ShellContext<'_>) {
        let output_name = Self::find_display_output(&self.snapshot, display, cx)
            .map(|output| output.name.clone());
        let spec = output_name
            .as_deref()
            .and_then(|name| self.preferences.wallpaper_outputs.get(name))
            .unwrap_or(&self.preferences.wallpaper)
            .clone();
        let generation = self.wallpaper_generation;
        if let Some(path) = spec.image {
            let size = cx.display(display).map(|display| display.size);
            cx.spawn_background(move || BackgroundResult::Wallpaper {
                display,
                generation,
                image: wallpaper::decode(&path, spec.fit, size),
            });
        } else {
            self.wallpaper_images.remove(&display);
            if let Some(&surface) = self.wallpapers.get(&display) {
                cx.mark_dirty(surface);
            }
        }
    }
}
