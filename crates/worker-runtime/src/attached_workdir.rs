//! Runtime-owned Workspace proxy for file, command, checkout and scope operations.
//!
//! The opener is bound to an authenticated Worker's client. Fresh attachment admission resolves
//! the current durable source immediately; restored handles defer that step until first use.
//! Every dispatch pins that connection again at the Backend boundary. Neither the Worker nor a
//! delegated router constructs execution transport.

use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use workdir::http::{
    WorkdirSessionOperation as Operation, WorkdirSessionOperationResult as ResultValue,
};
use workdir::{
    CheckedFilesystemCapacityRequest, CommandHandle, CommandOutput, CommandOutputRequest,
    CommandRequest, CommandStatus, EditRequest, EditResult, FilesystemCapacityRequest,
    FilesystemCapacityResult, GlobRequest, GlobResult, GrepRequest, GrepResult, ListRequest,
    ListResult, ReadBytesRequest, ReadBytesResult, ReadRequest, ReadResult, StatRequest,
    StatResult, Workdir, WorkdirAttachmentSessionOpener, WorkdirAttachmentSessionRequest,
    WorkdirError, WorkdirScopeAuthorizationRequest, WorkdirScopeOverlapRequest, WorkdirSession,
    WorkdirSessionCapabilities, WorkdirSessionHandle, WriteRequest, WriteResult,
};
use worker::{WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceRequestMethod};

#[cfg(test)]
mod tests;

#[derive(Debug)]
pub(crate) struct WorkspaceAttachmentOpener {
    client: Arc<dyn WorkspaceClient>,
}

impl WorkspaceAttachmentOpener {
    pub(crate) fn new(client: Arc<dyn WorkspaceClient>) -> Arc<Self> {
        Arc::new(Self { client })
    }

    /// The Backend must still own the exact active dispatch, even for a route
    /// that needs no remote source. This does not open a provider session.
    pub(crate) fn authorize_managed_admission(
        &self,
        child: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<(), WorkdirError> {
        let workspace = self
            .client
            .workspace_id()
            .ok_or_else(|| WorkdirError::Unavailable("Workspace identity is unavailable".into()))?;
        match self.request_managed_source(workspace.as_ref(), child, false)? {
            None => Ok(()),
            Some(_) => Err(WorkdirError::Transport(
                "unexpected prepared source proof".into(),
            )),
        }
    }

    fn request_managed_source(
        &self,
        workspace: &str,
        child: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
        prepare_source: bool,
    ) -> Result<Option<server_api::worker_workdirs::ManagedWorkerWorkdirPreparedSource>, WorkdirError>
    {
        let response = self
            .client
            .execute(WorkspaceRequest::json(
                WorkspaceRequestMethod::Post,
                format!(
                    "/api/w/{}/workers/self/workdir-attachments/managed-source",
                    encode_path_segment(workspace)
                ),
                serde_json::to_string(
                    &server_api::worker_workdirs::ManagedWorkerWorkdirSourceRequest {
                        child: child.clone(),
                        prepare_source,
                    },
                )
                .map_err(|_| WorkdirError::InvalidArgument("invalid source request".into()))?,
            ))
            .map_err(workspace_workdir_error)?;
        if !response.is_success() {
            return Err(WorkdirError::Denied(
                "managed source was not authorized for this call".into(),
            ));
        }
        serde_json::from_str(&response.body)
            .map_err(|_| WorkdirError::Transport("invalid managed Workdir admission proof".into()))
    }

    /// Prepare an authenticated Runtime child through the Host's current call.
    /// This handle pins the prospective connection lifetime and cannot perform
    /// operations before the Host commits it. The Host retains the complete
    /// provider session and returns only its coordinate projection.
    pub(crate) fn prepare_managed(
        &self,
        runtime_id: &str,
        worker_id: &str,
        reservation: &runtime_api::WorkerWorkdirRouteReservationRequest,
        previous_connection_id: Option<&str>,
    ) -> Result<WorkdirSessionHandle, WorkdirError> {
        let workspace = self
            .client
            .workspace_id()
            .ok_or_else(|| WorkdirError::Unavailable("Workspace identity is unavailable".into()))?;
        let desired = reservation
            .request
            .logical_workdir_attachments
            .iter()
            .find(|item| item.alias == reservation.alias)
            .ok_or_else(|| {
                WorkdirError::InvalidArgument("disconnect has no prepared source".into())
            })?;
        let proof = self
            .request_managed_source(workspace.as_ref(), &reservation.request, true)?
            .ok_or_else(|| WorkdirError::Transport("missing prepared source proof".into()))?;
        if proof.workspace_id != workspace
            || proof.target.runtime_id != runtime_id
            || proof.target.worker_id != worker_id
            || proof.runtime_child_id != reservation.request.request_id
            || proof.alias != reservation.alias.as_str()
            || proof.connection.working_directory_id != desired.working_directory_id
            || proof.connection.capabilities != desired.capabilities
            || proof.connection.connection_id.is_empty()
            || proof
                .previous_connection
                .as_ref()
                .map(|previous| previous.connection_id.as_str())
                != previous_connection_id
            || proof
                .environment
                .capabilities
                .intersection(desired.capabilities)
                != desired.capabilities
        {
            return Err(WorkdirError::Conflict(
                "prepared source proof does not match the reserved child".into(),
            ));
        }
        let environment = proof.environment;
        Ok(WorkspaceAttachedWorkdirSession::opened(
            self.client.clone(),
            proof.alias,
            proof.connection.working_directory_id,
            desired.capabilities,
            WorkspaceAttachmentSource {
                connection_id: proof.connection.connection_id,
                environment,
            },
        ))
    }
}

impl WorkspaceAttachmentOpener {
    /// Saved identity is not source admission. Only first use (including an explicit
    /// managed replacement) resolves current authority and pins its connection.
    pub(crate) fn deferred(
        &self,
        request: WorkdirAttachmentSessionRequest,
    ) -> WorkdirSessionHandle {
        Arc::new(WorkspaceAttachedWorkdirSession {
            client: self.client.clone(),
            target_workdir: request.alias.to_string(),
            workdir: Workdir::new(&request.working_directory_id),
            capabilities: request.capabilities,
            request,
            source: OnceLock::new(),
            opening: Mutex::new(()),
            closed: AtomicBool::new(false),
        })
    }

