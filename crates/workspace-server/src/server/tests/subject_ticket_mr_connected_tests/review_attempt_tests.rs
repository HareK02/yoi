//! Connected review-attempt regressions. Only model choices are scripted; Subject
//! delegation, public Tools, signed Host/Runtime transport, trusted child binding,
//! router, SQLite and isolated Git publication use the existing production harness.
//! The shared harness explicitly chooses a portable unconfined command Host for
//! its materializer; both Runtime provider paths retain that policy. These tests
//! exercise review authority, not required-isolation enforcement or OOM containment.
//! These normal library tests require the shared restore-test environment. HTTP
//! response replacement and snapshot races are isolated in the boundary child;
//! a real rejecting Git hook separates publication failure from a saved approval.
use super::*;
use merge_request::{
    ReviewAttemptStatus, ReviewDecision, ReviewGrantState, ReviewNextAction, ReviewSnapshotState,
    ReviewVerdictState,
};

#[path = "review_boundary_tests.rs"]
mod review_boundary_tests;

const ATTEMPT_BODY: &str = "review-attempt-body:";
const ATTEMPT_CODER: &str = "review-attempt-coder:";
const ATTEMPT_REVIEWER: &str = "review-attempt-reviewer:";
const FIRST_CHILD: &str = "changes-attempt";
const SECOND_CHILD: &str = "fresh-approval-attempt";

fn events_of<'a>(mr: &'a Value, kind: &str) -> Vec<&'a Value> {
    mr["thread"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == kind)
        .collect()
}

fn attempt(value: &Value) -> ReviewAttemptStatus {
    serde_json::from_value(value["review_attempt"].clone())
        .expect("public response contains a typed, non-secret attempt observation")
}

fn assert_known_source(value: &Value) {
    assert_eq!(
        value["source"]["status"], "known",
        "public source observation (including its diagnostic): {}",
        value["source"]
    );
    assert!(value["source"]["ref"].as_str().is_some());
}

fn assert_issued(value: &Value, requested: &Value) {
    assert_known_source(value);
    assert_eq!(
        attempt(value),
        ReviewAttemptStatus {
            request_event_id: requested["event_id"].as_str().unwrap().to_owned(),
            subject_ref: requested["subject_ref"].as_str().unwrap().to_owned(),
            verdict: ReviewVerdictState::NotSaved,
            grant: ReviewGrantState::Issued,
            snapshot: ReviewSnapshotState::Current,
            next_action: ReviewNextAction::CorrectInputOrContinueReview,
        }
    );
}

fn assert_saved(
    value: &Value,
    review: &Value,
    decision: ReviewDecision,
    snapshot: ReviewSnapshotState,
) {
    assert_eq!(
        attempt(value),
        ReviewAttemptStatus {
            request_event_id: review["request_event_id"].as_str().unwrap().to_owned(),
            subject_ref: review["subject_ref"].as_str().unwrap().to_owned(),
            verdict: ReviewVerdictState::Saved {
                event_id: review["event_id"].as_str().unwrap().to_owned(),
                decision,
            },
            grant: ReviewGrantState::Consumed,
            snapshot,
            next_action: match decision {
                ReviewDecision::RequestChanges => ReviewNextAction::RequestFreshReview,
                ReviewDecision::Approve => ReviewNextAction::DoNotResubmit,
            },
        }
    );
}

fn duplicate_refused(request: &agen::llm_client::Request) -> bool {
    tool_result(request, "attempt-review-duplicate").is_some_and(|(error, output)| {
        assert!(
            error
                && output.contains("before dispatch")
                && output.contains("review_continuation_verdict_saved")
        );
        true
    })
}

#[derive(Clone)]
struct AttemptModel {
    duplicate_control: bool,
    problem: Option<(&'static str, bool)>,
    finished: tokio::sync::mpsc::Sender<std::result::Result<Value, String>>,
    emitted: Arc<Mutex<bool>>,
}

impl AttemptModel {
    fn body(&self, request: &agen::llm_client::Request, input: &Value) -> Vec<Event> {
        let ticket = input["ticket"].as_str().unwrap();
        let Some(spawned) = success(request, "attempt-body-spawn") else {
            return call(
                request,
                "attempt-body-spawn",
                "WorkerSpawn",
                input["spawn"].clone(),
            );
        };
        if let Some(events) = record_and_submit(
            request,
            "attempt-body",
            ticket,
            &spawned,
            &input["spawn"],
            json!([{"kind":"text","content":format!("{ATTEMPT_CODER}{}", json!({"ticket":ticket}))}]),
        ) {
            return events;
        }
        done()
    }

