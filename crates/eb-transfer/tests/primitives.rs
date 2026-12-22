mod common;

use common::{Fixture, TempDir};
use eb_handoff::{
    verify_package, ArtifactEntry, ProviderStateMeta, SecretRef, ValidationLimits,
};
use eb_transfer::{
    assert_no_manual_steps, pack_task, probe_external_writers, task_events_segment,
    BlockSnapshot, E2HandoffPackage, ExternalWriter, ExternalWriterProbeEvidence,
    FenceMarker, FenceStore, FlowPlan, FlowStep, GateError, PackRequest, ProcessStopEvidence,
    QuiescenceEvidence, ReadOnlySourceHandle, TranscriptTurn, TransferError, TransferStage,
    TurnRole, AUTO_STAGES, FENCE_SCHEMA_VERSION, FENCE_STATE,
};
use std::io::Write;
use std::path::Path;

fn base_request(fixture: &Fixture, root: &Path) -> PackRequest {
    let turns = fixture.turns();
    let events = task_events_segment(&turns).unwrap();
    PackRequest {
        task_id: fixture.task_id.clone(),
        execution_id: fixture.execution_id.clone(),
        migration_id: fixture.migration_id.clone(),
        source_platform: "macos-aarch64".into(),
        image_digest: common::IMAGE_DIGEST.into(),
        agent_id: "eb-plugin-acp-agent".into(),
        agent_version: "0.7.42".into(),
        workspace_root: fixture.workspace_root.clone(),
        turns,
        provider_state_meta: ProviderStateMeta {
            schema_version: 1,
            provider_event_cursor: events.coverage.to,
            provider_revision: 3,
        },
        provider_checkpoint: b"provider checkpoint bytes".to_vec(),
        task_state: fixture.task_state(),
        policy: fixture.policy(),
        secret_refs: None,
        artifacts: None,
        policy_version: 1,
        dest_dir: root.join("package"),
        limits: ValidationLimits::default(),
        capture_id: None,
    }
}

