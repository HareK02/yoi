//! Operation and result boundaries between Runtime and execution backends.
//!
//! Lifecycle operation IDs identify durable reconciliation; they are not interchangeable with
//! controller command IDs or Submit/Notify request IDs. Catalog Idle/Stopped status alone does
//! not determine input acceptance. Submit/Notify success rests on their durable receipts,
//! not transport enqueueing or connection closure. Lost responses do not imply no effects;
//! operation-specific unknown/settlement rules still apply.

use crate::catalog::{
    ConfigBundleRef, ProfileSelector, RepositoryRefObservation, RepositoryRefObservationRequest,
    WorkingDirectoryRepositoryAccessRequest, WorkingDirectoryRequest, WorkingDirectoryStatus,
    WorkspaceApiRef,
};
use crate::config_bundle::ConfigBundle;
use crate::error::RuntimeError;
use crate::identity::WorkerRef;
use crate::interaction::WorkerInput;
#[cfg(feature = "ws-server")]
use crate::observation::WorkerObservationEvent;
use crate::working_directory::{WorkingDirectoryBinding, WorkingDirectoryDiagnostic};
use protocol::control_failure::RuntimeControlCause;
use protocol::{Method, UploadedFileRef};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[cfg(feature = "ws-server")]
use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
#[cfg(feature = "ws-server")]
use std::sync::Mutex;
use workdir::WorkdirSessionHandle;

/// In-process Host admission for one route change. The source must already be
/// authorized for this Worker, with inherited/provider restrictions intact.
/// This is intentionally not a wire DTO or a provider-opening request.
#[derive(Clone)]
pub struct WorkerWorkdirRouteChange {
    pub request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    pub alias: workdir::WorkdirAttachmentAlias,
    pub expected_route_generation: Option<u64>,
    pub source: Option<(WorkdirSessionHandle, workdir::WorkdirPath)>,
}

/// Execution operation that produced a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerExecutionOperation {
    Spawn,
    Restore,
    Input,
    UploadFile,
    DeleteUploadedFile,
    ProtocolMethod,
    Stop,
    Cancel,
}

/// Stable identity of one Runtime lifecycle operation across retries and restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkerLifecycleOperationId(uuid::Uuid);

impl WorkerLifecycleOperationId {
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7())
    }
}

impl Default for WorkerLifecycleOperationId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for WorkerLifecycleOperationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Evidence that a Submit request reached the durable Worker session boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSubmissionAck {
    pub submission_request_id: String,
    pub submission_id: String,
    pub disposition: protocol::SubmissionDisposition,
    #[serde(default)]
    pub outcome: protocol::SubmissionOutcome,
}

/// Evidence that a notification request reached the durable Worker session boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerNotificationAck {
    pub notification_request_id: String,
}

/// Actual execution-owner termination, not Backend Host drain, writer revocation,
/// disposable-resource cleanup, or completion of the owning domain operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerExecutionTermination {
    pub scope: WorkerExecutionTerminationScope,
    pub worker_ref: WorkerRef,
    pub stop_operation_id: WorkerLifecycleOperationId,
    pub execution_id: uuid::Uuid,
    pub shutdown_command_id: Option<u64>,
    /// Matching durable acknowledgements observed by this execution owner;
    /// absence does not establish that another submission was unaccepted.
    pub submissions: Vec<WorkerSubmissionAck>,
    /// Nonempty failures leave Feature scope termination/cleanup unconfirmed,
    /// even though the Controller and adapter-owned tasks have joined.
    pub feature_failures: Vec<WorkerFeatureShutdownFailure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerExecutionTerminationScope {
    Controller,
    UnpublishedStartupCandidate,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerFeatureShutdownFailure {
    pub category: worker::hook::HookErrorCategory,
    pub diagnostic: String,
}

impl WorkerExecutionTermination {
    pub(crate) fn joined_startup_candidate(
        worker_ref: WorkerRef,
        stop_operation_id: WorkerLifecycleOperationId,
        execution_id: uuid::Uuid,
    ) -> Self {
        Self {
            scope: WorkerExecutionTerminationScope::UnpublishedStartupCandidate,
            worker_ref,
            stop_operation_id,
            execution_id,
            shutdown_command_id: None,
            submissions: Vec::new(),
            feature_failures: Vec::new(),
        }
    }

    pub fn confirms_scope_shutdown(
        &self,
        worker_ref: &WorkerRef,
        operation_id: WorkerLifecycleOperationId,
    ) -> bool {
        &self.worker_ref == worker_ref
            && self.stop_operation_id == operation_id
            && self.feature_failures.is_empty()
    }
}

/// Typed execution result class. Results are transient operation outcomes and
/// are not persisted as Worker lifecycle authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerExecutionResult {
    pub operation: WorkerExecutionOperation,
    pub outcome: WorkerExecutionOutcome,
    /// Safe cause selected by the execution owner; absence carries no inferred cause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_cause: Option<RuntimeControlCause>,
    /// Controller admission evidence only; never Run or maintenance completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<protocol::WorkerCommandResult>,
    /// Actual Controller targeted or observed by this operation. Receipt lookup
    /// does not identify the originating run of a receipt retained across restore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_state: Option<protocol::WorkerStateSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Durable acceptance, independent of a later operation failure. Receipt
    /// reconciliation can retain this on an Errored result; it is not run completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<WorkerSubmissionAck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification: Option<WorkerNotificationAck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination: Option<WorkerExecutionTermination>,
    /// Projected primary facts. Never stop, cleanup, or retry evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_failure: Option<protocol::startup_failure::StartupFailureAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secondary_failures: Vec<protocol::startup_failure::StartupSecondaryFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_resources: Option<protocol::startup_failure::StartupResourceFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_failure_persistence: Option<protocol::startup_failure::StartupPersistenceOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_io_kind: Option<protocol::startup_failure::StartupIoKind>,
}

/// Backend result class for a Worker execution operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerExecutionOutcome {
    Accepted,
    Busy,
    Rejected,
    Errored,
    Unsupported,
}

impl WorkerExecutionResult {
    /// An adapter cannot substitute transport success for Controller admission.
    pub(crate) fn require_command_acknowledgement(&mut self, kind: protocol::WorkerCommandKind) {
        if !self.is_accepted() {
            return;
        }
        match self.command.as_ref() {
            Some(protocol::WorkerCommandResult::Acknowledged { acknowledgement })
                if acknowledgement.command == kind =>
            {
                if acknowledgement.disposition != protocol::WorkerCommandDisposition::Accepted {
                    self.outcome = WorkerExecutionOutcome::Rejected;
                    self.control_cause = self
                        .command
                        .as_ref()
                        .and_then(RuntimeControlCause::from_command_result);
                    self.message = Some(format!(
                        "Controller rejected {kind:?}: {:?}",
                        acknowledgement.disposition
                    ));
                }
            }
            _ => {
                self.outcome = WorkerExecutionOutcome::Errored;
                self.control_cause = Some(RuntimeControlCause::ResultUnavailable);
                self.message = Some(format!(
                    "{kind:?} admission is unconfirmed; execution backend returned no matching Controller acknowledgement; do not retry as a fresh command"
                ));
            }
        }
    }

    pub fn accepted(operation: WorkerExecutionOperation) -> Self {
        Self {
            operation,
            outcome: WorkerExecutionOutcome::Accepted,
            control_cause: None,
            command: None,
            execution_id: None,
            worker_state: None,
            message: None,
            submission: None,
            notification: None,
            termination: None,
            startup_failure: None,
            secondary_failures: Vec::new(),
            startup_resources: None,
            startup_failure_persistence: None,
            startup_io_kind: None,
        }
    }

    pub fn with_control_cause(mut self, cause: RuntimeControlCause) -> Self {
        self.control_cause = Some(cause);
        self
    }

    pub fn with_worker_state(mut self, worker_state: protocol::WorkerStateSnapshot) -> Self {
        self.worker_state = Some(worker_state);
        self
    }

    pub fn accepted_submission(
        operation: WorkerExecutionOperation,
        submission_request_id: impl Into<String>,
        submission_id: impl Into<String>,
        disposition: protocol::SubmissionDisposition,
    ) -> Self {
        Self {
            operation,
            outcome: WorkerExecutionOutcome::Accepted,
            control_cause: None,
            command: None,
            execution_id: None,
            worker_state: None,
            message: None,
            submission: Some(WorkerSubmissionAck {
                submission_request_id: submission_request_id.into(),
                submission_id: submission_id.into(),
                disposition,
                outcome: protocol::SubmissionOutcome::Accepted,
            }),
            notification: None,
            termination: None,
            startup_failure: None,
            secondary_failures: Vec::new(),
            startup_resources: None,
            startup_failure_persistence: None,
            startup_io_kind: None,
        }
    }

    pub fn accepted_notification(
        operation: WorkerExecutionOperation,
        notification_request_id: impl Into<String>,
    ) -> Self {
        Self {
            operation,
            outcome: WorkerExecutionOutcome::Accepted,
            control_cause: None,
            command: None,
            execution_id: None,
            worker_state: None,
            message: None,
            submission: None,
            notification: Some(WorkerNotificationAck {
                notification_request_id: notification_request_id.into(),
            }),
            termination: None,
            startup_failure: None,
            secondary_failures: Vec::new(),
            startup_resources: None,
            startup_failure_persistence: None,
            startup_io_kind: None,
        }
    }

