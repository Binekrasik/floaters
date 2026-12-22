use super::*;
use crate::config::schema::{OutputRule, Outputs};
use floaters_ipc::outputs::OutputSupport;

fn mode(width: u32, height: u32, hz: u32, preferred: bool) -> ModeDescription {
    ModeDescription {
        id: format!("{width}x{height}@{}", hz * 1000),
        width,
        height,
        refresh_mhz: hz * 1000,
        preferred,
        interlaced: false,
    }
}

fn identity(connector: &str, serial: Option<&str>) -> Identity {
    Identity {
        connector: connector.into(),
        make: serial.map(|_| "MSI".into()),
        model: serial.map(|_| "G2712".into()),
        serial: serial.map(Into::into),
    }
}

fn supports(position: Support) -> OutputSupport {
    let mut support = unsupported_all("Not on this test backend");
    support.position = position;
    support.enable = Support::Confirm;
    support.mode = Support::Confirm;
    support
}

fn output(connector: &str, modes: Vec<ModeDescription>) -> OutputDescription {
    OutputDescription {
        identity: identity(connector, None),
        session_output: None,
        label: connector.into(),
        physical_mm: None,
        primary: false,
        current: OutputSettings {
            enabled: true,
            mode: modes.first().map(|mode| mode.id.clone()),
            position: [0, 0],
            scale: 1.0,
            transform: Transform::Normal,
            overscan: 0,
            vrr: false,
            hdr: false,
            color_profile: None,
        },
        modes,
        supports: supports(Support::Live),
    }
}

fn topology() -> Topology {
    Topology::new(vec![
        output("HDMI-A-1", vec![mode(1920, 1080, 60, true)]),
        output(
            "DP-1",
            vec![
                mode(2560, 1440, 60, true),
                mode(2560, 1440, 165, false),
                mode(1920, 1080, 240, false),
            ],
        ),
    ])
}

fn rule(connector: &str, position: [i32; 2]) -> OutputRule {
    OutputRule {
        identity: identity(connector, None),
        enabled: true,
        mode: None,
        position,
        scale: Scale::ONE,
        transform: Transform::Normal,
        overscan: 0,
        vrr: false,
        hdr: false,
        color_profile: None,
    }
}

fn rects(plan: &Plan) -> Vec<Option<(i32, i32, u32, u32)>> {
    plan.outputs
        .iter()
        .map(|output| {
            output
                .logical()
                .map(|r| (r.x(), r.y(), r.width(), r.height()))
        })
        .collect()
}

#[test]
fn connectors_sort_naturally() {
    let mut names = ["DP-10", "HDMI-A-1", "DP-2", "DP-1", "DP-02x"];
    names.sort_by(|a, b| natural_order(a, b));
    assert_eq!(names, ["DP-1", "DP-2", "DP-02x", "DP-10", "HDMI-A-1"]);
}

#[test]
fn defaults_place_outputs_left_to_right_with_the_first_as_primary() {
    let plan = resolve(&Outputs::default(), &topology()).unwrap();
    assert_eq!(
        rects(&plan),
        [Some((0, 0, 2560, 1440)), Some((2560, 0, 1920, 1080))]
    );
    assert_eq!(plan.primary.as_deref(), Some("DP-1"));
    let fastest = resolve(
        &Outputs {
            policy: OutputPolicy::MaxRefreshRate,
            ..Outputs::default()
        },
        &topology(),
    )
    .unwrap();
    assert_eq!(
        fastest.outputs[0].mode.as_ref().unwrap().refresh_mhz,
        165_000
    );
}

#[test]
fn rules_place_outputs_and_unruled_ones_join_on_the_right() {
    let outputs = Outputs {
        rules: vec![rule("HDMI-A-1", [0, 0])],
        primary: Some(identity("HDMI-A-1", None)),
        ..Outputs::default()
    };
    let plan = resolve(&outputs, &topology()).unwrap();
    assert_eq!(
        rects(&plan),
        [Some((1920, 0, 2560, 1440)), Some((0, 0, 1920, 1080))]
    );
    assert_eq!(plan.primary.as_deref(), Some("HDMI-A-1"));
}