#[test]
fn wire_ids_and_digests() {
    assert!(eb_transfer::is_valid_wire_id("task-1"), "simple wire id");
    assert!(eb_transfer::is_valid_wire_id("a.b:c_d-E9"), "allowed punctuation");
    assert!(!eb_transfer::is_valid_wire_id(""), "empty rejected");
    assert!(!eb_transfer::is_valid_wire_id("has space"), "space rejected");
    assert!(!eb_transfer::is_valid_wire_id("slash/oops"), "slash rejected");
    assert!(!eb_transfer::is_valid_wire_id(&"x".repeat(129)), "too long rejected");
    assert!(eb_transfer::is_valid_wire_id(&"x".repeat(128)), "max length accepted");

    let digest = eb_transfer::sha256_bytes(b"hello");
    assert!(eb_transfer::is_valid_sha256(&digest), "computed digest valid");
    assert!(
        !eb_transfer::is_valid_sha256("sha256:0000000000000000000000000000000000000000000000000000000000000000"),
        "all-zero digest rejected"
    );
    assert!(
        !eb_transfer::is_valid_sha256("sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
        "uppercase hex rejected"
    );
    assert!(!eb_transfer::is_valid_sha256("hello"), "non-sha rejected");
    assert!(eb_transfer::random_hex(8).unwrap().len() == 16, "hex length");
}

#[test]
fn transcript_events_are_real_and_refuse_fabrication() {
    let fixture = Fixture::new(&TempDir::new("events").path);
    let turns = fixture.turns();
    let segment = task_events_segment(&turns).unwrap();
    assert!(segment.schema_version == 1, "schema version");
    assert!(!segment.explicit_empty, "explicit_empty must be false");
    assert!(segment.coverage.from == 0 && segment.coverage.to == 3, "coverage");
    assert!(segment.events.len() == 3, "three events from user/agent text/exec");
    let kinds: Vec<&str> = segment.events.iter().map(|event| event.kind.as_str()).collect();
    assert!(kinds == ["user_message", "agent_message", "tool_call"], "event kinds");
    let tool = &segment.events[2];
    assert!(tool.seq == 2, "contiguous seq");
    assert!(tool.tool_call_id.as_deref() == Some("exec-2"), "derived tool id");
    assert!(tool.tool_class.as_deref() == Some("terminal"), "tool class");
    assert!(tool.exit_status.as_deref() == Some("0"), "exit status");
    assert!(tool.effect_confirmed == Some(true), "known exit confirms effect");
    assert!(tool.retry_allowed == Some(false), "tool calls never auto-replayed");

    let empty: Vec<TranscriptTurn> = Vec::new();
    let error = task_events_segment(&empty).unwrap_err();
    assert!(matches!(error, TransferError::Events(_)), "empty transcript refused");
    assert!(error.code() == "events_invalid", "stable code");

    let mut empty_agent = vec![TranscriptTurn {
        role: TurnRole::Agent,
        text: "   ".into(),
        blocks: vec![BlockSnapshot::Text { text: "  ".into() }],
    }];
    assert!(task_events_segment(&empty_agent).is_err(), "whitespace-only refused");
    empty_agent[0].blocks.clear();
    assert!(task_events_segment(&empty_agent).is_err(), "empty agent turn refused");

    let unknown_exit = vec![TranscriptTurn {
        role: TurnRole::Agent,
        text: String::new(),
        blocks: vec![BlockSnapshot::Exec {
            command: "cmd".into(),
            output: String::new(),
            exit_code: None,
        }],
    }];
    let events = task_events_segment(&unknown_exit).unwrap();
    assert!(events.events[0].effect_confirmed == Some(false), "unknown exit unconfirmed");
    assert!(events.events[0].exit_status.as_deref() == Some("unknown"), "unknown wire status");

    let missing_exec = vec![TranscriptTurn {
        role: TurnRole::Agent,
        text: String::new(),
        blocks: vec![BlockSnapshot::Exec {
            command: " ".into(),
            output: String::new(),
            exit_code: None,
        }],
    }];
    assert!(task_events_segment(&missing_exec).is_err(), "empty exec refused");

    let rich = vec![TranscriptTurn {
        role: TurnRole::Agent,
        text: "fallback".into(),
        blocks: vec![
            BlockSnapshot::Group {
                title: "g".into(),
                blocks: vec![
                    BlockSnapshot::Thought { text: "think".into() },
                    BlockSnapshot::Tool {
                        status: "ok".into(),
                        primary: "read".into(),
                        detail: "file".into(),
                    },
                    BlockSnapshot::Diff { path: "src/lib.rs".into() },
                ],
            },
            BlockSnapshot::Plan { items: vec!["a".into()] },
            BlockSnapshot::Table { rows: 2 },
            BlockSnapshot::Other { label: "x".into() },
        ],
    }];
    let rich_events = task_events_segment(&rich).unwrap();
    let rich_kinds: Vec<&str> = rich_events.events.iter().map(|event| event.kind.as_str()).collect();
    assert!(
        rich_kinds == [
            "agent_thought",
            "tool_status",
            "file_diff",
            "agent_plan",
            "agent_table",
            "agent_block"
        ],
        "nested block events: {rich_kinds:?}"
    );
}

#[test]
fn gate_accepts_canonical_flow_and_fails_on_manual_step_probe() {
    let plan = FlowPlan::one_click_transfer();
    assert_no_manual_steps(&plan).expect("canonical one-click plan passes");
    assert!(plan.steps.len() == 6, "trigger + 5 auto stages");
    assert!(plan.manual_steps().is_empty(), "no manual steps");
    assert!(plan.steps[0] == FlowStep::Trigger, "trigger first");
    for (index, stage) in AUTO_STAGES.iter().enumerate() {
        assert!(plan.steps[index + 1] == FlowStep::automatic(*stage), "stage order");
    }

    // Counterexample probe: deliberately retain one manual script step.
    let mut manual = FlowPlan::one_click_transfer();
    manual
        .steps
        .insert(3, FlowStep::manual("evoremote-controller upload --manual"));
    let error = assert_no_manual_steps(&manual).expect_err("manual step must fail gate");
    match error {
        GateError::ManualStepPresent { step_index, command } => {
            assert!(step_index == 3, "manual step index");
            assert!(command == "evoremote-controller upload --manual", "command surfaced");
        }
        other => panic!("unexpected gate error: {other:?}"),
    }
    assert!(manual.manual_steps() == ["evoremote-controller upload --manual"], "manual listing");

    let manual_tail = FlowPlan {
        steps: vec![
            FlowStep::Trigger,
            FlowStep::automatic(TransferStage::Quiesce),
            FlowStep::manual("ssh host docker compose up"),
        ],
    };
    assert!(matches!(
        assert_no_manual_steps(&manual_tail),
        Err(GateError::ManualStepPresent { step_index: 2, .. })
    ));

    assert!(matches!(
        assert_no_manual_steps(&FlowPlan { steps: vec![] }),
        Err(GateError::EmptyPlan)
    ));
    let missing_trigger = FlowPlan {
        steps: plan.steps[1..].to_vec(),
    };
    assert!(matches!(
        assert_no_manual_steps(&missing_trigger),
        Err(GateError::MissingTrigger)
    ));
    let duplicate_trigger = FlowPlan {
        steps: vec![FlowStep::Trigger, FlowStep::Trigger],
    };
    assert!(matches!(
        assert_no_manual_steps(&duplicate_trigger),
        Err(GateError::DuplicateTrigger)
    ));
    let trigger_late = FlowPlan {
        steps: vec![
            FlowStep::automatic(TransferStage::Quiesce),
            FlowStep::Trigger,
            FlowStep::automatic(TransferStage::Pack),
            FlowStep::automatic(TransferStage::Fence),
            FlowStep::automatic(TransferStage::Transfer),
            FlowStep::automatic(TransferStage::ControllerConfirm),
        ],
    };
    assert!(matches!(
        assert_no_manual_steps(&trigger_late),
        Err(GateError::TriggerNotFirst { index: 1 })
    ));
    let missing_stage = FlowPlan {
        steps: vec![
            FlowStep::Trigger,
            FlowStep::automatic(TransferStage::Quiesce),
            FlowStep::automatic(TransferStage::Fence),
        ],
    };
    assert!(matches!(
        assert_no_manual_steps(&missing_stage),
        Err(GateError::StageMissing {
            stage: TransferStage::Pack
        })
    ));
    let out_of_order = FlowPlan {
        steps: vec![
            FlowStep::Trigger,
            FlowStep::automatic(TransferStage::Quiesce),
            FlowStep::automatic(TransferStage::Fence),
            FlowStep::automatic(TransferStage::Pack),
        ],
    };
    assert!(matches!(
        assert_no_manual_steps(&out_of_order),
        Err(GateError::StageMissing {
            stage: TransferStage::Pack
        })
    ));
    let duplicate_stage = FlowPlan {
        steps: vec![
            FlowStep::Trigger,
            FlowStep::automatic(TransferStage::Quiesce),
            FlowStep::automatic(TransferStage::Quiesce),
            FlowStep::automatic(TransferStage::Pack),
            FlowStep::automatic(TransferStage::Fence),
            FlowStep::automatic(TransferStage::Transfer),
            FlowStep::automatic(TransferStage::ControllerConfirm),
        ],
    };
    assert!(matches!(
        assert_no_manual_steps(&duplicate_stage),
        Err(GateError::DuplicateStage {
            stage: TransferStage::Quiesce
        })
    ));
    assert!(matches!(
        assert_no_manual_steps(&FlowPlan {
            steps: plan.steps[..plan.steps.len() - 1].to_vec()
        }),
        Err(GateError::StageMissing {
            stage: TransferStage::ControllerConfirm
        })
    ));
}

#[test]
fn quiescence_evidence_validation_and_disk_probes() {
    let temp = TempDir::new("evidence");
    let fixture = Fixture::new(&temp.path);
    let evidence = fixture.evidence();
    evidence.validate().unwrap();
    evidence.validate_against_disk().unwrap();
    let digest = evidence.stop_proof_digest().unwrap();
    assert!(evidence.stop_proof_digest().unwrap() == digest, "deterministic digest");

    let mut bad = evidence.clone();
    bad.in_flight_turns = 1;
    assert!(matches!(bad.validate(), Err(TransferError::Evidence(_))));

    let mut bad = evidence.clone();
    bad.flush.state_saved = false;
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.flush.kernel_events_flushed = false;
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.flush.pending_host_requests = 1;
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.flush.state_sha256 = "sha256:".to_string();
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.all_processes_stopped = false;
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.acp_processes[0].alive_pids = vec![99];
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.acp_processes[0].verified_stopped = false;
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.managed_processes.push(ProcessStopEvidence {
        root_pid: 0,
        group_id: None,
        observed_pids: vec![],
        root_stopped: false,
        in_group_pids: vec![],
        escaped_pids: vec![],
        alive_pids: vec![],
        verified_stopped: true,
        detail: "x".into(),
    });
    assert!(bad.validate().is_err());

    // v2 process-tree categories: root stop, observed membership and disjoint
    // in-group/escaped classification are all fail-closed.
    let mut bad = evidence.clone();
    bad.acp_processes[0].root_stopped = false;
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.acp_processes[0].in_group_pids = vec![4242];
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.acp_processes[0].escaped_pids = vec![4243];
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.acp_processes[0].in_group_pids = vec![4243, 4243];
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.acp_processes[0].escaped_pids.push(9999);
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.acp_processes[0].observed_pids.retain(|pid| *pid != 4242);
    assert!(bad.validate().is_err());

    // Schema v1 (pre process-tree categories) is rejected rather than
    // silently accepted without root/in-group/escaped evidence.
    let mut bad = evidence.clone();
    bad.schema_version = 1;
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.external_writers = ExternalWriterProbeEvidence {
        platform: "test".into(),
        supported: false,
        checked: true,
        active_writers: vec![],
        detail: "unsupported".into(),
    };
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.external_writers.checked = false;
    assert!(bad.validate().is_err());
    let mut bad = evidence.clone();
    bad.external_writers.active_writers = vec![ExternalWriter {
        pid: 1,
        command: "vim".into(),
        path: fixture.workspace_root.join("README.md").to_string_lossy().into(),
    }];
    assert!(bad.validate().is_err());

    // Tampered state bytes on disk must fail the disk re-hash.
    std::fs::write(&fixture.state_path, b"{\"tampered\":true}").unwrap();
    assert!(matches!(
        evidence.validate_against_disk(),
        Err(TransferError::Evidence(_))
    ));
    std::fs::write(&fixture.state_path, &fixture.state_bytes).unwrap();
    evidence.validate_against_disk().unwrap();

    // A symlinked state file is rejected even if its bytes match.
    let link = temp.path.join("state-link.json");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&fixture.state_path, &link).unwrap();
        let mut linked = evidence.clone();
        linked.flush.state_path = link.to_string_lossy().into();
        assert!(linked.validate_against_disk().is_err());
    }

    // Unknown fields fail closed.
    let mut value = serde_json::to_value(&evidence).unwrap();
    value["extra"] = serde_json::json!(true);
    assert!(serde_json::from_value::<QuiescenceEvidence>(value).is_err());

    assert_eq!(digest, evidence.stop_proof_digest().unwrap());
}