    pub fn busy(operation: WorkerExecutionOperation, message: impl Into<String>) -> Self {
        Self {
            operation,
            outcome: WorkerExecutionOutcome::Busy,
            control_cause: None,
            command: None,
            execution_id: None,
            worker_state: None,
            message: Some(message.into()),
            submission: None,
            notification: None,
            termination: None,
            startup_failure: None,
            secondary_failures: Vec::new(),
            startup_resources: None,
            startup_failure_persistence: None,
            startup_io_kind: None,
        }
    }

    pub fn rejected(operation: WorkerExecutionOperation, message: impl Into<String>) -> Self {
        Self {
            operation,
            outcome: WorkerExecutionOutcome::Rejected,
            control_cause: None,
            command: None,
            execution_id: None,
            worker_state: None,
            message: Some(message.into()),
            submission: None,
            notification: None,
            termination: None,
            startup_failure: None,
            secondary_failures: Vec::new(),
            startup_resources: None,
            startup_failure_persistence: None,
            startup_io_kind: None,
        }
    }

    pub fn errored(operation: WorkerExecutionOperation, message: impl Into<String>) -> Self {
        Self {
            operation,
            outcome: WorkerExecutionOutcome::Errored,
            control_cause: None,
            command: None,
            execution_id: None,
            worker_state: None,
            message: Some(message.into()),
            submission: None,
            notification: None,
            termination: None,
            startup_failure: None,
            secondary_failures: Vec::new(),
            startup_resources: None,
            startup_failure_persistence: None,
            startup_io_kind: None,
        }
    }

    pub fn unsupported(operation: WorkerExecutionOperation, message: impl Into<String>) -> Self {
        Self {
            operation,
            outcome: WorkerExecutionOutcome::Unsupported,
            control_cause: None,
            command: None,
            execution_id: None,
            worker_state: None,
            message: Some(message.into()),
            submission: None,
            notification: None,
            termination: None,
            startup_failure: None,
            secondary_failures: Vec::new(),
            startup_resources: None,
            startup_failure_persistence: None,
            startup_io_kind: None,
        }
    }

    pub fn with_startup_failure(
        mut self,
        failure: protocol::startup_failure::StartupFailureAttachment,
    ) -> Self {
        self.startup_failure = Some(failure);
        self
    }

    pub fn startup_failure<D: error_contract::WireDetails>(
        &self,
    ) -> Option<error_contract::DecodeFailure<D>> {
        self.startup_failure
            .as_ref()
            .map(|failure| failure.decode())
    }

    pub fn push_secondary_failure(
        &mut self,
        failure: protocol::startup_failure::StartupSecondaryFailure,
    ) {
        self.secondary_failures.push(failure);
    }

    pub fn is_accepted(&self) -> bool {
        self.outcome == WorkerExecutionOutcome::Accepted
    }

    pub fn message_or_default(&self) -> String {
        self.message
            .clone()
            .unwrap_or_else(|| format!("{:?} {:?}", self.operation, self.outcome))
    }
}

// Private one-shot synchronization at real publication boundaries. Disconnect
// releases the waiter during unwinding; timeout bounds a forgotten test owner.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct RestoreTestGate<T> {
    pub(crate) entered: std::sync::mpsc::Sender<T>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