    async fn coder(&self, request: &agen::llm_client::Request, input: &Value) -> Vec<Event> {
        let ticket = input["ticket"].as_str().unwrap();
        let Some(requirements) = success(request, "attempt-requirements") else {
            return call(
                request,
                "attempt-requirements",
                "ShowTicket",
                json!({"id":ticket}),
            );
        };
        let Some(opened) = success(request, "attempt-open") else {
            return call(
                request,
                "attempt-open",
                "OpenMergeRequest",
                json!({
                "ticket":ticket,"repository_key":"test-repository",
                "selector_from":FULL_SOURCE,"selector_to":FULL_TARGET,
                "summary":"Single-use review attempts with unchanged source and requirements"}),
            );
        };
        let mr_id = opened["merge_request_id"].as_str().unwrap();
        if let Some(final_mr) = success(request, "attempt-final") {
            assert_known_source(&final_mr);
            let requests = events_of(&final_mr, "review_requested");
            let reviews = events_of(&final_mr, "review");
            assert_eq!(requests.len(), 2);
            assert_eq!(reviews.len(), 2);
            assert_ne!(requests[0]["event_id"], requests[1]["event_id"]);
            assert_ne!(reviews[0]["event_id"], reviews[1]["event_id"]);
            for index in 0..2 {
                assert_eq!(requests[index]["subject_ref"], final_mr["source"]["ref"]);
                assert_eq!(
                    requests[index]["ticket_content_digest"],
                    requirements["content_digest"]
                );
                assert_eq!(
                    reviews[index]["request_event_id"],
                    requests[index]["event_id"]
                );
                assert_eq!(
                    reviews[index]["subject_ref"],
                    requests[index]["subject_ref"]
                );
                assert_eq!(
                    reviews[index]["ticket_content_digest"],
                    requirements["content_digest"]
                );
                assert_eq!(
                    reviews[index]["ticket_merge_request_subjects"],
                    requests[index]["ticket_merge_request_subjects"]
                );
                assert_eq!(reviews[index]["reviewer"], requests[index]["reviewer"]);
                assert_ne!(
                    reviews[index]["reviewer"]["worker_id"],
                    requests[index]["requested_by"]["worker_id"]
                );
            }
            assert_eq!(
                requests[0]["ticket_merge_request_subjects"],
                requests[1]["ticket_merge_request_subjects"]
            );
            assert_eq!(reviews[0]["decision"], "request_changes");
            assert_eq!(reviews[1]["decision"], "approve");
            assert_saved(
                &final_mr,
                reviews[1],
                ReviewDecision::Approve,
                ReviewSnapshotState::Current,
            );
            let emit = {
                let mut emitted = self.emitted.lock().unwrap();
                let emit = !*emitted;
                *emitted = true;
                emit
            };
            if emit {
                self.finished.send(Ok(final_mr)).await.unwrap();
            }
            return done();
        }
        if summary_ok(request, "attempt-second-spawn") {
            if !text(request).contains(&format!("SubWorker `{SECOND_CHILD}` lifecycle RunFinished"))
            {
                return done();
            }
            return call(
                request,
                "attempt-final",
                "ShowMergeRequest",
                json!({"merge_request_id":mr_id,"view":"detail","limit":50}),
            );
        }
        if summary_ok(request, "attempt-first-stop") {
            // A real MR-bound launch, not ordinary WorkerSendInput, creates the
            // second formal request even though no source/digest changed.
            return call(
                request,
                "attempt-second-spawn",
                "SubWorkerSpawn",
                json!({
                "name":SECOND_CHILD,"profile":"builtin:reviewer","command":true,
                "scope":[{"target_workdir":"checkout","target":".","permission":"write"}],
                "review":{"ticket_id":ticket,"merge_request_id":mr_id},
                "task":format!("{ATTEMPT_REVIEWER}{}", json!({"merge_request_id":mr_id,"first":false}))}),
            );
        }
        if let Some(children) = success(request, "attempt-first-list") {
            let child = children["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| {
                    item["target"]["kind"] == "sub_worker" && item["target"]["name"] == FIRST_CHILD
                })
                .expect("the actual first Reviewer remains observable");
            return call(
                request,
                "attempt-first-stop",
                "WorkerStop",
                json!({"target":child["target"],"reason":"Saved request_changes and consumed capability reconciled"}),
            );
        }
        if let Some(changes) = success(request, "attempt-changes") {
            let requests = events_of(&changes, "review_requested");
            let reviews = events_of(&changes, "review");
            assert_eq!(requests.len(), 1);
            assert_eq!(reviews.len(), 1);
            assert_saved(
                &changes,
                reviews[0],
                ReviewDecision::RequestChanges,
                ReviewSnapshotState::Current,
            );
            return call(request, "attempt-first-list", "WorkerList", json!({}));
        }
        if summary_ok(request, "attempt-first-spawn") {
            if !text(request).contains(&format!("SubWorker `{FIRST_CHILD}` lifecycle RunFinished"))
            {
                return done();
            }
            return call(
                request,
                "attempt-changes",
                "ShowMergeRequest",
                json!({"merge_request_id":mr_id,"view":"detail","limit":50}),
            );
        }
        call(
            request,
            "attempt-first-spawn",
            "SubWorkerSpawn",
            json!({
            "name":FIRST_CHILD,"profile":"builtin:reviewer","command":true,
            "scope":[{"target_workdir":"checkout","target":".","permission":"write"}],
            "review":{"ticket_id":ticket,"merge_request_id":mr_id},
            "task":format!("{ATTEMPT_REVIEWER}{}", json!({"merge_request_id":mr_id,"first":true}))}),
        )
    }