#[test]
fn external_writer_probe_checks_platform_tool() {
    let temp = TempDir::new("writers");
    let fixture = Fixture::new(&temp.path);
    let probe = probe_external_writers(&fixture.workspace_root);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        assert!(probe.supported, "platform probe supported: {}", probe.detail);
        assert!(probe.checked, "platform probe checked: {}", probe.detail);
        assert!(probe.active_writers.is_empty(), "no writers on idle fixture");
        probe.validate().unwrap();
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        assert!(!probe.supported, "unsupported platform fails closed");
        assert!(probe.validate().is_err());
    }

    // Missing root fails the probe (checked=false) instead of passing silently.
    let missing = probe_external_writers(&temp.path.join("does-not-exist"));
    assert!(!missing.checked, "missing root not checked");
    assert!(missing.validate().is_err());

    // An actively written workspace file must be observed on platforms with a probe.
    #[cfg(unix)]
    {
        let target = fixture.workspace_root.join("active-write.txt");
        let mut writer = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&target)
            .unwrap();
        writer.write_all(b"in progress").unwrap();
        writer.flush().unwrap();
        let observed = probe_external_writers(&fixture.workspace_root);
        drop(writer);
        if observed.checked {
            assert!(
                observed.active_writers.iter().any(|entry| entry.pid == std::process::id()
                    && entry.path.ends_with("active-write.txt")),
                "writer should be detected: {:?}",
                observed
            );
            assert!(observed.validate().is_err());
        }
    }
}

