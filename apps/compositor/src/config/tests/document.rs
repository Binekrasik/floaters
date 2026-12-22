//! Parsing, bounds and editing of the document.
use super::{super::*, patch};

#[test]
fn parser_rejects_unknown_duplicate_nonfinite_and_extreme_values() {
    for text in [
        "schema_version=2",
        "schema_version=1\nwat=1",
        "schema_version=1\nschema_version=1",
        "[pointer]\nspeed=nan",
        "[pointer]\nspeed=inf",
        "[pointer]\nspeed=1.001",
        "[cursor]\nsize=15",
        "[cursor]\nsize=97",
        "[animations]\nduration_scale=-0.1",
        "[animations]\ncurve=[0,0,0,2]",
        "[decorations]\nborder_width=17",
        "[decorations]\ntitle_height=15",
        "[decorations]\nshadow_radius=65",
        "[decorations]\ntitle_active=[1,1,1,0]",
        "[decorations]\nborder_active=[1,1,1,1.5]",
        "[outputs]\nscale=2",
        "[outputs]\nrules=[{identity={connector='DP-1'},enabled=false,position=[2147483648,0]}]",
        "bindings=[{chord='Ctrl+Alt+Shift+BackSpace',action='close'}]",
        "bindings=[{chord='Ctrl+Alt+F1',action='close'}]",
        "bindings=[{chord='Alt+F4',action='launch'}]",
        "bindings=[{chord='Alt+F4',action='close'},{chord='Alt+F4',action='minimize'}]",
    ] {
        assert!(schema::parse(text).is_err(), "accepted {text}");
    }
    assert!(schema::parse(&" ".repeat(65_537)).is_err());
    assert!(schema::parse(&format!("x={}0{}", "[".repeat(17), "]".repeat(17))).is_err());
    assert_eq!(
        schema::parse("schema_version=1").unwrap(),
        Document::default()
    );
}

#[test]
fn decoration_outlines_may_be_translucent() {
    let parsed = schema::parse("schema_version=1\n[decorations]\nborder_inactive=[1,1,1,0.25]")
        .unwrap()
        .decorations;
    assert_eq!(parsed.border_inactive, [1.0, 1.0, 1.0, 0.25]);
}

#[test]
fn the_lock_command_names_a_program_with_bounded_arguments() {
    let lock = |command: &str| {
        schema::parse(&format!("schema_version=1\n[lock]\ncommand={command}"))
            .map(|document| document.lock.command)
    };
    let default = schema::parse("schema_version=1").unwrap().lock.command;
    assert_eq!(default, ["hyprlock"]);
    assert_eq!(lock(&json!(default).to_string()).unwrap(), default);
    assert_eq!(
        lock("['swaylock','-c','']").unwrap(),
        ["swaylock", "-c", ""]
    );
    for invalid in ["'hyprlock'", "[]", "['']", "[\"a\\u0000b\"]"] {
        assert!(lock(invalid).is_err(), "accepted {invalid}");
    }
    assert!(lock(&format!("['a'{}]", ",'b'".repeat(40))).is_err());
    assert!(lock(&format!("['{}']", "a".repeat(2000))).is_err());
}

#[test]
fn keyboard_names_must_build_a_keymap_and_fit_four_layouts() {
    let keyboard = |fields: &str| schema::parse(&format!("schema_version=1\n[keyboard]\n{fields}"));
    let parsed =
        keyboard("layouts=['us','cz(qwerty)']\nmodel='pc105'\noptions='ctrl:nocaps,compose:ralt'")
            .unwrap()
            .keyboard;
    assert_eq!(parsed.layout_names(), [("us", ""), ("cz", "qwerty")]);
    assert_eq!(
        keyboard("options=''").unwrap().keyboard.options.as_deref(),
        Some("")
    );
    for fields in [
        "layouts=[]",
        "layouts=['us','cz','de','fr','it']",
        "layouts=['us','us']",
        "layouts=['us,cz']",
        "layouts=['cz()']",
        "layouts=['cz(qwerty']",
        "layouts=['no-such-layout']",
        "layouts=['cz(no-such-variant)']",
        "model='pc 105'",
        "options='ctrl:nocaps,'",
        "variant='qwerty'",
    ] {
        assert!(keyboard(fields).is_err(), "accepted {fields}");
    }
}

#[test]
fn stylus_acceleration_curve_parses_validates_and_applies_live() {
    let stylus = |fields: &str| {
        schema::parse(&format!(
            "schema_version=1\n[stylus.acceleration]\n{fields}"
        ))
    };
    let curve = stylus("enabled=true\nthreshold=300.0\nfloor=20.0\nmin_gain=0.5\nsmoothing_ms=0.0")
        .unwrap()
        .stylus
        .acceleration;
    assert!(curve.enabled);
    assert_eq!(
        (
            curve.threshold,
            curve.floor,
            curve.min_gain,
            curve.smoothing_ms
        ),
        (300.0, 20.0, 0.5, 0.0)
    );
    for fields in [
        "threshold=0.5",
        "threshold=20000.0",
        "floor=-1.0",
        "floor=240.0",
        "floor=300.0",
        "min_gain=0.0",
        "min_gain=1.5",
        "smoothing_ms=101.0",
        "smoothing_ms=nan",
        "speed=1.0",
    ] {
        assert!(stylus(fields).is_err(), "accepted {fields}");
    }
    let before = Document::default();
    let after = schema::edit(&before, &patch("stylus.acceleration.min_gain", json!(0.8))).unwrap();
    assert!((after.stylus.acceleration.min_gain - 0.8).abs() < f64::EPSILON);
    assert!(policy::prepare_diff(&before, &after).is_ok());
    let text = schema::render("schema_version=1\n", &before, &after).unwrap();
    assert!(text.contains("[stylus.acceleration]"), "{text}");
    assert_eq!(schema::parse(&text).unwrap(), after);
}

