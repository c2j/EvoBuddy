mod common;

use common::{
    settings, Fixture, Gate, MockController, MockSource, TempDir, IMAGE_DIGEST,
};
use eb_handoff::{verify_package, ProviderStateMeta, ValidationLimits};
use eb_transfer::{
    pack_task, sha256_bytes, BlockSnapshot, ControllerClient, ControllerConfig,
    E2HandoffPackage, FenceStore, FlowPlan, PackRequest, QuiescenceEvidence, TransferError,
    TransferJournal, TransferOrchestrator, TransferReport, TransferSettings, TransferStage,
    TranscriptTurn,
};
use serde_json::{json, Value};
use std::io::Write;
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn pack_payload(fixture: &Fixture, root: &Path) -> (Vec<u8>, String, String) {
    let turns = fixture.turns();
    let events = eb_transfer::task_events_segment(&turns).unwrap();
    let request = PackRequest {
        task_id: fixture.task_id.clone(),
        execution_id: fixture.execution_id.clone(),
        migration_id: fixture.migration_id.clone(),
        source_platform: "macos-aarch64".into(),
        image_digest: IMAGE_DIGEST.into(),
        agent_id: "eb-plugin-acp-agent".into(),
        agent_version: "0.7.42".into(),
        workspace_root: fixture.workspace_root.clone(),
        turns,
        provider_state_meta: ProviderStateMeta {
            schema_version: 1,
            provider_event_cursor: events.coverage.to,
            provider_revision: 2,
        },
        provider_checkpoint: b"checkpoint".to_vec(),
        task_state: fixture.task_state(),
        policy: fixture.policy(),
        secret_refs: None,
        artifacts: None,
        policy_version: 1,
        dest_dir: root.join("package"),
        limits: ValidationLimits::default(),
        capture_id: None,
    };
    let packed = pack_task(&request).unwrap();
    let bytes = std::fs::read(&packed.e2_package_path).unwrap();
    (bytes, packed.e2_package_sha256, sha256_bytes(b"stop-proof"))
}

fn make_orchestrator(settings: TransferSettings) -> TransferOrchestrator {
    TransferOrchestrator::new(settings).expect("orchestrator")
}

fn run_once<S: eb_transfer::QuiesceSource>(
    orchestrator: &TransferOrchestrator,
    source: &mut S,
) -> Result<TransferReport, TransferError> {
    let mut events = Vec::new();
    let result = orchestrator.run(source, &mut |event| events.push(event));
    if let Ok(report) = &result {
        let stages: Vec<TransferStage> = events.iter().map(|event| event.stage).collect();
        assert_eq!(
            stages,
            vec![
                TransferStage::Quiesce,
                TransferStage::Pack,
                TransferStage::Fence,
                TransferStage::Transfer,
                TransferStage::ControllerConfirm
            ],
            "all automatic stages observed in order"
        );
        assert_eq!(report.flow_plan, FlowPlan::one_click_transfer());
    }
    result
}

