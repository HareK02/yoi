//! Connect native checkout, Host authorization, WIP completion and saved Tool results.
use super::*;
use agen::llm_client::event::{Event, ResponseStatus, StatusEvent};
use server_api::authorization::PermissionResource;
use session_store::{FsStore, LogEntry, LoggedHistoryEntry, Store};
use workdir::authorization::{
    HostAuthorizationClassification as Classification, HostAuthorizationFailure,
    HostAuthorizationReason as Reason, HostAuthorizationVerification as Verification,
};
use workdir::diagnostic::OperationRef;

use crate::checkout::race_tests::HookedSession;
use crate::file_operation::Contract;
use crate::worker::{WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceResponse};

const PATH: &str = "/checkouts/main/sample.txt";
const ATTACHMENT: &str = "synthetic-private-attachment";
const WRITE_ID: &str = "checkout-fixture-write";

#[derive(Debug, Clone, Copy)]
enum Case {
    Success,
    Denied,
    AuthorizationUnknown,
    AuthorizationUnavailable,
    ReplyLost,
}

#[derive(Debug)]
struct CheckoutAuthority {
    case: Case,
    write_checks: AtomicUsize,
    request_ref: OperationRef,
}

impl WorkspaceClient for CheckoutAuthority {
    fn workspace_id(&self) -> Option<&str> {
        Some("synthetic-workspace")
    }

    fn kind(&self) -> &str {
        "synthetic-checkout-authority"
    }

    fn is_available(&self) -> bool {
        true
    }

    fn execute(&self, _: WorkspaceRequest) -> Result<WorkspaceResponse, WorkspaceClientError> {
        panic!("only the synthetic authorization boundary should be called")
    }

    fn authorize_operation_scope(
        &self,
        operation: &str,
        resource: &PermissionResource,
    ) -> Result<Option<PermissionResource>, WorkspaceClientError> {
        assert!(
            matches!(resource, PermissionResource::Workdir { working_directory_id, .. } if working_directory_id == ATTACHMENT)
        );
        if operation == "filesystem.read" {
            return Ok(None);
        }
        assert_eq!(operation, "filesystem.write");
        self.write_checks.fetch_add(1, Ordering::SeqCst);
        let (classification, reason, verification) = match self.case {
            Case::Success | Case::ReplyLost => return Ok(None),
            Case::Denied => (
                Classification::Denied,
                Reason::HostDenied,
                Verification::RequestVerified,
            ),
            Case::AuthorizationUnknown => (
                Classification::OutcomeUnknown,
                Reason::OutcomeUnknown,
                Verification::Unverified,
            ),
            Case::AuthorizationUnavailable => (
                Classification::Unavailable,
                Reason::HostUnavailable,
                Verification::Unverified,
            ),
        };
        Err(WorkspaceClientError::AuthorizationFailed(
            HostAuthorizationFailure {
                classification,
                reason,
                verification,
                request_ref: Some(self.request_ref),
            },
        ))
    }
}

fn invocation(contract: Contract, arguments: Json) -> String {
    let reference = contract.reference();
    json!({"path": PATH, "interface": {"scope": reference.scope, "name": reference.name},
           "operation": contract.operation(), "arguments": arguments})
    .to_string()
}

fn check_error_text(case: Case, summary: &str, content: Option<&str>, request_ref: OperationRef) {
    let visible = format!("{summary}\n{}", content.unwrap_or_default());
    assert!(!visible.contains(ATTACHMENT));
    assert!(!visible.contains("synthetic-private-provider-detail"));
    assert!(summary.contains("Operation reference:"));
    match case {
        Case::Denied => {
            assert!(visible.contains("host_authorization_denied"));
            assert!(visible.contains(&request_ref.to_string()));
            assert!(!summary.contains("do not automatically resend"));
        }
        Case::AuthorizationUnknown | Case::AuthorizationUnavailable => {
            assert!(summary.contains("was not dispatched"));
            let reason = match case {
                Case::AuthorizationUnknown => Reason::OutcomeUnknown,
                _ => Reason::HostUnavailable,
            };
            assert!(visible.contains(reason.as_str()));
            assert!(visible.contains(&request_ref.to_string()));
            assert!(!summary.contains("Checkout result unknown"), "{summary}");
            assert!(!summary.contains("effects may have occurred"), "{summary}");
        }
        Case::ReplyLost => {
            assert!(summary.contains("do not automatically resend"));
            assert!(!summary.contains("was not dispatched"));
            assert!(!visible.contains(&request_ref.to_string()));
        }
        Case::Success => unreachable!(),
    }
}

