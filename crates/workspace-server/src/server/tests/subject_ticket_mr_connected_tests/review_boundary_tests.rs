//! Deterministic HTTP fault/race boundaries around the real public Review Tool.
//! Only the reply or pre-handler scheduling is replaced; Host-issued capabilities,
//! signed transport, request validation, the verdict transaction and MR reads are
//! production implementations. No grant, request or verdict is manufactured here.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const CHILD: &str = "boundary-reviewer";
const VERDICT_BODY: &str = "Boundary review requires additional evidence";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Boundary {
    BeforeSave,
    AfterSave,
    Interrupted,
    InvalidSuccess,
    TemporaryRedirect,
    PermanentRedirect,
    AfterSaveReadUnavailable,
    SourceChanged,
    RequirementsChanged,
    LinkedSetChanged,
}
impl Boundary {
    fn mutation(self) -> bool {
        matches!(
            self,
            Self::SourceChanged | Self::RequirementsChanged | Self::LinkedSetChanged
        )
    }
}

#[derive(Clone)]
struct BoundaryModel {
    base: AttemptModel,
    boundary: Boundary,
    linked_ticket: Arc<Mutex<Option<String>>>,
    diagnosed: Arc<AtomicBool>,
    correction_ready: Arc<AtomicBool>,
}
impl BoundaryModel {
    fn stop_for_diagnosis(&self) -> Vec<Event> {
        self.diagnosed.store(true, Ordering::SeqCst);
        vec![
            Event::text_block_start(0),
            Event::text_delta(
                0,
                "Review save outcome cannot be confirmed from the available MR record. Stop and diagnose; do not resubmit or assume consumption.",
            ),
            Event::text_block_stop(0, Some(StopReason::EndTurn)),
        ]
    }

    async fn coder(&self, request: &agen::llm_client::Request, input: &Value) -> Vec<Event> {
        let ticket = input["ticket"].as_str().unwrap();
        let Some(requirements) = success(request, "boundary-requirements") else {
            return call(
                request,
                "boundary-requirements",
                "ShowTicket",
                json!({"id":ticket}),
            );
        };
        assert!(
            requirements["content_digest"]
                .as_str()
                .is_some_and(|digest| !digest.is_empty())
        );
        let Some(opened) = success(request, "boundary-open") else {
            return call(
                request,
                "boundary-open",
                "OpenMergeRequest",
                json!({
                "ticket":ticket,"repository_key":"test-repository",
                "selector_from":FULL_SOURCE,"selector_to":FULL_TARGET,
                "summary":"Review response-loss and exact-snapshot boundary"}),
            );
        };
        let mr_id = opened["merge_request_id"].as_str().unwrap();
        let linked_ticket = self.linked_ticket.lock().unwrap().clone();
        if let Some(linked) = linked_ticket {
            if success(request, "boundary-linked-open").is_none() {
                return call(
                    request,
                    "boundary-linked-open",
                    "OpenMergeRequest",
                    json!({
                    "ticket":linked,"repository_key":"test-repository",
                    "selector_from":"work/review-linked-source","selector_to":FULL_TARGET,
                    "summary":"Independent real MR used for a linked-set race"}),
                );
            }
        }
        if let Some(observed) = success(request, "boundary-final") {
            let emit = {
                let mut emitted = self.base.emitted.lock().unwrap();
                let emit = !*emitted;
                *emitted = true;
                emit
            };
            if emit {
                self.base
                    .finished
                    .send(Ok(
                        json!({"mr":observed,"diagnosed":self.diagnosed.load(Ordering::SeqCst)}),
                    ))
                    .await
                    .unwrap();
            }
            return done();
        }
        if summary_ok(request, "boundary-spawn") {
            if !text(request).contains(&format!("SubWorker `{CHILD}` lifecycle RunFinished")) {
                return done();
            }
            return call(
                request,
                "boundary-final",
                "ShowMergeRequest",
                json!({"merge_request_id":mr_id,"view":"detail","limit":50}),
            );
        }
        call(
            request,
            "boundary-spawn",
            "SubWorkerSpawn",
            json!({
            "name":CHILD,"profile":"builtin:reviewer","command":true,
            "scope":[{"target_workdir":"checkout","target":".","permission":"write"}],
            "review":{"ticket_id":ticket,"merge_request_id":mr_id},
            "task":format!("{ATTEMPT_REVIEWER}{}", json!({"ticket":ticket,"merge_request_id":mr_id}))}),
        )
    }

