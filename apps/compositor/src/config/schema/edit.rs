//! Setting fields in the TOML source while keeping its comments and layout.
use super::{Document, MAX_FILE, error, field, parse, validate::validate, value};
use floaters_ipc::config::{Diagnostic, Edit};
use serde_json::Value;
use std::collections::BTreeSet;
use toml_edit::{DocumentMut, Item};

pub(crate) const FIELDS: &[&str] = &[
    "pointer.profile",
    "pointer.speed",
    "stylus.acceleration.enabled",
    "stylus.acceleration.threshold",
    "stylus.acceleration.floor",
    "stylus.acceleration.min_gain",
    "stylus.acceleration.smoothing_ms",
    "cursor.theme",
    "cursor.size",
    "keyboard.layouts",
    "keyboard.model",
    "keyboard.options",
    "decorations.title_active",
    "decorations.title_inactive",
    "decorations.border_active",
    "decorations.border_inactive",
    "decorations.border_width",
    "decorations.title_height",
    "decorations.shadow_radius",
    "layer_blur.enabled",
    "layer_blur.namespaces",
    "layer_blur.size",
    "layer_blur.passes",
    "layer_blur.saturation",
    "layer_blur.contrast",
    "layer_blur.color_bias",
    "animations.enabled",
    "animations.duration_scale",
    "animations.curve",
    "lock.command",
    "bindings",
    "outputs.policy",
    "outputs.primary",
    "outputs.rules",
];
pub(crate) fn explicit_fields(text: &str) -> BTreeSet<String> {
    let Ok(document) = text.parse::<DocumentMut>() else {
        return BTreeSet::new();
    };
    FIELDS
        .iter()
        .filter(|path| {
            path.split('.')
                .try_fold(document.as_item(), |item, key| item.get(key))
                .is_some()
        })
        .map(|path| (*path).into())
        .collect()
}
pub(crate) fn edit(base: &Document, edit: &Edit) -> Result<Document, Diagnostic> {
    match edit {
        Edit::Document { text } => parse(text),
        Edit::Patch { fields } => {
            let mut value = value(base);
            for (path, replacement) in fields {
                if !FIELDS.contains(&path.as_str()) {
                    return Err(error(
                        "unknown_field",
                        path,
                        "Patch path is not a schema field",
                    ));
                }
                let mut target = &mut value;
                for key in path.split('.') {
                    target = target.get_mut(key).expect("schema field exists");
                }
                *target = replacement.clone();
            }
            let document = serde_json::from_value(value)
                .map_err(|e| error("invalid_value", "", e.to_string()))?;
            validate(&document)?;
            Ok(document)
        }
    }
}

/// Replaces only changed fields, retaining comments and formatting on existing values.
pub(crate) fn render(
    text: &str,
    before: &Document,
    after: &Document,
) -> Result<String, Diagnostic> {
    let mut syntax: DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| error("invalid_toml", "", e.to_string()))?;
    let before = value(before);
    let expected = after;
    let after = value(after);
    for path in FIELDS {
        let next = field(&after, path).expect("schema field exists");
        if field(&before, path) == Some(next) {
            continue;
        }
        let parts = path.split('.').collect::<Vec<_>>();
        let mut table = syntax.as_table_mut();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            if !table.contains_key(part) {
                table.insert(part, Item::Table(toml_edit::Table::new()));
            }
            table = table
                .get_mut(part)
                .and_then(Item::as_table_mut)
                .ok_or_else(|| {
                    error(
                        "manual_save_required",
                        path,
                        "Inline table editing requires a full-document save",
                    )
                })?;
        }
        let key = parts.last().expect("schema path nonempty");
        if next.is_null() {
            table.remove(key);
            continue;
        }
        let encoded = json_to_toml(next)?;
        let mut item = Item::Value(encoded);
        if let (Some(old), Some(new)) =
            (table.get(key).and_then(Item::as_value), item.as_value_mut())
        {
            *new.decor_mut() = old.decor().clone();
        }
        if let Some(existing) = table.get_mut(key) {
            *existing = item;
        } else {
            table.insert(key, item);
        }
    }
    if !syntax.contains_key("schema_version") {
        syntax.insert("schema_version", toml_edit::value(1));
    }
    let output = syntax.to_string();
    if output.len() > MAX_FILE {
        return Err(error("document_too_large", "", "Saved TOML exceeds 64 KiB"));
    }
    if parse(&output)? != *expected {
        return Err(error(
            "manual_save_required",
            "",
            "The edited document cannot be represented without changing unrelated syntax",
        ));
    }
    Ok(output)
}
fn json_to_toml(value: &Value) -> Result<toml_edit::Value, Diagnostic> {
    Ok(match value {
        Value::Bool(v) => (*v).into(),
        Value::String(v) => v.as_str().into(),
        Value::Number(v) => {
            if let Some(v) = v.as_i64() {
                v.into()
            } else {
                v.as_f64()
                    .ok_or_else(|| error("invalid_value", "", "Number does not fit TOML"))?
                    .into()
            }
        }
        Value::Array(values) => toml_edit::Value::Array(
            values
                .iter()
                .map(json_to_toml)
                .collect::<Result<toml_edit::Array, _>>()?,
        ),
        Value::Object(values) => {
            let mut table = toml_edit::InlineTable::new();
            for (key, value) in values {
                if !value.is_null() {
                    table.insert(key, json_to_toml(value)?);
                }
            }
            toml_edit::Value::InlineTable(table)
        }
        Value::Null => {
            return Err(error(
                "invalid_value",
                "",
                "TOML arrays cannot contain null",
            ));
        }
    })
}