    fn reviewer(&self, request: &agen::llm_client::Request, input: &Value) -> Vec<Event> {
        let mr_id = input["merge_request_id"].as_str().unwrap();
        let first = input["first"] == true;
        let decision = if first {
            ReviewDecision::RequestChanges
        } else {
            ReviewDecision::Approve
        };
        let Some(before) = success(request, "attempt-review-before") else {
            return call(
                request,
                "attempt-review-before",
                "ShowMergeRequest",
                json!({"merge_request_id":mr_id,"view":"detail","limit":50}),
            );
        };
        let requests = events_of(&before, "review_requested");
        assert_eq!(requests.len(), if first { 1 } else { 2 });
        let requested = *requests.last().unwrap();
        assert_issued(&before, requested);
        if let Some(after) = success(request, "attempt-review-after") {
            let saved = success(request, "attempt-review-save").unwrap();
            let reviews = events_of(&after, "review");
            assert_eq!(reviews.len(), if first { 1 } else { 2 });
            let persisted = *reviews.last().unwrap();
            // Success keeps the existing ReviewEvent flattened; compare every
            // event field with the canonical persisted event, not prose output.
            let mut canonical = persisted.clone();
            canonical.as_object_mut().unwrap().remove("kind");
            let returned: server_api::ReviewSubmissionResponse =
                serde_json::from_value(saved.clone()).unwrap();
            assert_eq!(serde_json::to_value(&returned.review).unwrap(), canonical);
            assert_saved(&saved, persisted, decision, ReviewSnapshotState::Unknown);
            assert_saved(&after, persisted, decision, ReviewSnapshotState::Current);
            if self.duplicate_control {
                assert!(duplicate_refused(request));
            }
            assert_eq!(attempt(&after).verdict, attempt(&saved).verdict);

            let publication: server_api::ReviewPublicationState =
                serde_json::from_value(saved["publication"].clone()).unwrap();
            if first {
                assert_eq!(
                    publication,
                    server_api::ReviewPublicationState::NotRequested
                );
                assert!(events_of(&after, "merge").is_empty());
            } else if let Some((reason, saved_comment)) = self.problem {
                let server_api::ReviewPublicationState::Unconfirmed {
                    diagnostic,
                    comment_confirmed,
                } = publication
                else {
                    panic!("unexpected completion")
                };
                assert!(diagnostic.contains(reason), "{diagnostic}");
                assert!(diagnostic.contains(persisted["event_id"].as_str().unwrap()));
                assert!(!diagnostic.contains("private-storage-detail"));
                assert_eq!(comment_confirmed, saved_comment);
                assert_eq!(
                    events_of(&after, "comment")
                        .iter()
                        .any(|event| event["body"] == diagnostic),
                    saved_comment
                );
                assert_ne!(after["state"]["kind"], "completed");
                assert!(events_of(&after, "merge").is_empty());
            } else {
                let merges = events_of(&after, "merge");
                assert_eq!(merges.len(), 1);
                assert_eq!(
                    publication,
                    server_api::ReviewPublicationState::Completed {
                        merge_event_id: merges[0]["event_id"].as_str().unwrap().to_owned(),
                    }
                );
            }
            assert_eq!(
                persisted["findings"],
                if first {
                    json!([{"severity":"major","body":"Additional evidence is required"}])
                } else {
                    json!([])
                }
            );
            assert_eq!(
                persisted["body"],
                if first {
                    "Additional evidence is required; source need not change"
                } else {
                    "Additional evidence resolves the finding without source or requirements changes"
                }
            );
            return done();
        }
        if (!self.duplicate_control && success(request, "attempt-review-save").is_some())
            || (self.duplicate_control && duplicate_refused(request))
        {
            return call(
                request,
                "attempt-review-after",
                "ShowMergeRequest",
                json!({"merge_request_id":mr_id,"view":"detail","limit":50}),
            );
        }
        if let Some(saved) = success(request, "attempt-review-save") {
            assert_eq!(saved["request_event_id"], requested["event_id"]);
            assert_saved(&saved, &saved, decision, ReviewSnapshotState::Unknown);
            // Explicit negative control: Review submit has no replay contract.
            // This second call must be refused, not return the previous success.
            return call(
                request,
                "attempt-review-duplicate",
                "ReviewMergeRequest",
                json!({
                "decision":"approve","body":"Must not overwrite the single saved verdict","findings":[]}),
            );
        }
        if first {
            let Some((is_error, _)) = tool_result(request, "attempt-review-invalid-severity")
            else {
                return call(
                    request,
                    "attempt-review-invalid-severity",
                    "ReviewMergeRequest",
                    json!({
                    "decision":"request_changes","body":"Invalid input must not consume this attempt",
                    "findings":[{"severity":"not-a-severity","body":"Must be rejected before saving"}]}),
                );
            };
            assert!(is_error, "invalid enum input must be rejected");
            let Some(reconciled) = success(request, "attempt-review-reconciled") else {
                return call(
                    request,
                    "attempt-review-reconciled",
                    "ShowMergeRequest",
                    json!({"merge_request_id":mr_id,"view":"summary"}),
                );
            };
            // Never infer NotSaved/Issued from an error or HTTP 422 alone.
            assert_issued(&reconciled, requested);
            assert_eq!(attempt(&before), attempt(&reconciled));
        }
        call(
            request,
            "attempt-review-save",
            "ReviewMergeRequest",
            json!({
            "decision":if first {"request_changes"} else {"approve"},
            "body":if first {"Additional evidence is required; source need not change"} else {"Additional evidence resolves the finding without source or requirements changes"},
            "findings":if first { json!([{"severity":"major","body":"Additional evidence is required"}]) } else { json!([]) }}),
        )
    }
}

// Relay a scripted-model assertion to the owning test before preserving the
// original unwind. Runtime/server Drop cleanup remains the existing harness path.
async fn report_model_panic(
    finished: &tokio::sync::mpsc::Sender<std::result::Result<Value, String>>,
    run: impl std::future::Future<Output = Vec<Event>>,
) -> Vec<Event> {
    use futures::FutureExt;
    match std::panic::AssertUnwindSafe(run).catch_unwind().await {
        Ok(events) => events,
        Err(panic) => {
            let message = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| {
                    panic
                        .downcast_ref::<&str>()
                        .map(|value| (*value).to_owned())
                })
                .unwrap_or_else(|| "non-string scripted-model panic".to_owned());
            let _ = finished.try_send(Err(message));
            std::panic::resume_unwind(panic)
        }
    }
}

#[tokio::test]
async fn scripted_model_panic_reaches_owner_and_preserves_task_failure() {
    let (finished, mut completion) = tokio::sync::mpsc::channel(1);
    let task = tokio::spawn(async move {
        report_model_panic(&finished, async { panic!("scripted assertion failed") }).await
    });
    assert!(task.await.unwrap_err().is_panic());
    assert_eq!(
        completion.try_recv().unwrap().unwrap_err(),
        "scripted assertion failed"
    );
}