    fn reviewer(&self, request: &agen::llm_client::Request, input: &Value) -> Vec<Event> {
        let mr_id = input["merge_request_id"].as_str().unwrap();
        let Some(requirements) = success(request, "boundary-review-requirements") else {
            return call(
                request,
                "boundary-review-requirements",
                "ShowTicket",
                json!({"id":input["ticket"]}),
            );
        };
        let Some(before) = success(request, "boundary-before") else {
            return call(
                request,
                "boundary-before",
                "ShowMergeRequest",
                json!({"merge_request_id":mr_id,"view":"detail","limit":50}),
            );
        };
        let requests = events_of(&before, "review_requested");
        assert_eq!(requests.len(), 1);
        let requested = requests[0];
        assert_eq!(
            requested["ticket_content_digest"],
            requirements["content_digest"]
        );
        assert_issued(&before, requested);
        if tool_result(request, "boundary-submit").is_none() {
            return call(
                request,
                "boundary-submit",
                "ReviewMergeRequest",
                json!({
                "decision":"request_changes","body":VERDICT_BODY,"findings":[]}),
            );
        }
        if self.boundary.mutation() {
            let (error, refusal) = tool_result(request, "boundary-submit").unwrap();
            assert!(
                error
                    && refusal.contains("rejected: HTTP 409")
                    && refusal.contains(requested["event_id"].as_str().unwrap())
            );
            let Some(after) = success(request, "boundary-reconciled") else {
                return call(
                    request,
                    "boundary-reconciled",
                    "ShowMergeRequest",
                    json!({"merge_request_id":mr_id,"view":"detail","limit":50}),
                );
            };
            let reconciled = attempt(&after);
            assert_eq!(
                reconciled.request_event_id,
                requested["event_id"].as_str().unwrap()
            );
            assert_eq!(reconciled.verdict, ReviewVerdictState::NotSaved);
            assert_eq!(reconciled.snapshot, ReviewSnapshotState::Changed);
            assert_eq!(reconciled.next_action, ReviewNextAction::RequestFreshReview);
            assert!(events_of(&after, "review").is_empty());
            if self.boundary == Boundary::SourceChanged {
                assert_eq!(reconciled.grant, ReviewGrantState::Revoked);
                // Explicit negative control, not recovery: a second use of the
                // now known revoked capability still refuses without a verdict.
                let Some((error, revoked)) = tool_result(request, "boundary-known-revoked") else {
                    return call(
                        request,
                        "boundary-known-revoked",
                        "ReviewMergeRequest",
                        json!({
                        "decision":"approve","body":"Known revoked negative control","findings":[]}),
                    );
                };
                assert!(
                    error
                        && revoked.contains("before dispatch")
                        && revoked.contains("review_continuation_grant_revoked")
                );
            } else {
                assert_eq!(reconciled.grant, ReviewGrantState::Issued);
                // Issued alone does not permit correction after requirements or
                // the linked snapshot changed. Do not submit this attempt again.
                assert!(tool_result(request, "boundary-correction").is_none());
            }
            return done();
        }

        let (is_error, output) = tool_result(request, "boundary-submit").unwrap();
        assert!(
            !output.contains("FixtureReplyUnavailable")
                && !output.contains("FixtureReadUnavailable")
        );
        assert!(output.contains(requested["event_id"].as_str().unwrap()) && output.contains(mr_id));
        if matches!(
            self.boundary,
            Boundary::BeforeSave | Boundary::AfterSaveReadUnavailable
        ) {
            assert!(
                is_error
                    && output.contains("outcome is unknown")
                    && output.contains("status=503")
                    && output.contains("do not resubmit or re-request")
            );
            if self.boundary == Boundary::AfterSaveReadUnavailable {
                assert!(output.contains("read status=503"));
                return self.stop_for_diagnosis();
            }
            assert!(output.contains("no saved verdict observed"));
        } else {
            let confirmed = success(request, "boundary-submit").unwrap();
            assert_eq!(confirmed["verdict"], "saved");
            assert_eq!(confirmed["decision"], "request_changes");
            let cause = match self.boundary {
                Boundary::AfterSave => "status=503",
                Boundary::Interrupted => "response body interrupted (status=200)",
                Boundary::TemporaryRedirect => "status=307",
                Boundary::PermanentRedirect => "status=308",
                Boundary::InvalidSuccess => "invalid JSON",
                _ => unreachable!(),
            };
            assert!(output.contains(cause));
        }
        if tool_result(request, "boundary-reconciled").is_none() {
            return call(
                request,
                "boundary-reconciled",
                "ShowMergeRequest",
                json!({"merge_request_id":mr_id,"view":"detail","limit":50}),
            );
        }
        let reconciled = success(request, "boundary-reconciled").unwrap();
        let status = attempt(&reconciled);
        match (
            &status.verdict,
            status.grant,
            status.snapshot,
            status.next_action,
        ) {
            (
                ReviewVerdictState::Saved { .. },
                ReviewGrantState::Consumed,
                ReviewSnapshotState::Current,
                ReviewNextAction::RequestFreshReview,
            ) => {
                assert_eq!(
                    success(request, "boundary-submit").unwrap()["event_id"],
                    events_of(&reconciled, "review")[0]["event_id"]
                );
                let reviews = events_of(&reconciled, "review");
                assert_eq!(reviews.len(), 1);
                assert_saved(
                    &reconciled,
                    reviews[0],
                    ReviewDecision::RequestChanges,
                    ReviewSnapshotState::Current,
                );
                assert_eq!(reviews[0]["request_event_id"], requested["event_id"]);
                assert_eq!(reviews[0]["body"], VERDICT_BODY);
                assert!(
                    tool_result(request, "boundary-correction").is_none(),
                    "saved response loss must not resubmit"
                );
                done()
            }
            (
                ReviewVerdictState::NotSaved,
                ReviewGrantState::Issued,
                ReviewSnapshotState::Current,
                ReviewNextAction::CorrectInputOrContinueReview,
            ) => {
                assert_eq!(self.boundary, Boundary::BeforeSave);
                assert_issued(&reconciled, requested);
                self.correction_ready.store(true, Ordering::SeqCst);
                let Some(corrected) = success(request, "boundary-correction") else {
                    // Resubmit only after the authoritative read proved both no
                    // verdict and a current, issued capability for this request.
                    return call(
                        request,
                        "boundary-correction",
                        "ReviewMergeRequest",
                        json!({
                        "decision":"request_changes","body":VERDICT_BODY,"findings":[]}),
                    );
                };
                let Some(after) = success(request, "boundary-correction-read") else {
                    return call(
                        request,
                        "boundary-correction-read",
                        "ShowMergeRequest",
                        json!({"merge_request_id":mr_id,"view":"detail","limit":50}),
                    );
                };
                let reviews = events_of(&after, "review");
                assert_eq!(reviews.len(), 1);
                let response: server_api::ReviewSubmissionResponse =
                    serde_json::from_value(corrected).unwrap();
                let mut canonical = reviews[0].clone();
                canonical.as_object_mut().unwrap().remove("kind");
                assert_eq!(serde_json::to_value(response.review).unwrap(), canonical);
                assert_saved(
                    &after,
                    reviews[0],
                    ReviewDecision::RequestChanges,
                    ReviewSnapshotState::Current,
                );
                done()
            }
            _ => self.stop_for_diagnosis(),
        }
    }
}
#[async_trait::async_trait]
impl agen::llm_client::LlmClient for BoundaryModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        request: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        let events = report_model_panic(&self.base.finished, async {
            if let Some(input) = marker(&request, ATTEMPT_REVIEWER) {
                self.reviewer(&request, &input)
            } else if let Some(input) = marker(&request, ATTEMPT_CODER) {
                self.coder(&request, &input).await
            } else if let Some(input) = marker(&request, ATTEMPT_BODY) {
                self.base.body(&request, &input)
            } else {
                done()
            }
        })
        .await;
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn review_redirects_never_forward_the_post_and_reconcile_only_the_original_request() {
    for boundary in [Boundary::TemporaryRedirect, Boundary::PermanentRedirect] {
        run_boundary(boundary).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn review_reply_loss_reconciles_before_correction_and_stops_when_record_is_unreadable() {
    for boundary in [
        Boundary::BeforeSave,
        Boundary::AfterSave,
        Boundary::Interrupted,
        Boundary::InvalidSuccess,
        Boundary::AfterSaveReadUnavailable,
    ] {
        run_boundary(boundary).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn exact_snapshot_changes_refuse_old_host_issued_attempt_without_saving_a_verdict() {
    for boundary in [
        Boundary::SourceChanged,
        Boundary::RequirementsChanged,
        Boundary::LinkedSetChanged,
    ] {
        run_boundary(boundary).await;
    }
}

async fn run_boundary(boundary: Boundary) {
    crate::restore_test_environment::require_restore_test_environment();
    let (finished, mut completion) = tokio::sync::mpsc::channel(1);
    let (mutation, mut pending_mutation) =
        tokio::sync::mpsc::channel::<(String, tokio::sync::oneshot::Sender<()>)>(1);
    let post_count = Arc::new(AtomicUsize::new(0));
    let replaced = Arc::new(AtomicBool::new(false));
    let read_replaced = Arc::new(AtomicBool::new(false));
    let diagnosed = Arc::new(AtomicBool::new(false));
    let linked_ticket = Arc::new(Mutex::new(None));
    let correction_ready = Arc::new(AtomicBool::new(false));
    let fault_path = Arc::new(Mutex::new(None::<String>));
    let model = BoundaryModel {
        base: AttemptModel {
            duplicate_control: true,
            problem: Some(("Not published", true)),
            finished,
            emitted: Default::default(),
        },
        boundary,
        linked_ticket: linked_ticket.clone(),
        diagnosed: diagnosed.clone(),
        correction_ready: correction_ready.clone(),
    };
    let forwarded = Arc::new(AtomicUsize::new(0));
    let layer_forwarded = forwarded.clone();
    let layer_count = post_count.clone();
    let layer_replaced = replaced.clone();
    let layer_read = read_replaced.clone();
    let layer_ready = correction_ready.clone();
    let h = ConnectedWorkerHarness::start_with_layer(model, move |router| {
        router.layer(axum::middleware::from_fn(move |request: axum::extract::Request, next: axum::middleware::Next| {
            let forwarded = layer_forwarded.clone();
            let count = layer_count.clone();
            let replaced = layer_replaced.clone();
            let read_replaced = layer_read.clone();
            let mutation = mutation.clone();
            let ready = layer_ready.clone();
            let fault_path = fault_path.clone();
            async move {
                let path = request.uri().path().to_owned();
                const REDIRECT: &str = "/review-redirect-trap";
                if path == REDIRECT {
                    forwarded.fetch_add(1, Ordering::SeqCst);
                    return StatusCode::FORBIDDEN.into_response();
                }
                let review_post = request.method() == axum::http::Method::POST
                    && path.starts_with(&format!("/api/w/{TEST_WORKSPACE_ID}/merge-requests/"))
                    && path.ends_with("/reviews");
                if boundary == Boundary::AfterSaveReadUnavailable
                    && request.method() == axum::http::Method::GET
                    && fault_path.lock().unwrap().as_deref() == Some(path.as_str())
                    && replaced.load(Ordering::SeqCst)
                    && !read_replaced.swap(true, Ordering::SeqCst)
                {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"FixtureReadUnavailable","message":"review record unavailable","diagnostics":[]}))).into_response();
                }
                if !review_post { return next.run(request).await; }
                let index = count.fetch_add(1, Ordering::SeqCst);
                if index != 0 {
                    if boundary == Boundary::BeforeSave {
                        assert_eq!(index, 1, "only the reconciled correction may submit again");
                        assert!(ready.load(Ordering::SeqCst), "no second POST before the model observed NotSaved/Issued/Current");
                    }
                    return next.run(request).await;
                }
                *fault_path.lock().unwrap() = Some(path.strip_suffix("/reviews").unwrap().to_owned());
                if boundary.mutation() {
                    let mr_id = path.strip_suffix("/reviews").unwrap().rsplit('/').next().unwrap().to_owned();
                    let (release, resume) = tokio::sync::oneshot::channel();
                    mutation.send((mr_id, release)).await.unwrap();
                    tokio::time::timeout(LIMIT, resume).await.expect("bounded fixture mutation").unwrap();
                    return next.run(request).await;
                }
                if boundary != Boundary::BeforeSave {
                    // Discard only the actual successful reply, after the real
                    // handler committed the review transaction and consumed grant.
                    let response = next.run(request).await;
                    assert!(response.status().is_success());
                    drop(response);
                    replaced.store(true, Ordering::SeqCst);
                    if matches!(boundary, Boundary::TemporaryRedirect | Boundary::PermanentRedirect) {
                        let status = if boundary == Boundary::TemporaryRedirect { StatusCode::TEMPORARY_REDIRECT } else { StatusCode::PERMANENT_REDIRECT };
                        return (status, [(axum::http::header::LOCATION, REDIRECT)]).into_response();
                    }
                    if boundary == Boundary::InvalidSuccess { return "FixtureReplyUnavailable".into_response(); }
                    if boundary == Boundary::Interrupted {
                        // Exceed the HTTP write buffer before the short EOF so headers
                        // and body bytes reach the client before the connection closes.
                        let stream = futures::stream::iter((0..32).map(|_| Ok::<_,std::io::Error>(axum::body::Bytes::from_static(&[b'x';8192]))));
                        return axum::response::Response::builder().header("content-length","262145").body(axum::body::Body::from_stream(stream)).unwrap();
                    }
                }
                replaced.store(true, Ordering::SeqCst);
                (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"FixtureReplyUnavailable","message":"review outcome unconfirmed","diagnostics":[]}))).into_response()
            }
        }))
    }).await;
    let fixture = launch_fixture(
        &h,
        true,
        (boundary == Boundary::LinkedSetChanged).then_some(&linked_ticket),
    )
    .await;
    let store = merge_request_store(&h.api, TEST_WORKSPACE_ID).unwrap();
    if boundary.mutation() {
        let (mr_id, release) = tokio::time::timeout(LIMIT, async {
            tokio::select! {
                mutation = pending_mutation.recv() => mutation,
                result = completion.recv() => panic!("scripted model ended before Review POST: {result:?}"),
            }
        })
            .await
            .expect("real Review POST reaches the scheduling boundary")
            .unwrap();
        let before =
            serde_json::to_value(store.get_by_id(TEST_WORKSPACE_ID, &mr_id).unwrap()).unwrap();
        assert_eq!(events_of(&before, "review_requested").len(), 1);
        assert!(events_of(&before, "review").is_empty());
        match boundary {
            Boundary::SourceChanged => {
                fs::write(
                    fixture.root.join("README.md"),
                    "updated source after formal request\n",
                )
                .unwrap();
                git(&fixture.root, &["add", "README.md"]);
                git(
                    &fixture.root,
                    &[
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.invalid",
                        "commit",
                        "-m",
                        "feat: changed review source",
                    ],
                );
                git(
                    &fixture.root,
                    &["push", "origin", &format!("HEAD:refs/heads/{FULL_SOURCE}")],
                );
                assert_ne!(git(&fixture.root, &["rev-parse", "HEAD"]), fixture.source);
            }
            Boundary::RequirementsChanged => {
                browser_ticket_backend(&h.api)
                    .unwrap()
                    .edit_item(
                        fixture.ticket.clone().into(),
                        TicketItemEdit {
                            body: Some(MarkdownText::new(
                                "Changed requirements require a fresh exact-content review.",
                            )),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }
            Boundary::LinkedSetChanged => {
                let linked = linked_ticket.lock().unwrap().clone().unwrap();
                let other = store.list_for_ticket(TEST_WORKSPACE_ID, &linked).unwrap();
                assert_eq!(other.len(), 1, "second MR came from the real Open Tool");
                // Only linked-set fixture preparation uses SQL: there is no public
                // attach-existing-MR operation. Both MRs/owners and this request's
                // Host binding were created normally; no grant/verdict is edited.
                let connection = rusqlite::Connection::open(&h.api.config.database_path).unwrap();
                connection.execute("INSERT INTO merge_request_ticket_relations VALUES(?1,?2,?3,'implements',?4)",
                    rusqlite::params![TEST_WORKSPACE_ID, other[0].merge_request_id, fixture.ticket, Utc::now().to_rfc3339()]).unwrap();
                assert_eq!(
                    store
                        .list_for_ticket(TEST_WORKSPACE_ID, &fixture.ticket)
                        .unwrap()
                        .len(),
                    2
                );
            }
            _ => unreachable!(),
        }
        release.send(()).unwrap();
    }
    let report = tokio::time::timeout(LIMIT, completion.recv())
        .await
        .expect("actual child finishes after reconciliation within the existing bound")
        .unwrap()
        .unwrap_or_else(|message| panic!("scripted model failed: {message}"));
    assert_eq!(forwarded.load(Ordering::SeqCst), 0);
    let mr = &report["mr"];
    assert_known_source(mr);
    let mr_id = mr["merge_request_id"].as_str().unwrap();
    let canonical = store.get_by_id(TEST_WORKSPACE_ID, mr_id).unwrap();
    let persisted = serde_json::to_value(&canonical).unwrap();
    let requests = events_of(&persisted, "review_requested");
    let reviews = events_of(&persisted, "review");
    assert_eq!(
        requests.len(),
        1,
        "no blind new request on response loss or stale snapshot"
    );
    assert_eq!(historical_publications(&h), fixture.historical);
    assert_eq!(
        git(
            h._dir.path(),
            &["rev-parse", &format!("refs/heads/{FULL_TARGET}")]
        ),
        fixture.baseline
    );
    assert!(
        !h._dir
            .path()
            .join(".git/attempt-target-push-count")
            .exists()
    );
    assert!(!canonical.state.is_completed());
    assert!(events_of(&persisted, "merge").is_empty());
    let grant: String = rusqlite::Connection::open(&h.api.config.database_path).unwrap().query_row(
        "SELECT status FROM merge_request_review_grants WHERE workspace_id=?1 AND merge_request_id=?2 AND request_event_id=?3",
        rusqlite::params![TEST_WORKSPACE_ID, mr_id, requests[0]["event_id"].as_str().unwrap()], |row| row.get(0),
    ).unwrap();
    if boundary.mutation() {
        assert!(reviews.is_empty());
        assert_eq!(attempt(mr).verdict, ReviewVerdictState::NotSaved);
        assert_eq!(attempt(mr).snapshot, ReviewSnapshotState::Changed);
        assert_eq!(
            attempt(mr).next_action,
            ReviewNextAction::RequestFreshReview
        );
        assert_eq!(
            grant,
            if boundary == Boundary::SourceChanged {
                "revoked"
            } else {
                "issued"
            }
        );
        let current_digest = h
            .api
            .authority
            .ticket(&fixture.ticket)
            .unwrap()
            .content_digest;
        match boundary {
            Boundary::SourceChanged => {
                assert_ne!(mr["source"]["ref"], requests[0]["subject_ref"]);
                assert_eq!(
                    current_digest,
                    requests[0]["ticket_content_digest"].as_str().unwrap()
                );
                assert_eq!(events_of(&persisted, "review_cancelled").len(), 1);
            }
            Boundary::RequirementsChanged => {
                assert_eq!(mr["source"]["ref"], requests[0]["subject_ref"]);
                assert_ne!(
                    current_digest,
                    requests[0]["ticket_content_digest"].as_str().unwrap()
                );
            }
            Boundary::LinkedSetChanged => {
                assert_eq!(mr["source"]["ref"], requests[0]["subject_ref"]);
                assert_eq!(
                    current_digest,
                    requests[0]["ticket_content_digest"].as_str().unwrap()
                );
                assert_eq!(
                    requests[0]["ticket_merge_request_subjects"]
                        .as_array()
                        .unwrap()
                        .len(),
                    1
                );
                assert_eq!(
                    store
                        .list_for_ticket(TEST_WORKSPACE_ID, &fixture.ticket)
                        .unwrap()
                        .len(),
                    2
                );
            }
            _ => unreachable!(),
        }
        assert_eq!(
            post_count.load(Ordering::SeqCst),
            1,
            "revoked attempts stop at preflight"
        );
    } else {
        assert!(replaced.load(Ordering::SeqCst));
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0]["request_event_id"], requests[0]["event_id"]);
        assert_eq!(reviews[0]["subject_ref"], requests[0]["subject_ref"]);
        assert_eq!(
            reviews[0]["ticket_content_digest"],
            requests[0]["ticket_content_digest"]
        );
        assert_eq!(
            reviews[0]["ticket_merge_request_subjects"],
            requests[0]["ticket_merge_request_subjects"]
        );
        assert_eq!(reviews[0]["reviewer"], requests[0]["reviewer"]);
        assert_eq!(reviews[0]["decision"], "request_changes");
        assert_eq!(reviews[0]["body"], VERDICT_BODY);
        assert_eq!(reviews[0]["findings"], json!([]));
        assert_eq!(grant, "consumed");
        assert_eq!(
            post_count.load(Ordering::SeqCst),
            if boundary == Boundary::BeforeSave {
                2
            } else {
                1
            }
        );
        assert_eq!(
            report["diagnosed"],
            boundary == Boundary::AfterSaveReadUnavailable
        );
        assert_eq!(
            correction_ready.load(Ordering::SeqCst),
            boundary == Boundary::BeforeSave
        );
        eprintln!(
            "boundary={boundary:?} verified: verdicts={} grant={grant} posts={} correction_after_reconciliation={} read_fault={} no_publication=true",
            reviews.len(),
            post_count.load(Ordering::SeqCst),
            correction_ready.load(Ordering::SeqCst),
            read_replaced.load(Ordering::SeqCst)
        );
        assert_eq!(
            read_replaced.load(Ordering::SeqCst),
            boundary == Boundary::AfterSaveReadUnavailable
        );
    }
}
