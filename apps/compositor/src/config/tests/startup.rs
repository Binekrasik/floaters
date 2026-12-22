//! Crash recovery and startup records.
use super::{super::*, Fixture, patch, state};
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

pub(super) fn restart(f: &mut Fixture) {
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