#[test]
fn client_wire_protocol_and_validation() {
    let temp = TempDir::new("client");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let config = ControllerConfig::new(&mock.base_url, Some(mock.auth_token.clone()))
        .with_target_pairing_token(mock.pairing_token.clone());

    let bad_urls = [
        ("https://127.0.0.1:1", false),
        ("http://user@127.0.0.1:1", false),
        ("http://127.0.0.1:1?x=1", false),
        ("http://127.0.0.1", true),
    ];
    for (url, ok) in bad_urls {
        let result = ControllerClient::new(ControllerConfig::new(url, None));
        assert_eq!(result.is_ok(), ok, "url {url}");
    }
    assert!(ControllerClient::new(ControllerConfig::new(
        "http://127.0.0.1:1",
        Some("bad\n".into())
    ))
    .is_err());
    assert!(ControllerClient::new(
        ControllerConfig::new("http://127.0.0.1:1", None).with_timeout_ms(0)
    )
    .is_err());

    let unauthorized = ControllerClient::new(ControllerConfig::new(
        &mock.base_url,
        Some("wrong".into()),
    ))
    .unwrap();
    let error = unauthorized.capabilities().unwrap_err();
    assert!(matches!(error, TransferError::Protocol(_)));
    assert!(error.to_string().contains("unauthorized"), "{error}");

    let client = ControllerClient::new(config.clone()).unwrap();
    assert!(client.capabilities().is_ok());

    let identity = settings(&fixture, &temp.path.join("work"), &mock.base_url)
        .identity()
        .unwrap();
    let (bytes, digest, stop_proof) = pack_payload(&fixture, &temp.path);
    let view = client.ensure_migration(&identity).unwrap();
    assert_eq!(view["phase"], "preparing");
    let replay = client.ensure_migration(&identity).unwrap();
    assert_eq!(view["state_version"], replay["state_version"]);

    let mut conflicting = identity.clone();
    conflicting.task_id = "task-other".into();
    let error = client.ensure_migration(&conflicting).unwrap_err();
    assert!(matches!(error, TransferError::Protocol(_)), "{error:?}");

    assert!(client.create_upload("migration-1", "not-a-sha", 10).is_err());
    assert!(client.create_upload("migration-1", &digest, 0).is_err());
    assert!(client.create_upload("migration-1", &digest, 17 * 1024 * 1024).is_err());
    assert!(client.put_chunk("migration-1", "u", 0, &[]).is_err());
    assert!(client
        .put_chunk("migration-1", "u", 0, &vec![0u8; 65537])
        .is_err());
    assert!(client.upload_package("migration-1", "u", &[]).is_err());

    let upload_id = client.create_upload("migration-1", &digest, bytes.len() as u64).unwrap();
    let first = client.put_chunk("migration-1", &upload_id, 0, &bytes[..bytes.len().min(65536)]).unwrap();
    assert_eq!(first["replayed"], false);
    let replay_chunk = client
        .put_chunk("migration-1", &upload_id, 0, &bytes[..bytes.len().min(65536)])
        .unwrap();
    assert_eq!(replay_chunk["replayed"], true);
    client.upload_package("migration-1", &upload_id, &bytes).unwrap();
    let complete = client.complete_upload("migration-1", &upload_id).unwrap();
    assert_eq!(complete["completed"], true);
    assert_eq!(mock.phase("migration-1").as_deref(), Some("exporting"));

    let outcome = client.validate("migration-1").unwrap();
    assert!(!outcome.needs_review);
    assert_eq!(outcome.migration["phase"], "ready");
    let credential = outcome.ready_credential.clone().unwrap();
    assert_eq!(credential.migration_id, "migration-1");
    assert_eq!(credential.manifest_digest, digest);
    let replay_outcome = client.validate("migration-1").unwrap();
    assert_eq!(replay_outcome.ready_credential.unwrap(), credential);

    let released = client
        .source_release(&identity, &digest, &stop_proof)
        .unwrap();
    assert_eq!(released["phase"], "source_released");
    assert_eq!(released["source_release"]["stop_proof_digest"], stop_proof);
    assert!(client
        .source_release(&identity, &digest, &sha256_bytes(b"other"))
        .is_err());

    let committed = client.commit(&identity, &credential).unwrap();
    assert_eq!(committed["phase"], "committed");
    assert_eq!(committed["owner"]["kind"], "target");
    assert_eq!(committed["owner_epoch"], 4);
    assert_eq!(committed["start_intent"]["start_state"], "issued");
    assert_eq!(committed["commit"]["old_epoch"], 3);
    assert_eq!(committed["commit"]["new_epoch"], 4);
    assert_eq!(committed["commit"]["credential_id"], credential.credential_id);

    // Replaying commit with the same credential reconciles to the committed view.
    let replayed = client.commit(&identity, &credential).unwrap();
    assert_eq!(replayed["phase"], "committed");

    let mut wrong_credential = credential.clone();
    wrong_credential.migration_id = "other-migration".into();
    assert!(client.commit(&identity, &wrong_credential).is_err());

    // Committed is not the acceptance endpoint: confirmation requires target Resumed.
    let error = client.confirm(&identity, &digest, &stop_proof).unwrap_err();
    assert!(
        matches!(error, TransferError::Protocol(_)) && error.to_string().contains("resumed"),
        "{error:?}"
    );
    assert_eq!(client.register_runner("runner-target-1", "wrong-pairing").unwrap_err().code(), "controller_protocol_error");
    assert_eq!(client.register_runner("../evil", &mock.pairing_token).unwrap_err().code(), "invalid_input");
    let registration = client
        .register_runner(&identity.target_runner_id, &mock.pairing_token)
        .unwrap();
    assert_eq!(registration.runner_id, "runner-target-1");
    assert!(!registration.runner_credential.is_empty());
    let wrong_claim = client
        .claim_start(&identity, 5, &registration.runner_credential)
        .unwrap_err();
    assert!(matches!(wrong_claim, TransferError::Protocol(_)), "{wrong_claim:?}");
    // Internal runner routes enforce the path runner's credential and the
    // claim-before-ack state machine.
    let forged = client
        .claim_start(&identity, 4, "forged-credential")
        .unwrap_err();
    assert!(matches!(forged, TransferError::Protocol(_)), "{forged:?}");
    assert!(forged.to_string().contains("runner_scope_denied"), "{forged}");
    let mut wrong_attempt = identity.clone();
    wrong_attempt.target_attempt_id = "attempt-other".into();
    let error = client
        .claim_start(&wrong_attempt, 4, &registration.runner_credential)
        .unwrap_err();
    assert!(matches!(error, TransferError::Protocol(_)), "{error:?}");
    let mut wrong_platform = identity.clone();
    wrong_platform.platform_instance_id = "instance-other".into();
    let error = client
        .claim_start(&wrong_platform, 4, &registration.runner_credential)
        .unwrap_err();
    assert!(matches!(error, TransferError::Protocol(_)), "{error:?}");
    let intent_id = committed["start_intent"]["intent_id"].as_str().unwrap();
    let ack_before_claim = client
        .ack_start(&identity, 4, intent_id, &registration.runner_credential)
        .unwrap_err();
    assert!(matches!(ack_before_claim, TransferError::Protocol(_)), "{ack_before_claim:?}");
    assert!(ack_before_claim.to_string().contains("start_not_claimed"), "{ack_before_claim}");
    assert_eq!(
        mock.view("migration-1")["start_intent"]["start_state"],
        json!("issued")
    );
    {
        let state = mock.state.lock().unwrap();
        assert_eq!(state.audits, vec!["runner_registered"]);
        assert!(state.events.is_empty());
    }
    let claim = client
        .claim_start(&identity, 4, &registration.runner_credential)
        .unwrap();
    assert_eq!(claim.intent_id, committed["start_intent"]["intent_id"].as_str().unwrap());
    assert_eq!(claim.start_state, "claimed_unknown");
    assert!(!claim.replayed);
    let replay_claim = client
        .claim_start(&identity, 4, &registration.runner_credential)
        .unwrap();
    assert!(replay_claim.replayed);
    assert_eq!(replay_claim.start_state, "claimed_unknown");
    let ack_forged = client
        .ack_start(&identity, 4, &claim.intent_id, "forged-credential")
        .unwrap_err();
    assert!(matches!(ack_forged, TransferError::Protocol(_)), "{ack_forged:?}");
    assert_eq!(
        mock.view("migration-1")["start_intent"]["start_state"],
        json!("claimed_unknown")
    );
    let ack = client
        .ack_start(&identity, 4, &claim.intent_id, &registration.runner_credential)
        .unwrap();
    assert_eq!(ack.start_state, "confirmed");
    assert_eq!(ack.phase, "resumed");
    assert!(!ack.replayed);
    let replay_ack = client
        .ack_start(&identity, 4, &claim.intent_id, &registration.runner_credential)
        .unwrap();
    assert!(replay_ack.replayed);
    assert_eq!(replay_ack.phase, "resumed");
    {
        let state = mock.state.lock().unwrap();
        assert_eq!(state.audits, vec!["runner_registered", "claim_start", "ack_start"]);
        assert_eq!(state.events, vec!["execution_resumed"]);
    }

    let confirmation = client.confirm(&identity, &digest, &stop_proof).unwrap();
    assert_eq!(confirmation.phase, "resumed");
    assert_eq!(confirmation.migration_id, "migration-1");
    assert_eq!(confirmation.task_id, "task-1");
    assert_eq!(confirmation.execution_id, "execution-1");
    assert_eq!(confirmation.manifest_digest, digest);
    assert_eq!(confirmation.package_digest, digest);
    assert_eq!(confirmation.owner_kind, "target");
    assert_eq!(confirmation.owner_runner_id, "runner-target-1");
    assert_eq!(confirmation.owner_attempt_id, "attempt-target-1");
    assert_eq!(confirmation.execution_epoch, 4);
    assert_eq!(confirmation.commit_old_epoch, 3);
    assert_eq!(confirmation.commit_new_epoch, 4);
    assert_eq!(confirmation.credential_id, credential.credential_id);
    assert_eq!(confirmation.start_state, "confirmed");
    assert!(confirmation.start_claimed_at_unix_ms > 0);
    assert!(confirmation.start_confirmed_at_unix_ms >= confirmation.start_claimed_at_unix_ms);
    assert_eq!(confirmation.start_runner_id, "runner-target-1");
    assert_eq!(confirmation.source_runner_id, "runner-source-1");
    assert_eq!(confirmation.source_epoch, 3);
    assert_eq!(confirmation.stop_proof_digest, stop_proof);
    assert_eq!(mock.phase("migration-1").as_deref(), Some("resumed"));
    assert!(!mock.state.lock().unwrap().packages.is_empty());
    let package: &E2HandoffPackage = &mock.state.lock().unwrap().packages[0];
    package.validate().unwrap();
}

#[test]
fn client_reconciles_lost_source_release_and_commit_replies() {
    for lose in ["release", "commit"] {
        let temp = TempDir::new(&format!("lost-{lose}"));
        let fixture = Fixture::new(&temp.path);
        let mock = MockController::start();
        if lose == "release" {
            mock.drop_source_release_reply_once.store(true, Ordering::SeqCst);
        } else {
            mock.drop_commit_reply_once.store(true, Ordering::SeqCst);
        }
        let settings_value = settings(&fixture, &temp.path.join("work"), &mock.base_url);
        let identity = settings_value.identity().unwrap();
        let client = ControllerClient::new(settings_value.controller_config()).unwrap();
        let (bytes, digest, stop_proof) = pack_payload(&fixture, &temp.path);
        let (_credential, _outcome, confirmation) = client
            .transfer_package(&identity, &bytes, &stop_proof)
            .unwrap_or_else(|error| panic!("{lose} lost reply did not reconcile: {error}"));
        assert_eq!(confirmation.phase, "resumed");
        assert_eq!(confirmation.start_state, "confirmed");
        assert_eq!(confirmation.manifest_digest, digest);
        assert_eq!(confirmation.stop_proof_digest, stop_proof);
        assert_eq!(mock.phase("migration-1").as_deref(), Some("resumed"));
        if lose == "release" {
            assert!(!mock.drop_source_release_reply_once.load(Ordering::SeqCst));
        } else {
            assert!(!mock.drop_commit_reply_once.load(Ordering::SeqCst));
        }
    }
}

