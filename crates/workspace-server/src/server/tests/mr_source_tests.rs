//! Normal signed MR OPEN connects real policy/SQLite, Runtime HTTP, production
//! Controller routes and an isolated Git materialization; no model or UI is run.
use super::*;

fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

struct SourceFixture {
    provider: Fixture,
    binding: worker_runtime::working_directory::WorkingDirectoryBinding,
    ticket: String,
}
impl SourceFixture {
    async fn new() -> Self {
        let provider = Fixture::new().await;
        git(provider._dir.path(), &["branch", "work/mr-source"]);
        let (_, Json(created)) = create_workspace_working_directory(
            &provider.api,
            TEST_WORKSPACE_ID,
            Some(RUNTIME),
            BrowserWorkingDirectoryCreateRequest {
                runtime_id: Some(RUNTIME.into()),
                display_name: None,
                repository_key: "test-repository".into(),
                selector: Some("work/mr-source".into()),
                operation_id: Some("mr-source-workdir".into()),
            },
        )
        .await
        .unwrap();
        provider
            .change(
                "mr-source-connect",
                Some(&created.item.working_directory_id),
            )
            .await
            .unwrap();
        let binding = worker_runtime::working_directory::RuntimeGitMaterializer::new(
            provider
                ._dir
                .path()
                .join(".test-embedded-runtime-store/provider-workdirs"),
        )
        .bind_working_directory(&created.item.working_directory_id, None)
        .unwrap();
        // Materialization deliberately starts detached; a Coder checks out its
        // source branch before publishing and opening an MR.
        git(binding.root(), &["checkout", "-B", "work/mr-source"]);
        assert_eq!(
            binding.status().summary.current_selector.as_deref(),
            Some("work/mr-source")
        );
        let mut input = ticket::NewTicket::new("MR current logical-only source");
        set_test_ticket_target(&mut input, "test-repository", "develop");
        let ticket = browser_ticket_backend(&provider.api)
            .unwrap()
            .create(input)
            .unwrap()
            .id;
        Self {
            provider,
            binding,
            ticket,
        }
    }
    async fn open(&self) -> (StatusCode, Value) {
        let f = &self.provider;
        public_request(
            &f.api,
            signed_request(
                &f.api,
                &f.identity,
                &f.child,
                &format!("/tickets/{}/merge-request", self.ticket),
                json!({"repository_key":"test-repository", "selector_from":"work/mr-source",
                "selector_to":"develop", "summary":"logical-only source regression"}),
            ),
        )
        .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_accepts_current_logical_source_without_local_projection() {
    let f = SourceFixture::new().await;
    let api = f.provider.api.clone();
    let child = f.provider.child.clone();
    let observed = tokio::task::spawn_blocking(move || api.runtime.worker(&child).unwrap())
        .await
        .unwrap();
    assert!(
        observed.workdir_attachments.is_empty(),
        "reproduce logical-only Worker"
    );
    assert_eq!(
        f.binding.status().summary.cleanliness.as_deref(),
        Some("clean")
    );
    let (status, body) = f.open().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["merge_request_id"].is_string(), "{body}");
}

impl SourceFixture {
    fn link(&self) -> WorkerWorkdirLinkRecord {
        self.provider
            .api
            .store
            .list_worker_workdir_links(TEST_WORKSPACE_ID, &self.provider.child)
            .unwrap()
            .pop()
            .unwrap()
    }

    fn fault(&self, fault: impl FnMut(&str, &mut Value) + Send + 'static) {
        *self.provider.observation_fault.lock().unwrap() = Some(Box::new(fault));
    }

    fn clear_fault(&self) {
        *self.provider.observation_fault.lock().unwrap() = None;
    }

