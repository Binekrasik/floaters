//! Icon lookup specs for windows; [`floaters_desktop::icons`] finds and decodes them.
pub(crate) use floaters_desktop::icons::{key, load};

/// Builds the icon lookup spec for `window`, preferring `xdg_toplevel_icon_v1` (`icon_name`, then
/// compositor-cached `icon_path`) before falling back to `desktop_icon` or `window.app_id`.
pub(crate) fn window_icon(window: &floaters_ipc::Window, desktop_icon: Option<&str>) -> String {
    let fallback = desktop_icon
        .filter(|icon| !icon.is_empty())
        .unwrap_or(&window.app_id);
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    for candidate in [
        window.icon_name.as_deref(),
        window.icon_path.as_deref(),
        Some(fallback),
    ]
    .into_iter()
    .flatten()
    {
        if !candidate.is_empty() && !parts.contains(&candidate) {
            parts.push(candidate);
        }
    }
    parts.join(&floaters_desktop::icons::CANDIDATE_SEP.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_icon_orders_candidates_and_falls_back_to_cached_png_path() {
        const GREEN_1X1_PNG: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 112, 56,
            96, 240, 31, 0, 4, 164, 2, 48, 98, 170, 35, 12, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        let root = std::env::temp_dir().join(format!("floaters-icon-path-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create test directory");
        let png = root.join("MixedCaseIcon.png");
        std::fs::write(&png, GREEN_1X1_PNG).expect("save test png");

        let path_str = png.to_string_lossy().into_owned();
        let window = floaters_ipc::Window {
            id: 42,
            title: "Minecraft* 26.4".to_owned(),
            app_id: "com.mojang.minecraft".to_owned(),
            workspace: 0,
            output: 1,
            geometry: [0, 0, 1280, 720],
            minimized: false,
            placement: "floating".to_owned(),
            always_on_top: false,
            icon_name: Some("nonexistent-theme-icon-name".to_owned()),
            icon_path: Some(path_str.clone()),
            pid: None,
        };
        let spec = window_icon(&window, None);
        assert_eq!(
            spec,
            format!("nonexistent-theme-icon-name\0{path_str}\0com.mojang.minecraft")
        );
        // Key must preserve absolute path casing while lowercasing theme names/app IDs.
        assert_eq!(
            key(&spec),
            format!("nonexistent-theme-icon-name\0{path_str}\0com.mojang.minecraft")
        );
        let loaded = load(&spec, 28);
        let fallback_img = thornyui::images::fallback_icon();
        assert_ne!(
            loaded.pixels(),
            fallback_img.pixels(),
            "missing theme icon name must fall through to the cached toplevel PNG"
        );
        std::fs::remove_dir_all(root).expect("remove test directory");
    }
}
