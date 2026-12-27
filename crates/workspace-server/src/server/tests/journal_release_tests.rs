//! Real Controller release and saved-scope recording use the removal suite's
//! isolated Server/Runtime fixture; only external model responses are scripted.
use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn explicit_release_admission_does_not_bypass_later_removal_recording_gate() {
    let f = idle_source().await;
    f.set_retention(worker_runtime::retention::SessionDisposition::Purge);
    f.seed_retained(vec![RemovalFixture::history(
        "release-before-remove",
        "original retained across release and later removal",
    )]);
    release(&f, "release-before-ordinary-remove").await;
    f.wait_for_input().await;
    let released = f
        .api()
        .config_store
        .get_subject_release_input_handoff(TEST_WORKSPACE_ID, &f.source)
        .unwrap()
        .unwrap();
    assert!(
        released.released
            && released.handoff.handoff_status == crate::store::InputHandoffStatus::Admitted
    );
    let before = released
        .handoff
        .members
        .iter()
        .map(|member| {
            (
                member.session_id.clone(),
                f.recording_ids(&member.session_id).len(),
            )
        })
        .collect::<Vec<_>>();
    RemovalFixture::stop_body(f.api(), &f.source).await;
    assert_waiting(&f.remove().await);
    let prepared = f.prepared();
    let removed = f.members();
    assert!(removed.iter().all(|member| member.descriptors.is_empty()));
    assert_eq!(removed.len(), released.handoff.members.len());
    for (member, released) in removed.iter().zip(&released.handoff.members) {
        assert_eq!(
            member.removal_boundary().unwrap(),
            released.removal_boundary().unwrap()
        );
    }
    assert!(!f.handoff().metadata.discard_unrecorded);
    assert!(
        f.root().exists(),
        "Release admission is not recording completion"
    );
    f.assert_no_archive();
    for (session, count) in &before {
        assert_eq!(
            f.recording_ids(session).len(),
            *count,
            "Remove cannot create a recording Job"
        );
    }
    f.model.set(ModelAction::Record);
    wait_recorded(&f).await;
    f.remove().await;
    f.wait_removed().await;
    assert_eq!(f.prepared().plan.operation_id, prepared.plan.operation_id);
    f.assert_no_archive();
}

async fn idle_source() -> RemovalFixture {
    let f = RemovalFixture::with_live_source(true).await;
    // A request observed after a snapshot can belong to a Run that started
    // after initial Idle was read. Hold the original model call through an
    // observed Run Busy, then wait for its post-Submit teardown, not initial Idle.
    tokio::time::timeout(Duration::from_secs(30), async {
        let running_sequence = loop {
            let original_entered = f
                .model
                .source_requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| {
                    request
                        .items
                        .iter()
                        .filter_map(Item::as_text)
                        .any(|text| text.contains("pending-original-model-turn"))
                });
            let summary = f.api().runtime.worker(&f.source).unwrap();
            if original_entered
                && let Some(state) = summary.worker_state.as_ref()
                && matches!(
                    state.state,
                    protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                        protocol::WorkerRunState::Running
                    ))
                )
            {
                break state.state_sequence;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        f.model.source_release.send_replace(true);
        loop {
            let summary = f.api().runtime.worker(&f.source).unwrap();
            if summary
                .worker_state
                .as_ref()
                .is_some_and(|state| original_turn_finished(state, running_sequence))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("original Controller finishes its turn before release");
    f
}

// This fresh fixture has exactly one Submit. Its finished id is a teardown
// fence, not success or release authority; release still needs exclusive Reserve.
fn original_turn_finished(state: &protocol::WorkerStateSnapshot, running_sequence: u64) -> bool {
    state.state == protocol::WorkerState::Idle
        && state.state_sequence > running_sequence
        && state.last_finished_submission_request_id.is_some()
}

#[test]
fn original_turn_completion_rejects_initial_idle_and_unfinished_snapshots() {
    let mut state: protocol::WorkerStateSnapshot = protocol::WorkerStatus::Idle.into();
    let running_sequence = state.state_sequence + 1;
    assert!(!original_turn_finished(&state, running_sequence));
    state.last_finished_submission_request_id = Some("original-submit".into());
    state.state_sequence = running_sequence;
    assert!(!original_turn_finished(&state, running_sequence));
    state.state_sequence += 1;
    state.last_finished_submission_request_id = None;
    assert!(!original_turn_finished(&state, running_sequence));
    state.last_finished_submission_request_id = Some("original-submit".into());
    state.state = protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
        protocol::WorkerRunState::Running,
    ));
    assert!(!original_turn_finished(&state, running_sequence));
    state.state = protocol::WorkerState::Idle;
    assert!(original_turn_finished(&state, running_sequence));
}