#[test]
fn unset_keyboard_fields_resolve_to_the_system_and_report_it() {
    let defaults = Defaults {
        keyboard: schema::Keyboard {
            layouts: Some(vec!["us".into(), "cz".into()]),
            model: Some("pc105".into()),
            options: None,
        },
        ..Defaults::default()
    };
    let mut document = Document::default();
    document.keyboard.model = Some("pc104".into());
    let resolved = defaults.resolve(&document);
    assert_eq!(resolved.keyboard.layouts, defaults.keyboard.layouts);
    assert_eq!(resolved.keyboard.model.as_deref(), Some("pc104"));
    assert_eq!(resolved.keyboard.options, None);
    let explicit = BTreeSet::from(["keyboard.model".to_owned()]);
    let origins = defaults.origins(&resolved, &document, Some(&document), &explicit, false);
    assert_eq!(origins["keyboard.layouts"]["source"], "system");
    assert_eq!(origins["keyboard.model"]["source"], "file");
    assert_eq!(origins["keyboard.options"]["source"], "default");
}

#[test]
fn bounded_arbitrary_bytes_never_panic() {
    let mut seed = 0x5abc_e9d1u32;
    for length in 0..512 {
        let bytes = (0..length)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                seed.to_le_bytes()[0]
            })
            .collect::<Vec<_>>();
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let _result = schema::parse(text);
        }
    }
    for length in 0..512 {
        let text = format!(
            "# {}\n[animations]\nduration_scale = {}",
            "a".repeat(length),
            length
        );
        let _result = schema::parse(&text);
    }
}

#[test]
fn syntax_editor_rejects_unknown_patch_paths_and_preserves_unset_fields() {
    let before = schema::parse("schema_version=1\n").unwrap();
    assert!(schema::edit(&before, &patch("renderer.queue_depth", json!(5))).is_err());
    let after = schema::edit(&before, &patch("animations.duration_scale", json!(2))).unwrap();
    let text = schema::render("# c\nschema_version=1\n", &before, &after).unwrap();
    assert!(text.starts_with("# c\n"));
    assert_eq!(schema::parse(&text).unwrap(), after);
    assert!(!text.contains("cursor"));
}

#[test]
fn semantic_diagnostics_have_field_paths_and_spans() {
    let diagnostic = schema::parse("schema_version=1\n[pointer]\nspeed=5\n").unwrap_err();
    assert_eq!(diagnostic.field, "pointer.speed");
    assert!(diagnostic.span.is_some());
    let diagnostic =
        schema::parse("schema_version=1\n[animations]\nenabled='wrong'\n").unwrap_err();
    assert_eq!(diagnostic.field, "animations.enabled");
    assert!(diagnostic.span.is_some());
}

#[test]
fn layer_blur_validates_controls_and_roundtrips_persistent_edits() {
    let before = schema::parse("schema_version = 1\n").unwrap();
    let after = schema::edit(
        &before,
        &Edit::Patch {
            fields: BTreeMap::from([
                ("layer_blur.size".into(), json!(12)),
                ("layer_blur.passes".into(), json!(4)),
                ("layer_blur.saturation".into(), json!(0.7)),
                ("layer_blur.contrast".into(), json!(1.1)),
                ("layer_blur.color_bias".into(), json!([0.15, -0.03, 0.0])),
                ("layer_blur.namespaces".into(), json!(["floaters-launcher"])),
            ]),
        },
    )
    .unwrap();
    let text = schema::render("schema_version = 1\n", &before, &after).unwrap();
    assert_eq!(schema::parse(&text).unwrap(), after);
    assert!(after.layer_blur.settings().is_some());
    for (field, value) in [
        ("size", "0"),
        ("size", "33"),
        ("size", "nan"),
        ("passes", "0"),
        ("passes", "9"),
        ("passes", "1.5"),
        ("saturation", "-0.1"),
        ("contrast", "inf"),
        ("color_bias", "[0.0, 0.0]"),
        ("color_bias", "[0.0, 1.1, 0.0]"),
        ("namespaces", "[\"\"]"),
    ] {
        assert!(
            schema::parse(&format!(
                "schema_version = 1\n[layer_blur]\n{field} = {value}\n"
            ))
            .is_err(),
            "{field}={value}"
        );
    }
}

#[test]
fn window_outlines_default_to_solid_333333() {
    let decorations = Document::default().decorations;
    for color in [decorations.border_active, decorations.border_inactive] {
        let bytes = color.map(|channel| (channel * 255.0).round());
        assert_eq!(bytes, [51.0, 51.0, 51.0, 255.0]);
    }
}

#[test]
fn every_commented_default_is_valid_and_matches_the_defaults() {
    let uncommented: String = files::DEFAULT_SOURCE
        .lines()
        .map(|line| {
            let body = line.strip_prefix("# ").unwrap_or(line);
            let setting = body.starts_with('[')
                || body.split_once(" = ").is_some_and(|(key, _)| {
                    key.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                });
            if setting { body } else { line }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let document = schema::parse(&uncommented).expect("uncommented defaults parse");
    let defaults = Document::default();
    assert_eq!(document.animations, defaults.animations);
    assert_eq!(document.layer_blur, defaults.layer_blur);
    assert_eq!(document.decorations, defaults.decorations);
    assert_eq!(document.outputs, defaults.outputs);
    assert_eq!(document.keyboard.layouts, Some(vec!["us".to_owned()]));
}
