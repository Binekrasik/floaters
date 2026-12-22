//! Output changes and their confirmation trials.
use super::{super::*, Fixture, patch, pump, state};
use std::{fs, thread};

pub(super) fn output_rules(hdmi_enabled: bool, hdmi: [i32; 2]) -> Edit {
    patch(
        "outputs.rules",
        json!([
            {"identity": {"connector": "DP-1"}, "enabled": true, "position": [0, 0]},
            {"identity": {"connector": "HDMI-A-1"}, "enabled": hdmi_enabled, "position": hdmi},
        ]),
    )
}

pub(super) fn outputs_fixture() -> (Fixture, crate::outputs::FakeBackend, Instant) {
    let mut f = Fixture::new(None);
    let mut backend = crate::outputs::FakeBackend::two_outputs();
    let now = Instant::now();
    pump(&mut f, &mut backend, now);
    (f, backend, now)
}

/// Starts a trial that disables HDMI-A-1 and returns the trial's id.
fn start_trial(
    f: &mut Fixture,
    backend: &mut crate::outputs::FakeBackend,
    now: Instant,
) -> (RequestId, String) {
    let (id, _) = f.apply(output_rules(false, [2560, 0]), false);
    pump(f, backend, now);
    let result = state(f, &id);
    assert_eq!(result["state"], "trial", "{result}");
    assert!(!backend.outputs[1].current.enabled);
    (id, result["trial"].as_str().unwrap().to_owned())
}

#[test]
fn outputs_describe_connected_outputs_and_their_support() {
    let (mut f, _backend, now) = outputs_fixture();
    let value = f.c().request(&Command::Outputs, now).unwrap();
    let outputs: floaters_ipc::outputs::Outputs = serde_json::from_value(value).unwrap();
    assert_eq!(outputs.topology_epoch, f.c().identities.topology_epoch);
    assert_eq!(outputs.outputs.len(), 2);
    assert!(outputs.outputs[0].primary);
    assert!(!outputs.outputs[1].primary);
    assert_eq!(outputs.outputs[1].current.position, [2560, 0]);
    assert_eq!(
        outputs.outputs[0].supports.transform,
        floaters_ipc::outputs::Support::Unsupported {
            reason: "Not on this test backend".into()
        }
    );
}

#[test]
fn live_output_changes_apply_before_publication_and_failures_reject() {
    let (mut f, mut backend, now) = outputs_fixture();
    let generation = f.c().generation();
    let (id, _) = f.apply(output_rules(true, [2560, 360]), false);
    pump(&mut f, &mut backend, now);
    assert_eq!(state(&mut f, &id)["state"], "committed");
    assert_eq!(backend.outputs[1].current.position, [2560, 360]);
    assert!(f.c().generation() > generation);
    let generation = f.c().generation();
    let rules = f.c().active.outputs.rules.clone();
    backend.fail = Some(error("device_rejected", "outputs", "The device said no"));
    let (id, _) = f.apply(output_rules(true, [2560, 0]), false);
    pump(&mut f, &mut backend, now);
    let result = state(&mut f, &id);
    assert_eq!(result["state"], "rejected");
    assert_eq!(result["error"]["code"], "device_rejected");
    assert_eq!(f.c().generation(), generation);
    assert_eq!(f.c().active.outputs.rules, rules);
}

#[test]
fn unsupported_output_fields_reject_with_the_backends_reason() {
    let (mut f, mut backend, now) = outputs_fixture();
    let (id, _) = f.apply(
        patch(
            "outputs.rules",
            json!([{"identity": {"connector": "DP-1"}, "enabled": true, "position": [0, 0], "transform": "90"}]),
        ),
        false,
    );
    pump(&mut f, &mut backend, now);
    let result = state(&mut f, &id);
    assert_eq!(result["state"], "rejected");
    assert_eq!(result["error"]["field"], "outputs.rules.transform");
    assert_eq!(result["error"]["message"], "Not on this test backend");
    let (id, _) = f.apply(output_rules(true, [100, 100]), false);
    pump(&mut f, &mut backend, now);
    assert_eq!(state(&mut f, &id)["error"]["code"], "invalid_layout");
}

#[test]
fn confirmed_output_changes_wait_for_the_card_and_local_confirmation() {
    let (mut f, mut backend, now) = outputs_fixture();
    let (id, trial) = start_trial(&mut f, &mut backend, now);
    assert_eq!(f.c().snapshot()["trial"]["id"], trial.as_str());
    assert_eq!(f.c().trial(now).unwrap().remaining, None);
    // Input that predates the card's presentation cannot confirm.
    assert!(!f.c().trial_confirm(now));
    assert!(f.c().check_idle().is_err());
    f.c().trial_presented(now);
    assert_eq!(
        f.c().trial(now).unwrap().remaining,
        Some(trial::TRIAL_LIFETIME)
    );
    assert!(f.c().trial_confirm(now));
    pump(&mut f, &mut backend, now);
    assert_eq!(state(&mut f, &id)["state"], "committed");
    assert!(f.c().trial.is_none());
    assert_eq!(f.c().durability, "session_only");
    assert!(!f.c().active.outputs.rules[1].enabled);
}