    fn resolve_source(
        &self,
        request: &WorkdirAttachmentSessionRequest,
    ) -> Result<WorkspaceAttachmentSource, WorkdirError> {
        let workspace = self
            .client
            .workspace_id()
            .ok_or_else(|| WorkdirError::Unavailable("Workspace identity is unavailable".into()))?;
        let mut offset = 0;
        loop {
            let response = self
                .client
                .execute(WorkspaceRequest::get(format!(
                    "/api/w/{}/workers/self/workdir-attachments?limit=100&offset={offset}",
                    encode_path_segment(workspace),
                )))
                .map_err(workspace_workdir_error)?;
            if !response.is_success() {
                // Inventory has a RepositoryApiError contract, not a session-operation cause.
                // Accept only its JSON shape; never copy Backend prose into a session error.
                let valid_error =
                    response.content_type.as_deref().is_some_and(|media| {
                        media.split(';').next().is_some_and(|media| {
                            media.trim().eq_ignore_ascii_case("application/json")
                        })
                    }) && serde_json::from_str::<server_api::RepositoryApiError>(&response.body)
                        .is_ok();
                if !valid_error {
                    return Err(WorkdirError::Transport(format!(
                        "Workdir attachment inventory failure could not be verified (HTTP {})",
                        response.status,
                    ))
                    .with_failure_reason(workdir::WorkdirFailureReason::HttpResponseInvalid));
                }
                let message = format!(
                    "Workdir attachment inventory failed (HTTP {})",
                    response.status
                );
                return Err(match response.status {
                    401 | 403 => WorkdirError::Denied(message.into()),
                    _ => WorkdirError::Transport(message),
                });
            }
            let page: server_api::CurrentWorkerWorkdirAttachmentListResponse =
                serde_json::from_str(&response.body).map_err(|_| {
                    WorkdirError::Transport(
                        "Current Workdir attachment response could not be verified".into(),
                    )
                })?;
            if page.workspace_id != workspace {
                return Err(WorkdirError::Transport(
                    "Workdir attachment Workspace did not match".into(),
                ));
            }
            if let Some(item) = page
                .items
                .into_iter()
                .find(|item| item.alias == request.alias.as_str())
            {
                if item.working_directory_id != request.working_directory_id
                    || item.connection_id.is_empty()
                    || request
                        .expected_connection_id
                        .as_ref()
                        .is_some_and(|expected| expected != &item.connection_id)
                {
                    return Err(WorkdirError::Conflict(
                        "Workdir attachment connection changed before opening".into(),
                    ));
                }
                let response = self
                    .client
                    .execute(WorkspaceRequest::json(
                        WorkspaceRequestMethod::Post,
                        format!(
                            "/api/w/{}/workers/self/workdir-session/open",
                            encode_path_segment(workspace)
                        ),
                        serde_json::to_string(
                            &workdir::workspace::WorkspaceWorkdirSessionOpenRequest {
                                target_workdir: request.alias.to_string(),
                                expected_connection_id: item.connection_id.clone(),
                            },
                        )
                        .map_err(|error| WorkdirError::InvalidArgument(error.to_string()))?,
                    ))
                    .map_err(workspace_workdir_error)?;
                if !response.is_success() {
                    return Err(match response.status {
                        401 | 403 => {
                            WorkdirError::Denied("Current provider source is unavailable".into())
                        }
                        409 => WorkdirError::Conflict("Current provider connection changed".into()),
                        _ => WorkdirError::Unavailable(
                            "Current provider source could not be opened".into(),
                        ),
                    });
                }
                let mut environment: workdir::WorkdirSessionEnvironment =
                    serde_json::from_str(&response.body).map_err(|_| {
                        WorkdirError::Transport(
                            "Current provider environment could not be verified".into(),
                        )
                    })?;
                let capabilities = request
                    .capabilities
                    .intersection(item.capabilities)
                    .intersection(environment.capabilities);
                environment.capabilities = capabilities;
                return Ok(WorkspaceAttachmentSource {
                    connection_id: item.connection_id,
                    environment,
                });
            }
            match page.next_offset {
                Some(next) if next > offset => offset = next,
                Some(_) => {
                    return Err(WorkdirError::Transport(
                        "Workdir attachment pagination did not advance".into(),
                    ));
                }
                None => {
                    return Err(WorkdirError::Unavailable(
                        "Workdir attachment is no longer available".into(),
                    ));
                }
            }
        }
    }
}

impl WorkdirAttachmentSessionOpener for WorkspaceAttachmentOpener {
    fn open(
        &self,
        request: WorkdirAttachmentSessionRequest,
    ) -> Result<WorkdirSessionHandle, WorkdirError> {
        let source = self.resolve_source(&request)?;
        Ok(WorkspaceAttachedWorkdirSession::opened(
            self.client.clone(),
            request.alias.to_string(),
            request.working_directory_id,
            request.capabilities,
            source,
        ))
    }
}

#[derive(Debug)]
struct WorkspaceAttachmentSource {
    connection_id: String,
    environment: workdir::WorkdirSessionEnvironment,
}

#[derive(Debug)]
struct WorkspaceAttachedWorkdirSession {
    client: Arc<dyn WorkspaceClient>,
    target_workdir: String,
    workdir: Workdir,
    capabilities: WorkdirSessionCapabilities,
    request: WorkdirAttachmentSessionRequest,
    source: OnceLock<WorkspaceAttachmentSource>,
    opening: Mutex<()>,
    closed: AtomicBool,
}

impl WorkspaceAttachedWorkdirSession {
    fn opened(
        client: Arc<dyn WorkspaceClient>,
        alias: String,
        workdir_id: String,
        capabilities: WorkdirSessionCapabilities,
        source: WorkspaceAttachmentSource,
    ) -> WorkdirSessionHandle {
        Arc::new(Self {
            client,
            request: WorkdirAttachmentSessionRequest {
                alias: workdir::WorkdirAttachmentAlias::new(&alias)
                    .expect("validated attachment alias"),
                working_directory_id: workdir_id.clone(),
                expected_connection_id: Some(source.connection_id.clone()),
                capabilities,
                environment: None,
            },
            target_workdir: alias,
            workdir: Workdir::new(workdir_id),
            capabilities,
            source: OnceLock::from(source),
            opening: Mutex::new(()),
            closed: AtomicBool::new(false),
        })
    }

