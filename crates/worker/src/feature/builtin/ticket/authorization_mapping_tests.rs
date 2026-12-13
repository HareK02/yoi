//! Real Ticket native/domain adapters, with only the Host transport substituted.
use super::*;
use crate::worker::{WorkspaceClientError, WorkspaceResponse};
use std::sync::atomic::{AtomicUsize, Ordering};
use workdir::authorization::{
    HostAuthorizationClassification as C, HostAuthorizationFailure as F,
    HostAuthorizationReason as R,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rejection {
    Denied,
    Unavailable,
    InvalidResponse,
    Rejected403,
    MissingDiagnostic,
    RequestProse,
    UnavailableProse,
}
impl Rejection {
    const ALL: [Self; 7] = [
        Self::Denied,
        Self::Unavailable,
        Self::InvalidResponse,
        Self::Rejected403,
        Self::MissingDiagnostic,
        Self::RequestProse,
        Self::UnavailableProse,
    ];
}
#[derive(Debug)]
struct HostClient {
    rejection: Rejection,
    effects: AtomicUsize,
    checks: AtomicUsize,
}
impl WorkspaceClient for HostClient {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn kind(&self) -> &str {
        "authorization-channel-fixture"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if !request.path.ends_with("/authorization/check")
            && !request.path.ends_with("/authorization/bound-check")
        {
            self.effects.fetch_add(1, Ordering::SeqCst);
            return Err(WorkspaceClientError::Request(
                "unexpected Backend dispatch".into(),
            ));
        }
        self.checks.fetch_add(1, Ordering::SeqCst);
        match self.rejection {
            Rejection::RequestProse => {
                return Err(WorkspaceClientError::Request(
                    "proxy says HTTP status 403: denied".into(),
                ));
            }
            Rejection::UnavailableProse => {
                return Err(WorkspaceClientError::Unavailable(
                    "Host unavailable; HTTP status 403: unrelated".into(),
                ));
            }
            _ => {}
        }
        let status = if self.rejection == Rejection::Unavailable {
            503
        } else {
            403
        };
        let mut error = server_api::RepositoryApiError::new(
            status,
            "Authorization",
            "HTTP status 403 in untrusted detail",
            vec![],
        );
        error.authorization = match self.rejection {
            Rejection::Denied => Some(F::local(C::Denied, R::HostDenied)),
            Rejection::Unavailable => Some(F::local(C::Unavailable, R::HostUnavailable)),
            _ => None,
        };
        let body = match self.rejection {
            Rejection::InvalidResponse => "not JSON; HTTP status 403".into(),
            Rejection::Rejected403 => "{}".into(),
            _ => serde_json::to_string(&error).unwrap(),
        };
        Ok(WorkspaceResponse {
            content_type: Some("application/json".into()),
            status,
            body,
        })
    }
}
fn context() -> WipCallContext {
    WipCallContext {
        execution: ToolExecutionContext::direct(),
        security_context: "test-worker".into(),
        result_namespaces: Default::default(),
    }
}
fn args(value: Value) -> BTreeMap<String, WipValue> {
    let WipValue::Record(fields) = json_to_wip(&value).unwrap() else {
        panic!("record arguments")
    };
    fields
}
fn assert_rejection(
    result: Result<WipOperationOutput, WipOperationError>,
    rejection: Rejection,
    surface: &str,
    has_dispatch_receipt: bool,
) {
    match (rejection == Rejection::Denied, result) {
        (
            true,
            Err(WipOperationError::Protocol(ProtocolError {
                code: ProtocolErrorCode::PermissionDenied,
                ..
            })),
        ) => {}
        (
            false,
            Err(WipOperationError::Protocol(ProtocolError {
                code: ProtocolErrorCode::Internal,
                ..
            })),
        ) if has_dispatch_receipt => {}
        (false, Err(WipOperationError::OutcomeUnknown(_))) if !has_dispatch_receipt => {}
        (_, Err(WipOperationError::Protocol(error))) => {
            panic!("{rejection:?}/{surface}: wrong protocol settlement {error:?}")
        }
        (_, Ok(_)) => panic!("{rejection:?}/{surface}: unexpected success"),
        _ => panic!("{rejection:?}/{surface}: wrong error channel"),
    }
}
#[tokio::test]
async fn native_and_legacy_authorization_channels_do_not_parse_status_prose() {
    for rejection in Rejection::ALL {
        let client = Arc::new(HostClient {
            rejection,
            effects: AtomicUsize::new(0),
            checks: AtomicUsize::new(0),
        });
        // Exercise the actual JSON decoder, including untyped rejection with status403.
        let error = client
            .authorize_operation(
                "ticket.query",
                &server_api::authorization::PermissionResource::Workspace {
                    workspace_id: "workspace".into(),
                },
            )
            .unwrap_err();
        if matches!(
            rejection,
            Rejection::Rejected403 | Rejection::MissingDiagnostic
        ) {
            assert!(matches!(
                error,
                WorkspaceClientError::AuthorizationRejected { status: 403 }
            ));
        } else {
            assert_eq!(
                error.is_authorization_denial(),
                rejection == Rejection::Denied
            );
        }
        let collection = TicketCollectionWipHandler {
            tools: operation_map(
                native_ticket_tools(client.clone(), TicketFeatureAccess::workspace_authoring())
                    .unwrap(),
            ),
            collection_route: "/tickets".into(),
            merge_request_route: "/merge-requests".into(),
            observations: Arc::new(Mutex::new(TicketObservationState::default())),
        };
        for (operation, input) in [
            ("create", json!({"content":{"title":"Create"}})),
            ("query", json!({})),
            (
                "notification_diagnostics",
                json!({"filter":{"ticket":"/tickets/T-1"}}),
            ),
        ] {
            assert_rejection(
                collection.call(operation, &args(input), context()).await,
                rejection,
                operation,
                true,
            );
        }
        let item = TicketItemWipHandler {
            tools: operation_map(
                native_ticket_tools(client.clone(), TicketFeatureAccess::workspace_authoring())
                    .unwrap(),
            ),
            ticket_reference: "T-1".into(),
            collection_route: "/tickets".into(),
            merge_request_route: "/merge-requests".into(),
            observations: Arc::new(Mutex::new(TicketObservationState::default())),
        };
        item.observations
            .lock()
            .unwrap()
            .content_digests
            .insert("T-1".into(), "observed".into());
        for (operation, input) in [
            ("read", json!({})),
            (
                "tags_set",
                json!({"operation_key":"set-1","tags":[],"observed":{"tags":[]}}),
            ),
            ("assignment_tracking_query", json!({})),
        ] {
            assert_rejection(
                item.call(operation, &args(input), context()).await,
                rejection,
                operation,
                true,
            );
        }
        // Also cover direct legacy domain adapters without relying on the WIP path to select them.
        for error in [
            authorize_ticket_operation(client.as_ref(), "ticket.create").unwrap_err(),
            authorize_ticket_item(client.as_ref(), "ticket.read", &TicketIdOrSlug::from("T-1"))
                .unwrap_err(),
        ] {
            let mapped = map_ticket_tool_error(ticket::tool::backend_error("legacy", error));
            assert_rejection(Err(mapped), rejection, "legacy domain", false);
        }
        assert!(
            client.checks.load(Ordering::SeqCst) >= 9,
            "each path must reach live Host preflight"
        );
        assert_eq!(
            client.effects.load(Ordering::SeqCst),
            0,
            "no Backend effect after any preflight failure"
        );
    }
}
#[test]
fn backend_rest_rejection_is_not_reclassified_as_host_preflight() {
    let error = ticket::tool::backend_error(
        "Backend",
        TicketError::Conflict("request failed with HTTP status 403: Backend refused".into()),
    );
    assert!(matches!(error, ToolError::ExecutionFailed(_)));
    assert!(matches!(
        map_ticket_tool_error(error),
        WipOperationError::Protocol(ProtocolError {
            code: ProtocolErrorCode::PermissionDenied,
            ..
        })
    ));
}
