use super::*;
use std::{fs, thread};

#[test]
fn completed_cleanup_restores_runtime_durability_after_timeout() {
    for session_only in [false, true] {
        for emergency in [None, Some(false), Some(true)] {
            let mut f = Fixture::new(Some("schema_version=1\n"));
            if session_only {
                f.apply(patch("animations.duration_scale", json!(1.25)), false);
                f.settle();
            }
            f.acquire();
            f.c().cancel_lease("cancelled", Instant::now());
            let started = f.c().pending.as_ref().unwrap().started;
            if emergency == Some(false) {
                f.c().emergency_reset(Instant::now());
            }
            f.c()
                .check_worker_deadline(started + Duration::from_secs(6));
            if emergency == Some(true) {
                f.c().emergency_reset(Instant::now());
            }
            let generation = f.c().generation();
            f.settle();
            assert!(f.c().storage_available);
            assert_eq!(f.c().generation(), generation);
            assert_eq!(
                f.c().durability,
                if session_only || emergency.is_some() {
                    "session_only"
                } else {
                    "saved"
                }
            );
            if emergency.is_some() {
                assert!(!f.c().active.animations.enabled);
            }
            let mut diagnostics = Vec::new();
            let record =
                files::read_recovery_for_test(&f.root.join("state"), &mut diagnostics).unwrap();
            assert!(matches!(record.phase, Phase::Accepted));
        }
    }
}

#[test]
fn a_new_marker_reconciles_prior_cleanup_failure_and_its_lease_baseline() {
    let mut f = Fixture::new(Some("schema_version=1\n"));
    f.acquire();
    f.c().cancel_lease("cancelled", Instant::now());
    let transaction = f.c().pending.as_ref().unwrap().transaction;
    f.c().recorded(
        transaction,
        Err(error("storage_error", "", "simulated failure")),
        true,
        Instant::now(),
    );
    assert_eq!(f.c().durability, "recovery_record_pending");
    let (lease, expected) = f.acquire();
    assert_eq!(f.c().durability, "saved");
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    f.c().cancel_lease("cancelled", Instant::now());
    f.settle();
    assert!(f.c().active.animations.enabled);
    assert_eq!(f.c().durability, "saved");
}

#[test]
fn session_patches_and_previews_do_not_require_source_serialization() {
    for source in [
        "schema_version=1\nanimations={duration_scale=1.0}\n",
        "schema_version=1\nunknown=true\n",
    ] {
        let mut f = Fixture::new(Some(source));
        let (id, _) = f.apply(patch("animations.duration_scale", json!(1.5)), false);
        f.settle();
        assert_eq!(state(&mut f, &id)["state"], "committed");
        assert_eq!(f.c().active.animations.duration_scale, 1.5);
        let (lease, expected) = f.acquire();
        let update = f.preview(
            &lease,
            &expected,
            1,
            patch("animations.duration_scale", json!(0.5)),
        );
        f.settle();
        assert_eq!(state(&mut f, &update)["state"], "committed");
        assert_eq!(f.c().active.animations.duration_scale, 0.5);
        let owner = f.owner.clone();
        f.c().disconnected(&owner, Instant::now());
        f.settle();
        assert_eq!(f.c().active.animations.duration_scale, 1.5);
        assert_eq!(
            fs::read_to_string(f.root.join("config.toml")).unwrap(),
            source
        );
    }
}

#[test]
fn session_finish_does_not_require_an_editable_source_document() {
    for source in [
        "schema_version=1\nanimations={duration_scale=1.0}\n",
        "schema_version=1\nunknown=true\n",
    ] {
        let mut f = Fixture::new(Some(source));
        let (lease, expected) = f.acquire();
        let update = f.preview(
            &lease,
            &expected,
            1,
            Edit::Document {
                text: "schema_version=1\n[animations]\nduration_scale=1.5\n".into(),
            },
        );
        f.settle();
        assert_eq!(state(&mut f, &update)["state"], "committed");
        let request_id = f.id();
        let owner = f.owner.clone();
        f.c()
            .request(
                &Command::FinishPreview {
                    request_id: request_id.clone(),
                    owner: owner.clone(),
                    lease,
                    expected_sequence: 1,
                    save: false,
                },
                Instant::now(),
            )
            .unwrap();
        f.settle();
        assert_eq!(state(&mut f, &request_id)["state"], "committed");
        assert!(f.c().lease.is_none());
        f.c().disconnected(&owner, Instant::now());
        f.settle();
        assert_eq!(f.c().active.animations.duration_scale, 1.5);
        assert_eq!(f.c().durability, "session_only");
        assert_eq!(
            fs::read_to_string(f.root.join("config.toml")).unwrap(),
            source
        );
    }
}

#[test]
fn session_finish_stays_committed_when_marker_completion_is_late_or_failed() {
    for failed in [false, true] {
        let mut f = Fixture::new(None);
        let (lease, expected) = f.acquire();
        f.preview(
            &lease,
            &expected,
            1,
            patch("animations.duration_scale", json!(1.5)),
        );
        f.settle();
        let request_id = f.id();
        let owner = f.owner.clone();
        f.c()
            .request(
                &Command::FinishPreview {
                    request_id: request_id.clone(),
                    owner,
                    lease,
                    expected_sequence: 1,
                    save: false,
                },
                Instant::now(),
            )
            .unwrap();
        let transaction = f.c().pending.as_ref().unwrap().transaction;
        let started = f.c().pending.as_ref().unwrap().started;
        f.c()
            .check_worker_deadline(started + Duration::from_secs(6));
        assert_eq!(state(&mut f, &request_id)["state"], "committed");
        f.c().storage_event(
            Event::Recorded {
                transaction,
                result: if failed {
                    Err(error("storage_error", "", "simulated failure"))
                } else {
                    Ok(())
                },
                write_available: true,
            },
            Instant::now(),
        );
        assert_eq!(f.c().active.animations.duration_scale, 1.5);
        assert_eq!(state(&mut f, &request_id)["state"], "committed");
        assert_eq!(
            f.c().durability,
            if failed {
                "recovery_record_pending"
            } else {
                "session_only"
            }
        );
    }
}