async fn run_case(case: Case) {
    let files = tempfile::tempdir().unwrap();
    let file = files.path().join("sample.txt");
    std::fs::write(&file, "before\n").unwrap();
    let provider = HookedSession::with_write_reply_loss(&files, matches!(case, Case::ReplyLost));
    let authority = Arc::new(CheckoutAuthority {
        case,
        write_checks: AtomicUsize::new(0),
        request_ref: OperationRef::fresh(),
    });
    let router = Arc::new(workdir::WorkdirSessionRouter::new());
    router
        .attach(
            workdir::WorkdirAttachmentAlias::new("main").unwrap(),
            crate::authorized_workdir::authorized_workdir_session(
                provider.clone(),
                authority.clone(),
                ATTACHMENT.into(),
            ),
        )
        .unwrap();
    let mut mounts = WipMountRegistry::new();
    crate::checkout::mount_checkouts(&mut mounts, router, tools::Tracker::new(), true, false)
        .unwrap();
    let completed = || {
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        })
    };
    let model = NativeImageClient {
        events: Arc::new(Mutex::new(VecDeque::from([
            vec![
                Event::tool_use_start(0, WRITE_ID, "Invoke"),
                Event::tool_input_delta(
                    0,
                    &invocation(Contract::Write, json!({"content":"after\n"})),
                ),
                Event::tool_use_stop(0),
                completed(),
            ],
            vec![completed()],
        ]))),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let mut engine = Engine::new(model.clone());
    let runtime =
        install_wip_mode_with_mounts(&mut engine, "checkout-dispatch-test".into(), mounts).unwrap();
    runtime
        .prepare_call_observations(PATH.into(), true)
        .await
        .unwrap();
    let tools = engine.tool_server_handle();
    tools.flush_pending();
    tools
        .call_tool(
            "Invoke",
            &invocation(Contract::ReadLines, json!({})),
            ToolExecutionContext::direct(),
        )
        .await
        .unwrap();
    assert_eq!(authority.write_checks.load(Ordering::SeqCst), 0);
    assert_eq!(provider.writes(), 0);

    let logs = tempfile::tempdir().unwrap();
    let store = FsStore::new(logs.path()).unwrap();
    let session = session_store::new_session_id();
    let segment = session_store::new_segment_id();
    let sink = store.clone();
    engine.on_history_append(move |item| {
        if matches!(item, agen::Item::ToolResult { call_id, .. } if call_id == WRITE_ID) {
            sink.append(
                session,
                segment,
                &LogEntry::AnnotatedToolResult {
                    ts: 1,
                    entry: LoggedHistoryEntry {
                        item: session_store::LoggedItem::from(item),
                        metadata: session_store::LoggedSessionHistoryMetadata {
                            input_metadata: None,
                            entry_id: session_store::LoggedSessionHistoryEntryId::new(),
                            origin: session_store::LoggedSessionHistoryOrigin::LegacyUnknown,
                            derivation: None,
                        },
                    },
                },
            )
            .unwrap();
        }
        Ok(())
    });
    let mut history = agen::History::new();
    assert!(matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.run(&mut history, "write once")
        )
        .await
        .expect("checkout Invoke did not settle")
        .result,
        agen::EngineRunExit::Finished
    ));
    let changed = matches!(case, Case::Success | Case::ReplyLost);
    assert_eq!(authority.write_checks.load(Ordering::SeqCst), 1);
    assert_eq!(provider.writes(), usize::from(changed));
    assert_eq!(
        std::fs::read_to_string(file).unwrap(),
        if changed { "after\n" } else { "before\n" }
    );

    let audit = runtime.audit();
    assert_eq!(audit.len(), 2, "one prior Read and one Write");
    assert_eq!(audit[1].operation, "write");
    assert_eq!(audit[1].path, PATH);
    {
        let state = runtime.state.lock().unwrap();
        let records = state.client.call_history(&state.session).unwrap();
        assert_eq!(records.len(), 2);
        let outcome = &records.back().unwrap().outcome;
        match (case, outcome) {
            (Case::Success, CallOutcome::Success(_)) => {
                assert_eq!(audit[1].outcome, WipAuditOutcome::Success)
            }
            (Case::Denied, CallOutcome::ProtocolFailure(error)) => {
                assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
                assert_eq!(audit[1].outcome, WipAuditOutcome::Rejected);
            }
            (
                Case::AuthorizationUnknown | Case::AuthorizationUnavailable,
                CallOutcome::ProtocolFailure(error),
            ) => {
                assert_eq!(error.code, ProtocolErrorCode::Internal);
                assert!(error.message.contains("not dispatched"), "{error:?}");
                assert_eq!(audit[1].outcome, WipAuditOutcome::ProviderNotDispatched);
            }
            (Case::ReplyLost, CallOutcome::Unknown { .. }) => {
                assert_eq!(audit[1].outcome, WipAuditOutcome::OutcomeUnknown)
            }
            (case, outcome) => panic!("unexpected public WIP completion for {case:?}: {outcome:?}"),
        }
    }
    assert_eq!(runtime.metrics().operation_round_trips, 2);
    let saved = history
        .items()
        .find(|item| matches!(item, agen::Item::ToolResult { call_id, .. } if call_id == WRITE_ID))
        .unwrap();
    let agen::Item::ToolResult {
        summary,
        content,
        is_error,
        attachments,
        ..
    } = saved
    else {
        unreachable!()
    };
    assert_eq!(*is_error, !matches!(case, Case::Success));
    assert!(attachments.is_empty());
    if *is_error {
        check_error_text(case, summary, content.as_deref(), authority.request_ref);
    }
    let entries = store.read_all(session, segment).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        session_store::collect_state(&entries).history.as_slice(),
        std::slice::from_ref(saved)
    );
    assert!(
        model.requests.lock().unwrap()[1]
            .items
            .iter()
            .any(|item| item == saved)
    );
}

#[tokio::test]
async fn checkout_dispatch_success() {
    run_case(Case::Success).await;
}

#[tokio::test]
async fn checkout_dispatch_formal_denial() {
    run_case(Case::Denied).await;
}

#[tokio::test]
async fn checkout_dispatch_authorization_unknown_does_not_enter_provider() {
    run_case(Case::AuthorizationUnknown).await;
    run_case(Case::AuthorizationUnavailable).await;
}

#[tokio::test]
async fn checkout_dispatch_reply_lost_after_effect_stays_unknown() {
    run_case(Case::ReplyLost).await;
}
