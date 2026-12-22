//! Bounds and consistency rules for a parsed document.
use super::{
    Document, Identity, Keyboard, LayerBlur, Lock, MAX_EXPANDED, MAX_KEYBOARD_LAYOUTS,
    MAX_LOCK_ARGUMENT, MAX_LOCK_COMMAND, MAX_OVERSCAN, MAX_PROFILE_PATH, StylusAcceleration, error,
    split_layout,
};
use floaters_ipc::config::Diagnostic;
use std::collections::BTreeSet;

pub(crate) fn validate(document: &Document) -> Result<(), Diagnostic> {
    if document.schema_version != 1 {
        return Err(error(
            "unsupported_schema",
            "schema_version",
            "Only schema version 1 is supported",
        ));
    }
    if document
        .pointer
        .speed
        .is_some_and(|s| !s.is_finite() || !(-1.0..=1.0).contains(&s))
    {
        return Err(error(
            "out_of_range",
            "pointer.speed",
            "Speed must be finite and between -1 and 1",
        ));
    }
    if let Some(theme) = &document.cursor.theme {
        bounded_name(theme, "cursor.theme", 128)?;
    }
    if document
        .cursor
        .size
        .is_some_and(|size| !(16..=96).contains(&size))
    {
        return Err(error(
            "out_of_range",
            "cursor.size",
            "Cursor size must be 16 through 96 logical pixels",
        ));
    }
    validate_keyboard(&document.keyboard)?;
    validate_stylus_acceleration(&document.stylus.acceleration)?;
    validate_visuals(document)?;
    validate_layer_blur(&document.layer_blur)?;
    validate_lock(&document.lock)?;
    validate_bindings(document)?;
    if document.outputs.rules.len() > 32 {
        return Err(error(
            "resource_limit",
            "outputs.rules",
            "At most 32 output rules are permitted",
        ));
    }
    let mut identities = BTreeSet::new();
    for rule in &document.outputs.rules {
        validate_identity(&rule.identity)?;
        let identity = serde_json::to_string(&rule.identity).expect("identity serializes");
        if !identities.insert(identity) {
            return Err(error(
                "ambiguous_output",
                "outputs.rules",
                "Duplicate output identity",
            ));
        }
        if let Some(mode) = &rule.mode {
            bounded_name(mode, "outputs.rules.mode", 256)?;
        }
        if rule
            .position
            .into_iter()
            .any(|v| !(-32_768..=32_767).contains(&v))
        {
            return Err(error(
                "out_of_range",
                "outputs.rules.position",
                "Output origins must be -32768 through 32767",
            ));
        }
        if rule.overscan > MAX_OVERSCAN {
            return Err(error(
                "out_of_range",
                "outputs.rules.overscan",
                "Overscan must be 0 through 10 percent",
            ));
        }
        if let Some(path) = &rule.color_profile {
            validate_profile_path(path)?;
        }
    }
    if let Some(primary) = &document.outputs.primary {
        validate_identity(primary)?;
    }
    if serde_json::to_vec(document)
        .expect("finite validated document serializes")
        .len()
        > MAX_EXPANDED
    {
        return Err(error(
            "expanded_limit",
            "",
            "Resolved document exceeds 256 KiB",
        ));
    }
    Ok(())
}

pub(crate) fn validate_keyboard(keyboard: &Keyboard) -> Result<(), Diagnostic> {
    let xkb_name = |name: &str, extra: &[char]| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-') || extra.contains(&c))
    };
    if let Some(layouts) = &keyboard.layouts {
        if layouts.is_empty() || layouts.len() > MAX_KEYBOARD_LAYOUTS {
            return Err(error(
                "out_of_range",
                "keyboard.layouts",
                format!("List 1 through {MAX_KEYBOARD_LAYOUTS} layouts"),
            ));
        }
        let mut seen = BTreeSet::new();
        for entry in layouts {
            bounded_name(entry, "keyboard.layouts", 64)?;
            let (layout, variant) = split_layout(entry);
            let variant_valid = !entry.contains('(') || xkb_name(variant, &[]);
            if !xkb_name(layout, &[]) || !variant_valid {
                return Err(error(
                    "invalid_value",
                    "keyboard.layouts",
                    "Layouts are XKB names such as \"us\" or \"cz(qwerty)\"",
                ));
            }
            if !seen.insert(entry.as_str()) {
                return Err(error(
                    "invalid_value",
                    "keyboard.layouts",
                    "A layout is listed twice",
                ));
            }
        }
    }
    if let Some(model) = &keyboard.model {
        bounded_name(model, "keyboard.model", 64)?;
        if !xkb_name(model, &[]) {
            return Err(error(
                "invalid_value",
                "keyboard.model",
                "The model is an XKB name such as \"pc105\"",
            ));
        }
    }
    if let Some(options) = &keyboard.options {
        // An empty string selects no options, overriding the system's.
        if !options.is_empty() {
            bounded_name(options, "keyboard.options", 256)?;
            if !options
                .split(',')
                .all(|option| xkb_name(option, &[':', '+']))
            {
                return Err(error(
                    "invalid_value",
                    "keyboard.options",
                    "Options are comma-separated XKB names such as \"ctrl:nocaps\"",
                ));
            }
        }
    }
    if *keyboard != Keyboard::default() {
        let context = smithay::input::keyboard::xkb::Context::new(
            smithay::input::keyboard::xkb::CONTEXT_NO_FLAGS,
        );
        if keyboard.compile(&context).is_none() {
            let field = if keyboard.layouts.is_some() {
                "keyboard.layouts"
            } else if keyboard.model.is_some() {
                "keyboard.model"
            } else {
                "keyboard.options"
            };
            return Err(error(
                "invalid_value",
                field,
                "The installed XKB data cannot build a keymap from these names",
            ));
        }
    }
    Ok(())
}