#[test]
fn source_observed_before_a_successful_save_cannot_replace_its_candidate() {
    let base = "schema_version=1\n";
    let old = "schema_version=1\n[animations]\nduration_scale=0.5\n";
    let mut f = Fixture::new(Some(base));
    fs::write(f.root.join("config.toml"), old).unwrap();
    let old_observation = files::read_source(&f.root.join("config.toml")).unwrap();
    fs::write(f.root.join("config.toml"), base).unwrap();
    let (id, _) = f.apply(patch("animations.duration_scale", json!(1.5)), true);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Ok(prepared) = f.c().preparation.poll() {
            f.c().prepared(prepared, Instant::now());
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    f.c().activate(Instant::now());
    f.c()
        .storage_event(Event::Source(Ok(old_observation)), Instant::now());
    f.settle();
    assert_eq!(state(&mut f, &id)["durability"], "saved");
    assert_eq!(
        schema::parse(&fs::read_to_string(f.root.join("config.toml")).unwrap())
            .unwrap()
            .animations
            .duration_scale,
        1.5
    );
    assert_eq!(f.c().active.animations.duration_scale, 1.5);
}

#[test]
fn expired_preparation_cannot_publish_a_queued_completion() {
    let mut f = Fixture::new(None);
    let start = Instant::now();
    let (id, _) = f.apply(patch("animations.duration_scale", json!(1.5)), false);
    f.c().pending.as_mut().unwrap().started = start;
    thread::sleep(Duration::from_millis(30));
    f.c().poll(start + Duration::from_secs(3));
    assert_eq!(f.c().active.animations.duration_scale, 1.0);
    assert_eq!(state(&mut f, &id)["error"]["code"], "deadline_exceeded");
}

#[test]
fn expired_ready_candidate_cannot_publish() {
    let mut f = Fixture::new(None);
    let (id, _) = f.apply(patch("animations.duration_scale", json!(1.5)), false);
    let started = f.c().pending.as_ref().unwrap().started;
    let deadline = Instant::now() + Duration::from_secs(2);
    let prepared = loop {
        if let Ok(prepared) = f.c().preparation.poll() {
            break prepared;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    };
    f.c().prepared(prepared, started);
    f.c().poll(started + Duration::from_secs(3));
    assert_eq!(f.c().active.animations.duration_scale, 1.0);
    assert_eq!(state(&mut f, &id)["error"]["code"], "deadline_exceeded");
}

#[test]
fn expired_marker_completion_cannot_establish_a_preview_lease() {
    let mut f = Fixture::new(None);
    let request_id = f.id();
    let owner = f.owner.clone();
    let expected = f.c().identities.clone();
    let started = Instant::now();
    f.c()
        .request(
            &Command::AcquirePreview {
                request_id: request_id.clone(),
                owner,
                expected,
            },
            started,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(30));
    f.c().poll(started + Duration::from_secs(6));
    f.settle();
    assert!(f.c().lease.is_none());
    let result = state(&mut f, &request_id);
    assert_eq!(result["state"], "rejected");
    assert_eq!(result["error"]["code"], "deadline_exceeded");
    assert!(f.c().storage_available);
}

#[test]
fn newer_source_during_startup_finalization_activates_normally() {
    let mut f = Fixture::new(None);
    f.c().initialized = false;
    let original = "schema_version=1\n[animations]\nduration_scale=2\n";
    let latest = "schema_version=1\n[animations]\nduration_scale=0.5\n";
    let revision = files::revision(original.as_bytes());
    f.c().storage_event(
        Event::Startup(Startup {
            source: Ok(Source {
                bytes: Some(original.as_bytes().to_vec()),
                revision: revision.clone(),
            }),
            recovery: Some(Recovery {
                version: 1,
                durable_text: "schema_version=1\n".into(),
                durable_revision: Revision::Missing,
                phase: Phase::ConfirmedSaveIntent {
                    base: Revision::Missing,
                    target: revision,
                    text: original.into(),
                },
            }),
            diagnostics: Vec::new(),
            write_available: true,
        }),
        Instant::now(),
    );
    f.c().storage_event(
        Event::Source(Ok(Source {
            bytes: Some(latest.as_bytes().to_vec()),
            revision: files::revision(latest.as_bytes()),
        })),
        Instant::now(),
    );
    f.settle();
    assert_eq!(f.c().active.animations.duration_scale, 0.5);
}

struct Fixture {
    root: PathBuf,
    config: Option<Coordinator>,
    epoch: String,
    owner: String,
    sequence: u64,
}
impl Fixture {
    fn new(text: Option<&str>) -> Self {
        let root =
            std::env::temp_dir().join(format!("floaters-config-{}", files::token().unwrap()));
        fs::create_dir(&root).unwrap();
        if let Some(text) = text {
            fs::write(root.join("config.toml"), text).unwrap();
        }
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
        let mut fixture = Self {
            root,
            config: Some(config),
            epoch: String::new(),
            owner: String::new(),
            sequence: 0,
        };
        fixture.settle();
        let (owner, state) = fixture.c().subscribe(Instant::now()).unwrap();
        fixture.owner = owner;
        fixture.epoch = state["client_epoch"].as_str().unwrap().into();
        fixture
    }
    fn c(&mut self) -> &mut Coordinator {
        self.config.as_mut().unwrap()
    }
    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            self.c().poll(Instant::now());
            if self.c().initialized
                && self.c().pending.is_none()
                && self.c().replacement.is_none()
                && self.c().deferred_source.is_none()
                && self.c().deferred_startup.is_none()
            {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("configuration did not settle: {}", self.c().snapshot());
    }
    fn id(&mut self) -> RequestId {
        self.sequence += 1;
        RequestId {
            epoch: self.epoch.clone(),
            sequence: self.sequence,
        }
    }
    fn apply(&mut self, edit: Edit, save: bool) -> (RequestId, Value) {
        let id = self.id();
        let expected = self.c().identities.clone();
        let response = self
            .c()
            .request(
                &Command::Apply {
                    request_id: id.clone(),
                    expected,
                    edit,
                    save,
                },
                Instant::now(),
            )
            .unwrap();
        (id, response)
    }
    fn acquire(&mut self) -> (String, Expected) {
        let request_id = self.id();
        let owner = self.owner.clone();
        let expected = self.c().identities.clone();
        self.c()
            .request(
                &Command::AcquirePreview {
                    request_id,
                    owner,
                    expected: expected.clone(),
                },
                Instant::now(),
            )
            .unwrap();
        self.settle();
        (self.c().lease.as_ref().unwrap().id.clone(), expected)
    }
    fn preview(
        &mut self,
        lease: &str,
        expected: &Expected,
        sequence: u64,
        edit: Edit,
    ) -> RequestId {
        let request_id = self.id();
        let owner = self.owner.clone();
        self.c()
            .request(
                &Command::Preview {
                    request_id: request_id.clone(),
                    owner,
                    lease: lease.into(),
                    expected: expected.clone(),
                    sequence,
                    edit,
                },
                Instant::now(),
            )
            .unwrap();
        request_id
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.config.take();
        fs::remove_dir_all(&self.root).unwrap();
    }
}
fn patch(path: &str, value: Value) -> Edit {
    Edit::Patch {
        fields: BTreeMap::from([(path.into(), value)]),
    }
}
fn state(f: &mut Fixture, id: &RequestId) -> Value {
    f.c().status(id, Instant::now()).unwrap()
}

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
    assert_eq!(default[..2], ["sh", "-c"]);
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
fn colors_apply_atomically_and_unsupported_field_rejects_whole_candidate() {
    let mut f = Fixture::new(None);
    let before = f.c().active.clone();
    let generation = f.c().generation();
    let (id, _) = f.apply(
        Edit::Patch {
            fields: BTreeMap::from([
                ("decorations.title_active".into(), json!([1, 0, 0, 1])),
                ("pointer.speed".into(), json!(-0.4)),
            ]),
        },
        false,
    );
    f.settle();
    assert_eq!(state(&mut f, &id)["state"], "rejected");
    assert_eq!(f.c().active, before);
    assert_eq!(f.c().generation(), generation);
    let (id, _) = f.apply(
        patch("decorations.title_active", json!([1, 0, 0, 1])),
        false,
    );
    f.settle();
    assert_eq!(state(&mut f, &id)["state"], "committed");
    assert_eq!(f.c().active.decorations.title_active, [1., 0., 0., 1.]);
    assert!(f.c().generation() > generation);
}

#[test]
fn stale_identities_and_duplicate_requests_cannot_execute_twice() {
    let mut f = Fixture::new(None);
    let request_id = f.id();
    let expected = f.c().identities.clone();
    let command = Command::Apply {
        request_id: request_id.clone(),
        expected: expected.clone(),
        edit: patch("animations.enabled", json!(false)),
        save: false,
    };
    f.c().request(&command, Instant::now()).unwrap();
    f.settle();
    let generation = f.c().generation();
    let result = f.c().request(&command, Instant::now()).unwrap();
    assert_eq!(result["state"], "committed");
    assert_eq!(f.c().generation(), generation);
    let command = Command::Apply {
        request_id: request_id.clone(),
        expected: expected.clone(),
        edit: patch("animations.enabled", json!(true)),
        save: false,
    };
    assert_eq!(
        f.c().request(&command, Instant::now()).unwrap_err().code,
        "request_id_reused"
    );
    let command = Command::Apply {
        request_id: f.id(),
        expected,
        edit: patch("animations.enabled", json!(true)),
        save: false,
    };
    let result = f.c().request(&command, Instant::now()).unwrap();
    assert_eq!(result["error"]["code"], "conflict");
    assert_eq!(f.c().generation(), generation);
}

#[test]
fn launch_locks_preserve_stored_preferences_and_reject_patches() {
    let mut f = Fixture::new(None);
    f.c()
        .defaults
        .locks
        .insert("pointer.speed".into(), json!(-0.4));
    f.c().active = f.c().defaults.resolve(&Document::default());
    let (id, _) = f.apply(patch("pointer.speed", json!(0)), false);
    assert_eq!(
        state(&mut f, &id)["error"]["code"],
        "locked_by_launch_option"
    );
    let bytes = b"schema_version=1\n[pointer]\nspeed=0.5\n";
    f.c().observe_source(
        Source {
            bytes: Some(bytes.to_vec()),
            revision: files::revision(bytes),
        },
        Instant::now(),
    );
    f.settle();
    assert_eq!(f.c().active.pointer.speed, Some(-0.4));
    assert_eq!(f.c().stored.as_ref().unwrap().pointer.speed, Some(0.5));
}

#[test]
fn previews_replace_fixed_baseline_and_disconnect_rolls_back() {
    let mut f = Fixture::new(None);
    let baseline = f.c().active.clone();
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    let generation = f.c().generation();
    assert!(!f.c().active.animations.enabled);
    f.preview(
        &lease,
        &expected,
        2,
        patch("animations.duration_scale", json!(2)),
    );
    f.settle();
    assert!(f.c().active.animations.enabled);
    assert_eq!(f.c().active.animations.duration_scale, 2.);
    let owner = f.owner.clone();
    f.c().disconnected(&owner, Instant::now());
    f.settle();
    assert_eq!(f.c().active, baseline);
    assert!(f.c().generation() > generation);
    assert!(f.c().lease.is_none());
}

#[test]
fn malformed_preview_retains_last_valid_candidate_and_cannot_finish() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    f.preview(
        &lease,
        &expected,
        2,
        patch("animations.duration_scale", json!(3)),
    );
    f.settle();
    assert!(!f.c().active.animations.enabled);
    let request_id = f.id();
    let owner = f.owner.clone();
    let result = f
        .c()
        .request(
            &Command::FinishPreview {
                request_id,
                owner,
                lease,
                expected_sequence: 2,
                save: false,
            },
            Instant::now(),
        )
        .unwrap();
    assert_eq!(result["error"]["code"], "failed_sequence");
}

#[test]
fn finish_waits_for_exact_latest_preview_and_freezes_updates() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    let old = f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.preview(
        &lease,
        &expected,
        2,
        patch("animations.duration_scale", json!(1.5)),
    );
    let request_id = f.id();
    let owner = f.owner.clone();
    f.c()
        .request(
            &Command::FinishPreview {
                request_id: request_id.clone(),
                owner: owner.clone(),
                lease: lease.clone(),
                expected_sequence: 2,
                save: false,
            },
            Instant::now(),
        )
        .unwrap();
    let rejected = f.preview(
        &lease,
        &expected,
        3,
        patch("animations.duration_scale", json!(2)),
    );
    assert_eq!(state(&mut f, &rejected)["error"]["code"], "busy");
    f.settle();
    assert_eq!(state(&mut f, &request_id)["state"], "committed");
    assert_eq!(state(&mut f, &old)["state"], "superseded");
    assert!(f.c().active.animations.enabled);
    assert_eq!(f.c().active.animations.duration_scale, 1.5);
    assert!(f.c().lease.is_none());
}