impl<T> RestoreTestGate<T> {
    pub(crate) fn wait(self, evidence: T) {
        let _ = self.entered.send(evidence);
        assert!(
            !matches!(
                self.release
                    .recv_timeout(std::time::Duration::from_secs(30)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "publication test gate timed out"
        );
    }
}

#[cfg(all(test, feature = "ws-server"))]
#[derive(Debug)]
pub(crate) struct RestoreFlushFault {
    pub(crate) remaining_successes: usize,
    pub(crate) gate: RestoreTestGate<protocol::Event>,
    pub(crate) restored: std::sync::mpsc::Sender<Vec<protocol::Event>>,
}

/// Runtime hooks available to an execution backend for one Worker.
#[cfg(feature = "ws-server")]
type WorkerObservationPublisher = Arc<
    dyn Fn(WorkerRef, protocol::Event) -> Result<WorkerObservationEvent, RuntimeError>
        + Send
        + Sync,
>;

#[cfg(feature = "ws-server")]
#[derive(Debug)]
enum WorkerExecutionPublicationState {
    Pending(VecDeque<protocol::Event>),
    Activating(VecDeque<protocol::Event>),
    Active,
    Discarded,
}

/// Acceptance is not publication: candidates have no observation-bus sequence yet.
#[cfg(feature = "ws-server")]
#[derive(Clone, Debug)]
#[must_use]
pub enum WorkerObservationPublication {
    Buffered,
    Published(WorkerObservationEvent),
}

/// Publication boundary for protocol observations bound to Worker identity.
///
/// Restore candidates buffer events until the execution commit to the catalog succeeds.
/// Events during activation join the same queue, so publication preserves event order.
/// Discarding a candidate on rollback also suppresses its later events. This isolation prevents
/// a newly started controller from exposing a live candidate inconsistent with the settled
/// catalog; it does not prove execution cleanup.
#[derive(Clone)]
pub struct WorkerExecutionContext {
    worker_ref: WorkerRef,
    runtime_owner: Option<(WorkerLifecycleOperationId, std::sync::Weak<dyn Send + Sync>)>,
    restore_progress: Option<Arc<dyn Fn(WorkerLifecycleOperationId) + Send + Sync>>,
    restore_repair_authorizer:
        Option<Arc<dyn Fn(WorkerLifecycleOperationId) -> Result<(), RuntimeError> + Send + Sync>>,
    #[cfg(feature = "ws-server")]
    observation_publisher: WorkerObservationPublisher,
    #[cfg(feature = "ws-server")]
    observation_invalidator: Option<Arc<dyn Fn(&str) -> Result<(), RuntimeError> + Send + Sync>>,
    #[cfg(feature = "ws-server")]
    publication_state: Arc<Mutex<WorkerExecutionPublicationState>>,
    #[cfg(all(test, feature = "ws-server"))]
    flush_fault: Arc<Mutex<Option<RestoreFlushFault>>>,
}

impl WorkerExecutionContext {
    #[cfg(feature = "ws-server")]
    pub(crate) fn new(
        worker_ref: WorkerRef,
        observation_publisher: WorkerObservationPublisher,
    ) -> Self {
        Self {
            worker_ref,
            runtime_owner: None,
            restore_progress: None,
            restore_repair_authorizer: None,
            observation_publisher,
            observation_invalidator: None,
            #[cfg(test)]
            flush_fault: Arc::default(),
            publication_state: Arc::new(Mutex::new(WorkerExecutionPublicationState::Active)),
        }
    }

    #[cfg(feature = "ws-server")]
    pub(crate) fn candidate(
        worker_ref: WorkerRef,
        observation_publisher: WorkerObservationPublisher,
    ) -> Self {
        Self {
            worker_ref,
            runtime_owner: None,
            restore_progress: None,
            restore_repair_authorizer: None,
            observation_publisher,
            observation_invalidator: None,
            #[cfg(test)]
            flush_fault: Arc::default(),
            publication_state: Arc::new(Mutex::new(WorkerExecutionPublicationState::Pending(
                VecDeque::new(),
            ))),
        }
    }

    #[cfg(not(feature = "ws-server"))]
    pub(crate) fn new(worker_ref: WorkerRef) -> Self {
        Self {
            worker_ref,
            runtime_owner: None,
            restore_progress: None,
            restore_repair_authorizer: None,
        }
    }

    #[cfg(not(feature = "ws-server"))]
    pub(crate) fn candidate(worker_ref: WorkerRef) -> Self {
        Self {
            worker_ref,
            runtime_owner: None,
            restore_progress: None,
            restore_repair_authorizer: None,
        }
    }

    pub(crate) fn with_runtime_owner(
        mut self,
        owner: WorkerLifecycleOperationId,
        lifetime: std::sync::Weak<dyn Send + Sync>,
    ) -> Self {
        self.runtime_owner = Some((owner, lifetime));
        self
    }

    pub(crate) fn runtime_owner(&self) -> Option<WorkerLifecycleOperationId> {
        self.runtime_owner.as_ref().map(|(owner, _)| *owner)
    }

    pub(crate) fn belongs_to_runtime(&self, lifetime: &std::sync::Weak<dyn Send + Sync>) -> bool {
        self.runtime_owner
            .as_ref()
            .is_some_and(|(_, current)| current.ptr_eq(lifetime))
    }

    pub(crate) fn runtime_lease(&self) -> Option<Arc<dyn Send + Sync>> {
        self.runtime_owner.as_ref()?.1.upgrade()
    }

    pub(crate) fn with_restore_repair_authorizer(
        mut self,
        authorizer: Arc<
            dyn Fn(WorkerLifecycleOperationId) -> Result<(), RuntimeError> + Send + Sync,
        >,
    ) -> Self {
        self.restore_repair_authorizer = Some(authorizer);
        self
    }

    pub(crate) fn authorize_restore_source_repair(
        &self,
        operation: WorkerLifecycleOperationId,
    ) -> Result<(), RuntimeError> {
        match &self.restore_repair_authorizer {
            Some(authorizer) => authorizer(operation),
            // Direct factory/component users own their source repair separately;
            // only Runtime contexts carry a Runtime aggregate authority callback.
            None => Ok(()),
        }
    }

    pub(crate) fn with_restore_progress(
        mut self,
        progress: Arc<dyn Fn(WorkerLifecycleOperationId) + Send + Sync>,
    ) -> Self {
        self.restore_progress = Some(progress);
        self
    }

    pub(crate) fn restore_progressed(&self, operation_id: WorkerLifecycleOperationId) {
        if let Some(progress) = &self.restore_progress {
            progress(operation_id);
        }
    }

    pub fn worker_ref(&self) -> &WorkerRef {
        &self.worker_ref
    }

    #[cfg(feature = "ws-server")]
    pub(crate) fn activate_candidate(&self) -> Result<(), RuntimeError> {
        {
            let mut state = self
                .publication_state
                .lock()
                .map_err(|_| RuntimeError::StatePoisoned)?;
            match &*state {
                WorkerExecutionPublicationState::Pending(_) => {
                    let WorkerExecutionPublicationState::Pending(events) = std::mem::replace(
                        &mut *state,
                        WorkerExecutionPublicationState::Activating(VecDeque::new()),
                    ) else {
                        unreachable!()
                    };
                    *state = WorkerExecutionPublicationState::Activating(events);
                }
                WorkerExecutionPublicationState::Activating(_) => {}
                WorkerExecutionPublicationState::Active => return Ok(()),
                WorkerExecutionPublicationState::Discarded => {
                    return Err(RuntimeError::InvalidRequest(
                        "discarded Worker execution candidate cannot be activated".to_string(),
                    ));
                }
            }
        }
        loop {
            let event = {
                let mut state = self
                    .publication_state
                    .lock()
                    .map_err(|_| RuntimeError::StatePoisoned)?;
                let WorkerExecutionPublicationState::Activating(events) = &mut *state else {
                    return Ok(());
                };
                match events.pop_front() {
                    Some(event) => Some(event),
                    None => {
                        *state = WorkerExecutionPublicationState::Active;
                        None
                    }
                }
            };
            let Some(event) = event else {
                return Ok(());
            };
            #[cfg(test)]
            let fault = {
                let mut fault = self.flush_fault.lock().unwrap();
                if fault.as_ref().is_some_and(|f| f.remaining_successes == 0) {
                    fault.take()
                } else {
                    if let Some(fault) = fault.as_mut() {
                        fault.remaining_successes -= 1;
                    }
                    None
                }
            };
            #[cfg(test)]
            let mut restored = None;
            #[cfg(test)]
            let publication = if let Some(fault) = fault {
                restored = Some(fault.restored);
                fault.gate.wait(event.clone());
                Err(RuntimeError::InvalidRequest(
                    "injected buffered publication failure".into(),
                ))
            } else {
                (self.observation_publisher)(self.worker_ref.clone(), event.clone())
            };
            #[cfg(not(test))]
            let publication = (self.observation_publisher)(self.worker_ref.clone(), event.clone());
            if let Err(error) = publication {
                let mut state = self
                    .publication_state
                    .lock()
                    .map_err(|_| RuntimeError::StatePoisoned)?;
                if let WorkerExecutionPublicationState::Activating(events) = &mut *state {
                    events.push_front(event);
                    #[cfg(test)]
                    if let Some(restored) = restored {
                        let _ = restored.send(events.iter().cloned().collect());
                    }
                }
                return Err(error);
            }
        }
    }

    #[cfg(all(test, feature = "ws-server"))]
    pub(crate) fn test_fail_flush(&self, fault: RestoreFlushFault) {
        assert!(self.flush_fault.lock().unwrap().replace(fault).is_none());
    }

    #[cfg(all(test, feature = "ws-server"))]
    pub(crate) fn test_buffered_events(&self) -> Vec<protocol::Event> {
        match &*self.publication_state.lock().unwrap() {
            WorkerExecutionPublicationState::Pending(events)
            | WorkerExecutionPublicationState::Activating(events) => {
                events.iter().cloned().collect()
            }
            _ => Vec::new(),
        }
    }

    #[cfg(not(feature = "ws-server"))]
    pub(crate) fn activate_candidate(&self) -> Result<(), RuntimeError> {
        Ok(())
    }

    #[cfg(feature = "ws-server")]
    pub(crate) fn discard_candidate(&self) {
        if let Ok(mut state) = self.publication_state.lock() {
            *state = WorkerExecutionPublicationState::Discarded;
        }
    }

    #[cfg(not(feature = "ws-server"))]
    pub(crate) fn discard_candidate(&self) {}

    #[cfg(feature = "ws-server")]
    pub(crate) fn with_observation_invalidator(
        mut self,
        invalidator: Arc<dyn Fn(&str) -> Result<(), RuntimeError> + Send + Sync>,
    ) -> Self {
        self.observation_invalidator = Some(invalidator);
        self
    }

    #[cfg(feature = "ws-server")]
    pub fn invalidate_observation(&self, message: &str) -> Result<(), RuntimeError> {
        match &self.observation_invalidator {
            Some(invalidate) => invalidate(message),
            None => Ok(()),
        }
    }

    #[cfg(feature = "ws-server")]
    pub fn publish_observation(
        &self,
        payload: protocol::Event,
    ) -> Result<WorkerObservationPublication, RuntimeError> {
        let mut state = self
            .publication_state
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        match &mut *state {
            WorkerExecutionPublicationState::Pending(events)
            | WorkerExecutionPublicationState::Activating(events) => {
                events.push_back(payload.clone());
                Ok(WorkerObservationPublication::Buffered)
            }
            WorkerExecutionPublicationState::Active => {
                drop(state);
                (self.observation_publisher)(self.worker_ref.clone(), payload)
                    .map(WorkerObservationPublication::Published)
            }
            WorkerExecutionPublicationState::Discarded => Err(RuntimeError::InvalidRequest(
                "Worker execution candidate was discarded".to_string(),
            )),
        }
    }

    #[cfg(feature = "ws-server")]
    pub fn publish_protocol_event(
        &self,
        payload: protocol::Event,
    ) -> Result<WorkerObservationPublication, RuntimeError> {
        self.publish_observation(payload)
    }
}

impl fmt::Debug for WorkerExecutionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerExecutionContext")
            .field("worker_ref", &self.worker_ref)
            .finish_non_exhaustive()
    }
}

/// Request passed to a [`WorkerExecutionBackend`] when spawning a Worker.
#[derive(Clone, Debug)]
pub struct WorkerExecutionSpawnRequest {
    pub worker_ref: WorkerRef,
    pub request: crate::catalog::CreateWorkerRequest,
    pub workspace_scope: Option<crate::runtime::RuntimeWorkspaceScope>,
    pub context: WorkerExecutionContext,
    pub workdir_attachments: BTreeMap<workdir::WorkdirAttachmentAlias, WorkingDirectoryBinding>,
    pub config_bundle: Option<ConfigBundle>,
}

/// Request passed to a [`WorkerExecutionBackend`] when restoring a persisted Worker.
#[derive(Clone, Debug)]
pub struct WorkerExecutionRestoreRequest {
    pub source_repair_possible: bool,
    pub operation_id: WorkerLifecycleOperationId,
    pub worker_ref: WorkerRef,
    pub request: crate::catalog::CreateWorkerRequest,
    pub workspace_scope: Option<crate::runtime::RuntimeWorkspaceScope>,
    pub context: WorkerExecutionContext,
    pub previous_workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    pub logical_workdir_attachments: Vec<crate::catalog::LogicalWorkdirAttachment>,
    pub workdir_attachments: BTreeMap<workdir::WorkdirAttachmentAlias, WorkingDirectoryBinding>,
    /// Process-owned sessions that open providers only on a Workdir operation.
    pub deferred_workdir_sessions:
        BTreeMap<workdir::WorkdirAttachmentAlias, workdir::WorkdirSessionHandle>,
    /// One preparation binds the reconstructed Worker policy before lazy local
    /// providers may open. None inside the cell is the explicit multi/logical
    /// capability-only policy, not an unbound implicit grant.
    pub deferred_workdir_scope: Arc<std::sync::OnceLock<Option<manifest::SharedScope>>>,
    pub config_bundle: Option<ConfigBundle>,
}

/// Cold Runtime reconnects only a retained actual execution, never a new candidate.
#[derive(Clone, Debug)]
pub struct WorkerExecutionReconnectRequest {
    pub(crate) runtime_lifetime: std::sync::Weak<dyn Send + Sync>,
    pub worker_ref: WorkerRef,
    pub request: crate::catalog::CreateWorkerRequest,
    pub workspace_scope: Option<crate::runtime::RuntimeWorkspaceScope>,
    pub workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    pub logical_workdir_attachments: Vec<crate::catalog::LogicalWorkdirAttachment>,
}