fn validate_layer_blur(blur: &LayerBlur) -> Result<(), Diagnostic> {
    for (field, value, min, max) in [
        ("size", blur.size, 1.0, 32.0),
        ("saturation", blur.saturation, 0.0, 2.0),
        ("contrast", blur.contrast, 0.0, 2.0),
    ] {
        if !value.is_finite() || !(min..=max).contains(&value) {
            return Err(error(
                "out_of_range",
                &format!("layer_blur.{field}"),
                format!("Value must be finite and between {min} and {max}"),
            ));
        }
    }
    if !(1..=8).contains(&blur.passes) {
        return Err(error(
            "out_of_range",
            "layer_blur.passes",
            "Passes must be 1 through 8",
        ));
    }
    if blur
        .color_bias
        .into_iter()
        .any(|v| !v.is_finite() || !(-1.0..=1.0).contains(&v))
    {
        return Err(error(
            "out_of_range",
            "layer_blur.color_bias",
            "RGB bias must contain three finite components between -1 and 1",
        ));
    }
    if blur.namespaces.len() > 64 {
        return Err(error(
            "resource_limit",
            "layer_blur.namespaces",
            "At most 64 layer namespaces are permitted",
        ));
    }
    for namespace in &blur.namespaces {
        bounded_name(namespace, "layer_blur.namespaces", 128)?;
    }
    Ok(())
}

fn validate_stylus_acceleration(curve: &StylusAcceleration) -> Result<(), Diagnostic> {
    for (field, value, min, max) in [
        ("threshold", curve.threshold, 1.0, 10_000.0),
        ("floor", curve.floor, 0.0, 10_000.0),
        ("min_gain", curve.min_gain, 0.1, 1.0),
        ("smoothing_ms", curve.smoothing_ms, 0.0, 100.0),
    ] {
        if !value.is_finite() || !(min..=max).contains(&value) {
            return Err(error(
                "out_of_range",
                &format!("stylus.acceleration.{field}"),
                format!("Value must be finite and between {min} and {max}"),
            ));
        }
    }
    if curve.floor >= curve.threshold {
        return Err(error(
            "out_of_range",
            "stylus.acceleration.floor",
            "Floor must be below threshold",
        ));
    }
    Ok(())
}