#[test]
fn file_echo_preserves_preview_but_new_invalid_revision_cancels_it() {
    let text = "schema_version = 1\n";
    let mut f = Fixture::new(Some(text));
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    f.c().observe_source(
        Source {
            bytes: Some(text.as_bytes().to_vec()),
            revision: files::revision(text.as_bytes()),
        },
        Instant::now(),
    );
    assert!(f.c().lease.is_some());
    let invalid = b"schema_version = 99\n";
    f.c().observe_source(
        Source {
            bytes: Some(invalid.to_vec()),
            revision: files::revision(invalid),
        },
        Instant::now(),
    );
    f.settle();
    assert!(f.c().lease.is_none());
    assert!(f.c().active.animations.enabled);
    assert_eq!(f.c().identities.source_revision, files::revision(invalid));
}

#[test]
fn changed_source_invalidates_a_prepared_candidate_before_publication() {
    let mut f = Fixture::new(None);
    let (id, _) = f.apply(patch("animations.enabled", json!(false)), false);
    let invalid = b"schema_version = 999\n";
    f.c().observe_source(
        Source {
            bytes: Some(invalid.to_vec()),
            revision: files::revision(invalid),
        },
        Instant::now(),
    );
    f.settle();
    assert!(f.c().active.animations.enabled);
    assert_eq!(state(&mut f, &id)["state"], "superseded");
}

#[test]
fn leases_expire_even_for_ordinary_previews() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    f.c()
        .poll(Instant::now() + LEASE_LIFETIME + Duration::from_secs(1));
    f.settle();
    assert!(f.c().lease.is_none());
    assert!(f.c().active.animations.enabled);
}

#[test]
fn saving_preserves_comments_and_updates_durable_baseline() {
    let text =
        "# my desktop\nschema_version = 1\n\n[animations]\n# local choice\nenabled = true # keep\n";
    let mut f = Fixture::new(Some(text));
    let (id, _) = f.apply(patch("animations.enabled", json!(false)), true);
    f.settle();
    assert_eq!(state(&mut f, &id)["durability"], "saved");
    let saved = fs::read_to_string(f.root.join("config.toml")).unwrap();
    assert!(saved.contains("# my desktop"));
    assert!(saved.contains("# local choice"));
    assert!(saved.contains("enabled = false # keep"));
    assert!(!schema::parse(&saved).unwrap().animations.enabled);
    let mut diagnostics = Vec::new();
    let record = files::read_recovery_for_test(&f.root.join("state"), &mut diagnostics).unwrap();
    assert_eq!(record.durable_text, saved);
    assert!(matches!(record.phase, Phase::Accepted));
}