#[test]
fn read_only_handle_and_fence_store_invariants() {
    let temp = TempDir::new("fence");
    let fixture = Fixture::new(&temp.path);
    let handle = ReadOnlySourceHandle::open(&fixture.workspace_root).unwrap();
    handle.verify().unwrap();
    handle.verify_path_same_object(&fixture.workspace_root).unwrap();
    let evidence = handle.evidence().clone();
    assert!(evidence.verified_read_only, "read-only flag");
    assert!(evidence.access_mode == "O_RDONLY", "access mode");
    assert!(evidence.dev != 0 || evidence.ino != 0, "identity recorded");
    let canonical = std::fs::canonicalize(&fixture.workspace_root).unwrap();
    assert!(Path::new(&evidence.path) == canonical, "canonical path recorded");

    // Symlink at the source path must be refused.
    let link = temp.path.join("workspace-link");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&fixture.workspace_root, &link).unwrap();
        assert!(handle.verify_path_same_object(&link).is_err());
        assert!(ReadOnlySourceHandle::open(&link).is_err());
    }

    // Replace the root directory with a different object: same path, new inode.
    let moved = temp.path.join("workspace-moved");
    std::fs::rename(&fixture.workspace_root, &moved).unwrap();
    std::fs::create_dir(&fixture.workspace_root).unwrap();
    assert!(handle.verify_path_same_object(&fixture.workspace_root).is_err());
    std::fs::remove_dir(&fixture.workspace_root).unwrap();
    std::fs::rename(&moved, &fixture.workspace_root).unwrap();
    handle.verify_path_same_object(&fixture.workspace_root).unwrap();
    drop(handle);

    let fresh = ReadOnlySourceHandle::open(&fixture.workspace_root).unwrap();
    let mut marker = FenceMarker {
        schema_version: FENCE_SCHEMA_VERSION,
        migration_id: fixture.migration_id.clone(),
        task_id: fixture.task_id.clone(),
        execution_id: fixture.execution_id.clone(),
        capture_id: "cap_0123456789abcdef0123456789abcdef".into(),
        workspace_root: fresh.evidence().path.clone(),
        source_runner_id: "runner-source-1".into(),
        source_attempt_id: "attempt-source-1".into(),
        source_epoch: 5,
        fenced_epoch: 5,
        state: FENCE_STATE.into(),
        stop_proof_digest: eb_transfer::sha256_bytes(b"stop"),
        package_manifest_digest: eb_transfer::sha256_bytes(b"manifest"),
        read_only_handle: fresh.evidence().clone(),
        created_at_unix_ms: 42,
        marker_digest: String::new(),
    };
    marker.seal().unwrap();
    marker.validate().unwrap();

    let mut tampered = marker.clone();
    tampered.fenced_epoch = 6;
    assert!(tampered.validate().is_err());
    let mut tampered = marker.clone();
    tampered.source_epoch = 6;
    tampered.fenced_epoch = 6;
    assert!(tampered.validate().is_err(), "re-sealing not done, digest mismatch");
    let mut tampered = marker.clone();
    tampered.fenced_epoch = 6;
    tampered.seal().unwrap();
    assert!(tampered.validate().is_err(), "fenced_epoch must equal source_epoch");

    let store = FenceStore::new(temp.path.join("fence-store"));
    let placed = store.place(&marker).unwrap();
    assert!(placed == marker, "placed marker matches");
    assert!(store.place(&marker).unwrap() == marker, "place is idempotent");
    let mut conflicting = marker.clone();
    conflicting.created_at_unix_ms += 1;
    conflicting.seal().unwrap();
    assert!(store.place(&conflicting).is_err(), "conflicting marker rejected");
    assert!(store.load(&fixture.migration_id).unwrap() == marker, "load matches");
    assert!(store.assert_epoch_allowed(&fixture.migration_id, 5).is_err(), "fenced epoch rejected");
    assert!(store.assert_epoch_allowed(&fixture.migration_id, 6).is_ok(), "newer epoch allowed");
    assert!(store.marker_path("bad/id").is_err(), "invalid migration id rejected");

    let marker_path = store.marker_path(&fixture.migration_id).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(store.dir()).unwrap().permissions().mode() & 0o777;
        assert!(mode == 0o700, "fence dir is 0700, got {mode:o}");
        let file_mode = std::fs::metadata(&marker_path).unwrap().permissions().mode() & 0o777;
        assert!(file_mode == 0o600, "fence marker is 0600, got {file_mode:o}");
    }

    // Tampered marker on disk is rejected by load/place.
    let original = std::fs::read(&marker_path).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&original).unwrap();
    value["stop_proof_digest"] = serde_json::json!(eb_transfer::sha256_bytes(b"other"));
    std::fs::write(&marker_path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(store.load(&fixture.migration_id).is_err(), "tampered marker rejected");
    std::fs::write(&marker_path, &original).unwrap();
    store.load(&fixture.migration_id).unwrap();

    // Marker path replaced by symlink is rejected.
    #[cfg(unix)]
    {
        let elsewhere = temp.path.join("elsewhere.json");
        std::fs::write(&elsewhere, &original).unwrap();
        std::fs::remove_file(&marker_path).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &marker_path).unwrap();
        assert!(store.load(&fixture.migration_id).is_err());
        std::fs::remove_file(&marker_path).unwrap();
        std::fs::write(&marker_path, &original).unwrap();
        store.load(&fixture.migration_id).unwrap();
    }
}