#[test]
fn a_unique_serial_follows_its_monitor_to_another_connector() {
    let mut topology = topology();
    topology.outputs[0].identity = identity("DP-1", Some("H4ZN"));
    let mut moved = rule("DP-3", [1920, 0]);
    moved.identity = identity("DP-3", Some("H4ZN"));
    let outputs = Outputs {
        rules: vec![moved, rule("HDMI-A-1", [0, 0])],
        ..Outputs::default()
    };
    let plan = resolve(&outputs, &topology).unwrap();
    assert_eq!(plan.outputs[0].position, (1920, 0));
    let mut exact = rule("DP-1", [-2560, 0]);
    exact.identity = identity("DP-1", Some("H4ZN"));
    let mut duplicate = exact.clone();
    duplicate.identity.connector = "DP-1".into();
    let ambiguous = Outputs {
        rules: vec![exact.clone(), duplicate],
        ..Outputs::default()
    };
    assert_eq!(
        resolve(&ambiguous, &topology).unwrap_err().code,
        "ambiguous_output"
    );
    let outputs = Outputs {
        rules: vec![exact, rule("HDMI-A-1", [0, 0])],
        ..Outputs::default()
    };
    assert_eq!(
        resolve(&outputs, &topology).unwrap().outputs[0].position,
        (-2560, 0)
    );
}

#[test]
fn disabling_keeps_connectors_and_dropping_one_is_reported() {
    let before = topology();
    let mut after = before.clone();
    after.outputs[0].current.enabled = false;
    after.outputs[0].session_output = None;
    assert_eq!(lost_connectors(&before, &after), Vec::<String>::new());
    after.outputs.remove(0);
    assert_eq!(lost_connectors(&before, &after), ["DP-1"]);
}

#[test]
fn layouts_must_stay_enabled_connected_and_apart() {
    let reject = |rules: Vec<OutputRule>, code: &str| {
        let outputs = Outputs {
            rules,
            ..Outputs::default()
        };
        assert_eq!(resolve(&outputs, &topology()).unwrap_err().code, code);
    };
    let mut off = rule("DP-1", [0, 0]);
    off.enabled = false;
    let mut off2 = rule("HDMI-A-1", [0, 0]);
    off2.enabled = false;
    reject(vec![off, off2], "invalid_layout");
    reject(
        vec![rule("DP-1", [0, 0]), rule("HDMI-A-1", [100, 100])],
        "invalid_layout",
    );
    reject(
        vec![rule("DP-1", [0, 0]), rule("HDMI-A-1", [2561, 0])],
        "invalid_layout",
    );
    // A corner touch shares less than 64 pixels of edge.
    reject(
        vec![rule("DP-1", [0, 0]), rule("HDMI-A-1", [2560, 1400])],
        "invalid_layout",
    );
    reject(
        vec![rule("DP-1", [0, 0]), rule("HDMI-A-1", [32_000, 0])],
        "invalid_layout",
    );
    let outputs = Outputs {
        rules: vec![rule("DP-1", [0, 0]), rule("HDMI-A-1", [2560, 1376])],
        ..Outputs::default()
    };
    assert!(resolve(&outputs, &topology()).is_ok());
    let mut stale = rule("DP-1", [0, 0]);
    stale.mode = Some("640x480@60000".into());
    reject(vec![stale], "unknown_mode");
}

#[test]
fn an_explicit_primary_must_be_enabled_at_the_origin() {
    let mut outputs = Outputs {
        rules: vec![rule("DP-1", [0, 0]), rule("HDMI-A-1", [2560, 0])],
        primary: Some(identity("HDMI-A-1", None)),
        ..Outputs::default()
    };
    assert_eq!(
        resolve(&outputs, &topology()).unwrap_err().code,
        "invalid_primary"
    );
    outputs.rules[1].enabled = false;
    assert_eq!(
        resolve(&outputs, &topology()).unwrap_err().code,
        "invalid_primary"
    );
    outputs.primary = Some(identity("DP-9", None));
    assert_eq!(
        resolve(&outputs, &topology()).unwrap().primary.as_deref(),
        Some("DP-1")
    );
}