#[test]
fn session_only_changes_do_not_become_startup_defaults() {
    let mut f = Fixture::new(Some("schema_version=1\n"));
    let accepted = f.c().durable.durable_text.clone();
    f.apply(patch("animations.enabled", json!(false)), false);
    f.settle();
    assert_eq!(f.c().durable.durable_text, accepted);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.duration_scale", json!(2)),
    );
    f.settle();
    let request_id = f.id();
    let owner = f.owner.clone();
    f.c()
        .request(
            &Command::FinishPreview {
                request_id,
                owner,
                lease,
                expected_sequence: 1,
                save: false,
            },
            Instant::now(),
        )
        .unwrap();
    f.settle();
    f.config.take();
    let restarted = Coordinator::open(
        f.root.join("config.toml"),
        f.root.join("state"),
        Defaults {
            cursor_theme: "default".into(),
            cursor_size: 24,
            keyboard: schema::Keyboard::default(),
            locks: BTreeMap::new(),
        },
        false,
    )
    .unwrap();
    f.config = Some(restarted);
    f.settle();
    assert!(f.c().active.animations.enabled);
    assert_eq!(f.c().active.animations.duration_scale, 1.);
}

#[test]
fn evicted_request_ids_are_unknown_and_never_execute_again() {
    let mut f = Fixture::new(None);
    let (id, _) = f.apply(patch("animations.enabled", json!(false)), false);
    f.settle();
    let expected = f.c().identities.clone();
    for _ in 0..256 {
        let request_id = f.id();
        f.c()
            .request(
                &Command::Apply {
                    request_id,
                    expected: Expected {
                        generation: 0,
                        ..expected.clone()
                    },
                    edit: patch("animations.enabled", json!(true)),
                    save: false,
                },
                Instant::now(),
            )
            .unwrap();
    }
    assert_eq!(f.c().records.len(), 256);
    assert_eq!(
        f.c().status(&id, Instant::now()).unwrap_err().code,
        "unknown"
    );
    let result = f.c().request(
        &Command::Apply {
            request_id: id,
            expected,
            edit: patch("animations.enabled", json!(true)),
            save: false,
        },
        Instant::now(),
    );
    assert_eq!(result.unwrap_err().code, "unknown");
    assert!(!f.c().active.animations.enabled);
}

#[test]
fn source_reader_rejects_nonregular_and_oversized_files_without_blocking() {
    let mut f = Fixture::new(None);
    assert!(files::read_source(&f.root).is_err());
    let fifo = f.root.join("fifo");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        0,
    )
    .unwrap();
    assert_eq!(
        files::read_source(&fifo).unwrap_err().code,
        "not_regular_file"
    );
    fs::write(f.root.join("large"), vec![b' '; 65_537]).unwrap();
    assert_eq!(
        files::read_source(&f.root.join("large")).unwrap_err().code,
        "document_too_large"
    );
    f.c().poll(Instant::now());
}

#[test]
fn semantic_noop_updates_source_without_publishing() {
    let mut f = Fixture::new(Some("schema_version=1\n"));
    let generation = f.c().generation();
    let text = b"# only a comment\nschema_version = 1\n";
    fs::write(f.root.join("config.toml"), text).unwrap();
    f.c().observe_source(
        Source {
            bytes: Some(text.to_vec()),
            revision: files::revision(text),
        },
        Instant::now(),
    );
    f.settle();
    assert_eq!(f.c().generation(), generation);
    assert_eq!(f.c().identities.source_revision, files::revision(text));
}

#[test]
fn topology_changes_cancel_unconfirmed_previews() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    f.c().topology(json!({"connected":[]}), Instant::now());
    f.settle();
    assert!(f.c().lease.is_none());
    assert!(f.c().active.animations.enabled);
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

fn restart(f: &mut Fixture) {
    f.config.take();
    f.config = Some(
        Coordinator::open(
            f.root.join("config.toml"),
            f.root.join("state"),
            Defaults {
                cursor_theme: "default".into(),
                cursor_size: 24,
                keyboard: schema::Keyboard::default(),
                locks: BTreeMap::new(),
            },
            false,
        )
        .unwrap(),
    );
    f.settle();
}

#[test]
fn pending_crash_restores_durable_baseline_and_quarantines_failed_source() {
    let mut f = Fixture::new(Some("schema_version=1\n[animations]\nduration_scale=1.5\n"));
    let mut recovery = f.c().durable.clone();
    f.config.take();
    let failed = "schema_version=1\n[animations]\nenabled=false\n";
    fs::write(f.root.join("config.toml"), failed).unwrap();
    recovery.phase = Phase::Pending {
        candidate_digest: Some(files::digest(failed.as_bytes())),
    };
    files::write_recovery_for_test(&f.root.join("state"), &recovery).unwrap();
    restart(&mut f);
    assert!(f.c().active.animations.enabled);
    assert_eq!(f.c().active.animations.duration_scale, 1.5);
    assert!(f.c().quarantine.contains(&files::digest(failed.as_bytes())));
}

#[test]
fn confirmed_intent_selects_old_target_or_external_source_by_exact_digest() {
    for case in ["base", "target", "external"] {
        let base = "schema_version=1\n[animations]\nduration_scale=1.5\n";
        let target = "schema_version=1\n[animations]\nduration_scale=2\n";
        let external = "schema_version=1\n[animations]\nduration_scale=0.5\n";
        let mut f = Fixture::new(Some(base));
        let mut recovery = f.c().durable.clone();
        f.config.take();
        recovery.phase = Phase::ConfirmedSaveIntent {
            base: files::revision(base.as_bytes()),
            target: files::revision(target.as_bytes()),
            text: target.into(),
        };
        files::write_recovery_for_test(&f.root.join("state"), &recovery).unwrap();
        fs::write(
            f.root.join("config.toml"),
            match case {
                "base" => base,
                "target" => target,
                _ => external,
            },
        )
        .unwrap();
        restart(&mut f);
        assert_eq!(
            f.c().active.animations.duration_scale,
            match case {
                "base" => 1.5,
                "target" => 2.,
                _ => 0.5,
            }
        );
        let mut diagnostics = Vec::new();
        let accepted =
            files::read_recovery_for_test(&f.root.join("state"), &mut diagnostics).unwrap();
        assert!(matches!(accepted.phase, Phase::Accepted));
        if case == "target" {
            assert_eq!(
                accepted.durable_revision,
                files::revision(target.as_bytes())
            );
        }
    }
}

#[test]
fn corrupt_primary_uses_valid_backup_and_nonregular_records_do_not_block() {
    let mut f = Fixture::new(Some("schema_version=1\n"));
    let baseline = f.c().durable.clone();
    f.config.take();
    files::write_recovery_for_test(&f.root.join("state"), &baseline).unwrap();
    fs::write(f.root.join("state/recovery.json"), b"broken").unwrap();
    let mut diagnostics = Vec::new();
    let record = files::read_recovery_for_test(&f.root.join("state"), &mut diagnostics).unwrap();
    assert_eq!(record.durable_text, baseline.durable_text);
    assert_eq!(diagnostics.len(), 1);
    fs::remove_file(f.root.join("state/recovery.json")).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        f.root.join("state/recovery.json"),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        0,
    )
    .unwrap();
    let mut diagnostics = Vec::new();
    assert!(files::read_recovery_for_test(&f.root.join("state"), &mut diagnostics).is_some());
}