#[test]
fn orchestrator_one_click_end_to_end() {
    let temp = TempDir::new("e2e");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let config = settings(&fixture, &work_dir, &mock.base_url);
    let orchestrator = make_orchestrator(config.clone());
    let mut source = MockSource::new(fixture.clone());

    let mut events = Vec::new();
    let report = orchestrator
        .run(&mut source, &mut |event| events.push(event))
        .unwrap();

    assert_eq!(
        events.iter().map(|event| event.stage).collect::<Vec<_>>(),
        vec![
            TransferStage::Quiesce,
            TransferStage::Pack,
            TransferStage::Fence,
            TransferStage::Transfer,
            TransferStage::ControllerConfirm
        ]
    );
    assert!(report.completed);
    assert!(report.gate_passed);
    assert_eq!(report.flow_plan, FlowPlan::one_click_transfer());
    assert_eq!(report.stop_proof_digest, report.quiescence.stop_proof_digest().unwrap());
    assert!(eb_handoff::is_valid_capture_id(&report.capture_id));
    assert_eq!(report.package_digest, report.e2_package_sha256);
    assert_eq!(report.stop_proof_digest, report.quiescence.stop_proof_digest().unwrap());
    assert_eq!(report.confirmation.phase, "resumed");
    assert_eq!(report.confirmation.start_state, "confirmed");
    assert!(report.confirmation.start_claimed_at_unix_ms > 0);
    assert!(report.confirmation.start_confirmed_at_unix_ms >= report.confirmation.start_claimed_at_unix_ms);
    assert_eq!(report.confirmation.manifest_digest, report.package_digest);
    assert_eq!(report.confirmation.stop_proof_digest, report.stop_proof_digest);
    assert_eq!(report.ready_credential.migration_id, "migration-1");
    assert_eq!(report.ready_credential.manifest_digest, report.package_digest);
    assert_eq!(
        report.confirmation.credential_id,
        report.ready_credential.credential_id
    );
    assert_eq!(source.call_counts(), (1, 1, 1, 1, 1));

    // Quiescence evidence in the report is backed by the persisted file and disk state.
    assert_eq!(report.quiescence.in_flight_turns, 0);
    assert!(report.quiescence.flush.state_saved);
    assert!(report.quiescence.flush.kernel_events_flushed);
    assert_eq!(report.quiescence.flush.pending_host_requests, 0);
    assert!(report.quiescence.all_processes_stopped);
    assert!(report.quiescence.acp_processes.iter().all(|p| p.verified_stopped && p.alive_pids.is_empty()));
    assert!(report.quiescence.managed_processes.iter().all(|p| p.verified_stopped && p.alive_pids.is_empty()));
    assert!(report.quiescence.external_writers.checked);
    assert!(report.quiescence.external_writers.active_writers.is_empty());
    let evidence_on_disk: QuiescenceEvidence =
        serde_json::from_slice(&std::fs::read(&report.quiescence_evidence_path).unwrap()).unwrap();
    assert_eq!(evidence_on_disk, report.quiescence);
    assert_eq!(
        evidence_on_disk.stop_proof_digest().unwrap(),
        report.stop_proof_digest
    );
    evidence_on_disk.validate_against_disk().unwrap();

    // Archive + E2 package on disk.
    let archive = std::fs::File::open(&report.archive_path).unwrap();
    let unpacked = verify_package(archive, ValidationLimits::default()).unwrap();
    assert_eq!(unpacked.manifest_digest, report.e1_manifest_digest);
    assert_eq!(report.e1_manifest_digest, unpacked.manifest.digest());
    let e2_bytes = std::fs::read(&report.e2_package_path).unwrap();
    assert_eq!(e2_bytes.len() as u64, report.e2_package_size);
    assert_eq!(sha256_bytes(&e2_bytes), report.package_digest);
    let e2: E2HandoffPackage = serde_json::from_slice(&e2_bytes).unwrap();
    e2.validate().unwrap();
    assert_eq!(e2.capture_id, report.capture_id);

    // Durable fence marker with read-only source handle.
    let fence_store = FenceStore::new(work_dir.join("fence"));
    let marker = fence_store.load("migration-1").unwrap();
    assert_eq!(marker.marker_digest, report.fence_marker_digest);
    assert_eq!(marker.state, eb_transfer::FENCE_STATE);
    assert_eq!(marker.fenced_epoch, 3);
    assert_eq!(marker.source_epoch, 3);
    assert_eq!(marker.capture_id, report.capture_id);
    assert_eq!(marker.stop_proof_digest, report.stop_proof_digest);
    assert_eq!(marker.package_manifest_digest, report.e1_manifest_digest);
    assert_eq!(marker.read_only_handle.access_mode, "O_RDONLY");
    assert!(marker.read_only_handle.verified_read_only);
    assert!(marker.read_only_handle.fd_flags & libc::O_ACCMODE as u32 == libc::O_RDONLY as u32);
    assert!(marker.workspace_root.ends_with("workspace"));
    assert_eq!(marker.read_only_handle.path, marker.workspace_root);

    // Journal is Confirmed with all evidence references.
    let journal_path = TransferJournal::journal_path(&work_dir, "migration-1");
    assert_eq!(journal_path.to_string_lossy(), report.journal_path);
    let journal = TransferJournal::load(&journal_path).unwrap().unwrap();
    assert_eq!(journal.stage, eb_transfer::orchestrator::JournalStage::Confirmed);
    assert_eq!(journal.capture_id.as_deref(), Some(report.capture_id.as_str()));
    assert_eq!(journal.stop_proof_digest.as_deref(), Some(report.stop_proof_digest.as_str()));
    assert_eq!(journal.confirmation.as_ref().unwrap(), &report.confirmation);
    assert_eq!(journal.last_error, None);
    assert!(journal.ready_credential.is_some());

    // Report JSON file parses back as the same schema.
    let report_json = std::fs::read_to_string(&report.report_path).unwrap();
    let reparsed: TransferReport = serde_json::from_str(&report_json).unwrap();
    assert_eq!(reparsed.completed, true);
    assert_eq!(reparsed.migration_id, "migration-1");
    assert_eq!(reparsed.confirmation, report.confirmation);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&journal_path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(&report.quiescence_evidence_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(std::fs::metadata(fence_store.dir()).unwrap().permissions().mode() & 0o777, 0o700);
    }

    // Controller receipt: committed authority consumed by target Resumed start.
    let view = mock.view("migration-1");
    assert_eq!(view["phase"], "resumed");
    assert_eq!(view["owner"]["kind"], "target");
    assert_eq!(view["owner"]["runner_id"], "runner-target-1");
    assert_eq!(view["owner_epoch"], 4);
    assert_eq!(view["manifest_digest"], report.package_digest);
    assert_eq!(view["source_release"]["stop_proof_digest"], report.stop_proof_digest);
    assert_eq!(view["commit"]["credential_id"], report.ready_credential.credential_id);
    assert_eq!(view["commit"]["old_epoch"], 3);
    assert_eq!(view["commit"]["new_epoch"], 4);
    assert_eq!(view["start_intent"]["start_state"], "confirmed");
    assert!(view["start_intent"]["claimed_at_unix_ms"].as_u64().unwrap() > 0);
    assert!(
        view["start_intent"]["confirmed_at_unix_ms"].as_u64().unwrap()
            >= view["start_intent"]["claimed_at_unix_ms"].as_u64().unwrap()
    );
    assert_eq!(view["start_intent"]["intent_id"], view["commit"]["start_intent_id"]);
    assert_eq!(view["start_intent"]["runner_id"], "runner-target-1");
    assert_eq!(view["start_intent"]["execution_epoch"], 4);
    let state = mock.state.lock().unwrap();
    let migration = state.migrations.get("migration-1").unwrap();
    assert!(migration.credential_consumed);
}

