//! Request admission, leases and previews.
use super::{
    super::*,
    Fixture,
    outputs::{output_rules, outputs_fixture},
    patch, pump, state,
};
use std::{fs, thread};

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