#[async_trait::async_trait]
impl agen::llm_client::LlmClient for AttemptModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        let events = report_model_panic(&self.finished, async {
            if let Some(input) = marker(&request, ATTEMPT_REVIEWER) {
                self.reviewer(&request, &input)
            } else if let Some(input) = marker(&request, ATTEMPT_CODER) {
                self.coder(&request, &input).await
            } else if let Some(input) = marker(&request, ATTEMPT_BODY) {
                self.body(&request, &input)
            } else {
                done()
            }
        })
        .await;
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn unchanged_snapshot_new_formal_request_saves_approval_after_changes_and_input_correction() {
    run_attempts(false, false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn publication_rejection_keeps_saved_approval_and_refuses_duplicate_verdict() {
    run_attempts(true, false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn target_only_movement_preserves_saved_approval_and_current_attempt_snapshot() {
    run_attempts(true, true, true).await;
}

struct AttemptFixture {
    subject: String,
    ticket: String,
    root: PathBuf,
    source: String,
    baseline: String,
    historical: Vec<String>,
}

fn historical_publications(h: &ConnectedWorkerHarness) -> Vec<String> {
    let connection = rusqlite::Connection::open(&h.api.config.database_path).unwrap();
    let mut query = connection.prepare(
        "SELECT payload_json FROM merge_request_publications WHERE workspace_id=?1 ORDER BY operation_id",
    ).unwrap();
    let rows = query
        .query_map([TEST_WORKSPACE_ID], |row| row.get(0))
        .unwrap()
        .collect::<std::result::Result<Vec<String>, _>>()
        .unwrap();
    rows
}

async fn launch_fixture(
    h: &ConnectedWorkerHarness,
    reject_publication: bool,
    linked_ticket: Option<&Arc<Mutex<Option<String>>>>,
) -> AttemptFixture {
    h.runtime.bind_runtime_identity(CONNECTED_RUNTIME).unwrap();
    h.api
        .runtime
        .unregister_if_idle(EMBEDDED_WORKER_RUNTIME_ID, 100)
        .unwrap();
    let _ = merge_request_store(&h.api, TEST_WORKSPACE_ID).unwrap();
    let historical = historical_publications(h);
    let baseline = git(h._dir.path(), &["rev-parse", "HEAD"]);
    git(h._dir.path(), &["branch", FULL_TARGET]);
    let (workdir, root) = temp_workdir(h, "attempt-coder-workdir").await;
    git(&root, &["switch", "-c", FULL_SOURCE]);
    fs::write(root.join("README.md"), "review attempt fixture candidate\n").unwrap();
    git(&root, &["add", "README.md"]);
    git(
        &root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "feat: reviewed candidate",
        ],
    );
    git(
        &root,
        &["push", "origin", &format!("HEAD:refs/heads/{FULL_SOURCE}")],
    );
    let source = git(&root, &["rev-parse", "HEAD"]);
    let linked_workdir = if linked_ticket.is_some() {
        let (id, linked_root) = temp_workdir(h, "attempt-linked-workdir").await;
        git(&linked_root, &["switch", "-c", "work/review-linked-source"]);
        git(
            &linked_root,
            &[
                "push",
                "origin",
                "HEAD:refs/heads/work/review-linked-source",
            ],
        );
        Some(id)
    } else {
        None
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let hook = h._dir.path().join(".git/hooks/update");
        let count = h._dir.path().join(".git/attempt-target-push-count");
        let finish = if reject_publication {
            "echo deliberate-publication-rejection >&2; exit 1"
        } else {
            "exit 0"
        };
        fs::write(&hook, format!("#!/bin/sh\nif [ \"$1\" = refs/heads/{FULL_TARGET} ]; then printf 'attempt\\n' >> '{}'; {finish}; fi\nexit 0\n", count.display())).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (subject, _) = normal_subject(h, "attempt-owner", FULL_EXECUTION, FULL_DELEGATION).await;
    let backend = browser_ticket_backend(&h.api).unwrap();
    let mut ticket = NewTicket::new("Review evidence without source changes");
    ticket.body = "Review the committed fixture source. Request changes for additional evidence, then use a fresh formal request to save approval without changing source or requirements. Keep saved verdict and Git publication independent.".into();
    set_test_ticket_target(&mut ticket, "test-repository", FULL_TARGET);
    let ticket = backend.create(ticket).unwrap().id;
    if let Some(destination) = linked_ticket {
        let mut linked = NewTicket::new("Independent linked review fixture");
        linked.body = "Publish only the independent source for linked-snapshot validation.".into();
        set_test_ticket_target(&mut linked, "test-repository", FULL_TARGET);
        let linked = backend.create(linked).unwrap().id;
        *destination.lock().unwrap() = Some(linked);
    }
    let conversation = ok(
        h,
        "POST",
        &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
        json!({"operation_id":"attempt-chat","subject_id":subject}),
    )
    .await;
    let assignment = standalone_assignment(
        r#"{ namespaces = [
        { namespace = "filesystem"; keys = ["filesystem.read", "filesystem.write"]; },
        { namespace = "bash"; keys = ["bash.execute"]; },
        { namespace = "ticket"; keys = ["ticket.read", "ticket.relation.read"]; },
        { namespace = "merge_request"; keys = ["merge_request.open", "merge_request.read", "merge_request.readiness", "merge_request.review", "merge_request.publish", "merge_request.complete"]; },
        { namespace = "worker"; keys = ["worker.list"]; }
    ]; }"#,
    );
    let mut attachments = vec![json!({"alias":"checkout","working_directory_id":workdir})];
    if let Some(linked_workdir) = linked_workdir {
        attachments.push(json!({"alias":"linked_checkout","working_directory_id":linked_workdir}));
    }
    let spawn = json!({"runtime_id":CONNECTED_RUNTIME,"profile":"builtin:coder",
        "operation_id":"attempt-spawn-coder","initial_submit":[],
        "workdir_attachments":attachments,
        "authorization":{"kind":"assignment","assignment":assignment}});
    let input = json!({"subject":subject,"ticket":ticket,"spawn":spawn});
    let sent = ok(
        h,
        "POST",
        &format!(
            "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
            conversation["id"].as_str().unwrap()
        ),
        json!({
        "operation_id":"attempt-request","text":format!("{ATTEMPT_BODY}{input}")}),
    )
    .await;
    assert_eq!(sent["delivery"]["state"], "accepted");
    AttemptFixture {
        subject,
        ticket,
        root,
        source,
        baseline,
        historical,
    }
}

async fn run_attempts(reject_publication: bool, move_target: bool, duplicate_control: bool) {
    crate::restore_test_environment::require_restore_test_environment();
    let (finished, mut completion) = tokio::sync::mpsc::channel(1);
    let h = ConnectedWorkerHarness::start(AttemptModel {
        duplicate_control,
        problem: reject_publication.then_some((
            "Not published: Git rejected the exact publication ref",
            true,
        )),
        finished,
        emitted: Default::default(),
    })
    .await;
    let AttemptFixture {
        subject: _,
        ticket: _,
        root,
        source,
        baseline,
        historical,
    } = launch_fixture(&h, reject_publication, None).await;
    let final_mr = tokio::time::timeout(LIMIT, completion.recv())
        .await
        .expect("real child review attempts finish within the existing fixture bound")
        .expect("scripted Coder reconciles canonical review records")
        .unwrap_or_else(|message| panic!("scripted model failed: {message}"));
    let mr_id = final_mr["merge_request_id"].as_str().unwrap();
    let store = merge_request_store(&h.api, TEST_WORKSPACE_ID).unwrap();
    let settled = tokio::time::timeout(LIMIT, async {
        let mut ticks = tokio::time::interval(Duration::from_millis(50));
        loop {
            ticks.tick().await;
            let mr = store.get_by_id(TEST_WORKSPACE_ID, mr_id).unwrap();
            if reject_publication {
                if mr.thread.iter().any(|event| {
                    matches!(event,
                    merge_request::MergeRequestThreadEvent::Comment(comment)
                        if comment.body.contains("Automatic Git publication did not complete"))
                }) {
                    break mr;
                }
            } else if mr.state.is_completed() {
                break mr;
            }
        }
    })
    .await
    .expect("the real publication settles within the unchanged fixture bound");
    let saved = serde_json::to_value(&settled).unwrap();
    let requests = events_of(&saved, "review_requested");
    let reviews = events_of(&saved, "review");
    assert_eq!(
        requests.len(),
        2,
        "duplicate submit cannot issue a fresh request"
    );
    assert_eq!(
        reviews.len(),
        2,
        "only one verdict per formal request persists"
    );
    assert_eq!(reviews[0]["decision"], "request_changes");
    assert_eq!(reviews[1]["decision"], "approve");
    assert_eq!(reviews[1]["subject_ref"], source);
    let publications = store.publications(TEST_WORKSPACE_ID, mr_id).unwrap();
    assert_eq!(historical_publications(&h), historical);
    assert_eq!(
        fs::read_to_string(h._dir.path().join(".git/attempt-target-push-count")).unwrap(),
        "attempt\n"
    );
    if reject_publication {
        // Historical publication rows are read-only; inspect the actual target,
        // hook invocations and canonical completion instead of expecting a row.
        assert!(!settled.state.is_completed());
        assert_eq!(
            git(
                h._dir.path(),
                &["rev-parse", &format!("refs/heads/{FULL_TARGET}")]
            ),
            baseline
        );
        assert!(events_of(&saved, "merge").is_empty());
    } else {
        let merges = events_of(&saved, "merge");
        assert_eq!(
            merges.len(),
            1,
            "one canonical completion, not a second publication"
        );
        assert_eq!(merges[0]["approval_event_id"], reviews[1]["event_id"]);
        assert_eq!(merges[0]["approved_source_ref"], source);
        assert_eq!(merges[0]["target_ref_before"], baseline);
        assert_eq!(merges[0]["target_ref_after"], source);
        assert!(settled.state.is_completed());
        assert_eq!(
            git(
                h._dir.path(),
                &["rev-parse", &format!("refs/heads/{FULL_TARGET}")]
            ),
            source
        );
    }
    if !reject_publication {
        // Negative API controls use a capability issued by the real child launch.
        // It stays local to this fixture and is never printed or reported.
        let connection = rusqlite::Connection::open(&h.api.config.database_path).unwrap();
        let capability: String = connection.query_row(
            "SELECT capability_token FROM merge_request_review_grants WHERE workspace_id=?1 AND merge_request_id=?2 LIMIT 1",
            rusqlite::params![TEST_WORKSPACE_ID, mr_id], |row| row.get(0),
        ).unwrap();
        let owner = &final_mr["worker_assignment"]["worker"];
        let coder = RuntimeWorkerRef::new(
            owner["runtime_id"].as_str().unwrap(),
            owner["worker_id"].as_str().unwrap(),
        );
        let unknown_input = json!({"capability_token":"unknown-fixture-credential","decision":"approve","body":"Must not save","findings":[]});
        let foreign_input = json!({"capability_token":capability,"decision":"approve","body":"Must not save","findings":[]});
        let (unknown_status, unknown_body) = connected_authorization_post(
            &h.backend_url,
            &h.identity,
            &coder,
            &format!("/api/w/{TEST_WORKSPACE_ID}/merge-requests/{mr_id}/reviews"),
            &unknown_input,
        )
        .await;
        let (foreign_status, foreign_body) = connected_authorization_post(
            &h.backend_url,
            &h.identity,
            &coder,
            &format!("/api/w/{TEST_WORKSPACE_ID}/merge-requests/foreign-fixture-mr/reviews"),
            &foreign_input,
        )
        .await;
        assert_eq!(unknown_status, StatusCode::CONFLICT);
        assert_eq!(foreign_status, StatusCode::CONFLICT);
        assert!(
            unknown_body
                .get("review_attempt")
                .is_none_or(Value::is_null)
        );
        assert!(
            foreign_body
                .get("review_attempt")
                .is_none_or(Value::is_null)
        );
        assert!(!foreign_body.to_string().contains(&capability));
        // Compare generic diagnostics without formatting a capability-bearing
        // request into an assertion failure or a retained test artifact.
        assert!(unknown_body == foreign_body);
        assert_eq!(store.get_by_id(TEST_WORKSPACE_ID, mr_id).unwrap(), settled);
        assert_eq!(
            store.publications(TEST_WORKSPACE_ID, mr_id).unwrap(),
            publications
        );
    }
    if move_target {
        // Publication has already settled as rejected. This independent target
        // edit does not race an in-flight attempt and never republishes source.
        assert!(reject_publication);
        let (_, target_root) = temp_workdir(&h, "attempt-independent-target").await;
        fs::write(
            target_root.join("TARGET_ONLY.txt"),
            "independent target work\n",
        )
        .unwrap();
        git(&target_root, &["add", "TARGET_ONLY.txt"]);
        git(
            &target_root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "feat: target-only work",
            ],
        );
        fs::remove_file(h._dir.path().join(".git/hooks/update")).unwrap();
        git(
            &target_root,
            &["push", "origin", &format!("HEAD:refs/heads/{FULL_TARGET}")],
        );
        let target_after = git(&target_root, &["rev-parse", "HEAD"]);
        assert_ne!(target_after, baseline);
        assert_ne!(target_after, source);
        let observed = ok(
            &h,
            "GET",
            &format!("/api/w/{TEST_WORKSPACE_ID}/merge-requests/{mr_id}?view=summary"),
            Value::Null,
        )
        .await;
        assert_eq!(observed["source"]["ref"], source);
        assert_eq!(observed["target"]["ref"], target_after);
        assert_eq!(observed["summary"]["review_status"], "approved");
        assert_saved(
            &observed,
            reviews[1],
            ReviewDecision::Approve,
            ReviewSnapshotState::Current,
        );
        let unchanged =
            serde_json::to_value(store.get_by_id(TEST_WORKSPACE_ID, mr_id).unwrap()).unwrap();
        assert_eq!(events_of(&unchanged, "review_requested"), requests);
        assert_eq!(events_of(&unchanged, "review"), reviews);
        assert!(events_of(&unchanged, "merge").is_empty());
        assert_eq!(
            store.publications(TEST_WORKSPACE_ID, mr_id).unwrap(),
            publications
        );
    }
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), source);
    assert!(git(&root, &["status", "--porcelain"]).is_empty());
    assert_eq!(historical_publications(&h), historical);
}

