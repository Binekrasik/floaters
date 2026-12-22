//! Source precedence and backend gates are pure; unsupported operations never reach device setters.
use super::schema::{self, Document, FIELDS, Profile};
use floaters_ipc::config::{Diagnostic, Edit};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Default)]
pub(super) struct Defaults {
    pub(super) cursor_theme: String,
    pub(super) cursor_size: u32,
    /// The system's keyboard layout configuration, used for unset keyboard fields.
    pub(super) keyboard: schema::Keyboard,
    pub(super) locks: BTreeMap<String, Value>,
}
impl Defaults {
    pub(super) fn launch(options: &crate::cli::Options, cursor: &crate::cursor::Settings) -> Self {
        let mut result = Self {
            cursor_theme: cursor.name.clone(),
            cursor_size: cursor.size,
            keyboard: crate::input::keyboard_layouts::system_keyboard(),
            locks: BTreeMap::new(),
        };
        if options.safe_mode {
            result.cursor_theme = "default".into();
            result.cursor_size = 24;
            return result;
        }
        if let Some(profile) = options.pointer.profile {
            result.locks.insert(
                "pointer.profile".into(),
                json!(
                    if profile == smithay::reexports::input::AccelProfile::Flat {
                        Profile::Flat
                    } else {
                        Profile::Adaptive
                    }
                ),
            );
        }
        if let Some(speed) = options.pointer.speed {
            result.locks.insert("pointer.speed".into(), json!(speed));
        }
        if options.mode_selection == crate::outputs::modes::ModeSelection::MaxRefreshRate {
            result
                .locks
                .insert("outputs.policy".into(), json!("max_refresh_rate"));
        }
        if std::env::var_os("XCURSOR_THEME").is_some() {
            result
                .locks
                .insert("cursor.theme".into(), json!(cursor.name));
        }
        if std::env::var_os("XCURSOR_SIZE").is_some() {
            result
                .locks
                .insert("cursor.size".into(), json!(cursor.size));
        }
        result
    }
    pub(super) fn resolve(&self, document: &Document) -> Document {
        let mut resolved = document.clone();
        if resolved.cursor.theme.is_none() {
            resolved.cursor.theme = Some(self.cursor_theme.clone());
        }
        if resolved.cursor.size.is_none() {
            resolved.cursor.size = Some(self.cursor_size);
        }
        let keyboard = &mut resolved.keyboard;
        if keyboard.layouts.is_none() {
            keyboard.layouts.clone_from(&self.keyboard.layouts);
        }
        if keyboard.model.is_none() {
            keyboard.model.clone_from(&self.keyboard.model);
        }
        if keyboard.options.is_none() {
            keyboard.options.clone_from(&self.keyboard.options);
        }
        if !self.locks.is_empty() {
            resolved = schema::edit(
                &resolved,
                &Edit::Patch {
                    fields: self.locks.clone(),
                },
            )
            .expect("validated launch locks fit schema");
        }
        resolved
    }
    pub(super) fn check_edit(&self, edit: &Edit, baseline: &Document) -> Result<(), Diagnostic> {
        match edit {
            Edit::Patch { fields } => {
                for path in fields.keys() {
                    if self.locks.contains_key(path) {
                        return Err(schema::error(
                            "locked_by_launch_option",
                            path,
                            "This field is locked for this session",
                        ));
                    }
                }
            }
            Edit::Document { text } => {
                let candidate = schema::value(&schema::parse(text)?);
                let baseline = schema::value(baseline);
                for path in self.locks.keys() {
                    if schema::field(&candidate, path) != schema::field(&baseline, path) {
                        return Err(schema::error(
                            "locked_by_launch_option",
                            path,
                            "This field is locked for this session",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
    pub(super) fn origins(
        &self,
        document: &Document,
        preferences: &Document,
        stored: Option<&Document>,
        explicit: &BTreeSet<String>,
        preview: bool,
    ) -> Value {
        let value = schema::value(document);
        let preferences = schema::value(preferences);
        let stored = schema::value(stored.unwrap_or(&Document::default()));
        Value::Object(FIELDS.iter().map(|path| {
            let origin = if self.locks.contains_key(*path) { if path.starts_with("cursor.") { "environment" } else { "launch" } }
                else if schema::field(&preferences,path) != schema::field(&stored,path) { if preview {"preview"} else {"session"} }
                else if explicit.contains(*path) { "file" } else if matches!(*path, "cursor.theme" | "cursor.size") { "desktop_default" } else if path.starts_with("keyboard.") && schema::field(&value, path).is_some_and(|value| !value.is_null()) { "system" } else { "default" };
            ((*path).into(), json!({"source": origin, "locked": self.locks.contains_key(*path), "value": schema::field(&value, path), "stored_value":schema::field(&stored,path), "stored_inactive":self.locks.contains_key(*path)&&explicit.contains(*path)}))
        }).collect())
    }
}

pub(super) fn prepare_diff(baseline: &Document, candidate: &Document) -> Result<(), Diagnostic> {
    let before = schema::value(baseline);
    let after = schema::value(candidate);
    for path in FIELDS {
        // Output fields are classified per output against the backend's support.
        if path.starts_with("outputs.")
            || schema::field(&before, path) == schema::field(&after, path)
        {
            continue;
        }
        if !live_field(path) {
            return Err(schema::error(
                "unsupported",
                path,
                "This backend cannot stage and reverse this change with independent recovery; the active generation is unchanged",
            ));
        }
    }
    Ok(())
}
pub(super) fn live_field(path: &str) -> bool {
    matches!(
        path,
        "keyboard.layouts"
            | "keyboard.model"
            | "keyboard.options"
            | "decorations.title_active"
            | "decorations.title_inactive"
            | "decorations.border_active"
            | "decorations.border_inactive"
            | "layer_blur.enabled"
            | "layer_blur.namespaces"
            | "layer_blur.size"
            | "layer_blur.passes"
            | "layer_blur.saturation"
            | "layer_blur.contrast"
            | "layer_blur.color_bias"
            | "animations.enabled"
            | "animations.duration_scale"
            | "animations.curve"
            | "lock.command"
            | "stylus.acceleration.enabled"
            | "stylus.acceleration.threshold"
            | "stylus.acceleration.floor"
            | "stylus.acceleration.min_gain"
            | "stylus.acceleration.smoothing_ms"
    )
}
fn application(path: &str) -> &'static str {
    if live_field(path) {
        "live"
    } else if path.starts_with("outputs.") {
        "per_output"
    } else {
        "unsupported"
    }
}
pub(super) fn capabilities() -> Value {
    json!({
        "schema_version": 1, "configuration_version": 2,
        "fields": FIELDS.iter().map(|path| json!({"path":path,"application":application(path)})).collect::<Vec<_>>(),
        "ranges": {"layer_blur.size":[1,32],"layer_blur.passes":[1,8],"layer_blur.saturation":[0,2],"layer_blur.contrast":[0,2],"layer_blur.color_bias":[-1,1],"pointer.speed":[-1,1],"stylus.acceleration.threshold":[1,10_000],"stylus.acceleration.floor":[0,10_000],"stylus.acceleration.min_gain":[0.1,1],"stylus.acceleration.smoothing_ms":[0,100],"cursor.size":[16,96],"animations.duration_scale":[0,2],"animations.curve":[0,1],"decorations.border_width":[0,16],"decorations.title_height":[16,64],"decorations.shadow_radius":[0,64],"outputs.rules.position":[-32_768,32_767],"outputs.rules.overscan":[0,10],"outputs.rules.scale":[1,3]},
        "limits":{"file_bytes":65_536,"expanded_bytes":262_144,"nesting":16,"bindings":256,"keyboard_layouts":4,"output_rules":32,"layer_blur_namespaces":64,"subscriptions":8,"subscription_queue_bytes":65_536,"request_records":256,"client_epochs":32},
        "preview_lease_ms":5000,"preview_max_hz":60,"epoch_lifetime_ms":600_000,
        "risky_live_changes":true,"native_output_changes":"per_output","nested_outputs":"parent_controlled",
        "recovery_overlay":true,"trial_ms":15_000,"output_scale":"unsupported","output_transform":"unsupported",
        "actions":["close","minimize","maximize","restore","fullscreen","snap_left","snap_right","cycle","show_desktop"],
        "reserved_controls":["Ctrl+Alt+Shift+BackSpace","Ctrl+Alt+Delete","Ctrl+Alt+Escape","Ctrl+Alt+F1..F12"]
    })
}