    async fn refused(&self, code: &str) {
        let (status, body) = self.open().await;
        assert!(!status.is_success(), "unexpected admission: {body}");
        assert!(
            body.to_string().contains(code),
            "expected {code}: {status}: {body}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rejects_runtime_worker_and_workdir_response_identity_faults() {
    let f = SourceFixture::new().await;
    let worker_path = format!("/v1/workers/{}", f.provider.child.worker_id);
    let workdir_path = format!("/v1/working-directories/{}", f.link().workdir_id);
    for (pointer, replacement, diagnostic) in [
        (
            "/worker/worker_id",
            json!(uuid::Uuid::now_v7().to_string()),
            None,
        ),
        (
            "/worker/workspace_id",
            json!("another-workspace"),
            Some("MR source Worker identity or Workspace mismatch"),
        ),
        (
            "/working_directory/summary/working_directory_id",
            json!("another-workdir"),
            Some("merge_request_source_workdir_identity_mismatch"),
        ),
        (
            "/working_directory/summary/repository_id",
            json!("another-repository"),
            Some("source_workdir_repository_mismatch"),
        ),
    ] {
        let path = if pointer.starts_with("/worker/") {
            worker_path.clone()
        } else {
            workdir_path.clone()
        };
        let hits = Arc::new(Mutex::new(0));
        let observed_hits = hits.clone();
        let mut source_observed = false;
        let fault_value = replacement.as_str().unwrap().to_owned();
        f.fault(move |observed_path, body| {
            // Leave signed source authentication untouched. The real published
            // source observation immediately precedes mr_source::resolve.
            if observed_path == runtime_api::RUNTIME_ROUTE_REPOSITORY_REFS_OBSERVE {
                source_observed = true;
            }
            if !source_observed || observed_path != path {
                return;
            }
            assert!(
                body.pointer(pointer).is_some(),
                "real response shape: {body}"
            );
            if pointer == "/worker/worker_id" {
                // Keep the wire DTO internally consistent, but not the identity
                // of the Worker whose authenticated endpoint was requested.
                *body.pointer_mut("/worker/worker_ref/worker_id").unwrap() = replacement.clone();
            }
            *body.pointer_mut(pointer).unwrap() = replacement.clone();
            *observed_hits.lock().unwrap() += 1;
        });
        if let Some(diagnostic) = diagnostic {
            f.refused(diagnostic).await;
        } else {
            // Remote Worker lookup rejects the mismatched identity before
            // projecting it into an MR source. Check the typed dependency
            // refusal, not an MR-layer message that cannot be reached.
            let (status, body) = f.open().await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
            assert_eq!(body["yoi_failure"]["domain"], "runtime_control", "{body}");
            assert_eq!(body["yoi_failure"]["reason"], "invalid_response", "{body}");
            assert!(!body.to_string().contains(&fault_value));
        }
        assert_eq!(*hits.lock().unwrap(), 1, "fault reached {pointer}");
        f.clear_fault();
    }
    let (status, body) = f.open().await;
    assert_eq!(
        status,
        StatusCode::OK,
        "unchanged real source without faults: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rechecks_runtime_logical_generation_around_workdir_observation() {
    let f = SourceFixture::new().await;
    let logical_path = format!(
        "/v1/workers/{}/workdir-attachments/observe",
        f.provider.child.worker_id
    );
    let workdir_path = format!("/v1/working-directories/{}", f.link().workdir_id);
    // Missing evidence must fail on either side; changed evidence must fail
    // even though both genuine observations report the exact requested plan.
    for (fault_at, missing, diagnostic) in [
        (1, true, "merge_request_source_connection_unconfirmed"),
        (2, true, "merge_request_source_connection_unconfirmed"),
        (2, false, "merge_request_source_connection_changed"),
    ] {
        let logical_path = logical_path.clone();
        let workdir_path = workdir_path.clone();
        let events = Arc::new(Mutex::new(Vec::new()));
        let observed_events = events.clone();
        let mut logical_reads = 0;
        f.fault(move |path, body| {
            if path == workdir_path {
                observed_events.lock().unwrap().push("workdir");
            }
            if path != logical_path {
                return;
            }
            let genuine: runtime_api::WorkerWorkdirAttachmentsObservation =
                serde_json::from_value(body.clone()).unwrap();
            assert_eq!(
                genuine.result,
                runtime_api::WorkerWorkdirAttachmentsMatch::Matching
            );
            let generation = genuine.current_generation.expect("real live generation");
            logical_reads += 1;
            observed_events.lock().unwrap().push("logical");
            if logical_reads == fault_at {
                body["current_generation"] = if missing {
                    Value::Null
                } else {
                    json!(format!("{generation}-replaced"))
                };
            }
        });
        f.refused(diagnostic).await;
        assert_eq!(
            *events.lock().unwrap(),
            if fault_at == 1 {
                vec!["logical"]
            } else {
                vec!["logical", "workdir", "logical"]
            },
            "fault must exercise the genuine before/after transport boundary"
        );
        f.clear_fault();
    }
    let (status, body) = f.open().await;
    assert_eq!(
        status,
        StatusCode::OK,
        "stable real generation without faults: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rejects_backend_connection_replacement_during_workdir_observation() {
    let f = SourceFixture::new().await;
    let link = f.link();
    let workdir_path = format!("/v1/working-directories/{}", link.workdir_id);
    let store = f.provider.api.store.clone();
    let old_connection = link.connection_id.clone();
    let replacements = Arc::new(Mutex::new(Vec::new()));
    let observed_replacements = replacements.clone();
    f.fault(move |path, body| {
        if path != workdir_path || !observed_replacements.lock().unwrap().is_empty() {
            return;
        }
        assert_eq!(
            body["working_directory"]["summary"]["working_directory_id"],
            link.workdir_id
        );
        // Deliberate out-of-band ledger race, not a managed change (which is
        // serialized by the production connection-use lock). Keep alias, plan,
        // Workdir and Runtime projection identical; only the connection changes.
        store
            .detach_worker_workdir_connection(
                TEST_WORKSPACE_ID,
                &link.worker,
                &link.alias,
                &link.connection_id,
                &Utc::now().to_rfc3339(),
            )
            .unwrap();
        let replacement = store.attach_worker_workdir(&link).unwrap();
        assert_ne!(replacement.connection_id, link.connection_id);
        observed_replacements
            .lock()
            .unwrap()
            .push(replacement.connection_id);
    });
    f.refused("merge_request_source_connection_changed: Backend connection lifetime changed")
        .await;
    f.clear_fault();
    let replacements = replacements.lock().unwrap();
    assert_eq!(
        replacements.len(),
        1,
        "race reached real Workdir response boundary"
    );
    assert_ne!(replacements[0], old_connection);
    assert_eq!(f.link().connection_id, replacements[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rechecks_actual_git_not_saved_clean_catalog() {
    let f = SourceFixture::new().await;
    std::fs::write(f.binding.root().join("untracked.txt"), "dirty").unwrap();
    f.refused("source_workdir_dirty").await;
    std::fs::remove_file(f.binding.root().join("untracked.txt")).unwrap();
    git(f.binding.root(), &["checkout", "-b", "wrong-selector"]);
    f.refused("source_workdir_ref_mismatch").await;
    git(f.binding.root(), &["checkout", "work/mr-source"]);
    git(
        f.binding.root(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "unpublished",
        ],
    );
    f.refused("source_workdir_ref_mismatch").await;
}

// The real signed registration route and SQLite distinguish child identity
// acceptance from the atomic review request/grant commit. This pins the closed
// source diagnostic contract consumed by SubWorkerSpawn; HTTP 502 alone is not
// evidence of rejection before persistence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reviewer_source_rejection_preserves_diagnostic_before_request_grant_commit() {
    let f = SourceFixture::new().await;
    let (status, opened) = f.open().await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let mr_id = opened["merge_request_id"].as_str().unwrap();
    let child_id = uuid::Uuid::now_v7().to_string();
    let (status, body) = public_request(
        &f.provider.api,
        signed_request(
            &f.provider.api,
            &f.provider.identity,
            &f.provider.child,
            "/internal/reviewer-child-sessions",
            json!({"child_session_id": child_id}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let store = merge_request_store(
        &f.provider.api,
        &parse_workspace_id(TEST_WORKSPACE_ID).unwrap(),
    )
    .unwrap();
    let before = store
        .thread_page_by_id(TEST_WORKSPACE_ID, mr_id, None, 200)
        .unwrap();
    for (code, change) in [
        ("source_workdir_ref_mismatch", "selector"),
        ("source_workdir_ref_mismatch", "head"),
        ("source_workdir_dirty", "dirty"),
    ] {
        match change {
            "selector" => {
                git(
                    f.binding.root(),
                    &["checkout", "-b", "wrong-review-selector"],
                );
            }
            "head" => {
                git(
                    f.binding.root(),
                    &[
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.invalid",
                        "commit",
                        "--allow-empty",
                        "-m",
                        "unpublished-review",
                    ],
                );
            }
            _ => {
                std::fs::write(f.binding.root().join("untracked-review.txt"), "dirty").unwrap();
            }
        }
        let token = format!("isolated-review-capability-{change}");
        let (status, body) = public_request(
            &f.provider.api,
            signed_request(
                &f.provider.api,
                &f.provider.identity,
                &f.provider.child,
                &format!("/merge-requests/{mr_id}/review-capabilities"),
                json!({"ticket_id": f.ticket, "child_session_id": child_id, "capability_token": token}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let error: server_api::RepositoryApiError = serde_json::from_value(body).unwrap();
        assert_eq!(error.diagnostics.len(), 1);
        assert_eq!(error.diagnostics[0].code, code);
        assert!(error.message.contains(if change == "dirty" {
            "must be clean"
        } else {
            "selector and HEAD"
        }));
        assert!(
            store
                .review_capability_status(TEST_WORKSPACE_ID, mr_id, &token, None)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .thread_page_by_id(TEST_WORKSPACE_ID, mr_id, None, 200)
                .unwrap(),
            before
        );
        match change {
            "selector" => {
                git(f.binding.root(), &["checkout", "work/mr-source"]);
            }
            "head" => {
                git(f.binding.root(), &["reset", "--hard", "HEAD^"]);
            }
            _ => {
                std::fs::remove_file(f.binding.root().join("untracked-review.txt")).unwrap();
            }
        }
    }
    // The same accepted child identity can still register once source evidence
    // matches. This is an explicit test action, not client automatic recovery.
    let token = "isolated-valid-review-capability";
    let (status, body) = public_request(
        &f.provider.api,
        signed_request(
            &f.provider.api,
            &f.provider.identity,
            &f.provider.child,
            &format!("/merge-requests/{mr_id}/review-capabilities"),
            json!({"ticket_id": f.ticket, "child_session_id": child_id, "capability_token": token}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let receipt: server_api::ReviewRequestReceipt = serde_json::from_value(body).unwrap();
    assert!(!receipt.request_event_id.is_empty());
    assert!(
        store
            .review_capability_status(TEST_WORKSPACE_ID, mr_id, token, None)
            .unwrap()
            .is_some()
    );
    let after = store
        .thread_page_by_id(TEST_WORKSPACE_ID, mr_id, None, 200)
        .unwrap();
    assert_eq!(after.len(), before.len() + 1);
    assert!(
        matches!(after.last(), Some(merge_request::MergeRequestThreadEvent::ReviewRequested(event)) if event.event_id == receipt.request_event_id)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rejects_detached_link_even_with_runtime_projection_remaining() {
    let f = SourceFixture::new().await;
    let link = f
        .provider
        .api
        .store
        .list_worker_workdir_links(TEST_WORKSPACE_ID, &f.provider.child)
        .unwrap()
        .pop()
        .unwrap();
    // Inject the stale-Runtime half of a disconnect, never import it as authority.
    f.provider
        .api
        .store
        .detach_worker_workdir_connection(
            TEST_WORKSPACE_ID,
            &f.provider.child,
            &link.alias,
            &link.connection_id,
            &Utc::now().to_rfc3339(),
        )
        .unwrap();
    f.refused("merge_request_source_workdir_missing").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rejects_revoked_profile_read_scope() {
    let f = SourceFixture::new().await;
    set_profile(&f.provider.api, "empty");
    f.refused("readable Workdir authority").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mr_open_rejects_multiple_exact_source_aliases() {
    let f = SourceFixture::new().await;
    let (_, Json(created)) = create_workspace_working_directory(
        &f.provider.api,
        TEST_WORKSPACE_ID,
        Some(RUNTIME),
        BrowserWorkingDirectoryCreateRequest {
            runtime_id: Some(RUNTIME.into()),
            display_name: None,
            repository_key: "test-repository".into(),
            selector: Some("work/mr-source".into()),
            operation_id: Some("second-source-workdir".into()),
        },
    )
    .await
    .unwrap();
    let second = worker_runtime::working_directory::RuntimeGitMaterializer::new(
        f.provider
            ._dir
            .path()
            .join(".test-embedded-runtime-store/provider-workdirs"),
    )
    .bind_working_directory(&created.item.working_directory_id, None)
    .unwrap();
    git(second.root(), &["checkout", "-B", "work/mr-source"]);
    let mutation = Mutation {
        operation_id: "second-source-connect".into(),
        target: f.provider.target(),
        alias: "other-source".into(),
        expected_connection: None,
        desired: Some(Desired {
            working_directory_id: created.item.working_directory_id,
            capabilities: Caps::READ_WRITE,
        }),
    };
    let (status, body) = f
        .provider
        .manage("change", serde_json::to_value(mutation).unwrap())
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.refused("merge_request_source_workdir_ambiguous").await;
}
