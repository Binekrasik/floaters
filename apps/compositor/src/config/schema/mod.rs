//! Bounded, pure configuration parsing. Values remain private to the coordinator until validated.
#![warn(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
mod edit;
mod validate;

pub(super) use edit::{FIELDS, edit, explicit_fields, render};
use floaters_ipc::config::Diagnostic;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use toml_edit::Item;
pub(super) use validate::validate;
pub(crate) use validate::validate_keyboard;

pub(super) const MAX_FILE: usize = 65_536;
pub(super) const MAX_EXPANDED: usize = 262_144;
const MAX_DIAGNOSTIC_FIELD_BYTES: usize = 128;
const MAX_DIAGNOSTIC_MESSAGE_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Document {
    pub(crate) schema_version: u32,
    pub(crate) pointer: Pointer,
    pub(crate) stylus: Stylus,
    pub(crate) cursor: Cursor,
    pub(crate) keyboard: Keyboard,
    pub(crate) decorations: Decorations,
    pub(crate) animations: Animations,
    pub(crate) layer_blur: LayerBlur,
    pub(crate) lock: Lock,
    pub(crate) bindings: Vec<Binding>,
    pub(crate) outputs: Outputs,
}
impl Default for Document {
    fn default() -> Self {
        Self {
            schema_version: 1,
            pointer: Pointer::default(),
            stylus: Stylus::default(),
            cursor: Cursor::default(),
            keyboard: Keyboard::default(),
            decorations: Decorations::default(),
            animations: Animations::default(),
            layer_blur: LayerBlur::default(),
            lock: Lock::default(),
            bindings: Vec::new(),
            outputs: Outputs::default(),
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Pointer {
    pub(crate) profile: Option<Profile>,
    pub(crate) speed: Option<f64>,
}
/// Artist-mode stylus preferences.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Stylus {
    pub(crate) acceleration: StylusAcceleration,
}
/// The gain curve that slows the stylus cursor while the pen moves slowly.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StylusAcceleration {
    /// Whether slow pen motion moves the cursor less than the pen.
    pub(crate) enabled: bool,
    /// Pen speed, in logical pixels per second, from which the cursor follows the pen one to one.
    pub(crate) threshold: f64,
    /// Pen speed, in logical pixels per second, at and below which the gain is `min_gain`.
    pub(crate) floor: f64,
    /// The share of the pen's motion the cursor covers at `floor` and slower.
    pub(crate) min_gain: f64,
    /// Time constant, in milliseconds, of the exponential smoothing on the pen's speed.
    pub(crate) smoothing_ms: f64,
}
impl Default for StylusAcceleration {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold: 240.0,
            floor: 30.0,
            min_gain: 0.7,
            smoothing_ms: 10.0,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Profile {
    Flat,
    Adaptive,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Cursor {
    pub(crate) theme: Option<String>,
    pub(crate) size: Option<u32>,
}
/// The lock screen started for Super+L, logind's `Lock` and before sleep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Lock {
    /// The program and its arguments. It must be the `ext-session-lock-v1` client itself or
    /// `exec` it.
    pub(crate) command: Vec<String>,
}
impl Default for Lock {
    fn default() -> Self {
        Self {
            command: vec!["hyprlock".into()],
        }
    }
}
/// Most entries in `lock.command`, and the longest of them in bytes.
const MAX_LOCK_COMMAND: usize = 32;
const MAX_LOCK_ARGUMENT: usize = 1024;
/// XKB keymap names. Unset fields come from the system's layout configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Keyboard {
    /// Layouts Super+Space switches between, as `layout` or `layout(variant)`.
    pub(crate) layouts: Option<Vec<String>>,
    pub(crate) model: Option<String>,
    /// Comma-separated XKB options such as `ctrl:nocaps,compose:ralt`.
    pub(crate) options: Option<String>,
}
/// XKB keymaps hold at most four layout groups.
pub(crate) const MAX_KEYBOARD_LAYOUTS: usize = 4;
impl Keyboard {
    /// The layout names and variants, split from `layout(variant)` entries.
    pub(crate) fn layout_names(&self) -> Vec<(&str, &str)> {
        self.layouts
            .iter()
            .flatten()
            .map(|entry| split_layout(entry))
            .collect()
    }
    /// The keymap these names select; unset fields use the `XKB_DEFAULT_*` variables.
    pub(crate) fn compile(
        &self,
        context: &smithay::input::keyboard::xkb::Context,
    ) -> Option<smithay::input::keyboard::xkb::Keymap> {
        let names = self.layout_names();
        let layout = names.iter().map(|(layout, _)| *layout).collect::<Vec<_>>();
        let variant = names
            .iter()
            .map(|(_, variant)| *variant)
            .collect::<Vec<_>>();
        smithay::input::keyboard::xkb::Keymap::new_from_names(
            context,
            "",
            self.model.as_deref().unwrap_or(""),
            &layout.join(","),
            &variant.join(","),
            self.options.clone(),
            smithay::input::keyboard::xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
    }
}
/// Splits `layout(variant)` into its parts; a plain layout has an empty variant.
pub(crate) fn split_layout(entry: &str) -> (&str, &str) {
    entry
        .strip_suffix(')')
        .and_then(|rest| rest.split_once('('))
        .unwrap_or((entry, ""))
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Decorations {
    pub(crate) title_active: [f32; 4],
    pub(crate) title_inactive: [f32; 4],
    pub(crate) border_active: [f32; 4],
    pub(crate) border_inactive: [f32; 4],
    pub(crate) border_width: u32,
    pub(crate) title_height: u32,
    pub(crate) shadow_radius: u32,
}
/// `#242424`, the title bar of a `ThornyUI` window in the dark theme.
const TITLE_FILL: [f32; 4] = [36.0 / 255.0, 36.0 / 255.0, 36.0 / 255.0, 1.0];
/// `#333333`, a solid grey outline.
const OUTLINE: [f32; 4] = [51.0 / 255.0, 51.0 / 255.0, 51.0 / 255.0, 1.0];
impl Default for Decorations {
    fn default() -> Self {
        Self {
            // ThornyUI's dark title bar: its faint fill over the opaque window background.
            title_active: TITLE_FILL,
            title_inactive: TITLE_FILL,
            border_active: OUTLINE,
            border_inactive: OUTLINE,
            border_width: 1,
            title_height: 34,
            shadow_radius: 20,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct LayerBlur {
    pub(crate) enabled: bool,
    pub(crate) namespaces: Vec<String>,
    pub(crate) size: f32,
    pub(crate) passes: u32,
    pub(crate) saturation: f32,
    pub(crate) contrast: f32,
    pub(crate) color_bias: [f32; 3],
}
impl Default for LayerBlur {
    fn default() -> Self {
        Self {
            enabled: true,
            namespaces: vec![
                "floaters-taskbar".into(),
                "floaters-launcher".into(),
                "floaters-menu".into(),
                "floaters-picker".into(),
                "floaters-layouts".into(),
                "floaters-volume".into(),
                "floaters-sound".into(),
            ],
            size: 12.0,
            passes: 3,
            saturation: 1.0,
            contrast: 1.0,
            color_bias: [0.0; 3],
        }
    }
}
/// The layer blur of a compositor running without a configuration.
pub(crate) static DEFAULT_LAYER_BLUR: std::sync::LazyLock<LayerBlur> =
    std::sync::LazyLock::new(LayerBlur::default);
impl LayerBlur {
    pub(crate) fn settings(&self) -> Option<floaters_vulkan::BlurSettings> {
        self.enabled.then(|| {
            floaters_vulkan::BlurSettings::new(
                self.size,
                self.passes,
                self.saturation,
                self.contrast,
                self.color_bias,
            )
            .expect("configuration validates blur settings")
        })
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Animations {
    pub(crate) enabled: bool,
    pub(crate) duration_scale: f64,
    pub(crate) curve: [f64; 4],
}
impl Default for Animations {
    fn default() -> Self {
        Self {
            enabled: true,
            duration_scale: 1.0,
            curve: [0.143, 0.737, 0.397, 1.0],
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    chord: String,
    action: BindingAction,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BindingAction {
    Close,
    Minimize,
    Maximize,
    Restore,
    Fullscreen,
    SnapLeft,
    SnapRight,
    Cycle,
    ShowDesktop,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Outputs {
    pub(crate) policy: OutputPolicy,
    pub(crate) primary: Option<Identity>,
    pub(crate) rules: Vec<OutputRule>,
}
impl Default for Outputs {
    fn default() -> Self {
        Self {
            policy: OutputPolicy::Preferred,
            primary: None,
            rules: Vec::new(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OutputPolicy {
    Preferred,
    MaxRefreshRate,
}
pub(crate) use floaters_ipc::outputs::{Identity, Transform};
/// Settings for one output, matched by identity. Fields after `position` default to the
/// output's unchanged behaviour and are left out of saved documents while at their default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutputRule {
    pub(crate) identity: Identity,
    pub(crate) enabled: bool,
    pub(crate) mode: Option<String>,
    pub(crate) position: [i32; 2],
    #[serde(default, skip_serializing_if = "Scale::is_one")]
    pub(crate) scale: Scale,
    #[serde(default, skip_serializing_if = "is_normal")]
    pub(crate) transform: Transform,
    /// Inset on every edge, in percent of the mode size.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) overscan: u8,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) vrr: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) hdr: bool,
    /// Absolute path of an ICC profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) color_profile: Option<String>,
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_normal(transform: &Transform) -> bool {
    *transform == Transform::Normal
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(value: &u8) -> bool {
    *value == 0
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_false(value: &bool) -> bool {
    !*value
}
/// Largest overscan inset, in percent of the mode size on each edge.
pub(crate) const MAX_OVERSCAN: u8 = 10;
/// Longest accepted colour profile path in bytes.
pub(crate) const MAX_PROFILE_PATH: usize = 4096;

/// An output scale factor in 1/120 steps, the unit of `wp_fractional_scale_v1`.
///
/// Every multiple of 1/120 from 1 to 3 parses, so values are exact and comparisons need no
/// tolerance. Whether a scale suits an output depends on its mode: [`crate::outputs::resolve`]
/// accepts only scales that divide the drawn area into whole logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub(crate) struct Scale(u16);
impl Scale {
    pub(crate) const ONE: Self = Self(120);
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    fn is_one(&self) -> bool {
        *self == Self::ONE
    }
    /// The scale in 1/120 units.
    pub(crate) fn units(self) -> u16 {
        self.0
    }
    pub(crate) fn from_units(units: u16) -> Option<Self> {
        (floaters_ipc::outputs::MIN_SCALE_UNITS..=floaters_ipc::outputs::MAX_SCALE_UNITS)
            .contains(&units)
            .then_some(Self(units))
    }
    pub(crate) fn factor(self) -> f64 {
        f64::from(self.0) / 120.0
    }
}
impl Default for Scale {
    fn default() -> Self {
        Self::ONE
    }
}
impl TryFrom<f64> for Scale {
    type Error = String;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::as_conversions,
        reason = "the value is finite and checked to lie in 1..=3 before conversion"
    )]
    fn try_from(value: f64) -> Result<Self, Self::Error> {
        let message = || "scale must be a multiple of 1/120 from 1 to 3".to_owned();
        if !value.is_finite() || !(1.0..=3.0).contains(&value) {
            return Err(message());
        }
        let units = (value * 120.0).round();
        if (value * 120.0 - units).abs() > 1e-6 {
            return Err(message());
        }
        Self::from_units(units as u16).ok_or_else(message)
    }
}
impl From<Scale> for f64 {
    fn from(scale: Scale) -> Self {
        scale.factor()
    }
}

pub(crate) fn error(code: &str, field: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic {
        code: code.into(),
        field: diagnostic_text(field, MAX_DIAGNOSTIC_FIELD_BYTES),
        span: None,
        message: diagnostic_text(&message.into(), MAX_DIAGNOSTIC_MESSAGE_BYTES),
    }
}

fn diagnostic_text(text: &str, limit: usize) -> String {
    let mut bounded = String::with_capacity(text.len().min(limit));
    for character in text.chars() {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if bounded.len().saturating_add(character.len_utf8()) > limit {
            break;
        }
        bounded.push(character);
    }
    bounded
}

pub(super) fn parse(text: &str) -> Result<Document, Diagnostic> {
    if text.len() > MAX_FILE {
        return Err(error("document_too_large", "", "TOML exceeds 64 KiB"));
    }
    let syntax: toml_edit::Document<String> =
        text.parse().map_err(|e: toml_edit::TomlError| Diagnostic {
            code: "invalid_toml".into(),
            field: String::new(),
            span: e.span().map(|s| [s.start, s.end]),
            message: diagnostic_text(e.message(), MAX_DIAGNOSTIC_MESSAGE_BYTES),
        })?;
    bound_item(syntax.as_item(), 0)?;
    for (path, limit) in [
        ("bindings", 256),
        ("keyboard.layouts", MAX_KEYBOARD_LAYOUTS),
        ("outputs.rules", 32),
        ("layer_blur.namespaces", 64),
        ("lock.command", MAX_LOCK_COMMAND),
    ] {
        if let Some(item) = path
            .split('.')
            .try_fold(syntax.as_item(), |item, key| item.get(key))
        {
            let count = item
                .as_array()
                .map(toml_edit::Array::len)
                .or_else(|| item.as_array_of_tables().map(toml_edit::ArrayOfTables::len));
            if count.is_some_and(|count| count > limit) {
                return Err(error(
                    "resource_limit",
                    path,
                    format!("At most {limit} entries are permitted"),
                ));
            }
        }
    }
    if !syntax.contains_key("schema_version") {
        return Err(error(
            "missing_schema_version",
            "schema_version",
            "A configuration document must declare schema_version = 1",
        ));
    }
    let deserializer = toml_edit::de::Deserializer::from(syntax.clone());
    let document: Document =
        serde_path_to_error::deserialize(deserializer).map_err(|e| Diagnostic {
            code: if e.inner().message().contains("unknown field") {
                "unknown_field"
            } else {
                "invalid_value"
            }
            .into(),
            field: diagnostic_text(&e.path().to_string(), MAX_DIAGNOSTIC_FIELD_BYTES),
            span: e.inner().span().map(|s| [s.start, s.end]),
            message: diagnostic_text(e.inner().message(), MAX_DIAGNOSTIC_MESSAGE_BYTES),
        })?;
    validate(&document).map_err(|mut diagnostic| {
        let item = diagnostic
            .field
            .split('.')
            .try_fold(syntax.as_item(), |item, part| item.get(part));
        diagnostic.span = item.and_then(Item::span).map(|span| [span.start, span.end]);
        diagnostic
    })?;
    Ok(document)
}

fn bound_item(item: &Item, depth: usize) -> Result<(), Diagnostic> {
    if depth > 16 {
        return Err(error("nesting_limit", "", "TOML nesting exceeds 16"));
    }
    if let Some(table) = item.as_table_like() {
        for (key, child) in table.iter() {
            if key.len() > 128 {
                return Err(error("invalid_key", key, "Key exceeds 128 bytes"));
            }
            bound_item(child, depth.saturating_add(1))?;
        }
    } else if let Some(array) = item.as_array_of_tables() {
        for table in array {
            for (_, child) in table {
                bound_item(child, depth.saturating_add(1))?;
            }
        }
    } else if let Some(value) = item.as_value() {
        bound_value(value, depth)?;
    }
    Ok(())
}
fn bound_value(value: &toml_edit::Value, depth: usize) -> Result<(), Diagnostic> {
    if depth > 16 {
        return Err(error("nesting_limit", "", "TOML nesting exceeds 16"));
    }
    match value {
        toml_edit::Value::Array(array) => {
            for value in array {
                bound_value(value, depth.saturating_add(1))?;
            }
        }
        toml_edit::Value::InlineTable(table) => {
            for (_, value) in table {
                bound_value(value, depth.saturating_add(1))?;
            }
        }
        _ => {}
    }
    Ok(())
}
pub(super) fn value(document: &Document) -> Value {
    serde_json::to_value(document).expect("validated document serializes")
}
pub(super) fn field<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |v, key| v.get(key))
}