#[test]
fn orchestrator_duplicate_click_is_busy_then_completed_rerun_is_idempotent() {
    let temp = TempDir::new("dup");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let config = settings(&fixture, &work_dir, &mock.base_url);
    let orchestrator = Arc::new(make_orchestrator(config.clone()));
    let gate = Gate::new();

    let thread_orchestrator = orchestrator.clone();
    let thread_fixture = fixture.clone();
    let thread_gate = gate.clone();
    let handle = thread::spawn(move || {
        let mut source = MockSource::new(thread_fixture).with_gate(thread_gate);
        run_once(&thread_orchestrator, &mut source)
    });
    gate.wait_started();

    let mut second_source = MockSource::new(fixture.clone());
    let busy = orchestrator
        .run(&mut second_source, &mut |_| {})
        .expect_err("duplicate click must be rejected while first runs");
    assert_eq!(busy.code(), "transfer_busy", "{busy}");
    assert_eq!(second_source.call_counts(), (0, 0, 0, 0, 0));

    gate.release();
    let first_report = handle.join().unwrap().unwrap();
    assert!(first_report.completed);
    let package_count = mock.package_count();

    // Same work dir second start after completion: reuse all artifacts, no new
    // source work and no new upload.
    let mut third_source = MockSource::new(fixture.clone()).with_fail_quiesce("must not quiesce");
    let second_report = run_once(&orchestrator, &mut third_source).unwrap();
    assert_eq!(third_source.call_counts(), (0, 0, 0, 0, 0));
    assert_eq!(second_report.capture_id, first_report.capture_id);
    assert_eq!(second_report.confirmation, first_report.confirmation);
    assert_eq!(second_report.ready_credential, first_report.ready_credential);
    assert_eq!(second_report.fence_marker_digest, first_report.fence_marker_digest);
    assert_eq!(second_report.package_digest, first_report.package_digest);
    assert_eq!(mock.package_count(), package_count);
    assert_eq!(mock.phase("migration-1").as_deref(), Some("resumed"));
    let journal = TransferJournal::load(&TransferJournal::journal_path(&work_dir, "migration-1"))
        .unwrap()
        .unwrap();
    assert_eq!(journal.stage, eb_transfer::orchestrator::JournalStage::Confirmed);
}

#[test]
fn orchestrator_resumes_after_fence_stage_failure_without_requiescing() {
    let temp = TempDir::new("resume-fenced");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let mut wrong = settings(&fixture, &work_dir, &mock.base_url);
    wrong.auth_token = Some("wrong-token".into());
    let failing = make_orchestrator(wrong);
    let mut source = MockSource::new(fixture.clone());
    let error = failing.run(&mut source, &mut |_| {}).unwrap_err();
    assert!(matches!(error, TransferError::Protocol(_)), "{error:?}");

    let journal_path = TransferJournal::journal_path(&work_dir, "migration-1");
    let failed_journal = TransferJournal::load(&journal_path).unwrap().unwrap();
    assert_eq!(failed_journal.stage, eb_transfer::orchestrator::JournalStage::Fenced);
    assert!(failed_journal.last_error.is_some());
    let capture_id = failed_journal.capture_id.clone().unwrap();
    assert!(failed_journal.evidence_path.as_ref().is_some_and(|p| Path::new(p).exists()));
    let fence_store = FenceStore::new(work_dir.join("fence"));
    let marker_before = fence_store.load("migration-1").unwrap();
    assert_eq!(marker_before.capture_id, capture_id);
    let requests_before = mock.request_count();

    let good = make_orchestrator(settings(&fixture, &work_dir, &mock.base_url));
    let mut resume_source = MockSource::new(fixture.clone()).with_fail_quiesce("resume must reuse evidence");
    let report = run_once(&good, &mut resume_source).unwrap();
    assert_eq!(resume_source.call_counts(), (0, 0, 0, 0, 0));
    assert_eq!(report.capture_id, capture_id);
    assert_eq!(report.completed, true);
    let journal = TransferJournal::load(&journal_path).unwrap().unwrap();
    assert_eq!(journal.stage, eb_transfer::orchestrator::JournalStage::Confirmed);
    assert_eq!(journal.last_error, None);
    let marker_after = fence_store.load("migration-1").unwrap();
    assert_eq!(marker_after, marker_before, "fence marker is durable and never rewritten");
    assert_eq!(mock.package_count(), 1);
    assert!(mock.request_count() > requests_before);
}

#[test]
fn orchestrator_resumes_after_source_release_and_commit_failures() {
    for fail_stage in ["release", "commit"] {
        let temp = TempDir::new(&format!("resume-{fail_stage}"));
        let fixture = Fixture::new(&temp.path);
        let mock = MockController::start();
        let work_dir = temp.path.join("work");
        if fail_stage == "release" {
            mock.fail_source_release_once.store(true, Ordering::SeqCst);
        } else {
            mock.fail_commit_once.store(true, Ordering::SeqCst);
        }
        let config = settings(&fixture, &work_dir, &mock.base_url);
        let orchestrator = make_orchestrator(config);
        let mut source = MockSource::new(fixture.clone());
        let error = orchestrator.run(&mut source, &mut |_| {}).unwrap_err();
        assert!(matches!(error, TransferError::Protocol(_)), "{fail_stage}: {error:?}");

        let journal_path = TransferJournal::journal_path(&work_dir, "migration-1");
        let journal = TransferJournal::load(&journal_path).unwrap().unwrap();
        if fail_stage == "release" {
            assert_eq!(journal.stage, eb_transfer::orchestrator::JournalStage::Credentialed);
            assert!(journal.ready_credential.is_some());
            assert_eq!(mock.phase("migration-1").as_deref(), Some("ready"));
        } else {
            assert_eq!(
                journal.stage,
                eb_transfer::orchestrator::JournalStage::SourceReleased
            );
            assert!(journal.ready_credential.is_some());
            assert_eq!(mock.phase("migration-1").as_deref(), Some("source_released"));
        }
        assert!(journal.last_error.is_some());
        let package_count = mock.package_count();

        let mut resume_source = MockSource::new(fixture.clone()).with_fail_quiesce("must resume from journal");
        let report = run_once(&orchestrator, &mut resume_source).unwrap();
        assert_eq!(resume_source.call_counts(), (0, 0, 0, 0, 0));
        assert_eq!(report.completed, true);
        assert_eq!(mock.package_count(), package_count, "no re-upload on resume");
        assert_eq!(mock.phase("migration-1").as_deref(), Some("resumed"));
        let journal = TransferJournal::load(&journal_path).unwrap().unwrap();
        assert_eq!(journal.stage, eb_transfer::orchestrator::JournalStage::Confirmed);
        assert_eq!(journal.last_error, None);
    }
}

#[test]
fn orchestrator_needs_review_fails_closed_without_source_release() {
    let temp = TempDir::new("review");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let config = settings(&fixture, &work_dir, &mock.base_url);
    let orchestrator = make_orchestrator(config);

    let mut turns = fixture.turns();
    if let BlockSnapshot::Exec { exit_code, .. } = &mut turns[1].blocks[1] {
        *exit_code = None;
    }
    let mut source = MockSource::new(fixture.clone()).with_turns(turns);
    let error = orchestrator.run(&mut source, &mut |_| {}).unwrap_err();
    assert!(matches!(error, TransferError::E2(_)), "{error:?}");
    assert_eq!(error.code(), "e2_package_invalid");
    assert_eq!(mock.phase("migration-1").as_deref(), Some("needs_review"));
    assert!(mock
        .view("migration-1")
        .pointer("/source_release")
        .is_some_and(Value::is_null));
    let journal_path = TransferJournal::journal_path(&work_dir, "migration-1");
    let journal = TransferJournal::load(&journal_path).unwrap().unwrap();
    assert_eq!(journal.stage, eb_transfer::orchestrator::JournalStage::Uploaded);
    assert!(journal.last_error.as_deref().unwrap_or("").contains("review"));
    assert!(!TransferJournal::report_path(&work_dir, "migration-1").exists());
    let package_count = mock.package_count();

    let mut source2 = MockSource::new(fixture.clone()).with_fail_quiesce("resume must not quiesce");
    let error = orchestrator.run(&mut source2, &mut |_| {}).unwrap_err();
    assert!(matches!(error, TransferError::E2(_)));
    assert_eq!(source2.call_counts(), (0, 0, 0, 0, 0));
    assert_eq!(mock.package_count(), package_count);
    assert_eq!(mock.phase("migration-1").as_deref(), Some("needs_review"));
}