fn validate_visuals(document: &Document) -> Result<(), Diagnostic> {
    let d = &document.decorations;
    for (field, color, opaque) in [
        ("title_active", d.title_active, true),
        ("title_inactive", d.title_inactive, true),
        ("border_active", d.border_active, false),
        ("border_inactive", d.border_inactive, false),
    ] {
        if color
            .into_iter()
            .any(|v| !v.is_finite() || !(0.0..=1.0).contains(&v))
            || (opaque && color[3].to_bits() != 1.0f32.to_bits())
        {
            return Err(error(
                "out_of_range",
                &format!("decorations.{field}"),
                if opaque {
                    "Colors are four finite components in [0, 1], with opaque alpha 1"
                } else {
                    "Colors are four finite components in [0, 1]"
                },
            ));
        }
    }
    for (field, value, min, max) in [
        ("border_width", d.border_width, 0, 16),
        ("title_height", d.title_height, 16, 64),
        ("shadow_radius", d.shadow_radius, 0, 64),
    ] {
        if !(min..=max).contains(&value) {
            return Err(error(
                "out_of_range",
                &format!("decorations.{field}"),
                format!("Value must be {min} through {max} logical pixels"),
            ));
        }
    }
    if !document.animations.duration_scale.is_finite()
        || !(0.0..=2.0).contains(&document.animations.duration_scale)
    {
        return Err(error(
            "out_of_range",
            "animations.duration_scale",
            "Scale must be finite and between 0 and 2",
        ));
    }
    if document
        .animations
        .curve
        .into_iter()
        .any(|v| !v.is_finite() || !(0.0..=1.0).contains(&v))
    {
        return Err(error(
            "out_of_range",
            "animations.curve",
            "Bezier control points must be finite and between 0 and 1",
        ));
    }
    Ok(())
}
fn validate_bindings(document: &Document) -> Result<(), Diagnostic> {
    if document.bindings.len() > 256 {
        return Err(error(
            "resource_limit",
            "bindings",
            "At most 256 bindings are permitted",
        ));
    }
    let mut chords = BTreeSet::new();
    for binding in &document.bindings {
        let chord = normalized_chord(&binding.chord)?;
        if !chords.insert(chord.clone()) {
            return Err(error(
                "duplicate_chord",
                "bindings",
                "Two bindings select the same chord",
            ));
        }
        if chord.iter().any(|s| s == "Ctrl") && chord.iter().any(|s| s == "Alt") {
            let key = chord.last().expect("validated chord is nonempty");
            let shift = chord.iter().any(|s| s == "Shift");
            if matches!(key.as_str(), "Delete" | "Escape")
                || (shift && key == "BackSpace")
                || (1..=12).any(|n| key == &format!("F{n}"))
            {
                return Err(error(
                    "reserved_chord",
                    "bindings",
                    "Recovery, exit and VT controls are reserved",
                ));
            }
        }
    }
    Ok(())
}
fn validate_lock(lock: &Lock) -> Result<(), Diagnostic> {
    if lock.command.is_empty() || lock.command.len() > MAX_LOCK_COMMAND {
        return Err(error(
            "invalid_value",
            "lock.command",
            format!(
                "Name a program and at most {} arguments",
                MAX_LOCK_COMMAND - 1
            ),
        ));
    }
    for (index, argument) in lock.command.iter().enumerate() {
        if (index == 0 && argument.is_empty())
            || argument.len() > MAX_LOCK_ARGUMENT
            || argument.contains('\0')
        {
            return Err(error(
                "invalid_value",
                "lock.command",
                format!("Entries hold at most {MAX_LOCK_ARGUMENT} bytes without NUL"),
            ));
        }
    }
    Ok(())
}
fn bounded_name(name: &str, field: &str, max: usize) -> Result<(), Diagnostic> {
    if name.is_empty() || name.len() > max || name.chars().any(char::is_control) {
        return Err(error(
            "invalid_value",
            field,
            format!("Name must contain 1 through {max} bytes without control characters"),
        ));
    }
    Ok(())
}
fn validate_profile_path(path: &str) -> Result<(), Diagnostic> {
    bounded_name(path, "outputs.rules.color_profile", MAX_PROFILE_PATH)?;
    let path = std::path::Path::new(path);
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(error(
            "invalid_value",
            "outputs.rules.color_profile",
            "Colour profiles must be absolute paths without '..'",
        ));
    }
    Ok(())
}
fn validate_identity(identity: &Identity) -> Result<(), Diagnostic> {
    bounded_name(&identity.connector, "outputs.rules.identity.connector", 128)?;
    for name in [&identity.make, &identity.model, &identity.serial]
        .into_iter()
        .flatten()
    {
        bounded_name(name, "outputs.rules.identity", 128)?;
    }
    Ok(())
}
fn normalized_chord(chord: &str) -> Result<Vec<String>, Diagnostic> {
    bounded_name(chord, "bindings.chord", 128)?;
    let mut parts = chord.split('+').map(String::from).collect::<Vec<_>>();
    let key = parts
        .pop()
        .ok_or_else(|| error("invalid_chord", "bindings", "A chord needs a key"))?;
    let mut modifiers = BTreeSet::new();
    for modifier in parts {
        if !matches!(modifier.as_str(), "Ctrl" | "Alt" | "Shift" | "Super")
            || !modifiers.insert(modifier)
        {
            return Err(error(
                "invalid_chord",
                "bindings",
                "Unknown or repeated modifier",
            ));
        }
    }
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(error(
            "invalid_chord",
            "bindings",
            "Key must be an XKB keysym name",
        ));
    }
    let mut result = modifiers.into_iter().collect::<Vec<_>>();
    result.push(key);
    Ok(result)
}