#[test]
fn managed_saves_reject_symlinks_and_retain_the_active_candidate() {
    let mut f = Fixture::new(None);
    let destination = f.root.join("actual.toml");
    fs::write(&destination, "schema_version=1\n").unwrap();
    fs::remove_file(f.root.join("config.toml")).unwrap();
    std::os::unix::fs::symlink(&destination, f.root.join("config.toml")).unwrap();
    f.c().observe_source(
        Source {
            bytes: Some(b"schema_version=1\n".to_vec()),
            revision: files::revision(b"schema_version=1\n"),
        },
        Instant::now(),
    );
    f.settle();
    let (id, _) = f.apply(patch("animations.enabled", json!(false)), true);
    f.settle();
    assert!(!f.c().active.animations.enabled);
    assert_eq!(state(&mut f, &id)["durability"], "active_not_saved");
    assert_eq!(state(&mut f, &id)["error"]["code"], "manual_save_required");
    assert_eq!(
        fs::read_to_string(destination).unwrap(),
        "schema_version=1\n"
    );
}

#[test]
fn disconnect_during_frozen_preparation_cancels_the_unconfirmed_finish() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    let request_id = f.id();
    let owner = f.owner.clone();
    f.c()
        .request(
            &Command::FinishPreview {
                request_id: request_id.clone(),
                owner: owner.clone(),
                lease,
                expected_sequence: 1,
                save: true,
            },
            Instant::now(),
        )
        .unwrap();
    f.c().disconnected(&owner, Instant::now());
    f.settle();
    assert!(f.c().active.animations.enabled);
    assert_eq!(state(&mut f, &request_id)["state"], "reverted");
}

#[test]
fn blocked_storage_freezes_admission_but_keeps_in_memory_recovery() {
    let mut f = Fixture::new(None);
    let transaction = f.c().next_transaction;
    f.c().next_transaction += 1;
    let started = Instant::now();
    let expected = f.c().identities.clone();
    f.c().pending = Some(Pending {
        transaction,
        expected,
        kind: Kind::Cleanup,
        stage: Stage::Recording,
        started,
        candidate: None,
    });
    f.c().poll(started + Duration::from_secs(6));
    assert!(!f.c().storage_available);
    assert!(matches!(
        f.c().pending.as_ref().unwrap().stage,
        Stage::TimedOut
    ));
    f.c().request_emergency_reset();
    f.c().poll(Instant::now());
    assert!(!f.c().active.animations.enabled);
    f.c().storage_event(
        Event::Recorded {
            transaction,
            write_available: true,
            result: Ok(()),
        },
        Instant::now(),
    );
    f.settle();
    assert!(f.c().pending.is_none());
}

#[test]
fn cancellation_and_local_recovery_publish_only_at_dispatch_boundaries() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    let generation = f.c().generation();
    let request_id = f.id();
    let owner = f.owner.clone();
    f.c()
        .request(
            &Command::Cancel {
                request_id,
                owner,
                lease,
            },
            Instant::now(),
        )
        .unwrap();
    assert_eq!(f.c().generation(), generation);
    f.settle();
    assert!(f.c().active.animations.enabled);
    assert!(f.c().generation() > generation);
    let generation = f.c().generation();
    f.c().request_emergency_reset();
    assert_eq!(f.c().generation(), generation);
    f.c().poll(Instant::now());
    assert!(!f.c().active.animations.enabled);
}