#[test]
fn orchestrator_resumes_after_quiesce_and_pack_failures() {
    // Quiesce failure leaves a Started journal with no artifacts; retry works.
    let temp = TempDir::new("resume-quiesce");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let config = settings(&fixture, &work_dir, &mock.base_url);
    let orchestrator = make_orchestrator(config);
    let mut failing = MockSource::new(fixture.clone()).with_fail_quiesce("turn still in flight");
    let error = orchestrator.run(&mut failing, &mut |_| {}).unwrap_err();
    assert!(matches!(error, TransferError::Evidence(_)), "{error:?}");
    let journal_path = TransferJournal::journal_path(&work_dir, "migration-1");
    let journal = TransferJournal::load(&journal_path).unwrap().unwrap();
    assert_eq!(journal.stage, eb_transfer::orchestrator::JournalStage::Started);
    assert!(journal.last_error.is_some());
    assert!(!work_dir.join("migration-1.quiescence.json").exists());
    assert!(!FenceStore::new(work_dir.join("fence"))
        .marker_path("migration-1")
        .unwrap()
        .exists());

    let mut good = MockSource::new(fixture.clone());
    let report = run_once(&orchestrator, &mut good).unwrap();
    assert_eq!(report.completed, true);
    assert_eq!(good.call_counts(), (1, 1, 1, 1, 1));
    assert_eq!(mock.phase("migration-1").as_deref(), Some("resumed"));

    // Pack failure after quiesce reuses evidence and only retries transcript/pack.
    let temp = TempDir::new("resume-pack");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let config = settings(&fixture, &work_dir, &mock.base_url);
    let orchestrator = make_orchestrator(config);
    let mut empty_source = MockSource::new(fixture.clone()).with_turns(Vec::new());
    let error = orchestrator.run(&mut empty_source, &mut |_| {}).unwrap_err();
    assert!(matches!(error, TransferError::Events(_)), "{error:?}");
    let journal_path = TransferJournal::journal_path(&work_dir, "migration-1");
    let journal = TransferJournal::load(&journal_path).unwrap().unwrap();
    assert_eq!(journal.stage, eb_transfer::orchestrator::JournalStage::Quiesced);
    assert!(journal.evidence_path.is_some());

    let mut good_source = MockSource::new(fixture.clone());
    let report = run_once(&orchestrator, &mut good_source).unwrap();
    assert_eq!(report.completed, true);
    assert_eq!(good_source.call_counts(), (0, 1, 1, 1, 1));
    assert!(mock.phase("migration-1").as_deref() == Some("resumed"));
}