#[test]
fn confirmed_output_changes_save_after_confirmation() {
    let (mut f, mut backend, now) = outputs_fixture();
    let (id, _) = f.apply(output_rules(false, [2560, 0]), true);
    pump(&mut f, &mut backend, now);
    assert_eq!(state(&mut f, &id)["state"], "trial");
    assert!(
        !fs::read_to_string(f.root.join("config.toml")).is_ok_and(|text| text.contains("HDMI"))
    );
    f.c().trial_presented(now);
    assert!(f.c().trial_confirm(now));
    pump(&mut f, &mut backend, now);
    let result = state(&mut f, &id);
    assert_eq!(result["state"], "committed");
    assert_eq!(result["durability"], "saved");
    assert!(
        fs::read_to_string(f.root.join("config.toml"))
            .unwrap()
            .contains("HDMI-A-1")
    );
}

#[test]
fn trials_revert_on_every_failure_path() {
    type Trigger = fn(&mut Fixture, &mut crate::outputs::FakeBackend, Instant, &str) -> Instant;
    let triggers: [(&str, Trigger); 8] = [
        ("timeout", |f, _, now, _| {
            f.c().trial_presented(now);
            now + trial::TRIAL_LIFETIME
        }),
        ("presentation_timeout", |_, _, now, _| {
            now + trial::PRESENTATION_DEADLINE + Duration::from_millis(500)
        }),
        ("presentation_stalled", |f, _, now, _| {
            f.c().trial_presented(now);
            now + trial::PRESENTATION_DEADLINE + Duration::from_millis(500)
        }),
        ("cancelled", |f, _, now, trial| {
            let request_id = f.id();
            let owner = f.owner.clone();
            let receipt = f
                .c()
                .request(
                    &Command::Cancel {
                        request_id,
                        owner,
                        lease: trial.into(),
                    },
                    now,
                )
                .unwrap();
            assert_ne!(receipt["state"], "rejected", "{receipt}");
            now
        }),
        ("owner_disconnected", |f, _, now, _| {
            let owner = f.owner.clone();
            f.c().disconnected(&owner, now);
            now
        }),
        ("topology_changed", |_, backend, now, _| {
            backend.outputs.pop();
            now
        }),
        ("local_revert", |f, _, now, _| {
            f.c().request_emergency_reset();
            now
        }),
        ("stalled", |f, _, now, _| {
            f.c().request_stall_recovery();
            now
        }),
    ];
    for (reason, trigger) in triggers {
        let (mut f, mut backend, now) = outputs_fixture();
        let rules = f.c().active.outputs.rules.clone();
        let (id, trial) = start_trial(&mut f, &mut backend, now);
        let generation = f.c().generation();
        let later = trigger(&mut f, &mut backend, now, &trial);
        pump(&mut f, &mut backend, later);
        let result = state(&mut f, &id);
        assert_eq!(result["state"], "reverted", "{reason}: {result}");
        assert_eq!(result["error"]["code"], reason);
        assert!(f.c().trial.is_none(), "{reason}");
        assert!(f.c().generation() > generation, "{reason}");
        assert_eq!(f.c().active.outputs.rules, rules, "{reason}");
        assert!(!f.c().outputs_busy(), "{reason}");
    }
}

#[test]
fn previews_cannot_change_outputs_that_need_confirmation() {
    let (mut f, mut backend, now) = outputs_fixture();
    let (lease, expected) = f.acquire();
    let expected = Expected {
        topology_epoch: f.c().identities.topology_epoch,
        ..expected
    };
    let id = f.preview(&lease, &expected, 1, output_rules(false, [2560, 0]));
    pump(&mut f, &mut backend, now);
    let result = state(&mut f, &id);
    assert_eq!(result["state"], "rejected", "{result}");
    assert!(backend.outputs[1].current.enabled);
}

#[test]
fn the_startup_file_applies_risky_output_settings_without_a_trial() {
    use crate::outputs::OutputBackend;
    let text = "schema_version = 1\n[outputs]\nrules = [{ identity = { connector = \"DP-1\" }, enabled = true, position = [0, 0] }, { identity = { connector = \"HDMI-A-1\" }, enabled = false, position = [2560, 0] }]\n";
    let root = std::env::temp_dir().join(format!("floaters-config-{}", files::token().unwrap()));
    fs::create_dir(&root).unwrap();
    fs::write(root.join("config.toml"), text).unwrap();
    let config = Coordinator::open(
        root.join("config.toml"),
        root.join("state"),
        Defaults {
            cursor_theme: "default".into(),
            cursor_size: 24,
            keyboard: schema::Keyboard::default(),
            locks: BTreeMap::new(),
        },
        false,
    )
    .unwrap();
    let mut f = Fixture {
        root,
        config: Some(config),
        epoch: String::new(),
        owner: String::new(),
        sequence: 0,
    };
    // The outputs are known before the startup read arrives, as on a real start.
    let mut backend = crate::outputs::FakeBackend::two_outputs();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !f.c().initialized {
        assert!(Instant::now() < deadline, "startup never finished");
        f.c().update_topology(
            json!({"fake": true}),
            Topology::new(backend.describe()),
            Instant::now(),
        );
        f.c().poll(Instant::now());
        thread::sleep(Duration::from_millis(1));
    }
    pump(&mut f, &mut backend, Instant::now());
    let (owner, subscription) = f.c().subscribe(Instant::now()).unwrap();
    f.owner = owner;
    f.epoch = subscription["client_epoch"].as_str().unwrap().into();
    assert!(
        f.c().snapshot()["trial"].is_null(),
        "{}",
        f.c().snapshot()["trial"]
    );
    assert!(!backend.outputs[1].current.enabled);
    assert!(!f.c().active.outputs.rules[1].enabled);
    // A later edit of the same kind still needs confirmation.
    let (id, _) = f.apply(output_rules(true, [2560, 0]), false);
    pump(&mut f, &mut backend, Instant::now());
    assert_eq!(state(&mut f, &id)["state"], "trial");
}