#[test]
fn pack_task_builds_verified_e1_and_e2_packages() {
    let temp = TempDir::new("pack");
    let fixture = Fixture::new(&temp.path);
    let request = base_request(&fixture, &temp.path);
    let packed = pack_task(&request).unwrap();
    assert!(packed.capture_id.starts_with("cap_"), "capture id issued");
    assert!(eb_handoff::is_valid_capture_id(&packed.capture_id), "valid capture id");
    assert!(packed.archive_size > 0 && packed.e2_package_size > 0, "sizes");
    assert!(packed.archive_path.exists() && packed.e2_package_path.exists(), "files");
    assert!(packed.manifest_digest == packed.e1_manifest.digest(), "manifest digest");
    assert!(packed.e2_package.manifest.digest == packed.manifest_digest, "E2 manifest digest");
    assert!(packed.e2_package.capture_id == packed.capture_id, "capture binding");
    assert!(packed.e2_package.policy.policy_version == 1, "policy version");
    assert!(!packed.e2_package.needs_review(), "exit 0 tool calls confirmed");
    assert!(packed.e2_package.events.tool_calls.len() == 1, "one tool call");
    assert!(packed.e1_manifest.barrier.provider_state.event_cursor == 3, "provider cursor");

    // Verify E1 archive independently.
    let file = std::fs::File::open(&packed.archive_path).unwrap();
    let unpacked = verify_package(file, ValidationLimits::default()).unwrap();
    assert!(unpacked.manifest_digest == packed.manifest_digest, "verified digest");
    assert!(unpacked.manifest == packed.e1_manifest, "verified manifest equality");
    assert!(
        unpacked
            .review
            .notices
            .iter()
            .all(|notice| matches!(notice, eb_handoff::ReviewNotice::RetryDisallowed { .. })),
        "retry_allowed=false is noticed without marking effects unconfirmed: {:?}",
        unpacked.review
    );

    // Verify E2 package JSON parses strictly and validates.
    let bytes = std::fs::read(&packed.e2_package_path).unwrap();
    assert!(bytes.len() as u64 == packed.e2_package_size, "size");
    assert!(eb_transfer::sha256_bytes(&bytes) == packed.e2_package_sha256, "sha");
    let e2: E2HandoffPackage = serde_json::from_slice(&bytes).unwrap();
    e2.validate().unwrap();
    assert!(e2 == packed.e2_package, "round-trip E2 package");

    // Strict parse rejects unknown fields.
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["unexpected"] = serde_json::json!(1);
    assert!(serde_json::from_value::<E2HandoffPackage>(value).is_err());

    // Validate rejects authority/digest/capture mismatches.
    let mut bad = packed.e2_package.clone();
    bad.manifest.authority = "wrong".into();
    assert!(bad.validate().is_err());
    let mut bad = packed.e2_package.clone();
    bad.workspace.capture_id = "cap_ffffffffffffffffffffffffffffffff".into();
    assert!(bad.validate().is_err());
    let mut bad = packed.e2_package.clone();
    bad.events.from_sequence = bad.events.to_sequence;
    assert!(bad.validate().is_err());
    let mut bad = packed.e2_package.clone();
    bad.policy.requested_host_invoke = vec![eb_transfer::E2HostInvokeRequest {
        service: "fs".into(),
        method: "write".into(),
    }];
    assert!(bad.validate().is_err());
    let mut bad = packed.e2_package.clone();
    bad.secret_refs = Some(eb_transfer::E2SecretRefsCategory {
        authority: "source-packager-secret-refs".into(),
        entries: vec![eb_transfer::E2SecretRefEntry {
            name: "k".into(),
            reference: "v".into(),
        }],
    });
    bad.validate().unwrap();
    let mut bad = packed.e2_package.clone();
    bad.artifacts = Some(eb_transfer::E2ArtifactsCategory {
        authority: "session-portability-artifacts".into(),
        entries: vec![eb_transfer::E2ArtifactEntry {
            logical_path: "../escape".into(),
            sha256: eb_transfer::sha256_bytes(b"x"),
            source: "s".into(),
        }],
    });
    assert!(bad.validate().is_err());
}