#[test]
fn orchestrator_tamper_probes_fail_closed_before_controller_mutation() {
    let temp = TempDir::new("tamper");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    // Produce a fenced journal via an unauthorized controller call.
    let mut wrong = settings(&fixture, &work_dir, &mock.base_url);
    wrong.auth_token = Some("wrong-token".into());
    let failing = make_orchestrator(wrong);
    let mut source = MockSource::new(fixture.clone());
    assert!(failing.run(&mut source, &mut |_| {}).is_err());
    let requests_before = mock.request_count();
    let journal_path = TransferJournal::journal_path(&work_dir, "migration-1");
    let journal_bytes = std::fs::read(&journal_path).unwrap();
    let journal: TransferJournal = serde_json::from_slice(&journal_bytes).unwrap();
    let evidence_path = journal.evidence_path.clone().unwrap();
    let evidence_bytes = std::fs::read(&evidence_path).unwrap();
    let archive_path = journal.archive_path.clone().unwrap();
    let archive_bytes = std::fs::read(&archive_path).unwrap();
    let e2_path = journal.e2_package_path.clone().unwrap();
    let e2_bytes = std::fs::read(&e2_path).unwrap();
    let fence_path = journal.fence_path.clone().unwrap();
    let fence_bytes = std::fs::read(&fence_path).unwrap();

    let good = make_orchestrator(settings(&fixture, &work_dir, &mock.base_url));
    let probe = |orchestrator: &TransferOrchestrator| {
        let mut source = MockSource::new(fixture.clone()).with_fail_quiesce("must not quiesce");
        orchestrator.run(&mut source, &mut |_| {})
    };

    // 1. Evidence tamper changes stop-proof digest.
    let mut value: Value = serde_json::from_slice(&evidence_bytes).unwrap();
    value["captured_at_unix_ms"] = json!(42);
    std::fs::write(&evidence_path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(matches!(probe(&good), Err(TransferError::Evidence(_))));
    std::fs::write(&evidence_path, &evidence_bytes).unwrap();

    // 2. Archive byte tamper.
    let mut tampered_archive = archive_bytes.clone();
    let last = tampered_archive.len() - 1;
    tampered_archive[last] ^= 0xff;
    std::fs::write(&archive_path, &tampered_archive).unwrap();
    assert!(matches!(probe(&good), Err(TransferError::Package(_))));
    std::fs::write(&archive_path, &archive_bytes).unwrap();

    // 3. E2 package byte tamper.
    let mut tampered_e2 = e2_bytes.clone();
    let last = tampered_e2.len() - 1;
    tampered_e2[last] ^= 0xff;
    std::fs::write(&e2_path, &tampered_e2).unwrap();
    assert!(matches!(probe(&good), Err(TransferError::Package(_))));
    std::fs::write(&e2_path, &e2_bytes).unwrap();

    // 4. Fence marker tamper.
    let mut value: Value = serde_json::from_slice(&fence_bytes).unwrap();
    value["stop_proof_digest"] = json!(sha256_bytes(b"other-proof"));
    std::fs::write(&fence_path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(matches!(probe(&good), Err(TransferError::Fence(_))));
    std::fs::write(&fence_path, &fence_bytes).unwrap();

    // 5. Source root replaced by a new directory object.
    let moved = temp.path.join("workspace-moved");
    std::fs::rename(&fixture.workspace_root, &moved).unwrap();
    std::fs::create_dir(&fixture.workspace_root).unwrap();
    assert!(
        matches!(probe(&good), Err(TransferError::Evidence(_) | TransferError::Fence(_))),
        "replaced source root must fail closed"
    );
    std::fs::remove_dir(&fixture.workspace_root).unwrap();
    std::fs::rename(&moved, &fixture.workspace_root).unwrap();

    // 6. Journal capture_id tamper.
    let mut value: Value = serde_json::from_slice(&journal_bytes).unwrap();
    value["capture_id"] = json!("cap_ffffffffffffffffffffffffffffffff");
    std::fs::write(&journal_path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(matches!(probe(&good), Err(TransferError::Package(_))));
    std::fs::write(&journal_path, &journal_bytes).unwrap();

    // 7. Journal unknown field tamper.
    let mut value: Value = serde_json::from_slice(&journal_bytes).unwrap();
    value["extra"] = json!(1);
    std::fs::write(&journal_path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(matches!(probe(&good), Err(TransferError::InvalidInput(_))));
    std::fs::write(&journal_path, &journal_bytes).unwrap();

    // 8. Persistent loaders refuse symlinked paths (final component and
    // parent directory) instead of following check-then-read windows.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let evidence_copy = temp.path.join("evidence-copy.json");
        std::fs::write(&evidence_copy, &evidence_bytes).unwrap();
        std::fs::remove_file(&evidence_path).unwrap();
        symlink(&evidence_copy, &evidence_path).unwrap();
        assert!(matches!(probe(&good), Err(TransferError::Evidence(_))));
        std::fs::remove_file(&evidence_path).unwrap();
        std::fs::write(&evidence_path, &evidence_bytes).unwrap();

        let archive_copy = temp.path.join("archive-copy.ebhoff");
        std::fs::write(&archive_copy, &archive_bytes).unwrap();
        std::fs::remove_file(&archive_path).unwrap();
        symlink(&archive_copy, &archive_path).unwrap();
        assert!(matches!(probe(&good), Err(TransferError::Package(_))));
        std::fs::remove_file(&archive_path).unwrap();
        std::fs::write(&archive_path, &archive_bytes).unwrap();

        let e2_copy = temp.path.join("e2-copy.json");
        std::fs::write(&e2_copy, &e2_bytes).unwrap();
        std::fs::remove_file(&e2_path).unwrap();
        symlink(&e2_copy, &e2_path).unwrap();
        assert!(matches!(probe(&good), Err(TransferError::Package(_))));
        std::fs::remove_file(&e2_path).unwrap();
        std::fs::write(&e2_path, &e2_bytes).unwrap();

        let journal_copy = temp.path.join("journal-copy.json");
        std::fs::write(&journal_copy, &journal_bytes).unwrap();
        std::fs::remove_file(&journal_path).unwrap();
        symlink(&journal_copy, &journal_path).unwrap();
        assert!(matches!(probe(&good), Err(TransferError::InvalidInput(_))));
        std::fs::remove_file(&journal_path).unwrap();
        std::fs::write(&journal_path, &journal_bytes).unwrap();

        let state_bytes = std::fs::read(&fixture.state_path).unwrap();
        let state_copy = temp.path.join("state-copy.json");
        std::fs::write(&state_copy, &state_bytes).unwrap();
        std::fs::remove_file(&fixture.state_path).unwrap();
        symlink(&state_copy, &fixture.state_path).unwrap();
        assert!(matches!(probe(&good), Err(TransferError::Evidence(_))));
        std::fs::remove_file(&fixture.state_path).unwrap();
        std::fs::write(&fixture.state_path, &state_bytes).unwrap();

        let fence_dir = Path::new(&fence_path).parent().unwrap().to_path_buf();
        let fence_real = temp.path.join("fence-real");
        std::fs::rename(&fence_dir, &fence_real).unwrap();
        symlink(&fence_real, &fence_dir).unwrap();
        assert!(matches!(probe(&good), Err(TransferError::Fence(_))));
        std::fs::remove_file(&fence_dir).unwrap();
        std::fs::rename(&fence_real, &fence_dir).unwrap();
    }

    // None of the rejected probes reached or mutated the controller.
    assert_eq!(mock.request_count(), requests_before);
    assert!(mock.state.lock().unwrap().migrations.is_empty());

    // Restored artifacts resume normally.
    let mut resume_source = MockSource::new(fixture.clone()).with_fail_quiesce("resume");
    let report = run_once(&good, &mut resume_source).unwrap();
    assert_eq!(report.completed, true);
    assert_eq!(mock.phase("migration-1").as_deref(), Some("resumed"));
}

#[test]
fn orchestrator_settings_and_journal_identity_are_strict() {
    let temp = TempDir::new("settings");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");

    let mut inside = settings(&fixture, &work_dir, &mock.base_url);
    inside.work_dir = fixture.workspace_root.join("work-inside").to_string_lossy().into_owned();
    let error = TransferOrchestrator::new(inside).err().expect("work_dir inside workspace rejected");
    assert!(matches!(error, TransferError::InvalidInput(_)), "{error:?}");

    let mut zero_epoch = settings(&fixture, &work_dir, &mock.base_url);
    zero_epoch.source_epoch = 0;
    assert!(TransferOrchestrator::new(zero_epoch).is_err());

    let mut bad_image = settings(&fixture, &work_dir, &mock.base_url);
    bad_image.image_digest = "sha256:not".into();
    assert!(TransferOrchestrator::new(bad_image).is_err());

    let mut bad_url = settings(&fixture, &work_dir, &mock.base_url);
    bad_url.controller_url = "https://127.0.0.1:9".into();
    assert!(TransferOrchestrator::new(bad_url).is_err());

    let mut missing_workspace = settings(&fixture, &work_dir, &mock.base_url);
    missing_workspace.workspace_root = temp.path.join("missing-ws").to_string_lossy().into_owned();
    assert!(TransferOrchestrator::new(missing_workspace).is_err());

    let config = settings(&fixture, &work_dir, &mock.base_url);
    let orchestrator = make_orchestrator(config.clone());
    let mut source = MockSource::new(fixture.clone());
    run_once(&orchestrator, &mut source).unwrap();

    let mut other_task = config.clone();
    other_task.task_id = "task-2".into();
    let other = make_orchestrator(other_task);
    let mut source = MockSource::new(fixture.clone());
    let error = other.run(&mut source, &mut |_| {}).unwrap_err();
    assert!(matches!(error, TransferError::InvalidInput(_)), "{error:?}");
    assert_eq!(source.call_counts(), (0, 0, 0, 0, 0));

    // Wrong target runner with same journal identity is rejected at confirmation.
    let mut other_target = config;
    other_target.target_runner_id = "runner-target-other".into();
    let other = make_orchestrator(other_target);
    let mut source = MockSource::new(fixture.clone());
    let error = other.run(&mut source, &mut |_| {}).unwrap_err();
    assert!(matches!(error, TransferError::Protocol(_)), "{error:?}");
}

#[test]
fn orchestrator_concurrent_second_process_lock_is_busy() {
    // The file lock is exercised by holding it directly through flock, proving
    // cross-process duplicate clicks are rejected independent of the in-process set.
    let temp = TempDir::new("flock");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let config = settings(&fixture, &work_dir, &mock.base_url);
    let orchestrator = make_orchestrator(config);
    std::fs::create_dir_all(&work_dir).unwrap();
    let lock_path = work_dir.join("migration-1.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    {
        use std::os::unix::io::AsRawFd;
        assert_eq!(unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    }
    let mut source = MockSource::new(fixture.clone());
    let error = orchestrator.run(&mut source, &mut |_| {}).unwrap_err();
    assert_eq!(error.code(), "transfer_busy");
    assert_eq!(source.call_counts(), (0, 0, 0, 0, 0));
    {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
        }
    }
    drop(lock_file);
    let mut source = MockSource::new(fixture.clone());
    let report = run_once(&orchestrator, &mut source).unwrap();
    assert!(report.completed);
}

#[test]
fn orchestrator_blocks_untrusted_source_evidence_identity_mismatch() {
    let temp = TempDir::new("evidence-id");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let config = settings(&fixture, &work_dir, &mock.base_url);
    let orchestrator = make_orchestrator(config);

    // The source returns evidence labelled with a different task id.
    struct MislabelSource {
        inner: MockSource,
    }
    impl eb_transfer::QuiesceSource for MislabelSource {
        fn begin_held_freeze(
            &mut self,
            workspace_root: &Path,
        ) -> eb_transfer::Result<eb_transfer::FreezeWindowEvidence> {
            self.inner.begin_held_freeze(workspace_root)
        }
        fn quiesce(&mut self, workspace_root: &Path) -> eb_transfer::Result<QuiescenceEvidence> {
            let mut evidence = self.inner.quiesce(workspace_root)?;
            evidence.task_id = "other-task".into();
            Ok(evidence)
        }
        fn verify_held_freeze(
            &mut self,
            workspace_root: &Path,
            evidence: &QuiescenceEvidence,
        ) -> eb_transfer::Result<()> {
            self.inner.verify_held_freeze(workspace_root, evidence)
        }
        fn end_held_freeze(&mut self, workspace_root: &Path) {
            self.inner.end_held_freeze(workspace_root)
        }
        fn transcript(&self) -> eb_transfer::Result<Vec<TranscriptTurn>> {
            self.inner.transcript()
        }
        fn provider_state(
            &self,
            event_cursor: u64,
        ) -> eb_transfer::Result<(ProviderStateMeta, Vec<u8>)> {
            self.inner.provider_state(event_cursor)
        }
        fn task_state(&self) -> eb_transfer::Result<eb_handoff::TaskState> {
            self.inner.task_state()
        }
        fn policy(&self) -> eb_transfer::Result<eb_handoff::TaskPolicy> {
            self.inner.policy()
        }
    }
    let mut source = MislabelSource {
        inner: MockSource::new(fixture.clone()),
    };
    let error = orchestrator.run(&mut source, &mut |_| {}).unwrap_err();
    assert!(matches!(error, TransferError::Evidence(_)), "{error:?}");
    let journal = TransferJournal::load(&TransferJournal::journal_path(&work_dir, "migration-1"))
        .unwrap()
        .unwrap();
    assert_eq!(journal.stage, eb_transfer::orchestrator::JournalStage::Started);
    assert!(!work_dir.join("migration-1.quiescence.json").exists());
    assert!(mock.state.lock().unwrap().migrations.is_empty());
}


struct VerifyMutationSource {
    inner: MockSource,
    hook_on_verify: usize,
    hook: Option<Box<dyn FnOnce()>>,
    verify_calls: usize,
}

impl eb_transfer::QuiesceSource for VerifyMutationSource {
    fn begin_held_freeze(
        &mut self,
        workspace_root: &Path,
    ) -> eb_transfer::Result<eb_transfer::FreezeWindowEvidence> {
        self.inner.begin_held_freeze(workspace_root)
    }

    fn quiesce(&mut self, workspace_root: &Path) -> eb_transfer::Result<QuiescenceEvidence> {
        self.inner.quiesce(workspace_root)
    }

    fn verify_held_freeze(
        &mut self,
        workspace_root: &Path,
        evidence: &QuiescenceEvidence,
    ) -> eb_transfer::Result<()> {
        self.verify_calls += 1;
        if self.verify_calls == self.hook_on_verify {
            if let Some(hook) = self.hook.take() {
                hook();
            }
        }
        self.inner.verify_held_freeze(workspace_root, evidence)
    }

    fn end_held_freeze(&mut self, workspace_root: &Path) {
        self.inner.end_held_freeze(workspace_root)
    }

    fn transcript(&self) -> eb_transfer::Result<Vec<TranscriptTurn>> {
        self.inner.transcript()
    }

    fn provider_state(
        &self,
        event_cursor: u64,
    ) -> eb_transfer::Result<(ProviderStateMeta, Vec<u8>)> {
        self.inner.provider_state(event_cursor)
    }

    fn task_state(&self) -> eb_transfer::Result<eb_handoff::TaskState> {
        self.inner.task_state()
    }

    fn policy(&self) -> eb_transfer::Result<eb_handoff::TaskPolicy> {
        self.inner.policy()
    }
}

#[test]
fn orchestrator_target_registration_preflight_failure_leaves_authority_unmoved() {
    let temp = TempDir::new("preflight");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let mut wrong = settings(&fixture, &work_dir, &mock.base_url);
    wrong.target_pairing_token = Some("wrong-pairing-token".into());
    let orchestrator = make_orchestrator(wrong);
    let mut source = MockSource::new(fixture.clone());
    let error = orchestrator.run(&mut source, &mut |_| {}).unwrap_err();
    assert!(matches!(error, TransferError::Protocol(_)), "{error:?}");
    assert!(error.to_string().contains("register target runner"), "{error}");

    let view = mock.view("migration-1");
    assert_eq!(view["phase"], "ready");
    assert_eq!(view["owner_epoch"], 3);
    assert!(view["source_release"].is_null());
    assert!(view["commit"].is_null());
    assert!(view["start_intent"].is_null());
    {
        let state = mock.state.lock().unwrap();
        assert!(state.audits.is_empty(), "{:?}", state.audits);
        assert!(state.events.is_empty(), "{:?}", state.events);
    }
    assert_eq!(source.verify_calls(), 0);
    assert_eq!(source.freeze_events(), vec!["begin", "end"]);
    let journal_path = TransferJournal::journal_path(&work_dir, "migration-1");
    let journal = TransferJournal::load(&journal_path).unwrap().unwrap();
    assert_eq!(
        journal.stage,
        eb_transfer::orchestrator::JournalStage::Credentialed
    );
    assert!(journal.last_error.as_deref().unwrap_or("").contains("register target runner"));
    assert!(!TransferJournal::report_path(&work_dir, "migration-1").exists());

    let good = make_orchestrator(settings(&fixture, &work_dir, &mock.base_url));
    let mut retry = MockSource::new(fixture.clone()).with_fail_quiesce("must reuse freeze");
    let report = run_once(&good, &mut retry).unwrap();
    assert!(report.completed);
    assert_eq!(report.confirmation.phase, "resumed");
    assert_eq!(report.confirmation.start_state, "confirmed");
    assert_eq!(retry.call_counts(), (0, 0, 0, 0, 0));
    assert_eq!(mock.phase("migration-1").as_deref(), Some("resumed"));
}

#[test]
fn orchestrator_precommit_rechecks_held_freeze_workspace_and_state() {
    for (label, hook_on_verify, target) in [
        ("workspace-before-release", 1, "workspace"),
        ("workspace-after-release", 2, "workspace"),
        ("state-after-release", 2, "state"),
    ] {
        let temp = TempDir::new(&format!("freeze-{label}"));
        let fixture = Fixture::new(&temp.path);
        let mock = MockController::start();
        let work_dir = temp.path.join("work");
        let config = settings(&fixture, &work_dir, &mock.base_url);
        let orchestrator = make_orchestrator(config);
        let mutation_path = if target == "workspace" {
            fixture.workspace_root.join("late-write.txt")
        } else {
            fixture.state_path.clone()
        };
        let hook_path = mutation_path.clone();
        let mut source = VerifyMutationSource {
            inner: MockSource::new(fixture.clone()),
            hook_on_verify,
            hook: Some(Box::new(move || {
                std::fs::write(&hook_path, b"mutated while held freeze was active").unwrap();
            })),
            verify_calls: 0,
        };
        let error = orchestrator.run(&mut source, &mut |_| {}).unwrap_err();
        assert!(
            matches!(error, TransferError::Evidence(_)),
            "{label}: expected Evidence, got {error:?}"
        );
        let view = mock.view("migration-1");
        assert_eq!(view["owner_epoch"], 3, "{label}");
        assert!(view["commit"].is_null(), "{label}");
        assert!(view["start_intent"].is_null(), "{label}");
        if hook_on_verify == 1 {
            assert_eq!(view["phase"], "ready", "{label}");
            assert!(view["source_release"].is_null(), "{label}");
        } else {
            assert_eq!(view["phase"], "source_released", "{label}");
            assert!(!view["source_release"].is_null(), "{label}");
        }
        let events = source.inner.freeze_events();
        assert_eq!(events.first(), Some(&"begin"), "{label}: {events:?}");
        assert_eq!(events.last(), Some(&"end"), "{label}: {events:?}");
        assert_eq!(
            events.iter().filter(|event| **event == "verify").count(),
            hook_on_verify,
            "{label}: {events:?}"
        );
        let journal_path = TransferJournal::journal_path(&work_dir, "migration-1");
        let journal = TransferJournal::load(&journal_path).unwrap().unwrap();
        assert!(journal.last_error.is_some(), "{label}");
        assert_ne!(
            journal.stage,
            eb_transfer::orchestrator::JournalStage::Confirmed,
            "{label}"
        );
        assert!(!TransferJournal::report_path(&work_dir, "migration-1").exists(), "{label}");

        if target == "workspace" {
            std::fs::remove_file(&mutation_path).unwrap();
        } else {
            std::fs::write(&fixture.state_path, &fixture.state_bytes).unwrap();
        }
        let mut retry = MockSource::new(fixture.clone()).with_fail_quiesce("must reuse freeze");
        let report = run_once(&orchestrator, &mut retry).unwrap();
        assert!(report.completed, "{label}");
        assert_eq!(report.confirmation.phase, "resumed", "{label}");
        assert_eq!(report.confirmation.start_state, "confirmed", "{label}");
        assert_eq!(retry.call_counts(), (0, 0, 0, 0, 0), "{label}");
        assert_eq!(mock.phase("migration-1").as_deref(), Some("resumed"), "{label}");
    }
}

#[test]
fn orchestrator_precommit_recheck_detects_external_writable_handle() {
    let temp = TempDir::new("freeze-writer");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let config = settings(&fixture, &work_dir, &mock.base_url);
    let orchestrator = make_orchestrator(config);
    let handle_slot: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
    let slot = handle_slot.clone();
    let target = fixture.workspace_root.join("README.md");
    let mut source = VerifyMutationSource {
        inner: MockSource::new(fixture.clone()),
        hook_on_verify: 2,
        hook: Some(Box::new(move || {
            let handle = std::fs::OpenOptions::new()
                .write(true)
                .open(&target)
                .unwrap();
            *slot.lock().unwrap() = Some(handle);
        })),
        verify_calls: 0,
    };
    let error = orchestrator.run(&mut source, &mut |_| {}).unwrap_err();
    assert!(matches!(error, TransferError::Evidence(_)), "{error:?}");
    assert!(
        error.to_string().contains("external writer"),
        "probe must detect the held writable handle: {error}"
    );
    assert_eq!(mock.view("migration-1")["phase"], "source_released");
    assert!(mock.view("migration-1")["commit"].is_null());
    assert_eq!(mock.view("migration-1")["owner_epoch"], 3);
    assert_eq!(
        source.inner.freeze_events(),
        vec!["begin", "verify", "verify", "end"]
    );
    let _ = handle_slot.lock().unwrap().take();

    let mut retry = MockSource::new(fixture.clone()).with_fail_quiesce("must reuse freeze");
    let report = run_once(&orchestrator, &mut retry).unwrap();
    assert!(report.completed);
    assert_eq!(report.confirmation.phase, "resumed");
    assert_eq!(report.confirmation.start_state, "confirmed");
    assert_eq!(retry.call_counts(), (0, 0, 0, 0, 0));
    assert_eq!(mock.phase("migration-1").as_deref(), Some("resumed"));
}

#[test]
fn orchestrator_confirmed_journal_requires_resumed_target_evidence() {
    let temp = TempDir::new("journal-confirm");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let work_dir = temp.path.join("work");
    let config = settings(&fixture, &work_dir, &mock.base_url);
    let orchestrator = make_orchestrator(config);
    let mut source = MockSource::new(fixture.clone());
    let report = run_once(&orchestrator, &mut source).unwrap();
    assert!(report.completed);
    let path = TransferJournal::journal_path(&work_dir, "migration-1");
    let original = std::fs::read(&path).unwrap();
    let loaded = TransferJournal::load(&path).unwrap().unwrap();
    assert_eq!(
        loaded.stage,
        eb_transfer::orchestrator::JournalStage::Confirmed
    );
    let reject = |label: &str, mutate: &dyn Fn(&mut Value)| {
        let mut value: Value = serde_json::from_slice(&original).unwrap();
        mutate(&mut value);
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let result = TransferJournal::load(&path);
        assert!(
            matches!(result, Err(TransferError::InvalidInput(_))),
            "{label}: expected rejection, got {result:?}"
        );
    };
    reject("phase", &|value| value["confirmation"]["phase"] = json!("committed"));
    reject("start_state", &|value| {
        value["confirmation"]["start_state"] = json!("issued")
    });
    reject("claimed_zero", &|value| {
        value["confirmation"]["start_claimed_at_unix_ms"] = json!(0)
    });
    reject("confirmed_before_claimed", &|value| {
        value["confirmation"]["start_claimed_at_unix_ms"] = json!(100);
        value["confirmation"]["start_confirmed_at_unix_ms"] = json!(99);
    });
    reject("migration_id", &|value| {
        value["confirmation"]["migration_id"] = json!("migration-other")
    });
    reject("manifest_digest", &|value| {
        value["confirmation"]["manifest_digest"] =
            json!("sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
    });
    reject("missing_confirmation", &|value| {
        value["confirmation"] = Value::Null
    });
    std::fs::write(&path, &original).unwrap();
    let restored = TransferJournal::load(&path).unwrap().unwrap();
    assert_eq!(restored.stage, eb_transfer::orchestrator::JournalStage::Confirmed);
}

#[test]
fn client_get_migration_retries_single_dropped_connection() {
    let temp = TempDir::new("get-retry");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let config = settings(&fixture, &temp.path.join("work"), &mock.base_url);
    let identity = config.identity().unwrap();
    let client = ControllerClient::new(config.controller_config()).unwrap();
    client.ensure_migration(&identity).unwrap();

    mock.drop_get_replies.store(1, Ordering::SeqCst);
    let before = mock.request_count();
    let view = client.get_migration("migration-1").unwrap();
    assert_eq!(view["phase"], "preparing");
    assert_eq!(mock.drop_get_replies.load(Ordering::SeqCst), 0);
    assert_eq!(mock.request_count() - before, 2);

    mock.drop_get_replies.store(2, Ordering::SeqCst);
    let before = mock.request_count();
    let error = client.get_migration("migration-1").unwrap_err();
    assert!(matches!(error, TransferError::Protocol(_)), "{error:?}");
    assert!(error.to_string().contains("get migration"), "{error}");
    assert_eq!(mock.drop_get_replies.load(Ordering::SeqCst), 0);
    assert_eq!(mock.request_count() - before, 2);

    let temp = TempDir::new("get-retry-e2e");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    mock.drop_get_replies.store(1, Ordering::SeqCst);
    let work_dir = temp.path.join("work");
    let orchestrator = make_orchestrator(settings(&fixture, &work_dir, &mock.base_url));
    let mut source = MockSource::new(fixture.clone());
    let report = run_once(&orchestrator, &mut source).unwrap();
    assert!(report.completed);
    assert_eq!(report.confirmation.phase, "resumed");
    assert_eq!(mock.drop_get_replies.load(Ordering::SeqCst), 0);
}

#[test]
fn mock_controller_serves_concurrent_clients_despite_stalled_connections() {
    let temp = TempDir::new("mock-concurrency");
    let fixture = Fixture::new(&temp.path);
    let mock = MockController::start();
    let config = settings(&fixture, &temp.path.join("work"), &mock.base_url);
    let identity = config.identity().unwrap();
    let client = ControllerClient::new(config.controller_config()).unwrap();
    client.ensure_migration(&identity).unwrap();

    let address = mock.base_url.strip_prefix("http://").unwrap().to_string();
    let mut stalled_header = TcpStream::connect(&address).unwrap();
    stalled_header
        .write_all(b"GET /v1/capabilities HTTP/1.1\r\nHost: mock\r\n")
        .unwrap();
    stalled_header.flush().unwrap();
    let mut stalled_body = TcpStream::connect(&address).unwrap();
    stalled_body
        .write_all(
            b"POST /v1/migrations HTTP/1.1\r\nHost: mock\r\nAuthorization: Bearer test-token\r\nContent-Length: 1000\r\n\r\n{\"partial\":",
        )
        .unwrap();
    stalled_body.flush().unwrap();
    thread::sleep(Duration::from_millis(150));

    let workers = 6;
    let barrier = Arc::new(Barrier::new(workers));
    let start = Instant::now();
    let base_url = mock.base_url.clone();
    let auth_token = mock.auth_token.clone();
    let pairing_token = mock.pairing_token.clone();
    let handles: Vec<_> = (0..workers)
        .map(|worker| {
            let base_url = base_url.clone();
            let auth_token = auth_token.clone();
            let pairing_token = pairing_token.clone();
            let barrier = barrier.clone();
            thread::spawn(move || -> Result<(), String> {
                let client = ControllerClient::new(
                    ControllerConfig::new(base_url, Some(auth_token))
                        .with_target_pairing_token(pairing_token)
                        .with_timeout_ms(1500),
                )
                .map_err(|error| error.to_string())?;
                barrier.wait();
                for round in 0..3 {
                    client
                        .capabilities()
                        .map_err(|error| format!("worker {worker} capabilities {round}: {error}"))?;
                    let view = client
                        .get_migration("migration-1")
                        .map_err(|error| format!("worker {worker} get {round}: {error}"))?;
                    if view["phase"] != "preparing" {
                        return Err(format!("worker {worker} unexpected view {view}"));
                    }
                }
                Ok(())
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap().unwrap();
    }
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "concurrent requests stalled behind partial connections: {:?}",
        start.elapsed()
    );

    let _ = stalled_header.shutdown(std::net::Shutdown::Both);
    let _ = stalled_body.shutdown(std::net::Shutdown::Both);
    drop(stalled_header);
    drop(stalled_body);
    assert!(client.capabilities().is_ok());
    drop(mock);
}
