use super::*;
use crate::worker::{WorkspaceClientError, WorkspaceResponse};
use server_api::authorization::{
    OperationAuthorizationRequest, PermissionResource, ScopedPermission,
};

pub(in crate::feature::builtin::ticket) fn denial_body(message: &str) -> String {
    use workdir::authorization::{
        HostAuthorizationClassification, HostAuthorizationFailure, HostAuthorizationReason,
    };
    let mut error = server_api::RepositoryApiError::new(403, "Forbidden", message, vec![]);
    error.authorization = Some(HostAuthorizationFailure::local(
        HostAuthorizationClassification::Denied,
        HostAuthorizationReason::HostDenied,
    ));
    serde_json::to_string(&error).unwrap()
}

// Component connection: real Tools/native WIP and WorkspaceClient authorization
// forwarding; the Host HTTP boundary evaluates exact operation/resource grants.
#[derive(Debug)]
pub(in crate::feature::builtin::ticket) struct AuthorizedClient {
    pub grants: Mutex<Vec<ScopedPermission>>,
    pub authorizations: Mutex<Vec<OperationAuthorizationRequest>>,
    pub requests: Mutex<Vec<WorkspaceRequest>>,
    response: Value,
}
impl AuthorizedClient {
    pub fn new(response: Value) -> Arc<Self> {
        Arc::new(Self {
            grants: Mutex::new(vec![]),
            authorizations: Mutex::new(vec![]),
            requests: Mutex::new(vec![]),
            response,
        })
    }
    pub fn grant(&self, operation: &str, resource: PermissionResource) {
        self.grants.lock().unwrap().push(ScopedPermission {
            operation: operation.into(),
            resource,
        });
    }
}
impl WorkspaceClient for AuthorizedClient {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn kind(&self) -> &str {
        "authorized-ticket-fixture"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if request.path == "/api/w/workspace/authorization/check" {
            let auth: OperationAuthorizationRequest =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            let requested = ScopedPermission {
                operation: auth.operation.clone(),
                resource: auth.resource.clone(),
            };
            let allowed = self
                .grants
                .lock()
                .unwrap()
                .iter()
                .any(|grant| grant.covers(&requested));
            self.authorizations.lock().unwrap().push(auth);
            return Ok(WorkspaceResponse {
                content_type: Some("application/json".into()),
                status: if allowed { 200 } else { 403 },
                body: if allowed {
                    json!({"scope": requested.resource}).to_string()
                } else {
                    denial_body("not granted")
                },
            });
        }
        self.requests.lock().unwrap().push(request);
        Ok(WorkspaceResponse {
            content_type: Some("application/json".into()),
            status: 200,
            body: self.response.to_string(),
        })
    }
}
pub(in crate::feature::builtin::ticket) fn ticket(id: &str) -> PermissionResource {
    PermissionResource::Ticket {
        workspace_id: "workspace".into(),
        ticket_id: id.into(),
    }
}
