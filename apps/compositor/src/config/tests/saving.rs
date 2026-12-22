//! Managed saves and edits made by other programs.
use super::{super::*, Fixture, patch, startup::restart, state};
use std::{fs, thread};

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