#[test]
fn a_stall_rolls_back_a_preview_and_keeps_confirmed_settings() {
    let (mut f, mut backend, now) = outputs_fixture();
    let (id, _) = f.apply(output_rules(true, [2560, 360]), false);
    pump(&mut f, &mut backend, now);
    assert_eq!(state(&mut f, &id)["state"], "committed");
    let confirmed = f.c().active.clone();
    assert_eq!(confirmed.outputs.rules.len(), 2);
    let generation = f.c().generation();
    f.c().request_stall_recovery();
    f.c().poll(Instant::now());
    assert_eq!(f.c().generation(), generation);

    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    assert!(!f.c().active.animations.enabled);
    f.c().request_stall_recovery();
    f.c().poll(Instant::now());
    f.settle();
    assert!(f.c().lease.is_none());
    assert_eq!(f.c().active, confirmed);
    assert!(!f.c().safe_mode);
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
fn deletion_preserves_running_preferences_and_selects_defaults_at_next_startup() {
    let mut f = Fixture::new(Some("schema_version=1\n[animations]\nenabled=false\n"));
    assert!(!f.c().active.animations.enabled);
    fs::remove_file(f.root.join("config.toml")).unwrap();
    f.c().observe_source(
        Source {
            bytes: None,
            revision: Revision::Missing,
        },
        Instant::now(),
    );
    assert!(!f.c().active.animations.enabled);
    restart(&mut f);
    assert!(f.c().active.animations.enabled);
}

#[test]
fn stable_unreadable_source_invalidates_preparation_without_inventing_a_digest() {
    let mut f = Fixture::new(None);
    let (id, _) = f.apply(patch("animations.enabled", json!(false)), false);
    f.c().storage_event(
        Event::Source(Err(error(
            "document_too_large",
            "",
            "Source exceeds its byte limit",
        ))),
        Instant::now(),
    );
    f.settle();
    assert!(f.c().active.animations.enabled);
    assert_eq!(state(&mut f, &id)["state"], "superseded");
    assert!(matches!(
        f.c().identities.source_revision,
        Revision::Unavailable { .. }
    ));
}

#[test]
fn managed_saves_do_not_downgrade_newer_schemas() {
    let mut f = Fixture::new(Some("schema_version=2\n"));
    let (id, _) = f.apply(
        Edit::Document {
            text: "schema_version=1\n[animations]\nenabled=false\n".into(),
        },
        true,
    );
    f.settle();
    assert_eq!(
        fs::read_to_string(f.root.join("config.toml")).unwrap(),
        "schema_version=2\n"
    );
    assert_eq!(state(&mut f, &id)["error"]["code"], "manual_save_required");
    assert!(!f.c().active.animations.enabled);
}

#[test]
fn uncertain_save_results_remain_retained_until_the_worker_finishes() {
    let mut f = Fixture::new(None);
    let (id, _) = f.apply(patch("animations.enabled", json!(false)), false);
    f.settle();
    let transaction = state(&mut f, &id)["transaction_id"].as_u64().unwrap();
    let started = Instant::now();
    let expected = f.c().identities.clone();
    f.c().pending = Some(Pending {
        transaction,
        expected,
        kind: Kind::Direct { save: true },
        stage: Stage::Persisting,
        started,
        candidate: None,
    });
    f.c().poll(started + Duration::from_secs(6));
    assert!(
        f.c()
            .records
            .iter()
            .find(|record| record.id == id)
            .unwrap()
            .terminal
            .is_none()
    );
    assert!(!f.c().active.animations.enabled);
    assert_eq!(state(&mut f, &id)["state"], "committed");
    f.c().storage_event(
        Event::Saved {
            transaction,
            write_available: true,
            result: Err(files::SaveError {
                diagnostic: error("storage_error", "", "simulated failure"),
                renamed: false,
            }),
        },
        Instant::now(),
    );
    assert!(
        f.c()
            .records
            .iter()
            .find(|record| record.id == id)
            .unwrap()
            .terminal
            .is_some()
    );
}

#[test]
fn late_startup_preserves_preferences_committed_after_its_deadline() {
    let mut f = Fixture::new(None);
    f.c().initialized = false;
    let started = Instant::now();
    f.c().startup_started = started;
    f.c().poll(started + Duration::from_secs(6));
    let (id, _) = f.apply(patch("animations.duration_scale", json!(1.5)), false);
    f.settle();
    assert_eq!(state(&mut f, &id)["state"], "committed");
    let generation = f.c().generation();
    let recovery = Recovery {
        version: 1,
        durable_text: "schema_version=1\n[animations]\nduration_scale=2\n".into(),
        durable_revision: Revision::Missing,
        phase: Phase::Pending {
            candidate_digest: None,
        },
    };
    f.c().storage_event(
        Event::Startup(Startup {
            write_available: true,
            source: Ok(Source {
                bytes: None,
                revision: Revision::Missing,
            }),
            recovery: Some(recovery),
            diagnostics: Vec::new(),
        }),
        Instant::now(),
    );
    f.settle();
    assert_eq!(f.c().active.animations.duration_scale, 1.5);
    assert_eq!(f.c().generation(), generation);
    assert!(f.c().storage_available);
}

#[test]
fn late_failed_save_resumes_the_returned_storage_worker() {
    let mut f = Fixture::new(None);
    let (id, _) = f.apply(patch("animations.enabled", json!(false)), false);
    f.settle();
    let transaction = state(&mut f, &id)["transaction_id"].as_u64().unwrap();
    let started = Instant::now();
    let expected = f.c().identities.clone();
    f.c().pending = Some(Pending {
        transaction,
        expected,
        kind: Kind::Direct { save: true },
        stage: Stage::Persisting,
        started,
        candidate: None,
    });
    f.c().poll(started + Duration::from_secs(6));
    f.c().storage_event(
        Event::Saved {
            transaction,
            write_available: true,
            result: Err(files::SaveError {
                diagnostic: error("source_conflict", "", "External edit"),
                renamed: false,
            }),
        },
        Instant::now(),
    );
    assert!(f.c().pending.is_none());
    assert!(f.c().storage_available);
    let (retry, _) = f.apply(patch("animations.enabled", json!(false)), true);
    f.settle();
    assert_eq!(state(&mut f, &retry)["durability"], "saved");
}

#[test]
fn late_startup_waits_for_pending_session_changes_before_reconciliation() {
    let mut f = Fixture::new(None);
    f.c().initialized = false;
    let started = Instant::now();
    f.c().startup_started = started;
    f.c().poll(started + Duration::from_secs(6));
    let (id, _) = f.apply(patch("animations.duration_scale", json!(1.5)), false);
    let transaction = state(&mut f, &id)["transaction_id"].as_u64().unwrap();
    let text = "schema_version=1\n[animations]\nduration_scale=2\n";
    let revision = files::revision(text.as_bytes());
    f.c().storage_event(
        Event::Startup(Startup {
            source: Ok(Source {
                bytes: Some(text.as_bytes().to_vec()),
                revision: revision.clone(),
            }),
            recovery: Some(Recovery {
                version: 1,
                durable_text: text.into(),
                durable_revision: revision.clone(),
                phase: Phase::Accepted,
            }),
            diagnostics: Vec::new(),
            write_available: true,
        }),
        Instant::now(),
    );
    assert_eq!(f.c().pending.as_ref().unwrap().transaction, transaction);
    f.settle();
    assert_eq!(state(&mut f, &id)["state"], "committed");
    assert_eq!(f.c().active.animations.duration_scale, 1.5);
    assert_eq!(
        f.c().stored.as_ref().unwrap().animations.duration_scale,
        2.0
    );
    assert_eq!(f.c().identities.source_revision, revision);
}

#[test]
fn late_save_intent_completion_updates_durability_without_publishing_its_candidate() {
    let mut f = Fixture::new(None);
    f.c().initialized = false;
    let started = Instant::now();
    f.c().startup_started = started;
    f.c().poll(started + Duration::from_secs(6));
    f.apply(patch("animations.duration_scale", json!(1.5)), false);
    f.settle();
    let generation = f.c().generation();
    let text = "schema_version=1\n[animations]\nduration_scale=2\n";
    fs::write(f.root.join("config.toml"), text).unwrap();
    let revision = files::revision(text.as_bytes());
    f.c().storage_event(
        Event::Startup(Startup {
            source: Ok(Source {
                bytes: Some(text.as_bytes().to_vec()),
                revision: revision.clone(),
            }),
            recovery: Some(Recovery {
                version: 1,
                durable_text: "schema_version=1\n".into(),
                durable_revision: Revision::Missing,
                phase: Phase::ConfirmedSaveIntent {
                    base: Revision::Missing,
                    target: revision.clone(),
                    text: text.into(),
                },
            }),
            diagnostics: Vec::new(),
            write_available: true,
        }),
        Instant::now(),
    );
    f.settle();
    assert_eq!(f.c().active.animations.duration_scale, 1.5);
    assert_eq!(f.c().generation(), generation);
    assert_eq!(f.c().persisted_revision, revision);
    assert_eq!(f.c().durability, "session_only");
}

#[test]
fn late_failed_marker_resumes_storage_but_a_missing_writer_lock_does_not() {
    for write_available in [true, false] {
        let mut f = Fixture::new(None);
        f.acquire();
        let transaction = f.c().records.back().unwrap().transaction;
        let started = Instant::now();
        let expected = f.c().identities.clone();
        f.c().pending = Some(Pending {
            transaction,
            expected,
            kind: Kind::Acquire,
            stage: Stage::Recording,
            started,
            candidate: None,
        });
        f.c().poll(started + Duration::from_secs(6));
        f.c().storage_event(
            Event::Recorded {
                transaction,
                result: Err(error("storage_error", "", "Late write failed")),
                write_available,
            },
            Instant::now(),
        );
        assert!(f.c().pending.is_none());
        assert_eq!(f.c().storage_available, write_available);
        if write_available {
            f.acquire();
            assert!(f.c().lease.as_ref().unwrap().ready);
        }
    }
}

#[test]
fn oversized_rejected_keys_do_not_prevent_subscriptions_or_reconnection() {
    let mut f = Fixture::new(None);
    let text = format!("schema_version=1\n{}=0\n", "k".repeat(65_500));
    assert!(text.len() <= 65_536);
    f.c().observe_source(
        Source {
            bytes: Some(text.as_bytes().to_vec()),
            revision: files::revision(text.as_bytes()),
        },
        Instant::now(),
    );
    f.settle();
    assert_eq!(f.c().diagnostics.back().unwrap().code, "invalid_key");
    let (owner, snapshot) = f.c().subscribe(Instant::now()).unwrap();
    assert!(
        serde_json::to_vec(&f.c().response(Ok(snapshot)))
            .unwrap()
            .len()
            < 65_536
    );
    f.c().disconnected(&owner, Instant::now());
    let text = "schema_version=1\n";
    fs::write(f.root.join("config.toml"), text).unwrap();
    f.c().observe_source(
        Source {
            bytes: Some(text.as_bytes().to_vec()),
            revision: files::revision(text.as_bytes()),
        },
        Instant::now(),
    );
    f.settle();
    let (_, snapshot) = f.c().subscribe(Instant::now()).unwrap();
    assert!(
        serde_json::to_vec(&f.c().response(Ok(snapshot)))
            .unwrap()
            .len()
            < 65_536
    );
}

#[test]
fn diagnostic_history_fits_subscription_budget_with_unicode_and_json_escapes() {
    let mut f = Fixture::new(None);
    let text = "\"\\\u{0010}🦀".repeat(1024);
    for index in 0..32 {
        f.c().diagnostic(error(
            "invalid_value",
            &format!("field{index}{text}"),
            text.clone(),
        ));
    }
    assert_eq!(f.c().diagnostics.len(), 32);
    let (_, snapshot) = f.c().subscribe(Instant::now()).unwrap();
    assert!(
        serde_json::to_vec(&f.c().response(Ok(snapshot)))
            .unwrap()
            .len()
            < 65_536
    );
    for diagnostic in &f.c().diagnostics {
        assert!(diagnostic.field.len() <= 128);
        assert!(diagnostic.message.len() <= 256);
    }
}

#[test]
fn emergency_recovery_cannot_be_undone_by_startup_record_completion() {
    let mut f = Fixture::new(None);
    f.c().initialized = false;
    let text = "schema_version=1\n[animations]\nenabled=true\n";
    let revision = files::revision(text.as_bytes());
    f.c().storage_event(
        Event::Startup(Startup {
            source: Ok(Source {
                bytes: Some(text.as_bytes().to_vec()),
                revision: revision.clone(),
            }),
            recovery: Some(Recovery {
                version: 1,
                durable_text: "schema_version=1\n".into(),
                durable_revision: Revision::Missing,
                phase: Phase::ConfirmedSaveIntent {
                    base: Revision::Missing,
                    target: revision,
                    text: text.into(),
                },
            }),
            diagnostics: Vec::new(),
            write_available: true,
        }),
        Instant::now(),
    );
    assert!(matches!(
        f.c().pending.as_ref().unwrap().kind,
        Kind::Recovery { .. }
    ));
    f.c().emergency_reset(Instant::now());
    let generation = f.c().generation();
    f.settle();
    assert!(f.c().safe_mode);
    assert!(!f.c().active.animations.enabled);
    assert_eq!(f.c().generation(), generation);
}

#[test]
fn save_completion_reports_its_candidate_and_preserves_emergency_session_durability() {
    let mut f = Fixture::new(None);
    let (id, _) = f.apply(patch("animations.duration_scale", json!(1.5)), true);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !f
        .c()
        .pending
        .as_ref()
        .is_some_and(|p| matches!(p.stage, Stage::Persisting))
    {
        assert!(Instant::now() < deadline);
        f.c().poll(Instant::now());
        thread::sleep(Duration::from_millis(1));
    }
    let saved_generation = f.c().generation();
    f.c().emergency_reset(Instant::now());
    let safe_generation = f.c().generation();
    f.settle();
    assert!(!f.c().active.animations.enabled);
    assert!(f.c().stored.as_ref().unwrap().animations.enabled);
    assert_eq!(f.c().durability, "session_only");
    let result = state(&mut f, &id);
    assert_eq!(result["saved_generation"], saved_generation);
    assert_eq!(result["applied_generation"], saved_generation);
    assert_eq!(result["active_generation"], safe_generation);
    assert_eq!(result["durability"], "saved");
    assert_eq!(result["active_durability"], "session_only");
}

#[test]
fn startup_record_completion_rechecks_topology_before_publication() {
    let mut f = Fixture::new(None);
    f.c().initialized = false;
    let text = "schema_version=1\n[animations]\nduration_scale=2\n";
    let revision = files::revision(text.as_bytes());
    f.c().storage_event(
        Event::Startup(Startup {
            source: Ok(Source {
                bytes: Some(text.as_bytes().to_vec()),
                revision: revision.clone(),
            }),
            recovery: Some(Recovery {
                version: 1,
                durable_text: "schema_version=1\n".into(),
                durable_revision: Revision::Missing,
                phase: Phase::ConfirmedSaveIntent {
                    base: Revision::Missing,
                    target: revision,
                    text: text.into(),
                },
            }),
            diagnostics: Vec::new(),
            write_available: true,
        }),
        Instant::now(),
    );
    let generation = f.c().generation();
    f.c().topology(json!({"changed":true}), Instant::now());
    f.settle();
    assert_eq!(f.c().generation(), generation);
    assert_eq!(f.c().active.animations.duration_scale, 1.0);
}

#[test]
fn save_failures_and_deadlines_do_not_change_emergency_preferences_durability() {
    for renamed in [false, true] {
        let mut f = Fixture::new(None);
        let (id, _) = f.apply(patch("animations.duration_scale", json!(1.5)), false);
        f.settle();
        let transaction = state(&mut f, &id)["transaction_id"].as_u64().unwrap();
        let generation = f.c().generation();
        let candidate = f.c().preferences.clone();
        let expected = f.c().identities.clone();
        let started = Instant::now();
        f.c().pending = Some(Pending {
            transaction,
            expected,
            kind: Kind::Direct { save: true },
            stage: Stage::Persisting,
            started,
            candidate: Some((candidate, String::new())),
        });
        f.c().emergency_reset(Instant::now());
        f.c().poll(started + Duration::from_secs(6));
        assert_eq!(f.c().durability, "session_only");
        let result = state(&mut f, &id);
        assert_eq!(result["durability"], "durability_uncertain");
        assert_eq!(result["applied_generation"], generation);
        f.c().storage_event(
            Event::Saved {
                transaction,
                result: Err(files::SaveError {
                    diagnostic: error("source_conflict", "", "External edit"),
                    renamed,
                }),
                write_available: true,
            },
            Instant::now(),
        );
        assert_eq!(f.c().durability, "session_only");
        let result = state(&mut f, &id);
        assert_eq!(result["active_durability"], "session_only");
        assert_eq!(result["saved_generation"], Value::Null);
        assert_eq!(
            result["durability"],
            if renamed {
                "durability_uncertain"
            } else {
                "active_not_saved"
            }
        );
    }
}

#[test]
fn finishing_preview_retains_the_saved_sequence_generation_across_emergency_recovery() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.duration_scale", json!(1.5)),
    );
    f.settle();
    let generation = f.c().generation();
    let request_id = f.id();
    let owner = f.owner.clone();
    f.c()
        .request(
            &Command::FinishPreview {
                request_id: request_id.clone(),
                owner,
                lease,
                expected_sequence: 1,
                save: true,
            },
            Instant::now(),
        )
        .unwrap();
    assert!(matches!(
        f.c().pending.as_ref().unwrap().stage,
        Stage::Persisting
    ));
    f.c().emergency_reset(Instant::now());
    f.settle();
    let result = state(&mut f, &request_id);
    assert_eq!(result["saved_generation"], generation);
    assert_eq!(result["applied_generation"], generation);
    assert_eq!(result["active_durability"], "session_only");
    assert_eq!(f.c().durability, "session_only");
}