/// Identity for a Stop invocation owned only by the current Runtime lifetime.
#[derive(Clone, Debug)]
pub struct WorkerExecutionStopRequest {
    pub operation_id: WorkerLifecycleOperationId,
    pub worker_ref: WorkerRef,
}

/// Runtime-side request to refresh the latest Workspace Config before Worker creation.
#[derive(Clone, Debug)]
pub struct WorkspaceConfigFetchRequest {
    pub workspace_api: WorkspaceApiRef,
    pub profile: ProfileSelector,
    pub expected: ConfigBundleRef,
    pub cached: Option<ConfigBundleRef>,
}

/// Result of a conditional Workspace Config fetch.
#[derive(Clone, Debug)]
pub enum WorkspaceConfigFetchResult {
    NotModified,
    Modified(ConfigBundle),
}

/// Backend outcome for Worker spawn/restore operations.
#[derive(Clone, Debug)]
pub enum WorkerExecutionSpawnResult {
    Connected {
        worker_state: protocol::WorkerStateSnapshot,
        workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    },
    /// A read-only preflight rejected the operation before live work started.
    Rejected(WorkerExecutionResult),
    /// Live work started, failed, and all operation-owned resources were joined/released.
    RolledBack(WorkerExecutionResult),
    /// The operation crossed the live side-effect boundary and could not prove
    /// either commit or complete cleanup. Optional state fields preserve
    /// concrete execution evidence for retry reconciliation.
    ReconciliationRequired {
        result: WorkerExecutionResult,
        worker_state: Option<protocol::WorkerStateSnapshot>,
        workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    },
    /// Legacy spawn failure. Restore implementations must use `RolledBack` or
    /// `ReconciliationRequired` after crossing their live side-effect boundary.
    Errored(WorkerExecutionResult),
}

impl WorkerExecutionSpawnResult {
    pub fn connected(
        worker_state: protocol::WorkerStateSnapshot,
        workdir_attachments: Vec<crate::catalog::WorkingDirectoryAttachmentStatus>,
    ) -> Self {
        Self::Connected {
            worker_state,
            workdir_attachments,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerSessionObservationRequest {
    pub worker_ref: WorkerRef,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerSessionHistoryRequest {
    pub worker_ref: WorkerRef,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerSessionAttachmentRequest {
    pub worker_ref: WorkerRef,
    pub session_id: String,
    pub attachment_id: String,
}

/// One real protocol connection, bound to the execution that was attached.
/// This is not a routing token and is never persisted as Worker authority.
#[cfg(feature = "ws-server")]
pub struct WorkerProtocolTransport {
    pub(crate) worker_ref: WorkerRef,
    pub snapshot: protocol::Event,
    pub events: tokio::sync::mpsc::Receiver<protocol::Event>,
    dispatch:
        Arc<dyn Fn(Method) -> Result<Vec<protocol::Event>, WorkerExecutionResult> + Send + Sync>,
    validate: Arc<dyn Fn() -> Result<(), WorkerExecutionResult> + Send + Sync>,
    stop: Option<Arc<dyn Fn(WorkerExecutionStopRequest) -> WorkerExecutionResult + Send + Sync>>,
}

#[cfg(feature = "ws-server")]
impl WorkerProtocolTransport {
    pub fn new(
        worker_ref: WorkerRef,
        snapshot: protocol::Event,
        events: tokio::sync::mpsc::Receiver<protocol::Event>,
        dispatch: Arc<
            dyn Fn(Method) -> Result<Vec<protocol::Event>, WorkerExecutionResult> + Send + Sync,
        >,
        validate: Arc<dyn Fn() -> Result<(), WorkerExecutionResult> + Send + Sync>,
    ) -> Self {
        Self {
            worker_ref,
            snapshot,
            events,
            dispatch,
            validate,
            stop: None,
        }
    }

    pub fn with_stop_dispatch(
        mut self,
        stop: Arc<dyn Fn(WorkerExecutionStopRequest) -> WorkerExecutionResult + Send + Sync>,
    ) -> Self {
        self.stop = Some(stop);
        self
    }

    pub fn stop(&self, request: WorkerExecutionStopRequest) -> WorkerExecutionResult {
        match &self.stop {
            Some(stop) => stop(request),
            None => WorkerExecutionResult::unsupported(
                WorkerExecutionOperation::Stop,
                "bound protocol transport cannot confirm scope shutdown",
            ),
        }
    }

    pub fn dispatch(&self, method: Method) -> Result<Vec<protocol::Event>, WorkerExecutionResult> {
        (self.dispatch)(method)
    }

    pub fn validate(&self) -> Result<(), WorkerExecutionResult> {
        (self.validate)()
    }
}

/// Read-only projection of a parent-owned internal conversation. The underlying
/// paired transport stays alive until this subscription is dropped; no relay task
/// or control dispatcher is exported for the selected Session.
#[cfg(feature = "ws-server")]
pub struct InternalWorkerProtocolTransport {
    pub snapshot: protocol::Event,
    pub events: InternalWorkerProtocolEvents,
}

#[cfg(feature = "ws-server")]
pub struct InternalWorkerProtocolEvents {
    transport: WorkerProtocolTransport,
    projection: worker::ipc::protocol_session::WorkerProtocolProjection,
}

#[cfg(feature = "ws-server")]
impl InternalWorkerProtocolEvents {
    pub async fn recv(&mut self) -> Option<protocol::Event> {
        if self.projection.is_terminal() {
            return None;
        }
        while let Some(event) = self.transport.events.recv().await {
            if let Some(event) = self.projection.project_event(event) {
                return Some(event);
            }
        }
        None
    }
}

#[cfg(feature = "ws-server")]
impl InternalWorkerProtocolTransport {
    pub(crate) fn select(
        transport: WorkerProtocolTransport,
        session_id: &str,
    ) -> Result<Self, String> {
        let (projection, snapshot) = worker::ipc::protocol_session::WorkerProtocolProjection::new(
            transport.snapshot.clone(),
            Some(session_id),
        )?;
        Ok(Self {
            snapshot,
            events: InternalWorkerProtocolEvents {
                transport,
                projection,
            },
        })
    }
}

#[cfg(feature = "ws-server")]
impl fmt::Debug for WorkerProtocolTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerProtocolTransport")
            .finish_non_exhaustive()
    }
}

/// Derived resource disposition for an existing restore owner. Not durable
/// authority: Runtime must reread its decision before choosing any action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreRecoveryDisposition {
    /// No live or pending owner for this exact operation. Not cleanup evidence.
    Absent,
    InFlight,
    Continue,
    Discard,
    /// A retained cleanup-only owner; never reconstruct or activate it.
    Reclaim,
}

/// The connection selects this backend; WorkerRef identifies an execution,
/// never a capability or authorization token.
pub trait WorkerExecutionBackend: Send + Sync + 'static {
    fn backend_id(&self) -> &str;

    /// Install a destination while holding the exact retained execution's operation
    /// lock. False means no retained execution (or unsupported), not a conflict.
    /// The callback must not call the backend. A failed reconnect retains the live
    /// Controller and binding; it is never candidate rollback or cleanup.
    fn reconnect_worker(
        &self,
        _request: &WorkerExecutionReconnectRequest,
        _install: &mut dyn FnMut(
            WorkerLifecycleOperationId,
            protocol::WorkerStateSnapshot,
        ) -> Result<WorkerExecutionContext, String>,
    ) -> Result<bool, String> {
        Ok(false)
    }

    /// Confirm actual absence under the backend Worker operation lock. Runtime has
    /// already durably fenced admission; unsupported or uncertain backends must fail.
    fn recover_subject_create(
        &self,
        _request: &runtime_api::SubjectCreateRecoveryRequest,
    ) -> Result<(), String> {
        Err("execution backend cannot confirm Subject create execution absence".into())
    }

    /// Reject current execution resource conflicts without re-proving a settled
    /// Stop. Runtime holds its Worker lease before entering the backend lock.
    fn preflight_worker_removal(&self, _worker_ref: &WorkerRef) -> Result<(), String> {
        Ok(())
    }

    /// Read-only exact execution identity check before Runtime persists exclusion.
    fn preflight_subject_delete_worker(
        &self,
        _request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        Err("execution backend cannot validate Subject Worker identity".into())
    }

    /// Runtime has durably fenced admission. Confirm shutdown and discard all
    /// execution candidates under the backend Worker lock; uncertainty must fail.
    fn subject_delete_worker(
        &self,
        _request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        Err("execution backend cannot confirm Subject Worker shutdown".into())
    }

    /// Retain the durable Runtime exclusion in the adapter even when no Stop
    /// can yet be admitted (for example an unresolved failed create).
    fn fence_subject_delete_worker(
        &self,
        _request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        Err("execution backend cannot fence Subject Worker admission".into())
    }

    /// Check current resources after a previously confirmed Subject deletion.
    /// Runtime separately verifies its durable fence and physical originals;
    /// this does not issue a Stop or establish historical termination.
    fn confirm_subject_delete_worker_absent(
        &self,
        _request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        Err("execution backend cannot confirm Subject Worker resource absence".into())
    }

    /// Internal Runtime consumer: the durable fence and original Stop child are
    /// owned by Runtime. A saved canonical receipt (settled or pending cleanup)
    /// is read-only execution evidence, not permission to stop a replacement or
    /// mint another operation. Runtime alone settles a still-pending Stop.
    fn subject_delete_worker_stop(
        &self,
        _request: &runtime_api::SubjectDeleteWorkerRequest,
        _stop: WorkerExecutionStopRequest,
        _canonical: Option<&WorkerExecutionTermination>,
    ) -> Result<WorkerExecutionResult, String> {
        Err("execution backend cannot reconcile Subject Worker Stop evidence".into())
    }

    /// Must reserve the actual Controller, not infer Idle from a catalog snapshot.
    fn subject_release(
        &self,
        _request: &runtime_api::SubjectReleaseRequest,
    ) -> Result<runtime_api::SubjectReleaseResponse, String> {
        Err("execution backend cannot reserve the actual Subject Controller".into())
    }

    fn fetch_workspace_config(
        &self,
        _request: WorkspaceConfigFetchRequest,
    ) -> Result<WorkspaceConfigFetchResult, String> {
        Err("execution backend does not support Workspace Config fetching".to_string())
    }

    fn worker_session(
        &self,
        _request: WorkerSessionObservationRequest,
    ) -> runtime_api::WorkerSessionAvailability {
        runtime_api::WorkerSessionAvailability::Unavailable {
            reason: runtime_api::WorkerSessionUnavailableReason::StorageUnavailable,
            message: "retained session storage is unavailable".to_string(),
        }
    }

    fn worker_session_history(
        &self,
        _request: WorkerSessionHistoryRequest,
    ) -> runtime_api::WorkerSessionHistoryAvailability {
        runtime_api::WorkerSessionHistoryAvailability::Unavailable {
            reason: runtime_api::WorkerSessionHistoryUnavailableReason::Unsupported,
            message: "session history paging is not supported by this Runtime".to_string(),
        }
    }

    fn worker_session_attachment(
        &self,
        _request: WorkerSessionAttachmentRequest,
    ) -> Result<session_store::RetainedSessionAttachment, session_store::RetainedAttachmentReadError>
    {
        Err(session_store::RetainedAttachmentReadError::RetentionMissing)
    }

    fn spawn_worker(&self, request: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult;

    /// Read-only restore validation performed before any live controller,
    /// bridge, task, or external registration is created.
    fn preflight_restore(
        &self,
        _request: &WorkerExecutionRestoreRequest,
    ) -> Result<(), WorkerExecutionResult> {
        Ok(())
    }

    /// Completed resource-owner evidence retained while Runtime settlement may
    /// still need retry. This is not a new request or execution authorization.
    fn completed_restore_failure(
        &self,
        _operation_id: WorkerLifecycleOperationId,
        _worker_ref: &WorkerRef,
    ) -> Option<WorkerExecutionSpawnResult> {
        None
    }

    /// Opt in to Runtime-owned autonomous restore continuation. Pending tasks
    /// signal completion through the original execution context; callbacks must
    /// not wait for Runtime locks. Independent of resource disposition support.
    fn supports_restore_continuation(&self) -> bool {
        false
    }

    /// Describe exact operation resource ownership for warm/cold recovery
    /// dispatch. This does not opt in to callbacks or autonomous continuation.
    fn restore_recovery_disposition(
        &self,
        _operation_id: WorkerLifecycleOperationId,
        _worker_ref: &WorkerRef,
    ) -> Option<RestoreRecoveryDisposition> {
        None
    }

    fn reconcile_restore(
        &self,
        request: WorkerExecutionRestoreRequest,
    ) -> WorkerExecutionSpawnResult {
        self.restore_worker(request)
    }

    /// Reclaim an uncommitted operation after restart without preparing,
    /// repairing, or activating a replacement candidate. Runtime must establish
    /// the durable uncommitted decision before calling this seam. Unsupported
    /// cleanup is uncertainty, never a successful rollback.
    fn reclaim_uncommitted_restore(
        &self,
        _request: WorkerExecutionRestoreRequest,
    ) -> WorkerExecutionSpawnResult {
        WorkerExecutionSpawnResult::ReconciliationRequired {
            result: WorkerExecutionResult::unsupported(
                WorkerExecutionOperation::Restore,
                "backend cannot reclaim an uncommitted restore after restart",
            ),
            worker_state: None,
            workdir_attachments: Vec::new(),
        }
    }

    /// Discard only the exact unpublished operation after Runtime has proved
    /// its durable decision uncommitted. This is not Stop and must not affect a
    /// connected execution. RolledBack requires confirmed cleanup and no repair.
    fn discard_uncommitted_restore(
        &self,
        _operation_id: WorkerLifecycleOperationId,
        _worker_ref: &WorkerRef,
    ) -> WorkerExecutionSpawnResult {
        WorkerExecutionSpawnResult::ReconciliationRequired {
            result: WorkerExecutionResult::unsupported(
                WorkerExecutionOperation::Restore,
                "backend cannot confirm unpublished restore cleanup",
            ),
            worker_state: None,
            workdir_attachments: Vec::new(),
        }
    }

    fn activate_restored_worker(
        &self,
        _operation_id: WorkerLifecycleOperationId,
        worker_ref: &WorkerRef,
    ) -> Result<(), String> {
        let _ = worker_ref;
        Ok(())
    }

    fn restore_worker(
        &self,
        _request: WorkerExecutionRestoreRequest,
    ) -> WorkerExecutionSpawnResult {
        WorkerExecutionSpawnResult::Rejected(WorkerExecutionResult::unsupported(
            WorkerExecutionOperation::Restore,
            "execution backend does not support restoring workers",
        ))
    }

    fn create_working_directory(
        &self,
        _request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::rejected(
            "working_directory_unsupported",
            "Worker execution backend does not support working directory materialization",
        ))
    }

    fn authorize_working_directory_repository_access(
        &self,
        _request: &WorkingDirectoryRepositoryAccessRequest,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::rejected(
            "working_directory_repository_access_unsupported",
            "Worker execution backend does not support Repository access authorization",
        ))
    }