    fn source(&self) -> Result<&WorkspaceAttachmentSource, WorkdirError> {
        let _opening = self
            .opening
            .lock()
            .map_err(|_| WorkdirError::Unavailable("Workdir source lock unavailable".into()))?;
        if self.closed.load(Ordering::Acquire) {
            return Err(WorkdirError::SessionClosed);
        }
        if self.source.get().is_none() {
            let source = WorkspaceAttachmentOpener {
                client: self.client.clone(),
            }
            .resolve_source(&self.request)?;
            // Failed opens are not cached. A successful lifetime is never silently
            // rebound after detach/reuse, even if a later operation is refused.
            self.source
                .set(source)
                .expect("source initialization is serialized");
        }
        Ok(self.source.get().expect("source initialized"))
    }

    fn operate(&self, operation: Operation) -> Result<ResultValue, WorkdirError> {
        let reference =
            workdir::diagnostic::current().unwrap_or_else(workdir::diagnostic::OperationRef::fresh);
        self.operate_with_reference(operation, reference)
            .map_err(|error| error.with_operation_ref(reference))
    }

    fn operate_with_reference(
        &self,
        operation: Operation,
        reference: workdir::diagnostic::OperationRef,
    ) -> Result<ResultValue, WorkdirError> {
        let source = self.source()?;
        let workspace = self
            .client
            .workspace_id()
            .ok_or_else(|| WorkdirError::Unavailable("Workspace identity is unavailable".into()))?;
        let expected_operation = workdir::failure::WorkdirFailureOperation::from(&operation);
        let request = WorkspaceRequest::json(
            WorkspaceRequestMethod::Post,
            format!(
                "/api/w/{}/workers/self/workdir-session/operations",
                encode_path_segment(workspace)
            ),
            serde_json::to_string(
                &workdir::workspace::WorkspaceWorkdirSessionOperationRequest {
                    operation_ref: Some(reference),
                    target_workdir: self.target_workdir.clone(),
                    expected_connection_id: source.connection_id.clone(),
                    operation,
                },
            )
            .map_err(|error| {
                WorkdirError::Transport(format!(
                    "failed to encode Workspace Workdir operation: {error}"
                ))
            })?,
        );
        let response = self
            .client
            .execute(request)
            .map_err(workspace_workdir_error)?;
        if !response.is_success() {
            let error = server_api::WorkdirHttpApiError::decode_received(
                response.status,
                response.content_type.as_deref().unwrap_or(""),
                response.body.as_bytes(),
            )
            .map_err(|_| {
                WorkdirError::Transport(format!(
                    "Workspace Workdir failure response could not be verified (HTTP {})",
                    response.status,
                ))
                .with_failure_reason(workdir::WorkdirFailureReason::HttpResponseInvalid)
            })?;
            // A decoded UUID is safe syntax, not proof that it belongs to this request.
            // Reject a foreign correlation before publishing audit receipts or causes.
            if error
                .legacy()
                .operation_ref
                .is_some_and(|received| received != reference)
                || error
                    .details()
                    .and_then(|details| details.operation_ref)
                    .is_some_and(|received| received != reference)
            {
                return Err(WorkdirError::Transport(
                    "Workspace Workdir failure reference did not match".into(),
                )
                .with_failure_reason(workdir::WorkdirFailureReason::HttpResponseInvalid));
            }
            if error.details().is_some_and(|details| {
                details.operation != expected_operation
                    && details.operation != workdir::failure::WorkdirFailureOperation::SessionOpen
            }) {
                return Err(WorkdirError::Transport(
                    "Workspace Workdir failure operation did not match".into(),
                )
                .with_failure_reason(workdir::WorkdirFailureReason::OperationResultMismatch));
            }
            let legacy = error.legacy();
            notify_workdir_audit_failures(&legacy.audit_failures);
            if let Some(details) = error.details() {
                return Err(workdir::http::WorkdirTransportError {
                    host_authorization: details.host_authorization,
                    code: details.classification,
                    message: "Workspace Workdir operation failed".into(),
                    denial_reason: details.denial_reason,
                    failure_reason: details.failure_reason,
                    operation_ref: Some(reference),
                }
                .into_workdir_error());
            }
            return Err(match legacy.code {
                Some(code) => workdir::http::WorkdirTransportError {
                    host_authorization: legacy.host_authorization,
                    code,
                    message: "Workspace Workdir operation failed".into(),
                    denial_reason: legacy.denial_reason,
                    failure_reason: legacy.failure_reason,
                    operation_ref: Some(reference),
                }
                .into_workdir_error(),
                None => WorkdirError::Transport(format!(
                    "Workspace Workdir operation failed with HTTP {}",
                    response.status
                )),
            });
        }
        let response: workdir::http::WorkdirSessionOperationResponse =
            serde_json::from_str(&response.body).map_err(|_| {
                WorkdirError::Transport(
                    "failed to decode Workspace Workdir operation result".into(),
                )
            })?;
        notify_workdir_audit_failures(&response.audit_failures);
        Ok(response.result)
    }