#[test]
fn pack_task_refuses_empty_events_stale_provider_and_bad_paths() {
    let temp = TempDir::new("pack-errors");
    let fixture = Fixture::new(&temp.path);

    let mut empty = base_request(&fixture, &temp.path);
    empty.turns.clear();
    empty.provider_state_meta.provider_event_cursor = 0;
    empty.dest_dir = temp.path.join("p1");
    assert!(matches!(pack_task(&empty), Err(TransferError::Events(_))));

    // Stale provider cursor is rejected by the barrier before any archive exists.
    let mut stale = base_request(&fixture, &temp.path);
    stale.provider_state_meta.provider_event_cursor = 2;
    stale.dest_dir = temp.path.join("p2");
    let error = pack_task(&stale).unwrap_err();
    assert!(matches!(error, TransferError::Barrier(_)), "got {error:?}");
    assert!(!stale.archive_path().exists(), "no archive after barrier rejection");

    let mut ahead = base_request(&fixture, &temp.path);
    ahead.provider_state_meta.provider_event_cursor = 9;
    ahead.dest_dir = temp.path.join("p3");
    assert!(matches!(pack_task(&ahead), Err(TransferError::Barrier(_))));

    // Destination inside workspace is refused.
    let mut inside = base_request(&fixture, &temp.path);
    inside.dest_dir = fixture.workspace_root.join("packages");
    assert!(matches!(pack_task(&inside), Err(TransferError::InvalidInput(_))));
    assert!(!fixture.workspace_root.join("packages").exists(), "nothing created inside workspace");

    // Existing destination is refused without overwriting.
    let first = pack_task(&base_request(&fixture, &temp.path)).unwrap();
    let original_archive = std::fs::read(&first.archive_path).unwrap();
    let retry = base_request(&fixture, &temp.path);
    assert!(matches!(pack_task(&retry), Err(TransferError::Package(_))));
    assert!(std::fs::read(&first.archive_path).unwrap() == original_archive, "existing untouched");

    // Symlinked workspace root refused.
    #[cfg(unix)]
    {
        let link = temp.path.join("ws-symlink");
        std::os::unix::fs::symlink(&fixture.workspace_root, &link).unwrap();
        let mut symlink = base_request(&fixture, &temp.path);
        symlink.workspace_root = link;
        symlink.dest_dir = temp.path.join("p4");
        assert!(matches!(pack_task(&symlink), Err(TransferError::InvalidInput(_))));
    }

    // Tool call with unconfirmed effect yields an E2 package flagged for review.
    let mut turns = fixture.turns();
    if let block @ BlockSnapshot::Exec { .. } = &mut turns[1].blocks[1] {
        if let BlockSnapshot::Exec { exit_code, .. } = block {
            *exit_code = None;
        }
    }
    let mut unconfirmed = base_request(&fixture, &temp.path);
    unconfirmed.turns = turns;
    unconfirmed.dest_dir = temp.path.join("p5");
    unconfirmed.provider_state_meta.provider_event_cursor = 3;
    let packed = pack_task(&unconfirmed).unwrap();
    assert!(packed.e2_package.needs_review(), "effect_confirmed=false flagged");
    assert!(packed.e2_package.events.tool_calls[0].exit_status.is_none(), "unknown exit wire");
    assert!(!packed.e2_package.events.tool_calls[0].effect_confirmed, "unconfirmed");

    // Optional secret refs and artifacts are mapped into E2.
    let mut optional = base_request(&fixture, &temp.path);
    optional.dest_dir = temp.path.join("p6");
    optional.secret_refs = Some(vec![SecretRef {
        name: "API_KEY".into(),
        provider: "vault".into(),
    }]);
    optional.artifacts = Some(vec![ArtifactEntry {
        logical_path: "logs/run.txt".into(),
        size: 3,
        sha256: eb_transfer::sha256_bytes(b"log"),
        source: "session".into(),
    }]);
    let packed = pack_task(&optional).unwrap();
    let secrets = packed.e2_package.secret_refs.as_ref().unwrap();
    assert!(secrets.entries[0].name == "API_KEY" && secrets.entries[0].reference == "vault", "secret mapping");
    let artifacts = packed.e2_package.artifacts.as_ref().unwrap();
    assert!(artifacts.entries[0].logical_path == "logs/run.txt", "artifact mapping");
}

#[test]
fn pack_task_preserves_explicit_capture_id_and_provider_meta() {
    let temp = TempDir::new("pack-capture");
    let fixture = Fixture::new(&temp.path);
    let capture = "cap_abcdefabcdefabcdefabcdefabcdefab".to_string();
    let mut request = base_request(&fixture, &temp.path);
    request.capture_id = Some(capture.clone());
    let packed = pack_task(&request).unwrap();
    assert!(packed.capture_id == capture, "externally issued capture id used verbatim");
    assert!(packed.e1_manifest.barrier.capture_id == capture, "barrier capture");
    assert!(packed.e2_package.capture_id == capture, "E2 capture");

    let mut invalid = base_request(&fixture, &temp.path);
    invalid.dest_dir = temp.path.join("bad-cap");
    invalid.capture_id = Some("cap_not-hex".into());
    assert!(matches!(pack_task(&invalid), Err(TransferError::Barrier(_))));
    assert!(!invalid.archive_path().exists(), "no files after invalid capture id");
}