#[test]
fn preview_publications_are_provisional_and_cancellation_restores_baseline_durability() {
    let mut f = Fixture::new(Some("schema_version=1\n"));
    assert_eq!(f.c().durability, "saved");
    let (lease, expected) = f.acquire();
    let id = f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    assert_eq!(f.c().durability, "provisional");
    assert_eq!(state(&mut f, &id)["durability"], "provisional");
    let request_id = f.id();
    let owner = f.owner.clone();
    f.c()
        .request(
            &Command::Cancel {
                request_id,
                owner,
                lease,
            },
            Instant::now(),
        )
        .unwrap();
    f.settle();
    assert_eq!(f.c().durability, "saved");
}

#[test]
fn cancellation_admission_blocks_finish_before_the_rollback_dispatch() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    let owner = f.owner.clone();
    let cancel_id = f.id();
    f.c()
        .request(
            &Command::Cancel {
                request_id: cancel_id.clone(),
                owner: owner.clone(),
                lease: lease.clone(),
            },
            Instant::now(),
        )
        .unwrap();
    let finish_id = f.id();
    let result = f
        .c()
        .request(
            &Command::FinishPreview {
                request_id: finish_id.clone(),
                owner,
                lease,
                expected_sequence: 1,
                save: true,
            },
            Instant::now(),
        )
        .unwrap();
    assert_eq!(result["state"], "rejected");
    assert_eq!(result["error"]["code"], "busy");
    f.settle();
    assert!(f.c().active.animations.enabled);
    assert_eq!(state(&mut f, &cancel_id)["state"], "committed");
}