#[test]
fn logical_sizes_apply_overscan_rotation_and_scale() {
    let size =
        |overscan, transform, units| logical_size_for((2560, 1440), overscan, transform, units);
    assert_eq!(size(0, Transform::Normal, 120), Some((2560, 1440)));
    assert_eq!(size(0, Transform::Rotate90, 120), Some((1440, 2560)));
    assert_eq!(size(0, Transform::Normal, 240), Some((1280, 720)));
    assert_eq!(size(0, Transform::Normal, 180), Some((1707, 960)));
    assert_eq!(size(5, Transform::Normal, 120), Some((2304, 1296)));
    assert_eq!(size(10, Transform::Rotate270, 240), Some((576, 1024)));
}

fn logical_size_for(
    mode: (u32, u32),
    overscan: u8,
    transform: Transform,
    units: u16,
) -> Option<(u32, u32)> {
    layout::logical_size(mode, overscan, transform, Scale::from_units(units)?)
}

#[test]
fn classification_uses_each_outputs_support_and_reason() {
    let topology = topology();
    let current = Plan::current(
        &Topology::new(
            topology
                .outputs
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, mut output)| {
                    output.current.position = [if index == 0 { 0 } else { 2560 }, 0];
                    output
                })
                .collect(),
        ),
        None,
    );
    let same = resolve(&Outputs::default(), &topology).unwrap();
    assert_eq!(current, same);
    assert_eq!(
        classify(&current, &same, &topology).unwrap(),
        Class::Unchanged
    );
    let moved = resolve(
        &Outputs {
            rules: vec![rule("DP-1", [0, 0]), rule("HDMI-A-1", [2560, 360])],
            ..Outputs::default()
        },
        &topology,
    )
    .unwrap();
    assert_eq!(classify(&current, &moved, &topology).unwrap(), Class::Live);
    let mut off = rule("HDMI-A-1", [2560, 0]);
    off.enabled = false;
    let disabled = resolve(
        &Outputs {
            rules: vec![rule("DP-1", [0, 0]), off],
            ..Outputs::default()
        },
        &topology,
    )
    .unwrap();
    assert_eq!(
        classify(&current, &disabled, &topology).unwrap(),
        Class::Confirm
    );
    let mut rotated = rule("DP-1", [0, 0]);
    rotated.transform = Transform::Rotate90;
    let rotated = resolve(
        &Outputs {
            rules: vec![rotated, rule("HDMI-A-1", [1440, 0])],
            ..Outputs::default()
        },
        &topology,
    )
    .unwrap();
    let error = classify(&current, &rotated, &topology).unwrap_err();
    assert_eq!(
        (
            error.code.as_str(),
            error.field.as_str(),
            error.message.as_str()
        ),
        (
            "unsupported",
            "outputs.rules.transform",
            "Not on this test backend"
        )
    );
}

#[test]
fn descriptions_report_the_plans_settings_and_primary() {
    let topology = topology();
    let outputs = Outputs {
        rules: vec![rule("HDMI-A-1", [0, 0]), rule("DP-1", [1920, 0])],
        primary: Some(identity("HDMI-A-1", None)),
        ..Outputs::default()
    };
    let plan = resolve(&outputs, &topology).unwrap();
    let described = plan.describe(&topology);
    assert_eq!(described[0].current.position, [1920, 0]);
    assert!(!described[0].primary);
    assert!(described[1].primary);
}

#[test]
fn a_mode_listed_twice_resolves_to_the_plan_it_shows() {
    let repeated = || vec![mode(1920, 1080, 60, true), mode(1920, 1080, 60, false)];
    let topology = Topology::new(vec![output("HDMI-A-1", repeated())]);
    for policy in [OutputPolicy::Preferred, OutputPolicy::MaxRefreshRate] {
        let outputs = Outputs {
            policy,
            ..Outputs::default()
        };
        let plan = resolve(&outputs, &topology).unwrap();
        assert_eq!(
            plan,
            Plan::current(&topology, plan.primary.as_deref()),
            "{policy:?}"
        );
    }
}