    fn observe_repository_ref(
        &self,
        _request: &RepositoryRefObservationRequest,
    ) -> Result<RepositoryRefObservation, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::for_reason(
            workdir::management_failure::WorkdirManagementReason::RefProviderUnavailable,
            "Worker execution backend does not support Repository ref observation",
        ))
    }

    /// Errors are pre-dispatch failures; uncertain external effects must return Unknown.
    fn publish_repository_source(
        &self,
        _request: &crate::catalog::RepositoryPublicationRequest,
    ) -> Result<crate::catalog::RepositoryPublicationResult, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::rejected(
            "repository_publication_unsupported",
            "Repository publication is unavailable",
        ))
    }

    fn list_working_directories(&self) -> Vec<WorkingDirectoryStatus> {
        Vec::new()
    }

    fn working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::rejected(
            "working_directory_unknown",
            format!("working directory `{working_directory_id}` is not known to this Runtime"),
        ))
    }

    fn observe_workdir_route(
        &self,
        _worker_ref: &WorkerRef,
        _alias: &workdir::WorkdirAttachmentAlias,
    ) -> Result<runtime_api::WorkerWorkdirRouteObservation, String> {
        Err("source-bound live Workdir observation is unsupported".into())
    }

    fn reserve_source_bound_workdir_change(
        &self,
        _worker_ref: &WorkerRef,
        _reservation: &runtime_api::WorkerWorkdirRouteReservationRequest,
        _existing_only: bool,
    ) -> Result<runtime_api::WorkerWorkdirRouteReservationOutcome, String> {
        Err("source-bound live Workdir reservation is unsupported".into())
    }

    /// Exact live admission/apply observation; no route mutation or replay.
    fn admitted_workdir_change_applied(
        &self,
        _worker_ref: &WorkerRef,
        _request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<Option<bool>, String> {
        Ok(None)
    }

    /// Observe the running connection lifetime for reservation CAS.
    fn workdir_route_generation(
        &self,
        _worker_ref: &WorkerRef,
        _alias: &workdir::WorkdirAttachmentAlias,
    ) -> Result<Option<u64>, String> {
        Err("execution backend cannot observe live Workdir generations".into())
    }

    /// Reserve the running Controller, never just a Runtime projection.
    fn reserve_workdir_change(
        &self,
        _worker_ref: &WorkerRef,
        _change: &WorkerWorkdirRouteChange,
    ) -> Result<(), String> {
        Err("execution backend cannot reserve live Workdir changes".into())
    }

    fn apply_reserved_workdir_change(
        &self,
        _worker_ref: &WorkerRef,
        _request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<(), String> {
        Err("execution backend cannot apply reserved Workdir changes".into())
    }

    fn settle_reserved_workdir_change(
        &self,
        _worker_ref: &WorkerRef,
        _request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
        _applied: bool,
    ) -> Result<(), String> {
        Err("execution backend cannot settle reserved Workdir changes".into())
    }

    /// Remove obsolete live routes after authoritative provider release. Must
    /// fence issued handles and durably notify the model before acknowledging.
    fn revoke_workdir_attachments(
        &self,
        _worker_ref: &WorkerRef,
        _operation_id: &str,
        _desired: &[(workdir::WorkdirAttachmentAlias, String)],
    ) -> Result<(), String> {
        Err("execution backend cannot revoke live Workdir attachments".into())
    }

    /// Confirm the live managed routes against the Runtime canonical set and fence.
    fn managed_workdir_routes_match(
        &self,
        _worker_ref: &WorkerRef,
        _canonical: &[crate::catalog::LogicalWorkdirAttachment],
        _pending: Option<(&runtime_api::WorkerWorkdirRouteReservationRequest, bool)>,
    ) -> Result<bool, String> {
        Err("execution backend cannot observe managed live Workdir routes".into())
    }

    /// Read live routes, not Runtime's saved logical attachment projection.
    fn workdir_attachments_conform_to(
        &self,
        _worker_ref: &WorkerRef,
        _desired: &[(workdir::WorkdirAttachmentAlias, String)],
    ) -> Result<bool, String> {
        Err("execution backend cannot observe live Workdir attachments".into())
    }

    /// Preserve a trusted source's live policy and leases for an exact pending
    /// binding. The ordinary unowned opener is not a policy inheritance path.
    fn open_prepared_workdir_session(
        &self,
        _binding: &workdir::http::PreparedWorkdirSessionBinding,
    ) -> Result<WorkdirSessionHandle, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::rejected(
            "prepared_workdir_source_unsupported",
            "provider cannot retain a policy-bearing prepared Workdir source",
        ))
    }

    fn open_profile_workdir_session(
        &self,
        _working_directory_id: &str,
        _policy: &workdir::http::ProviderWorkdirSourcePolicy,
    ) -> Result<WorkdirSessionHandle, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::rejected(
            "provider_policy_unsupported",
            "provider has no policy-bearing source factory",
        ))
    }

    fn open_workdir_observation_session(
        &self,
        _working_directory_id: &str,
    ) -> Result<WorkdirSessionHandle, workdir::WorkdirError> {
        Err(workdir::WorkdirError::UnsupportedOperation(
            "read-only Workdir observation".into(),
        ))
    }

    fn open_workdir_session(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkdirSessionHandle, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::rejected(
            "workdir_session_unsupported",
            format!(
                "working directory `{working_directory_id}` does not expose operation sessions"
            ),
        ))
    }

    fn cleanup_working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::rejected(
            "working_directory_cleanup_unsupported",
            format!(
                "working directory `{working_directory_id}` cannot be cleaned up by this backend"
            ),
        ))
    }

    fn discard_partial_working_directory(
        &self,
        _working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        Err(WorkingDirectoryDiagnostic::rejected(
            "working_directory_cleanup_unsupported",
            "This backend does not support explicit partial discard",
        ))
    }

    /// Observe a newer immutable Workspace Prompt projection. Profile-backed
    /// execution uses this as a content projection notification; other backends may
    /// safely ignore it.
    fn observe_workspace_prompt_projection(
        &self,
        _projection: worker::WorkspacePromptProjection,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Look up only the receipt for this exact input (request ID, source namespace
    /// and payload digest). Missing or inaccessible receipts remain unknown; this
    /// operation must not submit new work.
    fn reconcile_submission(
        &self,
        _worker_ref: &WorkerRef,
        _input: WorkerInput,
    ) -> WorkerExecutionResult {
        WorkerExecutionResult::errored(
            WorkerExecutionOperation::Input,
            "submission acceptance is unknown; exact receipt lookup is unavailable",
        )
    }

    /// Read an actual retained scope-termination receipt. A backend must reject
    /// receipts belonging to a replaced execution; absence is not shutdown proof.
    fn termination_receipt(
        &self,
        _worker_ref: &WorkerRef,
    ) -> Result<Option<WorkerExecutionTermination>, String> {
        Err("execution backend has no scope-termination receipt reader".into())
    }

    /// Reconcile canonical execution-owner evidence against current backend
    /// ownership. The default cannot certify a receipt lost by this backend.
    fn reconcile_termination_receipt(
        &self,
        worker_ref: &WorkerRef,
        saved: &WorkerExecutionTermination,
    ) -> Result<Option<WorkerExecutionTermination>, String> {
        Ok(self
            .termination_receipt(worker_ref)?
            .filter(|current| current == saved))
    }

    fn dispatch_input(&self, worker_ref: &WorkerRef, input: WorkerInput) -> WorkerExecutionResult;

    fn upload_file(
        &self,
        worker_ref: &WorkerRef,
        _file_name: &str,
        _media_type: &str,
        _content: &[u8],
        _context: Option<&session_store::UploadedFileUploadContext>,
    ) -> Result<UploadedFileRef, WorkerExecutionResult> {
        let _ = worker_ref;
        Err(WorkerExecutionResult::unsupported(
            WorkerExecutionOperation::UploadFile,
            "execution backend does not support file upload",
        ))
    }

    fn delete_uploaded_file(
        &self,
        worker_ref: &WorkerRef,
        _artifact_id: &str,
    ) -> WorkerExecutionResult {
        let _ = worker_ref;
        WorkerExecutionResult::unsupported(
            WorkerExecutionOperation::DeleteUploadedFile,
            "execution backend does not support uploaded-file deletion",
        )
    }

    fn dispatch_method(&self, worker_ref: &WorkerRef, _method: Method) -> WorkerExecutionResult {
        let _ = worker_ref;
        WorkerExecutionResult::unsupported(
            WorkerExecutionOperation::ProtocolMethod,
            "execution backend does not support direct Worker protocol methods",
        )
    }

    fn worker_completions(
        &self,
        worker_ref: &WorkerRef,
        _kind: protocol::CompletionKind,
        _prefix: &str,
        _context: Option<&protocol::CompletionContext>,
    ) -> Vec<protocol::CompletionEntry> {
        let _ = worker_ref;
        Vec::new()
    }

    /// Cleanup of resources owned after a confirmed stop. This never sends
    /// Shutdown or waits for an execution to join, and must reject replacements.
    fn cleanup_stopped_worker(
        &self,
        _worker_ref: &WorkerRef,
        _saved: Option<&WorkerExecutionTermination>,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Internal resource reconciliation for consumers holding actual termination
    /// evidence. This is not authority to reconstruct a pending Stop after restart.
    fn reconcile_stop_worker_operation(
        &self,
        request: WorkerExecutionStopRequest,
        saved: Option<&WorkerExecutionTermination>,
    ) -> WorkerExecutionResult {
        if saved.is_some() {
            return WorkerExecutionResult::errored(
                WorkerExecutionOperation::Stop,
                "execution backend cannot reconcile saved Stop termination and cleanup",
            );
        }
        self.stop_worker_operation(request)
    }

    fn stop_worker_operation(&self, request: WorkerExecutionStopRequest) -> WorkerExecutionResult {
        self.stop_worker(&request.worker_ref)
    }

    fn stop_worker(&self, worker_ref: &WorkerRef) -> WorkerExecutionResult {
        let _ = worker_ref;
        WorkerExecutionResult::unsupported(
            WorkerExecutionOperation::Stop,
            "execution backend does not support stopping workers",
        )
    }

    fn cancel_worker(&self, worker_ref: &WorkerRef) -> WorkerExecutionResult {
        let _ = worker_ref;
        WorkerExecutionResult::unsupported(
            WorkerExecutionOperation::Cancel,
            "execution backend does not support cancelling workers",
        )
    }

    #[cfg(feature = "ws-server")]
    fn attach_worker_protocol(
        self: Arc<Self>,
        worker_ref: &WorkerRef,
    ) -> Result<WorkerProtocolTransport, WorkerExecutionResult> {
        let _ = worker_ref;
        Err(WorkerExecutionResult::unsupported(
            WorkerExecutionOperation::ProtocolMethod,
            "execution backend does not support bound Worker protocol connections",
        ))
    }

    #[cfg(feature = "ws-server")]
    fn worker_snapshot(&self, worker_ref: &WorkerRef) -> Option<protocol::Event> {
        let _ = worker_ref;
        None
    }
}

#[derive(Clone)]
pub(crate) struct WorkerExecutionBackendRef {
    backend_id: String,
    backend: Arc<dyn WorkerExecutionBackend>,
}

impl WorkerExecutionBackendRef {
    pub(crate) fn observe_workdir_route(
        &self,
        worker_ref: &WorkerRef,
        alias: &workdir::WorkdirAttachmentAlias,
    ) -> Result<runtime_api::WorkerWorkdirRouteObservation, String> {
        self.backend.observe_workdir_route(worker_ref, alias)
    }

    pub(crate) fn reserve_source_bound_workdir_change(
        &self,
        worker_ref: &WorkerRef,
        reservation: &runtime_api::WorkerWorkdirRouteReservationRequest,
        existing_only: bool,
    ) -> Result<runtime_api::WorkerWorkdirRouteReservationOutcome, String> {
        self.backend
            .reserve_source_bound_workdir_change(worker_ref, reservation, existing_only)
    }

    pub(crate) fn admitted_workdir_change_applied(
        &self,
        worker_ref: &WorkerRef,
        request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<Option<bool>, String> {
        self.backend
            .admitted_workdir_change_applied(worker_ref, request)
    }

    pub(crate) fn workdir_route_generation(
        &self,
        worker_ref: &WorkerRef,
        alias: &workdir::WorkdirAttachmentAlias,
    ) -> Result<Option<u64>, String> {
        self.backend.workdir_route_generation(worker_ref, alias)
    }

    pub(crate) fn reserve_workdir_change(
        &self,
        worker_ref: &WorkerRef,
        change: &WorkerWorkdirRouteChange,
    ) -> Result<(), String> {
        self.backend.reserve_workdir_change(worker_ref, change)
    }

    pub(crate) fn apply_reserved_workdir_change(
        &self,
        worker_ref: &WorkerRef,
        request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<(), String> {
        self.backend
            .apply_reserved_workdir_change(worker_ref, request)
    }

    pub(crate) fn settle_reserved_workdir_change(
        &self,
        worker_ref: &WorkerRef,
        request: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
        applied: bool,
    ) -> Result<(), String> {
        self.backend
            .settle_reserved_workdir_change(worker_ref, request, applied)
    }

    pub(crate) fn reconnect_worker(
        &self,
        request: &WorkerExecutionReconnectRequest,
        install: &mut dyn FnMut(
            WorkerLifecycleOperationId,
            protocol::WorkerStateSnapshot,
        ) -> Result<WorkerExecutionContext, String>,
    ) -> Result<bool, String> {
        self.backend.reconnect_worker(request, install)
    }

    pub(crate) fn revoke_workdir_attachments(
        &self,
        worker_ref: &WorkerRef,
        operation_id: &str,
        desired: &[(workdir::WorkdirAttachmentAlias, String)],
    ) -> Result<(), String> {
        self.backend
            .revoke_workdir_attachments(worker_ref, operation_id, desired)
    }

    pub(crate) fn managed_workdir_routes_match(
        &self,
        worker_ref: &WorkerRef,
        canonical: &[crate::catalog::LogicalWorkdirAttachment],
        pending: Option<(&runtime_api::WorkerWorkdirRouteReservationRequest, bool)>,
    ) -> Result<bool, String> {
        self.backend
            .managed_workdir_routes_match(worker_ref, canonical, pending)
    }

    pub(crate) fn workdir_attachments_conform_to(
        &self,
        worker_ref: &WorkerRef,
        desired: &[(workdir::WorkdirAttachmentAlias, String)],
    ) -> Result<bool, String> {
        self.backend
            .workdir_attachments_conform_to(worker_ref, desired)
    }

    pub(crate) fn new(backend: Arc<dyn WorkerExecutionBackend>) -> Result<Self, RuntimeError> {
        let backend_id = backend.backend_id().to_string();
        if backend_id.trim().is_empty() {
            return Err(RuntimeError::InvalidRequest(
                "execution backend id must not be empty".to_string(),
            ));
        }
        Ok(Self {
            backend_id,
            backend,
        })
    }

    pub(crate) fn fetch_workspace_config(
        &self,
        request: WorkspaceConfigFetchRequest,
    ) -> Result<WorkspaceConfigFetchResult, String> {
        self.backend.fetch_workspace_config(request)
    }

    pub(crate) fn recover_subject_create(
        &self,
        request: &runtime_api::SubjectCreateRecoveryRequest,
    ) -> Result<(), String> {
        self.backend.recover_subject_create(request)
    }

    pub(crate) fn preflight_worker_removal(&self, worker_ref: &WorkerRef) -> Result<(), String> {
        self.backend.preflight_worker_removal(worker_ref)
    }

    pub(crate) fn preflight_subject_delete_worker(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        self.backend.preflight_subject_delete_worker(request)
    }

    pub(crate) fn fence_subject_delete_worker(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        self.backend.fence_subject_delete_worker(request)
    }

    pub(crate) fn confirm_subject_delete_worker_absent(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        self.backend.confirm_subject_delete_worker_absent(request)
    }

    pub(crate) fn subject_delete_worker_stop(
        &self,
        request: &runtime_api::SubjectDeleteWorkerRequest,
        stop: WorkerExecutionStopRequest,
        canonical: Option<&WorkerExecutionTermination>,
    ) -> Result<WorkerExecutionResult, String> {
        self.backend
            .subject_delete_worker_stop(request, stop, canonical)
    }

    pub(crate) fn subject_release(
        &self,
        request: &runtime_api::SubjectReleaseRequest,
    ) -> Result<runtime_api::SubjectReleaseResponse, String> {
        self.backend.subject_release(request)
    }

    pub(crate) fn worker_session(
        &self,
        request: WorkerSessionObservationRequest,
    ) -> runtime_api::WorkerSessionAvailability {
        self.backend.worker_session(request)
    }

    pub(crate) fn worker_session_history(
        &self,
        request: WorkerSessionHistoryRequest,
    ) -> runtime_api::WorkerSessionHistoryAvailability {
        self.backend.worker_session_history(request)
    }

    pub(crate) fn worker_session_attachment(
        &self,
        request: WorkerSessionAttachmentRequest,
    ) -> Result<session_store::RetainedSessionAttachment, session_store::RetainedAttachmentReadError>
    {
        self.backend.worker_session_attachment(request)
    }

    pub(crate) fn spawn_worker(
        &self,
        request: WorkerExecutionSpawnRequest,
    ) -> WorkerExecutionSpawnResult {
        self.backend.spawn_worker(request)
    }

    pub(crate) fn preflight_restore(
        &self,
        request: &WorkerExecutionRestoreRequest,
    ) -> Result<(), WorkerExecutionResult> {
        self.backend.preflight_restore(request)
    }

    pub(crate) fn completed_restore_failure(
        &self,
        operation_id: WorkerLifecycleOperationId,
        worker_ref: &WorkerRef,
    ) -> Option<WorkerExecutionSpawnResult> {
        self.backend
            .completed_restore_failure(operation_id, worker_ref)
    }

    pub(crate) fn supports_restore_continuation(&self) -> bool {
        self.backend.supports_restore_continuation()
    }

    pub(crate) fn restore_recovery_disposition(
        &self,
        operation_id: WorkerLifecycleOperationId,
        worker_ref: &WorkerRef,
    ) -> Option<RestoreRecoveryDisposition> {
        self.backend
            .restore_recovery_disposition(operation_id, worker_ref)
    }

    pub(crate) fn reconcile_restore(
        &self,
        request: WorkerExecutionRestoreRequest,
    ) -> WorkerExecutionSpawnResult {
        self.backend.reconcile_restore(request)
    }

    pub(crate) fn reclaim_uncommitted_restore(
        &self,
        request: WorkerExecutionRestoreRequest,
    ) -> WorkerExecutionSpawnResult {
        self.backend.reclaim_uncommitted_restore(request)
    }

    pub(crate) fn discard_uncommitted_restore(
        &self,
        operation_id: WorkerLifecycleOperationId,
        worker_ref: &WorkerRef,
    ) -> WorkerExecutionSpawnResult {
        self.backend
            .discard_uncommitted_restore(operation_id, worker_ref)
    }

    pub(crate) fn activate_restored_worker(
        &self,
        operation_id: WorkerLifecycleOperationId,
        worker_ref: &WorkerRef,
    ) -> Result<(), String> {
        self.backend
            .activate_restored_worker(operation_id, worker_ref)
    }

    pub(crate) fn restore_worker(
        &self,
        request: WorkerExecutionRestoreRequest,
    ) -> WorkerExecutionSpawnResult {
        self.backend.restore_worker(request)
    }

    pub(crate) fn create_working_directory(
        &self,
        request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        self.backend.create_working_directory(request)
    }

    pub(crate) fn authorize_working_directory_repository_access(
        &self,
        request: &WorkingDirectoryRepositoryAccessRequest,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        self.backend
            .authorize_working_directory_repository_access(request)
    }

    pub(crate) fn publish_repository_source(
        &self,
        request: &crate::catalog::RepositoryPublicationRequest,
    ) -> Result<crate::catalog::RepositoryPublicationResult, WorkingDirectoryDiagnostic> {
        self.backend.publish_repository_source(request)
    }
    pub(crate) fn observe_repository_ref(
        &self,
        request: &RepositoryRefObservationRequest,
    ) -> Result<RepositoryRefObservation, WorkingDirectoryDiagnostic> {
        self.backend.observe_repository_ref(request)
    }

    pub(crate) fn list_working_directories(&self) -> Vec<WorkingDirectoryStatus> {
        self.backend.list_working_directories()
    }

    pub(crate) fn working_directory(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        self.backend.working_directory(working_directory_id)
    }

    pub(crate) fn open_prepared_workdir_session(
        &self,
        binding: &workdir::http::PreparedWorkdirSessionBinding,
    ) -> Result<WorkdirSessionHandle, WorkingDirectoryDiagnostic> {
        self.backend.open_prepared_workdir_session(binding)
    }

    pub(crate) fn open_profile_workdir_session(
        &self,
        id: &str,
        policy: &workdir::http::ProviderWorkdirSourcePolicy,
    ) -> Result<WorkdirSessionHandle, WorkingDirectoryDiagnostic> {
        self.backend.open_profile_workdir_session(id, policy)
    }

    pub(crate) fn open_workdir_observation_session(
        &self,
        id: &str,
    ) -> Result<WorkdirSessionHandle, workdir::WorkdirError> {
        self.backend.open_workdir_observation_session(id)
    }

    pub(crate) fn open_workdir_session(
        &self,
        working_directory_id: &str,
    ) -> Result<WorkdirSessionHandle, WorkingDirectoryDiagnostic> {
        self.backend.open_workdir_session(working_directory_id)
    }

    pub(crate) fn cleanup_working_directory(
        &self,
        working_directory_id: &str,
        discard_partial: bool,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        if discard_partial {
            self.backend
                .discard_partial_working_directory(working_directory_id)
        } else {
            self.backend.cleanup_working_directory(working_directory_id)
        }
    }

    pub(crate) fn observe_workspace_prompt_projection(
        &self,
        projection: worker::WorkspacePromptProjection,
    ) -> Result<(), String> {
        self.backend.observe_workspace_prompt_projection(projection)
    }

    pub(crate) fn reconcile_submission(
        &self,
        worker_ref: &WorkerRef,
        input: WorkerInput,
    ) -> WorkerExecutionResult {
        self.backend.reconcile_submission(worker_ref, input)
    }

    pub(crate) fn reconcile_termination_receipt(
        &self,
        worker_ref: &WorkerRef,
        saved: &WorkerExecutionTermination,
    ) -> Result<Option<WorkerExecutionTermination>, String> {
        self.backend
            .reconcile_termination_receipt(worker_ref, saved)
    }

    pub(crate) fn dispatch_input(
        &self,
        worker_ref: &WorkerRef,
        input: WorkerInput,
    ) -> WorkerExecutionResult {
        self.backend.dispatch_input(worker_ref, input)
    }

    pub(crate) fn upload_file(
        &self,
        worker_ref: &WorkerRef,
        file_name: &str,
        media_type: &str,
        content: &[u8],
        context: Option<&session_store::UploadedFileUploadContext>,
    ) -> Result<UploadedFileRef, WorkerExecutionResult> {
        self.backend
            .upload_file(worker_ref, file_name, media_type, content, context)
    }

    pub(crate) fn delete_uploaded_file(
        &self,
        worker_ref: &WorkerRef,
        artifact_id: &str,
    ) -> WorkerExecutionResult {
        self.backend.delete_uploaded_file(worker_ref, artifact_id)
    }

    pub(crate) fn dispatch_method(
        &self,
        worker_ref: &WorkerRef,
        method: Method,
    ) -> WorkerExecutionResult {
        self.backend.dispatch_method(worker_ref, method)
    }

    #[cfg(feature = "ws-server")]
    pub(crate) fn attach_worker_protocol(
        &self,
        worker_ref: &WorkerRef,
    ) -> Result<WorkerProtocolTransport, WorkerExecutionResult> {
        Arc::clone(&self.backend).attach_worker_protocol(worker_ref)
    }

    #[cfg(feature = "ws-server")]
    pub(crate) fn worker_snapshot(&self, worker_ref: &WorkerRef) -> Option<protocol::Event> {
        self.backend.worker_snapshot(worker_ref)
    }

    pub(crate) fn worker_completions(
        &self,
        worker_ref: &WorkerRef,
        kind: protocol::CompletionKind,
        prefix: &str,
        context: Option<&protocol::CompletionContext>,
    ) -> Vec<protocol::CompletionEntry> {
        self.backend
            .worker_completions(worker_ref, kind, prefix, context)
    }

    pub(crate) fn cleanup_stopped_worker(
        &self,
        worker_ref: &WorkerRef,
        saved: Option<&WorkerExecutionTermination>,
    ) -> Result<(), String> {
        self.backend.cleanup_stopped_worker(worker_ref, saved)
    }

    pub(crate) fn reconcile_stop_worker_operation(
        &self,
        request: WorkerExecutionStopRequest,
        saved: Option<&WorkerExecutionTermination>,
    ) -> WorkerExecutionResult {
        self.backend.reconcile_stop_worker_operation(request, saved)
    }

    pub(crate) fn stop_worker_operation(
        &self,
        request: WorkerExecutionStopRequest,
    ) -> WorkerExecutionResult {
        self.backend.stop_worker_operation(request)
    }

    pub(crate) fn stop_worker(&self, worker_ref: &WorkerRef) -> WorkerExecutionResult {
        self.backend.stop_worker(worker_ref)
    }

    pub(crate) fn cancel_worker(&self, worker_ref: &WorkerRef) -> WorkerExecutionResult {
        self.backend.cancel_worker(worker_ref)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "ws-server")]
    #[test]
    fn restore_candidate_buffers_observations_until_activation() {
        let worker_ref = WorkerRef::new(crate::identity::WorkerId::now_v7());
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_publisher = observed.clone();
        let context = WorkerExecutionContext::candidate(
            worker_ref.clone(),
            Arc::new(move |worker_ref, payload| {
                observed_for_publisher.lock().unwrap().push(payload.clone());
                Ok(WorkerObservationEvent::new(1, worker_ref, payload))
            }),
        );

        assert!(matches!(
            context
                .publish_protocol_event(protocol::Event::TextDelta {
                    text: "before commit".to_string(),
                })
                .unwrap(),
            WorkerObservationPublication::Buffered
        ));
        assert!(observed.lock().unwrap().is_empty());

        context.activate_candidate().unwrap();
        assert_eq!(observed.lock().unwrap().len(), 1);

        assert!(matches!(context
            .publish_protocol_event(protocol::Event::TextDelta {
                text: "after commit".to_string(),
            })
            .unwrap(), WorkerObservationPublication::Published(event) if event.sequence == 1));
        assert_eq!(observed.lock().unwrap().len(), 2);
    }

    #[test]
    fn submission_ack_survives_json_round_trip() {
        let result = WorkerExecutionResult::accepted_submission(
            WorkerExecutionOperation::Input,
            "request-1",
            "submission-1",
            protocol::SubmissionDisposition::Started,
        );

        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("\"submission_request_id\":\"request-1\""));
        assert!(json.contains("\"submission_id\":\"submission-1\""));
        assert_eq!(
            serde_json::from_str::<WorkerExecutionResult>(&json).unwrap(),
            result
        );
    }
}

impl fmt::Debug for WorkerExecutionBackendRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerExecutionBackendRef")
            .field("backend_id", &self.backend_id)
            .finish_non_exhaustive()
    }
}