#[test]
fn owner_disconnect_preserves_an_admitted_cancellation_receipt() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    let owner = f.owner.clone();
    let request_id = f.id();
    let command = Command::Cancel {
        request_id: request_id.clone(),
        owner: owner.clone(),
        lease,
    };
    f.c().request(&command, Instant::now()).unwrap();
    f.c().disconnected(&owner, Instant::now());
    f.settle();
    assert_eq!(state(&mut f, &request_id)["state"], "committed");
    assert!(
        f.c()
            .records
            .iter()
            .find(|record| record.id == request_id)
            .unwrap()
            .terminal
            .is_some()
    );
    assert_eq!(
        f.c().request(&command, Instant::now()).unwrap()["state"],
        "committed"
    );
    assert!(f.c().active.animations.enabled);
}

#[test]
fn cancellation_closes_preview_updates_and_renewals_at_admission() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    f.settle();
    let owner = f.owner.clone();
    let request_id = f.id();
    f.c()
        .request(
            &Command::Cancel {
                request_id,
                owner: owner.clone(),
                lease: lease.clone(),
            },
            Instant::now(),
        )
        .unwrap();
    let preview = f.preview(
        &lease,
        &expected,
        2,
        patch("animations.duration_scale", json!(2.0)),
    );
    assert_eq!(state(&mut f, &preview)["error"]["code"], "busy");
    let request_id = f.id();
    let result = f
        .c()
        .request(
            &Command::RenewPreview {
                request_id,
                owner,
                lease,
            },
            Instant::now(),
        )
        .unwrap();
    assert_eq!(result["error"]["code"], "busy");
    assert_eq!(f.c().lease.as_ref().unwrap().sequence, Some(1));
    f.settle();
    assert!(f.c().active.animations.enabled);
}

#[test]
fn a_frozen_preview_can_be_cancelled_before_its_final_candidate_is_ready() {
    let mut f = Fixture::new(None);
    let (lease, expected) = f.acquire();
    f.preview(
        &lease,
        &expected,
        1,
        patch("animations.enabled", json!(false)),
    );
    let owner = f.owner.clone();
    let finish_id = f.id();
    f.c()
        .request(
            &Command::FinishPreview {
                request_id: finish_id.clone(),
                owner: owner.clone(),
                lease: lease.clone(),
                expected_sequence: 1,
                save: true,
            },
            Instant::now(),
        )
        .unwrap();
    let cancel_id = f.id();
    f.c()
        .request(
            &Command::Cancel {
                request_id: cancel_id.clone(),
                owner,
                lease,
            },
            Instant::now(),
        )
        .unwrap();
    f.settle();
    assert_eq!(state(&mut f, &finish_id)["state"], "reverted");
    assert_eq!(state(&mut f, &cancel_id)["state"], "committed");
    assert!(f.c().active.animations.enabled);
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(128))]
    #[test]
    fn arbitrary_utf8_documents_are_bounded_and_do_not_panic(text in ".{0,70000}") {
        let _result=schema::parse(&text);
    }
    #[test]
    fn valid_visual_preferences_roundtrip_without_changing_other_fields(
        scale in 0.0f64..=2.0, enabled in proptest::bool::ANY,
        curve in proptest::array::uniform4(0.0f64..=1.0),
        red in 0.0f32..=1.0, green in 0.0f32..=1.0, blue in 0.0f32..=1.0
    ) {
        let before=Document::default();let mut after=before.clone();
        after.animations.duration_scale=scale;after.animations.enabled=enabled;after.animations.curve=curve;
        after.decorations.title_active=[red,green,blue,1.];
        let text=schema::render("# property test\nschema_version=1\n",&before,&after).unwrap();
        proptest::prop_assert_eq!(schema::parse(&text).unwrap(),after);
        proptest::prop_assert!(text.starts_with("# property test\n"));
    }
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
fn layer_blur_applies_live_and_rejects_invalid_edits_atomically() {
    let mut f = Fixture::new(None);
    let (id, _) = f.apply(
        patch("layer_blur.color_bias", json!([0.2, 0.0, -0.1])),
        false,
    );
    f.settle();
    assert_eq!(state(&mut f, &id)["state"], "committed");
    let before = f.c().active.clone();
    let invalid = Edit::Patch {
        fields: BTreeMap::from([
            ("layer_blur.enabled".into(), json!(false)),
            ("layer_blur.passes".into(), json!(100)),
        ]),
    };
    assert!(schema::edit(&before, &invalid).is_err());
    assert_eq!(f.c().active, before);
    assert!(policy::live_field("layer_blur.color_bias"));
}

fn pump(f: &mut Fixture, backend: &mut crate::outputs::FakeBackend, now: Instant) {
    use crate::outputs::OutputBackend;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        // Publication is paced from real time; later instants simulate waiting.
        let now = now.max(Instant::now());
        f.c().update_topology(
            json!({"fake": true}),
            Topology::new(backend.describe()),
            now,
        );
        f.c().poll(now);
        if let Some((transaction, plan)) = f.c().output_request(now) {
            let result = backend.apply(&plan);
            f.c().update_topology(
                json!({"fake": true}),
                Topology::new(backend.describe()),
                now,
            );
            f.c().output_applied(transaction, result, now);
        }
        if f.c().pending.is_none() && f.c().replacement.is_none() {
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!(
        "outputs did not settle: {} {}",
        f.c().snapshot()["transaction"],
        f.c().snapshot()["trial"]
    );
}

fn output_rules(hdmi_enabled: bool, hdmi: [i32; 2]) -> Edit {
    patch(
        "outputs.rules",
        json!([
            {"identity": {"connector": "DP-1"}, "enabled": true, "position": [0, 0]},
            {"identity": {"connector": "HDMI-A-1"}, "enabled": hdmi_enabled, "position": hdmi},
        ]),
    )
}

fn outputs_fixture() -> (Fixture, crate::outputs::FakeBackend, Instant) {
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
fn the_default_file_parses_to_the_defaults() {
    let document = schema::parse(files::DEFAULT_SOURCE).expect("default file parses");
    assert_eq!(document, Document::default());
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

#[test]
fn a_missing_file_gets_the_commented_defaults_at_startup() {
    let root = std::env::temp_dir().join(format!("floaters-default-{}", files::token().unwrap()));
    let path = root.join("floaters").join("config.toml");
    let storage = files::Storage::start(path.clone(), root.join("state"), true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let startup = loop {
        match storage.poll() {
            Ok(files::Event::Startup(startup)) => break startup,
            Ok(_) => {}
            Err(_) => {
                assert!(Instant::now() < deadline, "no startup event");
                thread::sleep(Duration::from_millis(5));
            }
        }
    };
    drop(storage);
    let text = fs::read_to_string(&path).unwrap();
    fs::remove_dir_all(&root).unwrap();
    assert_eq!(text, files::DEFAULT_SOURCE);
    let source = startup.source.unwrap();
    assert_eq!(source.revision, files::revision(text.as_bytes()));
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