    fn mismatch(expected: &str) -> WorkdirError {
        WorkdirError::Transport(format!(
            "Workspace Backend returned a mismatched Workdir operation result; expected {expected}"
        ))
    }
}

// Audit delivery is independent of the operation return. Never resend a side effect for audit loss.
fn notify_workdir_audit_failures(failures: &[workdir::http::WorkdirAuditFailure]) {
    use sha2::Digest;
    for failure in failures {
        workdir::audit::notify(failure.clone());
        let operation_id_hash = sha2::Sha256::digest(failure.operation_id.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        tracing::error!(event = "external_workdir_audit_failed", operation_id_hash,
            audit_stage = ?failure.stage, audit_reason = ?failure.reason,
            operation_outcome = ?failure.operation_outcome,
            "External Workdir audit persistence failed; operation result is independent; do not resend");
    }
}

fn workspace_workdir_error(error: WorkspaceClientError) -> WorkdirError {
    match error {
        WorkspaceClientError::Unavailable(message) => WorkdirError::Unavailable(message),
        other => WorkdirError::Transport(other.to_string()),
    }
}

fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

#[async_trait]
impl WorkdirSession for WorkspaceAttachedWorkdirSession {
    fn workdir(&self) -> &Workdir {
        &self.workdir
    }
    fn attachment_connection_id(&self) -> Option<&str> {
        self.source
            .get()
            .map(|source| source.connection_id.as_str())
    }
    fn backend_owned_attachment_connection(&self) -> Option<&str> {
        // This is an explicit managed-source operation, not environment/history
        // reconstruction. Resolve even an unused restored route before replacement.
        self.source()
            .ok()
            .map(|source| source.connection_id.as_str())
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.source.get().map_or(self.capabilities, |source| {
            self.capabilities
                .intersection(source.environment.capabilities)
        })
    }
    fn environment(&self) -> workdir::WorkdirSessionEnvironment {
        let mut environment = self.source.get().map(|source| source.environment.clone()).unwrap_or_else(|| {
            let mut environment = workdir::WorkdirSessionEnvironment::root(self.capabilities);
            environment.restrictions.push("Deferred Workspace source: current authority and scope are checked on first use and every operation".into());
            environment
        });
        environment.capabilities = self.capabilities();
        environment
    }
    async fn authorize_scope_path(
        &self,
        request: WorkdirScopeAuthorizationRequest,
    ) -> Result<(), WorkdirError> {
        match self.operate(Operation::AuthorizeScope(request))? {
            ResultValue::AuthorizeScope => Ok(()),
            _ => Err(Self::mismatch("authorize_scope")),
        }
    }
    async fn scope_rules_overlap(
        &self,
        request: WorkdirScopeOverlapRequest,
    ) -> Result<bool, WorkdirError> {
        match self.operate(Operation::ScopeRulesOverlap(request))? {
            ResultValue::ScopeRulesOverlap { overlaps } => Ok(overlaps),
            _ => Err(Self::mismatch("scope_rules_overlap")),
        }
    }
    async fn checkout_observe(
        &self,
        path: workdir::WorkdirPath,
    ) -> Result<workdir::CheckoutObservation, WorkdirError> {
        match self.operate(Operation::CheckoutObserve(path.clone()))? {
            ResultValue::CheckoutObserve(mut result)
                if result.path == path
                    && !result.validator.is_empty()
                    && result.validator.len() <= 256 =>
            {
                result.capabilities = result.capabilities.intersection(self.capabilities());
                Ok(result)
            }
            _ => Err(Self::mismatch("checkout_observe")),
        }
    }
    async fn checkout_execute(
        &self,
        request: workdir::CheckoutRequest,
    ) -> Result<workdir::CheckoutResult, WorkdirError> {
        let cap = request.operation.capability();
        if !self.capabilities().supports(cap) {
            return Err(WorkdirError::Unsupported(cap));
        }
        let target = request.target.clone();
        let mutation = cap != workdir::WorkdirSessionCapability::Read;
        match self.operate(Operation::CheckoutExecute(request)) {
            Ok(ResultValue::CheckoutExecute(mut result))
                if result.observation.path == target
                    && !result.observation.validator.is_empty()
                    && result.observation.validator.len() <= 256
                    && matches!(
                        (&result.output, cap),
                        (
                            workdir::CheckoutOutput::Read(_),
                            workdir::WorkdirSessionCapability::Read
                        ) | (
                            workdir::CheckoutOutput::Write(_),
                            workdir::WorkdirSessionCapability::Write
                        ) | (
                            workdir::CheckoutOutput::Edit(_),
                            workdir::WorkdirSessionCapability::Edit
                        )
                    ) =>
            {
                result.observation.capabilities = result
                    .observation
                    .capabilities
                    .intersection(self.capabilities());
                Ok(result)
            }
            Ok(_) if mutation => Err(WorkdirError::OutcomeUnknown(
                "mismatched checkout mutation response".into(),
            )),
            Ok(_) => Err(Self::mismatch("checkout_execute")),
            Err(error)
                if matches!(error.classification_source(), WorkdirError::Unavailable(_))
                    && error.host_authorization().is_some_and(|diagnostic| {
                        diagnostic.is_consistent()
                            && diagnostic.classification
                                == workdir::authorization::HostAuthorizationClassification::Unavailable
                            && error.failure_reason() == Some(diagnostic.failure_reason())
                    }) =>
            {
                // A validated Host failure precedes provider dispatch, unlike a lost mutation result.
                Err(error)
            }
            Err(error)
                if mutation
                    && matches!(
                        error.classification_source(),
                        WorkdirError::Transport(_) | WorkdirError::Unavailable(_)
                    ) =>
            {
                let outcome = WorkdirError::OutcomeUnknown(
                    "checkout mutation response lost; inspect effects before retry".into(),
                );
                let outcome = match error.failure_reason() {
                    Some(reason) => outcome.with_failure_reason(reason),
                    None => outcome,
                };
                Err(match error.operation_ref() {
                    Some(reference) => outcome.with_operation_ref(reference),
                    None => outcome,
                })
            }
            Err(error) => Err(error),
        }
    }
    async fn checkout_search(
        &self,
        request: workdir::CheckoutSearchRequest,
    ) -> Result<workdir::CheckoutSearchResult, WorkdirError> {
        use workdir::{
            CheckoutSearchOperation as Op, CheckoutSearchResult as SearchResult,
            WorkdirSessionCapability as Cap,
        };
        let cap = match &request.operation {
            Op::List(_) => Cap::Read,
            Op::Glob(_) => Cap::Glob,
            Op::Grep(_) => Cap::Grep,
        };
        if !self.capabilities().supports(cap) {
            return Err(WorkdirError::Unsupported(cap));
        }
        match self.operate(Operation::CheckoutSearch(request))? {
            ResultValue::CheckoutSearch(result)
                if matches!(
                    (&result, cap),
                    (SearchResult::List(_), Cap::Read)
                        | (SearchResult::Glob(_), Cap::Glob)
                        | (SearchResult::Grep(_), Cap::Grep)
                ) =>
            {
                Ok(result)
            }
            _ => Err(Self::mismatch("checkout_search")),
        }
    }
    async fn filesystem_capacity(
        &self,
        request: FilesystemCapacityRequest,
    ) -> Result<FilesystemCapacityResult, WorkdirError> {
        match self.operate(Operation::FilesystemCapacity(request))? {
            ResultValue::FilesystemCapacity(result) => Ok(result),
            _ => Err(Self::mismatch("filesystem_capacity")),
        }
    }

    async fn checked_filesystem_capacity(
        &self,
        request: CheckedFilesystemCapacityRequest,
    ) -> Result<FilesystemCapacityResult, WorkdirError> {
        match self.operate(Operation::CheckedFilesystemCapacity(request))? {
            ResultValue::CheckedFilesystemCapacity(result) => Ok(result),
            _ => Err(Self::mismatch("checked_filesystem_capacity")),
        }
    }

    async fn stat(&self, request: StatRequest) -> Result<StatResult, WorkdirError> {
        match self.operate(Operation::Stat(request))? {
            ResultValue::Stat(result) => Ok(result),
            _ => Err(Self::mismatch("stat")),
        }
    }
    async fn read(&self, request: ReadRequest) -> Result<ReadResult, WorkdirError> {
        match self.operate(Operation::Read(request))? {
            ResultValue::Read(result) => Ok(result),
            _ => Err(Self::mismatch("read")),
        }
    }
    async fn read_bytes(&self, request: ReadBytesRequest) -> Result<ReadBytesResult, WorkdirError> {
        match self.operate(Operation::ReadBytes(request))? {
            ResultValue::ReadBytes(result) => Ok(result),
            _ => Err(Self::mismatch("read_bytes")),
        }
    }
    async fn write(&self, request: WriteRequest) -> Result<WriteResult, WorkdirError> {
        match self.operate(Operation::Write(request))? {
            ResultValue::Write(result) => Ok(result),
            _ => Err(Self::mismatch("write")),
        }
    }
    async fn edit(&self, request: EditRequest) -> Result<EditResult, WorkdirError> {
        match self.operate(Operation::Edit(request))? {
            ResultValue::Edit(result) => Ok(result),
            _ => Err(Self::mismatch("edit")),
        }
    }
    async fn list(&self, request: ListRequest) -> Result<ListResult, WorkdirError> {
        match self.operate(Operation::List(request))? {
            ResultValue::List(result) => Ok(result),
            _ => Err(Self::mismatch("list")),
        }
    }
    async fn glob(&self, request: GlobRequest) -> Result<GlobResult, WorkdirError> {
        match self.operate(Operation::Glob(request))? {
            ResultValue::Glob(result) => Ok(result),
            _ => Err(Self::mismatch("glob")),
        }
    }
    async fn grep(&self, request: GrepRequest) -> Result<GrepResult, WorkdirError> {
        match self.operate(Operation::Grep(request))? {
            ResultValue::Grep(result) => Ok(result),
            _ => Err(Self::mismatch("grep")),
        }
    }
    async fn start_command(&self, request: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        match self.operate(Operation::CommandStart(request))? {
            ResultValue::CommandStart(result) => Ok(result),
            _ => Err(Self::mismatch("command_start")),
        }
    }
    async fn command_status(&self, handle: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        match self.operate(Operation::CommandStatus(handle))? {
            ResultValue::CommandStatus(result) => Ok(result),
            _ => Err(Self::mismatch("command_status")),
        }
    }
    async fn command_output(
        &self,
        request: CommandOutputRequest,
    ) -> Result<CommandOutput, WorkdirError> {
        match self.operate(Operation::CommandOutput(request))? {
            ResultValue::CommandOutput(result) => Ok(result),
            _ => Err(Self::mismatch("command_output")),
        }
    }
    async fn cancel_command(&self, handle: CommandHandle) -> Result<(), WorkdirError> {
        match self.operate(Operation::CommandCancel(handle))? {
            ResultValue::CommandCancel => Ok(()),
            _ => Err(Self::mismatch("command_cancel")),
        }
    }
    async fn close(&self) -> Result<(), WorkdirError> {
        let _opening = self
            .opening
            .lock()
            .map_err(|_| WorkdirError::Unavailable("Workdir source lock unavailable".into()))?;
        self.closed.store(true, Ordering::Release);
        Ok(())
    }
}