async fn release(f: &RemovalFixture, operation: &str) -> runtime_api::SubjectReleaseResponse {
    let api = f.api().clone();
    let input = serde_json::from_value(json!({
        "worker": f.source, "binding_id": "", "operation_id": operation,
    }))
    .unwrap();
    tokio::task::spawn_blocking(move || subjektiv_journal::release_subject(&api, input))
        .await
        .unwrap()
        .unwrap()
}

async fn wait_recorded(f: &RemovalFixture) {
    let progress = f
        .api()
        .config_store
        .get_subject_release_input_handoff(TEST_WORKSPACE_ID, &f.source)
        .unwrap()
        .unwrap();
    assert_eq!(
        progress.handoff.handoff_status,
        crate::store::InputHandoffStatus::Admitted
    );
    wait_members_recorded(f, &progress.handoff.members).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn explicit_release_hands_off_unadmitted_multisession_history_without_waiting_for_jobs() {
    let f = idle_source().await;
    let (retained, _) = f.seed_retained(vec![
        RemovalFixture::history("release-retained-first", "retained original before release"),
        // Cross saved capture chunks and resume one descriptor across bounded Jobs.
        // Byte-budget/escaped UTF-8 edge cases belong to journal::snapshot_inputs;
        // this release connection does not need a larger repeated-history stress load.
        RemovalFixture::history("release-unadmitted-tail", &"未投入の原文".repeat(8000)),
    ]);
    let response = release(&f, "release-pending-recording").await;
    assert_eq!(
        response.state,
        runtime_api::SubjectReleaseState::Disconnected
    );
    let saved = f
        .api()
        .config_store
        .get_subject_release_input_handoff(TEST_WORKSPACE_ID, &f.source)
        .unwrap()
        .unwrap();
    assert!(
        saved.released
            && saved.handoff.handoff_status == crate::store::InputHandoffStatus::Admitted
    );
    assert_eq!(saved.handoff.members.len(), 2);
    assert!(
        saved
            .handoff
            .members
            .iter()
            .any(|m| m.session_id == retained.session_id && m.descriptors.len() >= 3)
    );
    assert!(f.root().exists(), "release is not removal");
    assert!(
        f.api()
            .config_store
            .recover_worker_removal_execution(TEST_WORKSPACE_ID, &f.source)
            .unwrap()
            .is_none()
    );
    let store = open_subjektiv_store(f.api()).unwrap();
    assert!(
        store
            .journal_worker_was_released(
                &f.attr.subject_id,
                &f.source.runtime_id,
                &f.source.worker_id
            )
            .unwrap()
    );
    let next = RemovalFixture::create_body(f.api(), &f.attr.subject_id, false).await;
    f.wait_for_input().await;
    let observed = browser_recording(&f).await;
    assert_eq!(observed["producer"], "released");
    assert_eq!(observed["status"], "admitted");
    assert_eq!(
        release(&f, "release-pending-recording").await.state,
        runtime_api::SubjectReleaseState::Disconnected
    );
    let key = crate::subjektiv::subject_worker_singleton_key(&f.attr.subject_id).unwrap();
    assert_eq!(
        f.api()
            .store
            .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
            .unwrap()
            .unwrap()
            .worker,
        next
    );
    {
        let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
        let ids = conn
            .prepare("SELECT job_id FROM backend_job_recording_inputs WHERE workspace_id=?1 AND json_extract(scope_json,'$.session_id')=?2")
            .unwrap()
            .query_map(rusqlite::params![TEST_WORKSPACE_ID, retained.session_id], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(ids.len(), 1);
        let page = f
            .api()
            .config_store
            .get_backend_job_recording_chunks(TEST_WORKSPACE_ID, &ids[0], 0, 2)
            .unwrap();
        assert_eq!(
            page.chunks.len(),
            2,
            "retained history crosses saved capture chunks"
        );
    }
    f.model.set(ModelAction::Record);
    wait_recorded(&f).await;
    {
        use sha2::Digest as _;

        // Inputs are deduplicated by child Job, not by request/attempt. Compare
        // delivered bytes with frozen originals, not hashes derived from delivery.
        let inputs = f.model.inputs.lock().unwrap();
        assert!(
            inputs
                .iter()
                .filter(|(_, input)| input.capture.session_id() == retained.session_id)
                .count()
                >= 2,
            "one Session must continue across immutable Job inputs"
        );
        let mut retained_continued = false;
        for member in &saved.handoff.members {
            for descriptor in &member.descriptors {
                let mut fragments = Vec::new();
                for (_, input) in inputs
                    .iter()
                    .filter(|(_, input)| input.capture.session_id() == member.session_id)
                {
                    for entry in input.capture.entries() {
                        if entry.order != descriptor.canonical_order {
                            continue;
                        }
                        let session_store::capture::CaptureBody::CanonicalPublic {
                            descriptor: actual,
                            byte_offset,
                            text,
                            ..
                        } = &entry.body
                        else {
                            panic!("only canonical originals may be delivered");
                        };
                        assert_eq!(actual, descriptor);
                        fragments.push((*byte_offset, text.as_bytes()));
                    }
                }
                fragments.sort_by_key(|(offset, _)| *offset);
                retained_continued |=
                    member.session_id == retained.session_id && fragments.len() > 1;
                let mut bytes = Vec::new();
                for (offset, part) in fragments {
                    assert_eq!(
                        offset,
                        bytes.len() as u64,
                        "no source gap, overlap or duplicate"
                    );
                    assert!(!part.is_empty());
                    bytes.extend_from_slice(part);
                }
                assert_eq!(bytes.len() as u64, descriptor.total_bytes);
                assert_eq!(
                    sha2::Sha256::digest(&bytes)
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>(),
                    descriptor.sha256,
                    "every frozen descriptor is delivered completely and unchanged"
                );
            }
        }
        assert!(
            retained_continued,
            "the same retained descriptor resumes at a nonzero byte offset"
        );
    }
    assert_eq!(
        browser_recording(&f).await,
        json!({
            "producer": "released", "status": "admitted", "cause": null
        })
    );
    let current = f
        .api()
        .config_store
        .get_subject_release_input_handoff(TEST_WORKSPACE_ID, &f.source)
        .unwrap()
        .unwrap();
    assert_eq!(current.handoff.members, saved.handoff.members);
    for member in &current.handoff.members {
        let attr = store
            .session_attribution(&member.session_id)
            .unwrap()
            .unwrap();
        let host = subjektiv::journal::JournalHostContext::validated_session(&store, attr).unwrap();
        let id = store.journal_for_session(&host).unwrap().unwrap();
        let journal = store.read_journal(&host, &id).unwrap();
        assert_eq!(
            (journal.process_order, journal.process_byte),
            (member.end.canonical_order, member.end.byte_offset)
        );
    }
    RemovalFixture::stop_body(f.api(), &next).await;
    RemovalFixture::stop_body(f.api(), &f.source).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn release_evidence_disconnect_survives_unreadable_handoff() {
    let f = idle_source().await;
    let mut api = f.api().clone();
    let runtime = api.runtime.clone();
    let db = api.config.database_path.clone();
    Arc::make_mut(&mut api.runtime).release_transport = Some(Arc::new(move |id, req| {
        let action = req.action;
        let receipt = runtime.subject_release(id, req)?;
        if action == runtime_api::SubjectReleaseAction::Disconnect {
            assert_eq!(
                receipt.state,
                runtime_api::SubjectReleaseState::Disconnected
            );
            let conn = rusqlite::Connection::open(&db).unwrap();
            assert_eq!(conn.execute("UPDATE subject_worker_releases SET recording_json=json_set(recording_json,'$.handoff_status','private-input') WHERE operation_id='release-unreadable' AND recording_json IS NOT NULL",[]).unwrap(),1);
        }
        Ok(receipt)
    }));
    let input =
        serde_json::from_value(json!({"worker":f.source,"operation_id":"release-unreadable"}))
            .unwrap();
    let message =
        tokio::task::spawn_blocking(move || subjektiv_journal::release_subject(&api, input))
            .await
            .unwrap()
            .unwrap_err()
            .to_string();
    assert!(
        message.contains("disconnect=confirmed")
            && message.contains("handoff=unreadable")
            && !message.contains("private-input"),
        "{message}"
    );
    let observed = subjektiv_journal::observation::observe_release(
        f.api(),
        serde_json::from_value(json!({"worker":f.source,"operation_id":"release-unreadable"}))
            .unwrap(),
    )
    .unwrap();
    let observed = serde_json::to_value(observed).unwrap();
    assert_eq!(observed["runtime_snapshot"], "disconnected");
    assert_eq!(observed["handoff"], "unreadable");
    assert_eq!(observed["host_disconnect_proof"], false);
    assert_eq!(observed["host_completed"], false);
    assert!(!observed.to_string().contains("private-input"));
    assert!(
        f.api()
            .config_store
            .subject_release_pending(TEST_WORKSPACE_ID, &f.source)
            .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn release_evidence_http_revalidation_failure_keeps_disconnect_proof_private_input_hidden() {
    let f = idle_source().await;
    let token = seed_test_owner_api_token(f.api(), "release-revalidation");
    let conn = rusqlite::Connection::open(&f.api().config.database_path).unwrap();
    // Only the second read fails: the real Runtime receipt has already been
    // matched against the prepared scope and the Host records its proof.
    conn.execute_batch("CREATE TRIGGER corrupt_after_proof AFTER UPDATE OF proof ON subject_worker_releases
        WHEN NEW.operation_id='release-revalidate' AND NEW.proof='runtime_disconnected'
        BEGIN UPDATE subject_worker_releases SET recording_json=json_set(recording_json,'$.handoff_status','private-input')
        WHERE operation_id=NEW.operation_id; END;").unwrap();
    let request = |suffix: &str| {
        axum::http::Request::builder()
            .method("POST")
            .uri(format!(
                "/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release{suffix}"
            ))
            .header(CONTENT_TYPE, "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(
                json!({"worker":f.source,"operation_id":"release-revalidate"}).to_string(),
            ))
            .unwrap()
    };
    let router = build_router(f.api().clone());
    let response = tower::ServiceExt::oneshot(router.clone(), request(""))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), MAX_JOURNAL_RESPONSE_BYTES)
        .await
        .unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    for fact in [
        "operation_hash=",
        "disconnect=confirmed",
        "proof=recorded",
        "handoff=revalidation_failed",
    ] {
        assert!(text.contains(fact), "missing {fact}");
    }
    assert!(!text.contains("private-input"));
    // SQLite also accepts valid JSON bytes stored as a non-TEXT value. The
    // unreadable column must not hide the independent Host and Runtime facts.
    assert_eq!(conn.execute("UPDATE subject_worker_releases SET recording_json=CAST(recording_json AS BLOB) WHERE operation_id='release-revalidate'",[]).unwrap(),1);
    let response = tower::ServiceExt::oneshot(router, request("/observe"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), MAX_JOURNAL_RESPONSE_BYTES)
        .await
        .unwrap();
    let observed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(observed["runtime_snapshot"], "disconnected");
    assert_eq!(observed["host_disconnect_proof"], true);
    assert_eq!(observed["handoff"], "unreadable");
    assert_eq!(observed["current_owner"], true);
    assert!(!observed.to_string().contains("private-input"));
    assert!(
        f.api()
            .config_store
            .subject_release_pending(TEST_WORKSPACE_ID, &f.source)
            .unwrap()
    );
}