/// Transfer a spawn result without deriving operation acceptance from its error text,
/// HTTP status, cleanup disposition, or persistence outcome. Other operation kinds
/// keep their existing result contracts and are not reclassified as creation.
pub fn startup_create_failure(
    result: &WorkerExecutionResult,
) -> Result<Option<runtime_api::startup::WorkerCreateFailure>, error_contract::ContractError> {
    use runtime_api::startup::{
        CreationAcceptance, ExecutionOutcome, StartupOperationFacts, WorkerCreateFailure,
    };
    if result.operation != WorkerExecutionOperation::Spawn {
        return Ok(None);
    }
    let execution = match result.outcome {
        WorkerExecutionOutcome::Accepted => ExecutionOutcome::Accepted,
        WorkerExecutionOutcome::Busy => ExecutionOutcome::Busy,
        WorkerExecutionOutcome::Rejected => ExecutionOutcome::Rejected,
        WorkerExecutionOutcome::Errored => ExecutionOutcome::Errored,
        WorkerExecutionOutcome::Unsupported => ExecutionOutcome::Unsupported,
    };
    let acceptance = match result.outcome {
        WorkerExecutionOutcome::Accepted => CreationAcceptance::Accepted,
        WorkerExecutionOutcome::Rejected | WorkerExecutionOutcome::Unsupported => {
            CreationAcceptance::Rejected
        }
        WorkerExecutionOutcome::Busy | WorkerExecutionOutcome::Errored => {
            CreationAcceptance::Unknown
        }
    };
    let primary = match result.startup_failure.as_ref() {
        Some(primary) => primary.clone(),
        None => worker::startup_failure::runtime_startup_attachment(
            protocol::startup_failure::RuntimeStartupCause {
                stage: protocol::startup_failure::StartupStage::Controller,
                reason: protocol::startup_failure::RuntimeStartupReason::StartupFailed,
            },
        )?,
    };
    WorkerCreateFailure::new(
        runtime_api::WorkerStartupFailure {
            primary,
            secondary: result.secondary_failures.clone(),
            resources: result.startup_resources,
            persistence: result.startup_failure_persistence,
            io_kind: result.startup_io_kind,
        },
        StartupOperationFacts {
            acceptance,
            execution,
            finalize: None,
            correlation: None,
            backend_compensation: None,
        },
    )
    .map(Some)
}