// Local Git + SQLite: a blocked comment must not gate a merge. If both
// writes fail, only the original submission can still report the confirmed update.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn confirmed_target_survives_merge_and_diagnostic_write_failures() {
    crate::restore_test_environment::require_restore_test_environment();
    for (fail_merge, fail_comment) in [(false, true), (true, false), (true, true)] {
        let (finished, mut completion) = tokio::sync::mpsc::channel(1);
        let h = ConnectedWorkerHarness::start(AttemptModel {
            duplicate_control: false,
            problem: fail_merge.then_some((
                "Target confirmed at approved source; merge recording failed",
                !fail_comment,
            )),
            finished,
            emitted: Default::default(),
        })
        .await;
        let store = merge_request_store(&h.api, TEST_WORKSPACE_ID).unwrap();
        let db = rusqlite::Connection::open(&h.api.config.database_path).unwrap();
        for (blocked, kind) in [(fail_merge, "merge"), (fail_comment, "comment")] {
            if blocked {
                db.execute_batch(&format!("CREATE TRIGGER fail_{kind} BEFORE INSERT ON merge_request_thread_events WHEN NEW.kind='{kind}' AND EXISTS (SELECT 1 FROM merge_request_thread_events WHERE kind='review' AND merge_request_id=NEW.merge_request_id) BEGIN SELECT RAISE(ABORT,'private-storage-detail'); END;")).unwrap();
            }
        }
        let fixture = launch_fixture(&h, false, None).await;
        let shown = tokio::time::timeout(LIMIT, completion.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let id = shown["merge_request_id"].as_str().unwrap();
        let read = ok(
            &h,
            "GET",
            &format!("/api/w/{TEST_WORKSPACE_ID}/merge-requests/{id}?view=detail"),
            Value::Null,
        )
        .await;
        assert_eq!(read["target"]["ref"], fixture.source);
        assert!(!read.to_string().contains("private-storage-detail"));
        let mr = store.get_by_id(TEST_WORKSPACE_ID, id).unwrap();
        assert_eq!(mr.state.is_completed(), !fail_merge);
        let saved = serde_json::to_value(mr).unwrap();
        assert_eq!(events_of(&saved, "review_requested").len(), 2);
        assert_eq!(events_of(&saved, "review").len(), 2);
        assert_eq!(events_of(&saved, "merge").len(), usize::from(!fail_merge));
        assert_eq!(
            events_of(&saved, "comment")
                .iter()
                .filter(|e| e["body"]
                    .as_str()
                    .unwrap()
                    .contains("Automatic Git publication"))
                .count(),
            usize::from(fail_merge && !fail_comment)
        );
        assert_eq!(
            git(
                h._dir.path(),
                &["rev-parse", &format!("refs/heads/{FULL_TARGET}")]
            ),
            fixture.source
        );
        // Once storage is available again, the signed completion route can
        // record the existing Git result. Replay rechecks current authority.
        if fail_merge && fail_comment {
            db.execute_batch("DROP TRIGGER fail_merge; DROP TRIGGER fail_comment;")
                .unwrap();
            let path = format!("/api/w/{TEST_WORKSPACE_ID}/merge-requests/{id}/complete");
            let owner = &shown["worker_assignment"];
            let coder = RuntimeWorkerRef::new(
                owner["worker"]["runtime_id"].as_str().unwrap(),
                owner["worker"]["worker_id"].as_str().unwrap(),
            );
            let completion = json!({
                "operation_id":"record-existing-target",
                "expected_owner_operation_id":owner["operation_id"],
                "approval_event_id":events_of(&saved,"review")[1]["event_id"],
                "expected_source_ref":fixture.source,
            });
            let record = || {
                connected_authorization_post(
                    &h.backend_url,
                    &h.identity,
                    &coder,
                    &path,
                    &completion,
                )
            };
            let (status, result) = record().await;
            assert_eq!(status, StatusCode::OK, "{result}");
            let (status, replay) = record().await;
            assert_eq!(status, StatusCode::OK, "{replay}");
            let recorded = store.get_by_id(TEST_WORKSPACE_ID, id).unwrap();
            let event = recorded.merged_result().unwrap();
            assert_eq!(result["event_id"], event.event_id);
            assert_eq!(replay["event_id"], event.event_id);
            assert_eq!(event.target_ref_after, fixture.source);
            super::super::super::chat_tests::adopt_subject_policy(
                &h.api,
                &h.owner,
                &fixture.subject,
                "{}",
                "{}",
            )
            .await;
            let (status, error) = record().await;
            assert!(
                status.is_client_error(),
                "revoked completion replay: {status} {error}"
            );
        }
        assert_eq!(
            fs::read_to_string(h._dir.path().join(".git/attempt-target-push-count")).unwrap(),
            "attempt\n"
        );
    }
}

// Unlike the verdict-rejection controls, exercise publication recovery with
// no duplicate submission. Each fixture owns its own DB and bare target.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn automatic_publication_reconciles_success_and_rejection_without_resubmission() {
    run_attempts(false, false, false).await;
    run_attempts(true, true, false).await;
}

// Observe the actual attachment locks on the Runtime side of the HTTP calls.
// Discard one successful response only after Git has returned to the router.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn publication_fences_attachment_changes_through_the_runtime_reply() {
    use axum::response::IntoResponse;
    use runtime_api::{
        RUNTIME_ROUTE_REPOSITORY_PUBLICATIONS_PUBLISH as PUBLISH,
        RUNTIME_ROUTE_REPOSITORY_REFS_OBSERVE as OBSERVE,
    };
    use std::{collections::HashMap, sync::OnceLock};
    type Locks = Arc<Mutex<HashMap<RuntimeWorkerRef, Arc<tokio::sync::Mutex<()>>>>>;
    crate::restore_test_environment::require_restore_test_environment();
    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        None,
        StaleBinding,
        LostReply,
        RemoteError,
    }
    for (reject, fault, expected) in [
        (false, Fault::None, None),
        (
            true,
            Fault::None,
            Some((
                "Not published: Git rejected the exact publication ref",
                true,
            )),
        ),
        (
            false,
            Fault::StaleBinding,
            Some(("Not dispatched: Runtime authorization failed", true)),
        ),
        (
            false,
            Fault::LostReply,
            Some(("Publication unknown: response unavailable", true)),
        ),
        (
            false,
            Fault::RemoteError,
            Some(("Publication unknown: response unavailable", true)),
        ),
    ] {
        let (finished, mut completion) = tokio::sync::mpsc::channel(1);
        let database = Arc::new(OnceLock::<PathBuf>::new());
        let registry = Arc::new(OnceLock::<Locks>::new());
        let probes = Arc::new(Mutex::new(Vec::new()));
        let model = AttemptModel {
            duplicate_control: false,
            problem: expected,
            finished,
            emitted: Default::default(),
        };
        let h = ConnectedWorkerHarness::start_prepared_layers(model, None, |r| r, |_| {}, {
            let database = database.clone();
            let registry = registry.clone();
            let probes = probes.clone();
            move |router| {
                router.layer(axum::middleware::from_fn(
                    move |req: axum::extract::Request, next: axum::middleware::Next| {
                        let database = database.clone();
                        let registry = registry.clone();
                        let probes = probes.clone();
                        async move {
                            let path = req.uri().path().to_owned();
                            let reply = next.run(req).await;
                            if matches!(path.as_str(), OBSERVE | PUBLISH)
                                && let Some(locks) = registry.get()
                            {
                                let held = locks
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .filter_map(|(worker, lock)| {
                                        lock.try_lock().is_err().then_some(worker.clone())
                                    })
                                    .collect::<Vec<_>>();
                                probes.lock().unwrap().push((path.clone(), held));
                            }
                            if path == OBSERVE && reply.status().is_success()
                                && let Some(database) = database.get()
                            {
                                // Replace the connection after observing the approved target,
                                // before the Backend can sign the publication request.
                                let (parts, body) = reply.into_parts();
                                let bytes = axum::body::to_bytes(body, 65536).await.unwrap();
                                let observed: Value = serde_json::from_slice(&bytes).unwrap();
                                if observed["selector"].as_str().unwrap().ends_with(FULL_TARGET) {
                                    let db = rusqlite::Connection::open(database).unwrap();
                                    db.execute("UPDATE workspace_runtime_bindings
                                        SET binding_id='private-replacement:' || binding_id
                                        WHERE workspace_id=?1 AND binding_id NOT LIKE 'private-replacement:%'
                                        AND (SELECT count(*) FROM merge_request_thread_events WHERE kind='review')=2
                                        AND (SELECT kind FROM merge_request_thread_events ORDER BY sequence DESC LIMIT 1)='review'", [TEST_WORKSPACE_ID]).unwrap();
                                }
                                return axum::response::Response::from_parts(parts, axum::body::Body::from(bytes));
                            }
                            if path == PUBLISH {
                                match fault {
                                    Fault::LostReply => return StatusCode::BAD_GATEWAY.into_response(),
                                    Fault::RemoteError => return (StatusCode::BAD_GATEWAY, axum::Json(json!({"error": {
                                        "code": "workspace_runtime_authorization_stale",
                                        "message": "private-remote-detail"
                                    }}))).into_response(),
                                    _ => {}
                                }
                            }
                            reply
                        }
                    },
                ))
            }
        })
        .await;
        assert!(registry.set(h.api.workdir_session_locks.clone()).is_ok());
        if fault == Fault::StaleBinding {
            let _ = merge_request_store(&h.api, TEST_WORKSPACE_ID).unwrap();
            database.set(h.api.config.database_path.clone()).unwrap();
            // Restore the fixture for the signed Show following submission.
            rusqlite::Connection::open(database.get().unwrap()).unwrap().execute_batch(
                "CREATE TRIGGER restore_binding AFTER INSERT ON merge_request_thread_events
                    WHEN NEW.kind='comment' BEGIN
                    UPDATE workspace_runtime_bindings SET binding_id=substr(binding_id, length('private-replacement:')+1)
                    WHERE binding_id LIKE 'private-replacement:%'; END;"
            ).unwrap();
        }
        let fixture = launch_fixture(&h, reject, None).await;
        let shown = tokio::time::timeout(LIMIT, completion.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let owner = &shown["worker_assignment"]["worker"];
        let worker = RuntimeWorkerRef::new(
            owner["runtime_id"].as_str().unwrap(),
            owner["worker_id"].as_str().unwrap(),
        );
        let probes = probes.lock().unwrap();
        assert_eq!(events_of(&shown, "review").len(), 2);
        assert!(!shown.to_string().contains("private-remote-detail"));
        assert!(!shown.to_string().contains("private-replacement"));
        if fault == Fault::StaleBinding {
            assert_eq!(shown["target"]["ref"], fixture.baseline);
            assert!(!probes.iter().any(|(path, _)| path == PUBLISH));
            continue;
        }
        assert_eq!(probes.iter().filter(|(path, _)| path == PUBLISH).count(), 1);
        let index = probes.iter().position(|(path, _)| path == PUBLISH).unwrap();
        // The last provider read before publication is the target observation
        // after source resolution. No connection change can start at either point.
        assert_eq!(probes[index - 1].0, OBSERVE);
        assert!(probes[index - 1].1.contains(&worker));
        assert!(probes[index].1.contains(&worker));
        assert!(
            current_worker_session_lock(&h.api, &worker)
                .try_lock_owned()
                .is_ok()
        );
        if matches!(fault, Fault::LostReply | Fault::RemoteError) {
            assert_eq!(shown["target"]["ref"], fixture.source);
            assert!(events_of(&shown, "merge").is_empty());
        }
    }
}

// Change only the local checkout after the second grant, before the approval
// POST. A clean remote source alone must not cause a Runtime publication.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn changed_checkout_preserves_the_preflight_reason_without_dispatch() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    crate::restore_test_environment::require_restore_test_environment();
    for (dirty, reason) in [
        (true, "Not dispatched: source Workdir not confirmed clean"),
        (
            false,
            "Not dispatched: source Workdir selector or HEAD mismatch",
        ),
    ] {
        let (finished, mut completion) = tokio::sync::mpsc::channel(1);
        let model = AttemptModel {
            duplicate_control: false,
            problem: Some((reason, true)),
            finished,
            emitted: Default::default(),
        };
        let posts = Arc::new(AtomicUsize::new(0));
        let publishes = Arc::new(AtomicUsize::new(0));
        let (arrived, mut approval) = tokio::sync::mpsc::channel(1);
        let h = ConnectedWorkerHarness::start_prepared_layers(
            model,
            None,
            move |router| {
                router.layer(axum::middleware::from_fn(
                    move |req: axum::extract::Request, next: axum::middleware::Next| {
                        let posts = posts.clone();
                        let arrived = arrived.clone();
                        async move {
                            if req.method() == axum::http::Method::POST
                                && req.uri().path().ends_with("/reviews")
                                && posts.fetch_add(1, Ordering::SeqCst) == 1
                            {
                                let (release, ready) = tokio::sync::oneshot::channel();
                                arrived.send(release).await.unwrap();
                                tokio::time::timeout(LIMIT, ready).await.unwrap().unwrap();
                            }
                            next.run(req).await
                        }
                    },
                ))
            },
            |_| {},
            |router| {
                let count = publishes.clone();
                router.layer(axum::middleware::from_fn(
                    move |req: axum::extract::Request, next: axum::middleware::Next| {
                        if req.uri().path()
                            == runtime_api::RUNTIME_ROUTE_REPOSITORY_PUBLICATIONS_PUBLISH
                        {
                            count.fetch_add(1, Ordering::SeqCst);
                        }
                        next.run(req)
                    },
                ))
            },
        )
        .await;
        let fixture = launch_fixture(&h, false, None).await;
        let release = tokio::time::timeout(LIMIT, approval.recv())
            .await
            .unwrap()
            .unwrap();
        if dirty {
            fs::write(fixture.root.join("untracked.txt"), "dirty").unwrap();
        } else {
            git(&fixture.root, &["switch", "-c", "wrong-selector"]);
        }
        release.send(()).unwrap();
        let shown = tokio::time::timeout(LIMIT, completion.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(shown["target"]["ref"], fixture.baseline);
        assert_eq!(publishes.load(Ordering::SeqCst), 0);
    }
}
