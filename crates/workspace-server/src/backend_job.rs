//! Backend-owned Jobs with fixed input and execution limits.
//!
//! Jobs retain immutable input and final results. Each attempt binds one trial to a dedicated
//! Runtime Worker, input digest, tracked submission identity, and deadline. Requesting and
//! notification Workers are sources and destinations, not parents; stopping or removing them
//! does not cancel the Job. Worker retention and execution lifecycle follow existing Runtime
//! and Workspace resource management.
//!
//! # Replay and reevaluation
//!
//! Replaying the same Job ID and fingerprint returns the current attempt; ID reuse with different
//! input is rejected. Attempts without execution slots remain durably reserved; dispatch advances
//! on completion and restart. Only explicit reevaluation adds attempts. The store checks confirmed
//! failure, remaining attempt budget, completed cleanup of prior attempt Workers, and no occupancy
//! by other Jobs. Missing execution evidence never authorizes a new attempt.
//!
//! Serialization-key resource conflicts return the original immutable request as resource_reused.
//! This does not mean new input was processed. Pending Jobs and unfinished cleanup
//! retain resource occupancy, distinct from replay of an identical request.
//!
//! # Structured results and notifications
//!
//! Result admission matches the authenticated Worker, Workspace, Job, current attempt, input
//! digest, and tracked run, then stores bounded JSON. Identical result replay is idempotent;
//! differing results and stale attempts are rejected. Final prose, Idle, Stopped, and successful
//! model calls are not evidence of Job success. Submission authority comes from the Job binding
//! fixed by the Host at creation/Restore, not a Profile name or purpose alone.
//!
//! Notifications have delivery records separate from results. After restart, unknown deliveries
//! are retried with the same tracked notification ID. Results survive stopped/missing destinations
//! without rerunning the model. Execution reconciliation and resource release are separate from
//! the accepted result; absence of a Worker or a response is not proof that its effects ended.
//! Exactly-once execution of arbitrary external side effects is not guaranteed.
//!
//! # Structured failure recording / investigation
//!
//! Failure evidence is attached by the existing store transaction, never by a
//! second write or notification. The `*_with_cause` store APIs add optional
//! `BackgroundFailure` to reconciliation, terminal failure, cleanup preflight,
//! and cleanup completion. Legacy calls remain reader-compatible with no facts.
//! Terminal replay returns original evidence, never backfills historical prose.
//!
//! Dispatch/startup producers must convert the retained `WorkerStartupFailure`
//! primary with `background_failure_from_startup` before reducing legacy details
//! to text. A failed conversion is independent projection failure, not an excuse
//! to replace a known domain cause with a generic local reason. Input/terminal
//! producers without known domain facts can select `BackgroundJobCause` at the
//! observation site. Cleanup uses `worker_cleanup_failure_cause`, never the Job's
//! primary cause/result. Notification errors remain in the delivery ledger.
//!
//! To investigate, authorize access to the Workspace/Job first, then query the
//! same Job/attempt/input digest/Worker/run and reproject `StoredFailure` with
//! current domain visibility. Legacy absence, unsupported and corrupt attachments
//! remain distinct and do not change the authoritative execution state. A start
//! refusal requires the existing admission/allocation proof; uncertain admission
//! requires the same receipt reconciliation; cleanup failure requires the exact
//! owner/fence checks. No cause/retry hint/timeout authorizes a replacement run.
//! A store error is not durable success: preserve the observed primary separately
//! from the save error and use existing recovery, not a new Job or second write.
//!
//! Nullable failure attachments do not change the current Job structure. Missing facts
//! never authorize inference from retained prose or replacement execution.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use worker_runtime::identity::RuntimeWorkerRef;

use crate::{Error, Result};

pub use protocol::background_failure::{BackgroundFailure, StoredFailure};

pub(crate) mod execution_evidence;
pub(crate) mod observation;
mod record_codec;
pub(crate) use record_codec::{decode_attempt_row, decode_job_row};

/// Preserve the retained Runtime primary via its domain Storage projector.
/// Secondary cleanup/save facts remain independent; this is not a durable write.
pub fn background_failure_from_startup(
    failure: &runtime_api::WorkerStartupFailure,
) -> std::result::Result<BackgroundFailure, error_contract::ContractError> {
    BackgroundFailure::from_startup_primary(&failure.primary)
}

/// Select retained startup/control facts by type, never by diagnostic severity,
/// prose or position. Generic execution rejection/failure describes the outer
/// startup result, not a second primary. Specific conflicting typed causes are
/// projection failure, never permission to pick one or use a generic Job cause.
pub(crate) fn diagnostic_failure_cause(
    diagnostics: &[crate::hosts::RuntimeDiagnostic],
    fallback: BackgroundJobCause,
) -> std::result::Result<BackgroundFailure, error_contract::ContractError> {
    let mut primary = None;
    let has_startup = diagnostics
        .iter()
        .any(|diagnostic| diagnostic.startup.is_some());
    for diagnostic in diagnostics {
        let startup = diagnostic
            .startup
            .as_ref()
            .map(background_failure_from_startup)
            .transpose()?;
        let control = diagnostic
            .control
            .filter(|cause| {
                !has_startup
                    || !matches!(
                        cause,
                        protocol::control_failure::RuntimeControlCause::ExecutionRejected
                            | protocol::control_failure::RuntimeControlCause::ExecutionFailed
                    )
            })
            .map(|cause| {
                let facts = error_contract::FailureFacts::new(cause)?;
                BackgroundFailure::from_projected(&error_contract::project_failure::<
                    error_contract::Storage,
                    _,
                >(&facts, &())?)
            })
            .transpose()?;
        for cause in startup.into_iter().chain(control) {
            if primary.as_ref().is_some_and(|known| known != &cause) {
                return Err(error_contract::ContractError::ProjectionUnavailable);
            }
            primary = Some(cause);
        }
    }
    match primary {
        Some(primary) => Ok(primary),
        None => fallback.storage(),
    }
}

/// Preserve an already retained primary, including a failed projection. A known
/// but unprojectable primary must not be replaced by a local fallback on recovery.
pub(crate) fn operation_failure_cause(
    error: &Error,
    fallback: BackgroundJobCause,
) -> std::result::Result<BackgroundFailure, error_contract::ContractError> {
    match error {
        Error::RemovalLookup(lookup) => {
            let facts = error_contract::FailureFacts::new(*lookup)?;
            BackgroundFailure::from_projected(&error_contract::project_failure::<
                error_contract::Storage,
                _,
            >(&facts, &())?)
        }
        Error::BackendJobFailure { failure_cause, .. } => failure_cause
            .clone()
            .ok_or(error_contract::ContractError::ProjectionUnavailable),
        Error::RuntimeControlFailed { cause, .. } => {
            let facts = error_contract::FailureFacts::new(cause.clone())?;
            BackgroundFailure::from_projected(&error_contract::project_failure::<
                error_contract::Storage,
                _,
            >(&facts, &())?)
        }
        _ => fallback.storage(),
    }
}

/// Cleanup has its own cause; never copy the terminal Job/startup cause here.
pub(crate) fn worker_cleanup_failure_cause(
    error: &Error,
) -> std::result::Result<BackgroundFailure, error_contract::ContractError> {
    operation_failure_cause(error, BackgroundJobCause::CleanupFailed)
}

/// Preserve a retained supported startup/control primary across receipt/timeout updates.
/// The new operation state still comes from its existing owner, not from this cause.
pub(crate) fn prefer_retained_primary_cause(
    retained: Option<&StoredFailure>,
    new: Option<&BackgroundFailure>,
) -> std::result::Result<Option<BackgroundFailure>, error_contract::ContractError> {
    if let Some(retained) = retained {
        if matches!(
            retained.decode::<protocol::session_failure::SessionRegistrationCause>(),
            error_contract::DecodeFailure::Known(_)
        ) {
            return BackgroundFailure::from_projected(&retained.project_for::<error_contract::Storage,
                protocol::session_failure::SessionRegistrationCause>(&())?).map(Some);
        }
        if matches!(
            retained.decode::<protocol::startup_failure::RuntimeStartupCause>(),
            error_contract::DecodeFailure::Known(_)
        ) {
            return BackgroundFailure::from_projected(&retained.project_for::<error_contract::Storage,
                protocol::startup_failure::RuntimeStartupCause>(&())?).map(Some);
        }
        if matches!(
            retained.decode::<protocol::control_failure::RuntimeControlCause>(),
            error_contract::DecodeFailure::Known(_)
        ) {
            return BackgroundFailure::from_projected(&retained.project_for::<error_contract::Storage, protocol::control_failure::RuntimeControlCause>(&())?).map(Some);
        }
        if !matches!(
            retained.decode::<BackgroundJobCause>(),
            error_contract::DecodeFailure::Known(_)
        ) {
            return Err(error_contract::ContractError::ProjectionUnavailable);
        }
    }
    Ok(new.cloned())
}

/// Always return the observed operation failure. Projection and persistence are
/// independent secondary observations, even when both fail. The caller supplies
/// the existing transaction, so there is no second ledger or replacement write.
pub(crate) fn record_operation_failure<T>(
    primary: Error,
    cause: std::result::Result<BackgroundFailure, error_contract::ContractError>,
    record: impl FnOnce(Option<&BackgroundFailure>) -> Result<T>,
) -> Error {
    record_retained_operation_failure(std::sync::Arc::new(primary), cause, record)
}

pub(crate) fn record_retained_operation_failure<T>(
    primary: std::sync::Arc<Error>,
    cause: std::result::Result<BackgroundFailure, error_contract::ContractError>,
    record: impl FnOnce(Option<&BackgroundFailure>) -> Result<T>,
) -> Error {
    let mut recording = Vec::new();
    let failure_cause = match cause {
        Ok(cause) => Some(cause),
        Err(error) => {
            recording.push(Error::BackendJobCauseProjection(error));
            None
        }
    };
    if let Err(error) = record(failure_cause.as_ref()) {
        recording.push(error);
    }
    Error::BackendJobFailure {
        primary,
        failure_cause,
        recording,
    }
}

/// Save an observation without changing a caller's existing nonterminal control
/// flow on successful recording. On failure, retain the original operation too.
pub(crate) fn record_failure_observation<T>(
    primary: Error,
    cause: std::result::Result<BackgroundFailure, error_contract::ContractError>,
    record: impl FnOnce(Option<&BackgroundFailure>) -> Result<T>,
) -> Result<T> {
    let mut saved = None;
    let error = record_operation_failure(primary, cause, |cause| {
        record(cause).map(|value| saved = Some(value))
    });
    match saved {
        Some(value) if matches!(&error, Error::BackendJobFailure { recording, .. } if recording.is_empty()) => {
            Ok(value)
        }
        _ => Err(error),
    }
}

/// Owner-selected local evidence when no more specific domain cause exists.
/// Never determines state, cleanup completion or retry safety.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundJobCause {
    DispatchFailed,
    InputFailed,
    ExecutionFailed,
    ReconciliationRequired,
    JournalAttemptFenced,
    DeadlineExceeded,
    CleanupFailed,
    CleanupAdmissionUnconfirmed,
}

impl BackgroundJobCause {
    fn reason(self) -> &'static str {
        match self {
            Self::DispatchFailed => "dispatch_failed",
            Self::InputFailed => "input_failed",
            Self::ExecutionFailed => "execution_failed",
            Self::ReconciliationRequired => "reconciliation_required",
            Self::JournalAttemptFenced => "journal_attempt_fenced",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::CleanupFailed => "cleanup_failed",
            Self::CleanupAdmissionUnconfirmed => "cleanup_admission_unconfirmed",
        }
    }
    fn explanation(self) -> &'static str {
        match self {
            Self::DispatchFailed => "Backend Job Worker dispatch failed.",
            Self::InputFailed => "Backend Job input submission failed.",
            Self::ExecutionFailed => "Backend Job execution failed.",
            Self::JournalAttemptFenced => {
                "Backend Journal attempt ended before all required recording completed; retained operations remain valid."
            }
            Self::ReconciliationRequired => {
                "Backend Job execution evidence requires reconciliation."
            }
            Self::DeadlineExceeded => {
                "Backend Job execution deadline elapsed; termination is not implied."
            }
            Self::CleanupFailed => "Backend Job Worker cleanup failed.",
            Self::CleanupAdmissionUnconfirmed => {
                "Backend Job cleanup Host admission could not be confirmed."
            }
        }
    }
    pub fn storage(self) -> std::result::Result<BackgroundFailure, error_contract::ContractError> {
        let facts = error_contract::FailureFacts::new(self)?;
        BackgroundFailure::from_projected(&error_contract::project_failure::<
            error_contract::Storage,
            _,
        >(&facts, &())?)
    }
}
impl error_contract::FailureCause for BackgroundJobCause {
    fn identity(&self) -> error_contract::FailureIdentity {
        error_contract::FailureIdentity {
            domain: "backend_job",
            reason: self.reason(),
            details_version: 1,
            category: match self {
                Self::ReconciliationRequired => error_contract::Category::Unknown,
                _ => error_contract::Category::Internal,
            },
        }
    }
    fn validate(&self) -> std::result::Result<(), error_contract::ContractError> {
        Ok(())
    }
}
impl error_contract::WireDetails for BackgroundJobCause {
    fn supports(domain: &str, reason: &str, version: u16) -> bool {
        domain == "backend_job"
            && version == 1
            && matches!(
                reason,
                "dispatch_failed"
                    | "input_failed"
                    | "execution_failed"
                    | "reconciliation_required"
                    | "journal_attempt_fenced"
                    | "deadline_exceeded"
                    | "cleanup_failed"
                    | "cleanup_admission_unconfirmed"
            )
    }
}
/// Current query-boundary decision, never deserialized from retained evidence.
#[derive(Debug, Clone, Copy, Default)]
pub struct BackgroundJobFailureVisibility {
    pub can_view_cause: bool,
}
macro_rules! project_job_cause_internal {
    ($($audience:ty),*) => {$(
        impl error_contract::ProjectFor<$audience> for BackgroundJobCause {
            type Authorization = ();
            type Details = Self;
            fn disclose(&self, _: &error_contract::FailureFacts<Self>, _: &())
                -> std::result::Result<error_contract::Disclosure<Self>, error_contract::ContractError> {
                Ok(error_contract::Disclosure::new(*self, self.explanation()))
            }
        }
    )*};
}
project_job_cause_internal!(error_contract::Storage, error_contract::InternalTransfer);
macro_rules! project_job_cause_public {
    ($($audience:ty),*) => {$(
        impl error_contract::ProjectFor<$audience> for BackgroundJobCause {
            type Authorization = BackgroundJobFailureVisibility;
            type Details = Self;
            fn disclose(&self, _: &error_contract::FailureFacts<Self>, current: &Self::Authorization)
                -> std::result::Result<error_contract::Disclosure<Self>, error_contract::ContractError> {
                if !current.can_view_cause { return Err(error_contract::ContractError::ProjectionUnavailable); }
                Ok(error_contract::Disclosure::new(*self, self.explanation()))
            }
        }
    )*};
}
project_job_cause_public!(error_contract::Browser, error_contract::Tool);

/// Query-time observations. Retained bytes never become a fresh disclosure capability.
/// The existing owner must authorize the exact Job/attempt before supplying current visibility.
pub enum BackendJobFailureObservation<A> {
    LegacyWithoutFacts,
    Job(error_contract::ProjectedFailure<A, BackgroundJobCause>),
    Control(error_contract::ProjectedFailure<A, protocol::control_failure::RuntimeControlCause>),
    Session(
        error_contract::ProjectedFailure<A, protocol::session_failure::SessionRegistrationCause>,
    ),
    Startup(error_contract::ProjectedFailure<A, protocol::startup_failure::RuntimeStartupCause>),
    Unsupported,
    Corrupt,
    NotVisible,
}

pub struct BackendJobFailureObservations<A> {
    pub primary: BackendJobFailureObservation<A>,
    pub cleanup: BackendJobFailureObservation<A>,
}

macro_rules! backend_query_projection {
    ($method:ident, $audience:ty) => {
        impl BackendJobRecord {
            pub fn $method(
                &self,
                current: &BackgroundJobFailureVisibility,
            ) -> BackendJobFailureObservation<$audience> {
                project_background_failure::<$audience>(self.failure_cause.as_ref(), current)
            }
        }
        impl BackendJobAttemptRecord {
            pub fn $method(
                &self,
                current: &BackgroundJobFailureVisibility,
            ) -> BackendJobFailureObservations<$audience> {
                BackendJobFailureObservations {
                    primary: project_background_failure::<$audience>(
                        self.failure_cause.as_ref(),
                        current,
                    ),
                    cleanup: project_background_failure::<$audience>(
                        self.worker_cleanup_failure_cause.as_ref(),
                        current,
                    ),
                }
            }
        }
    };
}
backend_query_projection!(failure_for_browser, error_contract::Browser);
backend_query_projection!(failure_for_tool, error_contract::Tool);

fn project_background_failure<A: error_contract::Audience>(
    stored: Option<&StoredFailure>,
    current: &BackgroundJobFailureVisibility,
) -> BackendJobFailureObservation<A>
where
    protocol::control_failure::RemovalLookup: error_contract::ProjectFor<
            A,
            Authorization = (),
            Details = protocol::control_failure::RuntimeControlCause,
        >,
    BackgroundJobCause: error_contract::ProjectFor<
            A,
            Authorization = BackgroundJobFailureVisibility,
            Details = BackgroundJobCause,
        >,
    protocol::control_failure::RuntimeControlCause: error_contract::ProjectFor<
            A,
            Authorization = (),
            Details = protocol::control_failure::RuntimeControlCause,
        >,
    protocol::startup_failure::RuntimeStartupCause: error_contract::ProjectFor<
            A,
            Authorization = (),
            Details = protocol::startup_failure::RuntimeStartupCause,
        >,
    protocol::session_failure::SessionRegistrationCause: error_contract::ProjectFor<
            A,
            Authorization = protocol::session_failure::SessionFailureVisibility,
            Details = protocol::session_failure::SessionRegistrationCause,
        >,
{
    use BackendJobFailureObservation as O;
    use error_contract::DecodeFailure;
    if !current.can_view_cause {
        return O::NotVisible;
    }
    let Some(stored) = stored else {
        return O::LegacyWithoutFacts;
    };
    macro_rules! known {
        ($domain:ty, $auth:expr, $variant:ident) => {
            if matches!(stored.decode::<$domain>(), DecodeFailure::Known(_)) {
                return match stored.project_for::<A, $domain>($auth) {
                    Ok(projected) => O::$variant(projected),
                    Err(_) => O::NotVisible,
                };
            }
        };
    }
    known!(
        protocol::session_failure::SessionRegistrationCause,
        &protocol::session_failure::SessionFailureVisibility {
            can_view_cause: true
        },
        Session
    );
    known!(protocol::startup_failure::RuntimeStartupCause, &(), Startup);
    if let DecodeFailure::Known(received) =
        stored.decode::<protocol::control_failure::RuntimeControlCause>()
        && let Some(lookup) =
            protocol::control_failure::RemovalLookup::from_received(received.facts())
    {
        return match error_contract::FailureFacts::new(lookup)
            .and_then(|facts| error_contract::project_failure::<A, _>(&facts, &()))
        {
            Ok(projected) => O::Control(projected),
            Err(_) => O::NotVisible,
        };
    }
    known!(protocol::control_failure::RuntimeControlCause, &(), Control);
    match stored.decode::<BackgroundJobCause>() {
        DecodeFailure::Known(_) => match stored.project_for::<A, BackgroundJobCause>(current) {
            Ok(projected) => O::Job(projected),
            Err(_) => O::NotVisible,
        },
        DecodeFailure::Unsupported(_) => O::Unsupported,
        DecodeFailure::Corrupt(_) => O::Corrupt,
    }
}

pub const BACKEND_JOB_RUNTIME_ID: &str = crate::hosts::EMBEDDED_RUNTIME_ID;
pub use job::{
    ABSOLUTE_MAX_ATTEMPTS, ABSOLUTE_MAX_CONCURRENT_JOBS, ABSOLUTE_MAX_RESULT_BYTES,
    DEFAULT_JOB_TIMEOUT_SECONDS, DEFAULT_MAX_ATTEMPTS, DEFAULT_MAX_CONCURRENT_JOBS,
    DEFAULT_MAX_RESULT_BYTES, JobResultSubmission as BackendJobResultSubmission,
    MAX_JOB_DELIVERY_BYTES, MAX_JOB_FAILURE_BYTES, MAX_JOB_INPUT_BYTES, MAX_JOB_INSTRUCTION_BYTES,
    MAX_JOB_PURPOSE_BYTES, MAX_JOB_REFERENCE_BYTES, MAX_JOB_TIMEOUT_SECONDS, attempt_id,
    bounded_failure_detail,
};

// Preserve the Backend InvalidInput surface and its exact historical messages.
fn backend_error(error: job::JobError) -> Error {
    match error {
        job::JobError::InvalidInput(detail) => {
            Error::InvalidInput(detail.replacen("Job ", "Backend Job ", 1))
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackendJobState {
    Pending,
    /// Outcome saved; execution, Host effects or resource retirement remain owned.
    Finalizing,
    Completed,
    Failed,
}

impl From<BackendJobState> for job::JobState {
    fn from(state: BackendJobState) -> Self {
        match state {
            BackendJobState::Pending => Self::Pending,
            BackendJobState::Finalizing => Self::Finalizing,
            BackendJobState::Completed => Self::Completed,
            BackendJobState::Failed => Self::Failed,
        }
    }
}

impl BackendJobState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Finalizing => "finalizing",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "finalizing" => Ok(Self::Finalizing),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            other => Err(Error::Store(format!("unknown Backend Job state `{other}`"))),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackendJobAttemptState {
    Reserved,
    Dispatching,
    Dispatched,
    Completed,
    Failed,
}

impl From<BackendJobAttemptState> for job::JobAttemptState {
    fn from(state: BackendJobAttemptState) -> Self {
        match state {
            BackendJobAttemptState::Reserved => Self::Reserved,
            BackendJobAttemptState::Dispatching => Self::Dispatching,
            BackendJobAttemptState::Dispatched => Self::Dispatched,
            BackendJobAttemptState::Completed => Self::Completed,
            BackendJobAttemptState::Failed => Self::Failed,
        }
    }
}

impl BackendJobAttemptState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Dispatching => "dispatching",
            Self::Dispatched => "dispatched",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "reserved" => Ok(Self::Reserved),
            "dispatching" => Ok(Self::Dispatching),
            "dispatched" => Ok(Self::Dispatched),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            other => Err(Error::Store(format!(
                "unknown Backend Job attempt state `{other}`"
            ))),
        }
    }

    pub fn terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BackendJobLimits {
    #[serde(default = "default_max_concurrent_jobs")]
    pub max_concurrent_jobs: u16,
    #[serde(default = "default_job_timeout_seconds")]
    pub timeout_seconds: u32,
    #[serde(default = "default_max_result_bytes")]
    pub max_result_bytes: u32,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u8,
}

impl Default for BackendJobLimits {
    fn default() -> Self {
        Self {
            max_concurrent_jobs: DEFAULT_MAX_CONCURRENT_JOBS,
            timeout_seconds: DEFAULT_JOB_TIMEOUT_SECONDS,
            max_result_bytes: DEFAULT_MAX_RESULT_BYTES,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }
}

impl BackendJobLimits {
    pub fn validate(&self) -> Result<()> {
        job::JobLimits::from(self).validate().map_err(backend_error)
    }
}

impl From<&BackendJobLimits> for job::JobLimits {
    fn from(limits: &BackendJobLimits) -> Self {
        Self {
            max_concurrent_jobs: limits.max_concurrent_jobs,
            timeout_seconds: limits.timeout_seconds,
            max_result_bytes: limits.max_result_bytes,
            max_attempts: limits.max_attempts,
        }
    }
}

impl From<job::JobLimits> for BackendJobLimits {
    fn from(limits: job::JobLimits) -> Self {
        Self {
            max_concurrent_jobs: limits.max_concurrent_jobs,
            timeout_seconds: limits.timeout_seconds,
            max_result_bytes: limits.max_result_bytes,
            max_attempts: limits.max_attempts,
        }
    }
}

const fn default_max_concurrent_jobs() -> u16 {
    DEFAULT_MAX_CONCURRENT_JOBS
}
const fn default_job_timeout_seconds() -> u32 {
    DEFAULT_JOB_TIMEOUT_SECONDS
}
const fn default_max_result_bytes() -> u32 {
    DEFAULT_MAX_RESULT_BYTES
}
const fn default_max_attempts() -> u8 {
    DEFAULT_MAX_ATTEMPTS
}

/// Explicit Backend-issued domain capabilities, never inferred from purpose or profile.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BackendJobGrants {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subjektiv_consolidation: Option<SubjektivConsolidationGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subjektiv_journal: Option<SubjektivJournalGrant>,
}

impl BackendJobGrants {
    pub fn is_empty(&self) -> bool {
        self.subjektiv_consolidation.is_none() && self.subjektiv_journal.is_none()
    }
}

/// Authority handed from the signed Memory producer to each catalog write.
/// The reservation is not a permit to supply input after the body changes.
#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemoryJobOrigin {
    pub(crate) binding_id: String,
    pub(crate) body: crate::store::WorkerSingletonLease,
}

#[cfg(unix)]
pub(crate) struct MemoryJobPlan {
    pub(crate) candidate_count: usize,
    pub(crate) total_bytes: u64,
    pub(crate) action: MemoryJobAction,
}

#[cfg(unix)]
pub(crate) enum MemoryJobAction {
    Skip {
        status: &'static str,
        summary: String,
    },
    Dispatch {
        origin: MemoryJobOrigin,
        request: Box<BackendJobRequest>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubjektivConsolidationGrant {
    pub subject_id: String,
    /// Exact immutable candidate scope. Empty is a surface-only refresh grant:
    /// the subject is still locked, but no candidate access is authorized.
    pub candidate_ids: Vec<String>,
}

/// A frozen public-source capability, separate from subject Memory administration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubjektivJournalGrant {
    /// Immutable producer lifetime for this source Session, never a live writer lease.
    /// It must match retained provenance even after the original body is released.
    pub binding_id: String,
    pub subject_id: String,
    pub session_id: String,
    pub journal_id: String,
    pub selected_ranges: Vec<subjektiv::journal::JournalSourceRange>,
}

pub fn journal_serialization_key(journal_id: &str) -> String {
    format!("subjektiv-journal:{journal_id}")
}

/// Common runner lock identity for a subject, independent of the candidate snapshot.
pub fn subjektiv_serialization_key(subject_id: &str) -> String {
    format!("subjektiv-consolidation:{subject_id}")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BackendJobRequest {
    /// Stable caller-selected idempotency key within one Workspace.
    pub job_id: String,
    /// Stable machine-readable use-site name, for example `ticket_item_check`.
    pub purpose: String,
    /// Durable domain reference used to reload or explain the input.
    pub input_ref: String,
    /// Bounded immutable input snapshot. This must not contain credentials.
    pub input: Value,
    /// Bounded task instruction; the profile supplies the system instruction.
    pub instruction: String,
    /// Existing configured profile selector. Job dispatch never accepts raw profile source.
    pub profile: String,
    /// Immutable domain grants; profile resolution alone never grants access.
    #[serde(default, skip_serializing_if = "BackendJobGrants::is_empty")]
    pub grants: BackendJobGrants,
    /// Optional common-runner single-flight resource, not a separate domain state machine.
    /// Consolidation grants always derive their subject lock; an explicit key must match it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serialization_key: Option<String>,
    /// Writer provenance and optional advisory destination, not parent ownership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_worker: Option<RuntimeWorkerRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_target: Option<RuntimeWorkerRef>,
    #[serde(default)]
    pub limits: BackendJobLimits,
}

impl BackendJobRequest {
    /// Adapt neutral intent without granting domain access or writer/notification
    /// authority. Validation remains the Backend submission boundary's job;
    /// the caller-selected profile is retained exactly, with no fallback.
    pub fn from_job_request(request: job::JobRequest) -> Self {
        Self {
            job_id: request.job_id,
            purpose: request.purpose,
            input_ref: request.input_ref,
            input: request.input,
            instruction: request.instruction,
            profile: request.profile,
            grants: BackendJobGrants::default(),
            serialization_key: request.serialization_key,
            source_worker: None,
            notification_target: None,
            limits: request.limits.into(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        let request = self.to_job_request();
        request.validate_fields().map_err(backend_error)?;
        if let Some(grant) = &self.grants.subjektiv_consolidation {
            validate_identifier("grant subject_id", &grant.subject_id, 256)?;
            if grant.candidate_ids.len() > 256 {
                return Err(Error::InvalidInput(
                    "Backend Job consolidation grant requires 0..=256 candidate ids".into(),
                ));
            }
            let mut seen = std::collections::HashSet::new();
            for id in &grant.candidate_ids {
                validate_identifier("grant candidate_id", id, 256)?;
                if !seen.insert(id) {
                    return Err(Error::InvalidInput(
                        "Backend Job consolidation grant has duplicate candidate ids".into(),
                    ));
                }
            }
            if let Some(key) = &self.serialization_key
                && *key != subjektiv_serialization_key(&grant.subject_id)
            {
                return Err(Error::InvalidInput(
                    "Backend Job serialization_key must match the consolidation subject lock"
                        .into(),
                ));
            }
        }
        if let Some(grant) = &self.grants.subjektiv_journal {
            if self.grants.subjektiv_consolidation.is_some() {
                return Err(Error::InvalidInput(
                    "Journal and Memory grants are mutually exclusive".into(),
                ));
            }
            for (name, id) in [
                ("journal source lifetime", &grant.binding_id),
                ("journal subject", &grant.subject_id),
                ("journal session", &grant.session_id),
                ("journal id", &grant.journal_id),
            ] {
                validate_identifier(name, id, 256)?;
            }
            if grant.selected_ranges.is_empty()
                || grant.selected_ranges.len() > subjektiv::journal::MAX_JOURNAL_RANGES
                || grant.selected_ranges.iter().any(|r| {
                    r.source.session_id != grant.session_id
                        || r.bytes.start >= r.bytes.end
                        || r.bytes.end > r.source.total_bytes
                })
                || self.serialization_key.as_deref()
                    != Some(journal_serialization_key(&grant.journal_id).as_str())
            {
                return Err(Error::InvalidInput(
                    "invalid Journal range capability or serialization key".into(),
                ));
            }
        }
        request.validate_input().map_err(backend_error)?;
        self.limits.validate()
    }

    /// Transport-neutral projection only. Domain grants, writer authority and
    /// derived resource locks remain Backend-owned; never fingerprint this
    /// projection as a substitute for the full Backend intent.
    pub fn to_job_request(&self) -> job::JobRequest {
        job::JobRequest {
            job_id: self.job_id.clone(),
            purpose: self.purpose.clone(),
            input_ref: self.input_ref.clone(),
            input: self.input.clone(),
            instruction: self.instruction.clone(),
            profile: self.profile.clone(),
            serialization_key: self.serialization_key.clone(),
            limits: (&self.limits).into(),
        }
    }

    /// Validate selector syntax only. Registry existence and resolution are dispatch authority.
    pub fn profile_selector(&self) -> Result<manifest::ProfileSelector> {
        job::profile_selector(&self.profile).map_err(backend_error)
    }

    /// Effective single-flight key. Typed grants cannot bypass their subject fence.
    pub fn resource_key(&self) -> Option<String> {
        self.grants
            .subjektiv_consolidation
            .as_ref()
            .map(|grant| subjektiv_serialization_key(&grant.subject_id))
            .or_else(|| {
                self.grants
                    .subjektiv_journal
                    .as_ref()
                    .map(|g| journal_serialization_key(&g.journal_id))
            })
            .or_else(|| self.serialization_key.clone())
    }

    pub fn input_digest(&self) -> Result<String> {
        self.to_job_request().input_digest().map_err(backend_error)
    }

    pub fn fingerprint(&self) -> Result<String> {
        self.validate()?;
        job::fingerprint(self).map_err(backend_error)
    }

    pub fn worker_input(&self, attempt_id: &str) -> Result<String> {
        job::worker_input_with_label(&self.to_job_request(), attempt_id, "Backend Job")
            .map_err(backend_error)
    }
}

/// Availability of the immutable input body, independent of execution outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobInputDisposition {
    Available,
    Reclaimed,
    Erased,
}

impl JobInputDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Reclaimed => "reclaimed",
            Self::Erased => "erased",
        }
    }
}

/// Host-authorized retirement; erasure does not change outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobInputRetirementReason {
    Completed,
    ExplicitErasure,
}

impl JobInputRetirementReason {
    pub fn disposition(self) -> JobInputDisposition {
        match self {
            Self::Completed => JobInputDisposition::Reclaimed,
            Self::ExplicitErasure => JobInputDisposition::Erased,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BackendJobRecord {
    pub workspace_id: String,
    /// Receipt metadata. After retirement `input` is null; use the verified loader to execute.
    pub request: BackendJobRequest,
    pub input_digest: String,
    pub input_disposition: JobInputDisposition,
    pub intent_fingerprint: String,
    pub state: BackendJobState,
    pub current_attempt: u8,
    pub result: Option<Value>,
    pub result_digest: Option<String>,
    pub failure_category: Option<String>,
    pub failure_detail: Option<String>,
    /// Internal evidence; public DTOs must explicitly reproject it.
    #[serde(skip)]
    pub failure_cause: Option<StoredFailure>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

impl BackendJobRecord {
    /// Verify the original immutable body and envelope before any execution or retry.
    /// No Session read or replay request may repair unavailable/corrupt input.
    pub fn load_executable_request(&self) -> Result<&BackendJobRequest> {
        if self.input_disposition != JobInputDisposition::Available {
            return Err(Error::InvalidInput(format!(
                "Backend Job input is {}",
                self.input_disposition.as_str()
            )));
        }
        self.request.validate()?;
        if self.request.input_digest()? != self.input_digest
            || self.request.fingerprint()? != self.intent_fingerprint
        {
            return Err(Error::Store(
                "Backend Job immutable input or intent fingerprint mismatch".into(),
            ));
        }
        Ok(&self.request)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackendJobWorkerCleanupState {
    Pending,
    Executing,
    Completed,
    Failed,
}

impl BackendJobWorkerCleanupState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Executing => "executing",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "executing" => Ok(Self::Executing),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            other => Err(Error::Store(format!(
                "unknown Backend Job Worker cleanup state `{other}`"
            ))),
        }
    }
}

/// Host-owned settlement of domain result application, independent of execution,
/// result acceptance, cleanup and input retirement. This is not a Job outcome.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobResultApplicationDisposition {
    Applied,
    NotRequired,
}

impl JobResultApplicationDisposition {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::NotRequired => "not_required",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "applied" => Ok(Self::Applied),
            "not_required" => Ok(Self::NotRequired),
            other => Err(Error::Store(format!(
                "unknown Backend Job result application disposition `{other}`"
            ))),
        }
    }
}

/// Immutable application receipt. Replay returns the original settlement time,
/// even when execution/cleanup/input retirement have subsequently progressed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackendJobResultApplicationReceipt {
    pub workspace_id: String,
    pub job_id: String,
    pub attempt_id: String,
    pub attempt: u8,
    pub input_digest: String,
    pub intent_fingerprint: String,
    pub worker: Option<RuntimeWorkerRef>,
    pub runtime_run_id: Option<String>,
    pub disposition: JobResultApplicationDisposition,
    pub recorded_at: String,
    pub replayed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BackendJobAttemptRecord {
    pub workspace_id: String,
    pub job_id: String,
    pub attempt_id: String,
    pub attempt: u8,
    pub input_digest: String,
    pub state: BackendJobAttemptState,
    pub worker: Option<RuntimeWorkerRef>,
    pub runtime_run_id: Option<String>,
    pub dispatched_at: Option<String>,
    /// The Reserved -> Failed transaction closed dispatch admission before any
    /// allocation was allowed. Absence of a Worker or a terminal state is not this proof.
    pub allocation_precluded_at: Option<String>,
    pub deadline_at: String,
    pub result: Option<Value>,
    pub result_digest: Option<String>,
    pub failure_category: Option<String>,
    pub failure_detail: Option<String>,
    #[serde(skip)]
    pub failure_cause: Option<StoredFailure>,
    /// None means unsettled, not failed or implicitly applied.
    #[serde(default)]
    pub result_application_disposition: Option<JobResultApplicationDisposition>,
    #[serde(default)]
    pub result_application_recorded_at: Option<String>,
    pub worker_cleanup_state: Option<BackendJobWorkerCleanupState>,
    /// Cleanup never replaces the original result/cause.
    #[serde(skip)]
    pub worker_cleanup_failure_cause: Option<StoredFailure>,
    pub worker_cleanup_failure_category: Option<String>,
    pub worker_cleanup_failure_detail: Option<String>,
    pub worker_cleanup_updated_at: Option<String>,
    pub worker_cleanup_completed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BackendJobReservation {
    pub job: BackendJobRecord,
    pub attempt: BackendJobAttemptRecord,
    /// Exact replay of the caller-selected immutable intent.
    pub replayed: bool,
    /// A different intent already fences this resource. The returned request is
    /// the original snapshot; the caller must defer its new input to a followup.
    #[serde(default)]
    pub resource_reused: bool,
}

impl BackendJobReservation {
    pub fn outcome(&self) -> job::JobOutcome {
        job_outcome(&self.job, &self.attempt)
    }
}

pub(crate) enum CatalogMemoryResult {
    Accepted(Box<BackendJobResultAcceptance>),
    Correctable { rebuild_surface: bool },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BackendJobResultAcceptance {
    pub job: BackendJobRecord,
    pub attempt: BackendJobAttemptRecord,
    pub replayed: bool,
}

impl BackendJobResultAcceptance {
    pub fn outcome(&self) -> job::JobOutcome {
        job_outcome(&self.job, &self.attempt)
    }
}

// Project the durable Job outcome, not Worker lifecycle, cleanup or delivery.
// The paired attempt supplies its own identity, number and execution state.
fn job_outcome(job: &BackendJobRecord, attempt: &BackendJobAttemptRecord) -> job::JobOutcome {
    job::JobOutcome {
        job_id: job.request.job_id.clone(),
        input_digest: attempt.input_digest.clone(),
        attempt_id: attempt.attempt_id.clone(),
        attempt: attempt.attempt,
        state: job.state.into(),
        attempt_state: attempt.state.into(),
        result: job.result.clone(),
        failure_category: job.failure_category.clone(),
        failure_detail: job.failure_detail.clone(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackendJobWorkerBinding {
    pub job_id: String,
    pub attempt_id: String,
    pub purpose: String,
}

/// Validate the current Job intent before reading its original creation reservation.
pub(crate) fn validate_current_allocation_intent(
    workspace: &str,
    job: &BackendJobRecord,
    attempt: &BackendJobAttemptRecord,
) -> crate::Result<()> {
    if job.workspace_id != workspace
        || attempt.workspace_id != workspace
        || job.request.job_id != attempt.job_id
        || job.current_attempt != attempt.attempt
        || job.input_digest != attempt.input_digest
        || attempt.attempt_id != attempt_id(&job.request.job_id, attempt.attempt)
    {
        return Err(crate::Error::InvalidInput(
            "allocation lookup requires the exact current Job intent".into(),
        ));
    }
    if job.input_disposition == JobInputDisposition::Available {
        job.load_executable_request()?;
    }
    Ok(())
}

pub fn allocation_key(attempt_id: &str) -> String {
    format!("backend-job:{attempt_id}")
}

/// Fixed-size Runtime request identity for the exact Job attempt. Caller-selected
/// Job ids may be longer than the Worker protocol request-id bound, so never
/// embed them directly in tracked Runtime identities.
pub fn runtime_run_id(attempt_id: &str) -> String {
    tracked_request_id("run", attempt_id.as_bytes())
}

/// Immutable source facts, not a notification routing decision.
pub(crate) fn job_notification_facts(
    job: &str,
    attempt: &str,
    id: &str,
    purpose: &str,
    target: &Option<RuntimeWorkerRef>,
    result_digest: Option<&str>,
) -> serde_json::Value {
    let source = serde_json::json!({"job_id":job,"attempt_id":attempt,"delivery_id":id});
    serde_json::json!({"principal_kind":if target.is_some(){Some("worker")}else{None}, "principal_id":null,"runtime_id":target.as_ref().map(|w|&w.runtime_id),"worker_id":target.as_ref().map(|w|&w.worker_id),"status":null,"case_state":"open","released":false,"backend_job":source,"recipient_kind":"fixed_worker","job_purpose":purpose,"result_digest":result_digest})
}

pub(crate) fn input_request(
    attempt: &BackendJobAttemptRecord,
    content: String,
) -> crate::hosts::WorkerInputRequest {
    use crate::hosts::{WorkerInputKind, WorkerInputRequest};
    WorkerInputRequest {
        source: None,
        kind: WorkerInputKind::User,
        content,
        submission_request_id: attempt.runtime_run_id.clone(),
        segments: None,
    }
}

pub(crate) fn receipt_matches(
    attempt: &BackendJobAttemptRecord,
    result: &crate::hosts::WorkerInputResult,
) -> bool {
    use crate::hosts::{InternalWorkerOperationState, WorkerInputDisposition};
    result.state == InternalWorkerOperationState::Accepted
        && result.disposition == WorkerInputDisposition::Accepted
        && attempt.worker.as_ref() == Some(&result.worker)
        && attempt.runtime_run_id.is_some()
        && result.runtime_run_id == attempt.runtime_run_id
}

pub(crate) enum ResultAcceptancePlan {
    Replay,
    Accept { digest: String, result_json: String },
}

/// Interpret an already-authorized, locked attempt observation; no store I/O.
pub(crate) fn plan_result_acceptance(
    job: &BackendJobRecord,
    attempt: &BackendJobAttemptRecord,
    source_worker: &RuntimeWorkerRef,
    submission: &BackendJobResultSubmission,
) -> crate::Result<ResultAcceptancePlan> {
    let (digest, result_json) =
        result_digest(&submission.result, job.request.limits.max_result_bytes)?;
    if submission.input_digest != job.input_digest
        || attempt.input_digest != submission.input_digest
        || attempt.attempt != job.current_attempt
    {
        return Err(Error::InvalidInput(
            "Backend Job result is stale for the current attempt or input digest".to_string(),
        ));
    }
    if attempt.worker.as_ref() != Some(source_worker) {
        return Err(Error::InvalidInput(
            "Backend Job result source is not the attempt Worker".to_string(),
        ));
    }
    if attempt.runtime_run_id.is_none() {
        return Err(Error::InvalidInput(
            "Backend Job result source has no fenced Runtime run".to_string(),
        ));
    }
    if attempt.state == BackendJobAttemptState::Completed {
        if attempt.result_digest.as_deref() != Some(digest.as_str()) {
            return Err(Error::InvalidInput(
                "Backend Job result replay conflicts with the accepted result".to_string(),
            ));
        }
        return Ok(ResultAcceptancePlan::Replay);
    }
    job.load_executable_request()?;

    if attempt.state != BackendJobAttemptState::Dispatched || job.state != BackendJobState::Pending
    {
        return Err(Error::InvalidInput(
            "Backend Job attempt no longer accepts results".to_string(),
        ));
    }
    Ok(ResultAcceptancePlan::Accept {
        digest,
        result_json,
    })
}

pub(crate) fn require_failed_retry_owner(
    job: &BackendJobRecord,
    attempt: &BackendJobAttemptRecord,
) -> crate::Result<()> {
    if job.state != BackendJobState::Failed || attempt.state != BackendJobAttemptState::Failed {
        return Err(crate::Error::InvalidInput(
            "Backend Job re-evaluation requires a definitively failed current attempt; unknown execution outcomes cannot be retried".into(),
        ));
    }
    Ok(())
}

pub(crate) fn next_retry_number(job: &BackendJobRecord) -> crate::Result<u8> {
    if job.current_attempt >= job.request.limits.max_attempts {
        return Err(crate::Error::InvalidInput(format!(
            "Backend Job `{}` reached its attempt limit",
            job.request.job_id
        )));
    }
    Ok(job.current_attempt + 1)
}

/// Fixed-size durable delivery identity, also reused as the Worker's tracked
/// notification request id so restart replay converges on one receipt.
pub fn delivery_id(job_id: &str, attempt_id: &str) -> String {
    let mut identity = Vec::with_capacity(job_id.len() + attempt_id.len() + 1);
    identity.extend_from_slice(job_id.as_bytes());
    identity.push(0);
    identity.extend_from_slice(attempt_id.as_bytes());
    tracked_request_id("notification", &identity)
}

fn tracked_request_id(kind: &str, identity: &[u8]) -> String {
    format!("backend-job-{kind}:{}", job::sha256(identity))
}

pub fn result_digest(result: &Value, max_bytes: u32) -> Result<(String, String)> {
    job::result_digest(result, max_bytes).map_err(backend_error)
}

fn validate_identifier(field: &str, value: &str, max_bytes: usize) -> Result<()> {
    job::validate_identifier(field, value, max_bytes).map_err(backend_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn producer_cause_uses_typed_primary_not_diagnostic_order_severity_or_prose() {
        use crate::hosts::RuntimeDiagnostic;
        use protocol::session_failure::{
            SessionRegistrationCause, session_registration_attachment,
        };
        let mut typed =
            RuntimeDiagnostic::new("irrelevant", "warning", "TEST_ONLY_SECRET /private/path");
        typed.startup = Some(runtime_api::WorkerStartupFailure {
            primary: session_registration_attachment(SessionRegistrationCause::binding_mismatch())
                .unwrap(),
            secondary: vec![],
            persistence: None,
            resources: None,
            io_kind: None,
        });
        let unrelated = RuntimeDiagnostic::new("unknown_worker", "error", "not the primary");
        let first = diagnostic_failure_cause(
            &[unrelated.clone(), typed.clone()],
            BackgroundJobCause::DispatchFailed,
        )
        .unwrap();
        typed.severity = crate::hosts::HostDiagnosticSeverity::Info;
        typed.message = "changed explanation".into();
        let reordered = diagnostic_failure_cause(
            &[typed.clone(), unrelated],
            BackgroundJobCause::DispatchFailed,
        )
        .unwrap();
        assert_eq!(first, reordered);
        assert!(!first.as_storage_str().contains("TEST_ONLY_SECRET"));
        let mut conflict = typed.clone();
        conflict.startup.as_mut().unwrap().primary =
            session_registration_attachment(SessionRegistrationCause::transport()).unwrap();
        assert!(
            diagnostic_failure_cause(
                &[typed.clone(), conflict],
                BackgroundJobCause::DispatchFailed
            )
            .is_err()
        );
        typed.startup.as_mut().unwrap().primary =
            serde_json::from_value(serde_json::json!("corrupt attachment")).unwrap();
        assert!(diagnostic_failure_cause(&[typed], BackgroundJobCause::DispatchFailed).is_err());
    }

    #[test]
    fn diagnostic_control_cause_survives_order_severity_prose_and_duplicate_observations() {
        use crate::hosts::{HostDiagnosticSeverity, RuntimeDiagnostic};
        use protocol::control_failure::RuntimeControlCause;

        for &cause in RuntimeControlCause::ALL {
            let mut typed =
                RuntimeDiagnostic::new("unrelated", "info", "TEST_ONLY_SECRET /private/path");
            typed.control = Some(cause);
            let unrelated = RuntimeDiagnostic::new("input_failed", "error", "not the primary");
            for fallback in [
                BackgroundJobCause::InputFailed,
                BackgroundJobCause::ReconciliationRequired,
            ] {
                let first = diagnostic_failure_cause(&[unrelated.clone(), typed.clone()], fallback)
                    .unwrap();
                let mut changed = typed.clone();
                changed.severity = HostDiagnosticSeverity::Error;
                changed.code = "another_code".into();
                changed.message = "changed explanation".into();
                let reordered = diagnostic_failure_cause(
                    &[changed, unrelated.clone(), typed.clone()],
                    fallback,
                )
                .unwrap();
                assert_eq!(first, reordered);
                assert!(!first.as_storage_str().contains("TEST_ONLY_SECRET"));
                assert!(!first.as_storage_str().contains("/private/path"));
                let stored = StoredFailure::from_storage(first.as_storage_str().into());
                match stored.decode::<RuntimeControlCause>() {
                    error_contract::DecodeFailure::Known(received) => {
                        assert_eq!(received.facts().cause(), &cause);
                    }
                    _ => panic!("typed control cause was not retained: {cause:?}"),
                }
                let error = Error::RuntimeControlFailed {
                    runtime_id: "runtime-a".into(),
                    cause,
                };
                assert_eq!(first, operation_failure_cause(&error, fallback).unwrap());
            }
        }
    }

    #[test]
    fn conflicting_diagnostic_controls_are_explicitly_ambiguous_in_either_order() {
        use crate::hosts::RuntimeDiagnostic;
        use protocol::control_failure::RuntimeControlCause;

        let mut authorization = RuntimeDiagnostic::new("ignored", "info", "authorization");
        authorization.control = Some(RuntimeControlCause::AuthorizationFailed);
        let mut transport = RuntimeDiagnostic::new("ignored", "error", "transport");
        transport.control = Some(RuntimeControlCause::TransportFailed);
        for diagnostics in [
            vec![authorization.clone(), transport.clone()],
            vec![transport, authorization],
        ] {
            assert!(matches!(
                diagnostic_failure_cause(&diagnostics, BackgroundJobCause::InputFailed),
                Err(error_contract::ContractError::ProjectionUnavailable)
            ));
        }
    }

    #[test]
    fn diagnostic_startup_and_control_primaries_are_ambiguous_even_on_one_diagnostic() {
        use crate::hosts::RuntimeDiagnostic;
        use protocol::control_failure::RuntimeControlCause;
        use protocol::session_failure::{
            SessionRegistrationCause, session_registration_attachment,
        };

        let mut startup = RuntimeDiagnostic::new("ignored", "info", "startup");
        startup.startup = Some(runtime_api::WorkerStartupFailure {
            primary: session_registration_attachment(SessionRegistrationCause::binding_mismatch())
                .unwrap(),
            secondary: vec![],
            persistence: None,
            resources: None,
            io_kind: None,
        });
        let primary =
            diagnostic_failure_cause(&[startup.clone()], BackgroundJobCause::DispatchFailed)
                .unwrap();
        for outer in [
            RuntimeControlCause::ExecutionRejected,
            RuntimeControlCause::ExecutionFailed,
        ] {
            let mut wrapped = startup.clone();
            wrapped.control = Some(outer);
            assert_eq!(
                diagnostic_failure_cause(&[wrapped], BackgroundJobCause::DispatchFailed).unwrap(),
                primary
            );
        }
        let mut control = RuntimeDiagnostic::new("ignored", "error", "control");
        control.control = Some(RuntimeControlCause::AuthorizationFailed);
        let mut combined = startup.clone();
        combined.control = control.control;
        for diagnostics in [
            vec![startup.clone(), control.clone()],
            vec![control.clone(), startup.clone()],
            vec![combined],
        ] {
            assert!(matches!(
                diagnostic_failure_cause(&diagnostics, BackgroundJobCause::ReconciliationRequired),
                Err(error_contract::ContractError::ProjectionUnavailable)
            ));
        }

        startup.startup.as_mut().unwrap().primary =
            serde_json::from_value(serde_json::json!("corrupt attachment")).unwrap();
        for diagnostics in [
            vec![startup.clone(), control.clone()],
            vec![control, startup],
        ] {
            assert!(
                diagnostic_failure_cause(&diagnostics, BackgroundJobCause::InputFailed).is_err(),
                "a valid control must not hide an unprojectable startup primary"
            );
        }
    }

    #[test]
    fn diagnostics_without_typed_primaries_use_only_the_owner_selected_fallback() {
        use crate::hosts::RuntimeDiagnostic;

        for diagnostics in [
            vec![],
            vec![RuntimeDiagnostic::new(
                "authorization_failed",
                "error",
                "runtime_control authorization_failed",
            )],
        ] {
            for fallback in [
                BackgroundJobCause::InputFailed,
                BackgroundJobCause::ReconciliationRequired,
            ] {
                assert_eq!(
                    diagnostic_failure_cause(&diagnostics, fallback).unwrap(),
                    fallback.storage().unwrap()
                );
            }
        }
    }

    #[test]
    fn producer_recording_keeps_primary_projection_and_save_failures_distinct_without_fallback() {
        let primary = Error::InvalidInput("original operation refusal".into());
        let error = record_operation_failure::<()>(
            primary,
            Err(error_contract::ContractError::ProjectionUnavailable),
            |cause| {
                assert!(
                    cause.is_none(),
                    "unprojectable primary must not mint generic Job facts"
                );
                Err(Error::DbOperationOutcomeUnknown)
            },
        );
        assert!(operation_failure_cause(&error, BackgroundJobCause::ExecutionFailed).is_err());
        assert!(!error.to_string().contains("original operation refusal"));
        match error {
            Error::BackendJobFailure {
                primary,
                failure_cause: None,
                recording,
            } => {
                assert!(matches!(primary.as_ref(), Error::InvalidInput(_)));
                assert_eq!(recording.len(), 2);
                assert!(matches!(recording[0], Error::BackendJobCauseProjection(_)));
                assert!(matches!(recording[1], Error::DbOperationOutcomeUnknown));
            }
            error => panic!("lost primary/recording separation: {error:?}"),
        }
    }

    fn request() -> BackendJobRequest {
        BackendJobRequest {
            job_id: "ticket-check:T-1:content-7".to_string(),
            purpose: "ticket_item_check".to_string(),
            input_ref: "ticket://T-1/contents/content-7".to_string(),
            input: serde_json::json!({"title": "Check me"}),
            instruction: "Check this immutable Ticket snapshot.".to_string(),
            profile: "builtin:backend-job".to_string(),
            grants: BackendJobGrants::default(),
            serialization_key: None,
            source_worker: Some(RuntimeWorkerRef::new("runtime-a", "worker-a")),
            notification_target: Some(RuntimeWorkerRef::new("runtime-a", "worker-a")),
            limits: BackendJobLimits::default(),
        }
    }

    fn reservation() -> BackendJobReservation {
        serde_json::from_value(serde_json::json!({
            "job": {
                "workspace_id": "workspace-a",
                "request": request(),
                "intent_fingerprint": request().fingerprint().unwrap(),
                "input_digest": request().input_digest().unwrap(),
                "input_disposition": "available",
                "state": "pending",
                "current_attempt": 2,
                "created_at": "created",
                "updated_at": "updated"
            },
            "attempt": {
                "workspace_id": "workspace-a",
                "job_id": "ticket-check:T-1:content-7",
                "attempt_id": "ticket-check:T-1:content-7:attempt:2",
                "attempt": 2,
                "input_digest": "7",
                "state": "reserved",
                "worker": {"runtime_id": "runtime-a", "worker_id": "worker-a"},
                "runtime_run_id": "run-a",
                "deadline_at": "deadline",
                "created_at": "created",
                "updated_at": "updated"
            },
            "replayed": false,
            "resource_reused": false
        }))
        .unwrap()
    }

    #[test]
    fn input_disposition_accepts_only_current_values_and_retirement_blocks_execution() {
        for disposition in [
            JobInputDisposition::Available,
            JobInputDisposition::Reclaimed,
            JobInputDisposition::Erased,
        ] {
            assert_eq!(
                serde_json::from_value::<JobInputDisposition>(
                    serde_json::to_value(disposition).unwrap()
                )
                .unwrap(),
                disposition
            );
            let mut job = reservation().job;
            job.input_disposition = disposition;
            assert_eq!(
                job.load_executable_request().is_ok(),
                disposition == JobInputDisposition::Available
            );
        }
        assert!(serde_json::from_str::<JobInputDisposition>("\"invalidated\"").is_err());
        assert_eq!(
            JobInputRetirementReason::Completed.disposition(),
            JobInputDisposition::Reclaimed
        );
        assert_eq!(
            JobInputRetirementReason::ExplicitErasure.disposition(),
            JobInputDisposition::Erased
        );
    }

    #[test]
    fn executable_input_still_requires_original_body_and_intent() {
        let job = reservation().job;
        assert!(job.load_executable_request().is_ok());
        let mut changed_body = job.clone();
        changed_body.request.input = serde_json::json!({"title": "replacement"});
        assert!(changed_body.load_executable_request().is_err());
        let mut changed_intent = job;
        changed_intent.request.instruction = "replacement instruction".into();
        assert!(changed_intent.load_executable_request().is_err());
    }

    #[test]
    fn backend_state_projections_use_current_execution_vocabulary() {
        for state in [
            BackendJobState::Pending,
            BackendJobState::Completed,
            BackendJobState::Failed,
        ] {
            let shared = job::JobState::from(state);
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::to_value(shared).unwrap()
            );
        }
        for state in [
            BackendJobAttemptState::Reserved,
            BackendJobAttemptState::Dispatching,
            BackendJobAttemptState::Dispatched,
            BackendJobAttemptState::Completed,
            BackendJobAttemptState::Failed,
        ] {
            let shared = job::JobAttemptState::from(state);
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::to_value(shared).unwrap()
            );
        }
        // Legacy uncertain outcomes are accepted only by the migration reader.
        assert!(BackendJobState::parse("unknown").is_err());
        assert!(BackendJobAttemptState::parse("unknown").is_err());
        assert!(serde_json::from_str::<BackendJobState>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<BackendJobAttemptState>("\"unknown\"").is_err());
        // The shared read vocabulary does not add Backend cancellation support.
        assert!(BackendJobState::parse("cancelled").is_err());
        assert!(BackendJobAttemptState::parse("cancelled").is_err());
        assert!(serde_json::from_str::<BackendJobState>("\"cancelled\"").is_err());
        assert!(serde_json::from_str::<BackendJobAttemptState>("\"cancelled\"").is_err());
    }

    #[test]
    fn neutral_request_round_trip_does_not_infer_authority_or_replace_profile() {
        for profile in ["builtin:backend-job", "builtin:job", "project:custom-job"] {
            for key in [None, Some("resource:7".to_string())] {
                let mut neutral = request().to_job_request();
                neutral.profile = profile.into();
                neutral.serialization_key = key;
                neutral.limits = job::JobLimits {
                    max_concurrent_jobs: 3,
                    timeout_seconds: 17,
                    max_result_bytes: 777,
                    max_attempts: 1,
                };
                let backend = BackendJobRequest::from_job_request(neutral.clone());
                backend.validate().unwrap();
                assert_eq!(backend.to_job_request(), neutral);
                assert!(backend.grants.is_empty());
                assert!(backend.source_worker.is_none());
                assert!(backend.notification_target.is_none());
                let encoded = serde_json::to_value(&backend).unwrap();
                for field in ["grants", "source_worker", "notification_target"] {
                    assert!(encoded.get(field).is_none());
                }
                assert_eq!(encoded["profile"], profile);
            }
        }
        // Conversion is not validation and must not normalize an invalid request.
        let mut neutral = request().to_job_request();
        neutral.limits.timeout_seconds = 0;
        neutral.profile = "inherit".into();
        let backend = BackendJobRequest::from_job_request(neutral.clone());
        assert_eq!(backend.to_job_request(), neutral);
        assert!(backend.validate().is_err());
    }

    #[test]
    fn reservation_and_acceptance_outcomes_expose_durable_job_and_attempt_not_host_lifecycle() {
        let mut reservation = reservation();
        let encoded_before = serde_json::to_value(&reservation).unwrap();
        assert_eq!(
            reservation.outcome(),
            job::JobOutcome {
                job_id: reservation.job.request.job_id.clone(),
                input_digest: "7".into(),
                attempt_id: "ticket-check:T-1:content-7:attempt:2".into(),
                attempt: 2,
                state: job::JobState::Pending,
                attempt_state: job::JobAttemptState::Reserved,
                result: None,
                failure_category: None,
                failure_detail: None,
            }
        );
        assert_eq!(serde_json::to_value(&reservation).unwrap(), encoded_before);
        for (state, attempt_state) in [
            (
                BackendJobState::Pending,
                BackendJobAttemptState::Dispatching,
            ),
            (BackendJobState::Pending, BackendJobAttemptState::Dispatched),
            (BackendJobState::Failed, BackendJobAttemptState::Failed),
        ] {
            reservation.job.state = state;
            reservation.attempt.state = attempt_state;
            reservation.job.failure_category = Some("job-category".into());
            reservation.job.failure_detail = Some("job-detail".into());
            reservation.attempt.failure_category = Some("attempt-category".into());
            let outcome = reservation.outcome();
            assert_eq!(outcome.state, state.into());
            assert_eq!(outcome.attempt_state, attempt_state.into());
            assert_eq!(outcome.failure_category.as_deref(), Some("job-category"));
            assert_eq!(outcome.failure_detail.as_deref(), Some("job-detail"));
            assert!(outcome.result.is_none());
            let accepted = BackendJobResultAcceptance {
                job: reservation.job.clone(),
                attempt: reservation.attempt.clone(),
                replayed: true,
            };
            assert_eq!(accepted.outcome(), outcome);
        }
        reservation.job.state = BackendJobState::Completed;
        reservation.attempt.state = BackendJobAttemptState::Completed;
        reservation.job.result = Some(serde_json::json!({"ok": true}));
        reservation.job.failure_category = None;
        reservation.job.failure_detail = None;
        reservation.attempt.worker_cleanup_state = Some(BackendJobWorkerCleanupState::Failed);
        reservation.attempt.worker_cleanup_failure_detail =
            Some("cleanup is not model failure".into());
        reservation.replayed = true;
        reservation.resource_reused = true;
        let acceptance = BackendJobResultAcceptance {
            job: reservation.job.clone(),
            attempt: reservation.attempt.clone(),
            replayed: false,
        };
        let outcome = acceptance.outcome();
        assert_eq!(outcome, reservation.outcome());
        assert_eq!(outcome.state, job::JobState::Completed);
        assert_eq!(outcome.result, Some(serde_json::json!({"ok": true})));
        assert!(outcome.failure_category.is_none());
        assert!(outcome.failure_detail.is_none());
        let encoded = serde_json::to_value(outcome).unwrap();
        assert_eq!(encoded.as_object().unwrap().len(), 9);
        for field in [
            "workspace_id",
            "worker",
            "runtime_run_id",
            "request",
            "replayed",
            "resource_reused",
            "worker_cleanup_state",
        ] {
            assert!(encoded.get(field).is_none());
        }
    }

    #[test]
    fn extraction_preserves_backend_wire_fingerprint_and_worker_envelope() {
        let request = request();
        let encoded = serde_json::to_string(&request).unwrap();
        assert_eq!(
            encoded,
            r#"{"job_id":"ticket-check:T-1:content-7","purpose":"ticket_item_check","input_ref":"ticket://T-1/contents/content-7","input":{"title":"Check me"},"instruction":"Check this immutable Ticket snapshot.","profile":"builtin:backend-job","source_worker":{"runtime_id":"runtime-a","worker_id":"worker-a"},"notification_target":{"runtime_id":"runtime-a","worker_id":"worker-a"},"limits":{"max_concurrent_jobs":8,"timeout_seconds":120,"max_result_bytes":16384,"max_attempts":2}}"#
        );
        assert_eq!(
            request.fingerprint().unwrap(),
            "sha256:d7a3eb420eb1404e1a0aacd198726ce7f23b84a00b5d81a1b15d002b3075b8b0"
        );
        let neutral = request.to_job_request();
        neutral.validate().unwrap();
        assert_ne!(
            request.fingerprint().unwrap(),
            neutral.fingerprint().unwrap()
        );
        assert_eq!(
            serde_json::to_value(&request.limits).unwrap(),
            serde_json::to_value(&neutral.limits).unwrap()
        );
        assert_eq!(
            request.worker_input("attempt-1").unwrap(),
            "Check this immutable Ticket snapshot.\n\nBackend Job envelope (immutable):\njob_id: ticket-check:T-1:content-7\nattempt_id: attempt-1\ninput_digest: sha256:7d0f26b7fc612e982fd7acf2b64f29d2e8f65c7e1292683e36d7dcac38905c50\ninput_ref: ticket://T-1/contents/content-7\ninput_json: {\"title\":\"Check me\"}\n\nReturn success only through the structured Backend Job result capability. Final prose and Worker Idle/Stopped state are not result authority."
        );
    }

    #[test]
    fn shared_result_contract_preserves_backend_wire_and_errors() {
        let submission = BackendJobResultSubmission {
            job_id: "job-1".into(),
            attempt_id: "job-1:attempt:1".into(),
            input_digest: "7".into(),
            result: serde_json::json!({"ok": true}),
        };
        let encoded = serde_json::to_string(&submission).unwrap();
        assert_eq!(
            encoded,
            r#"{"job_id":"job-1","attempt_id":"job-1:attempt:1","input_digest":"7","result":{"ok":true}}"#
        );
        let neutral: job::JobResultSubmission = serde_json::from_str(&encoded).unwrap();
        assert_eq!(neutral, submission);
        assert_eq!(
            result_digest(&submission.result, 128).unwrap(),
            job::result_digest(&submission.result, 128).unwrap()
        );
        assert!(
            matches!(result_digest(&submission.result, 4), Err(Error::InvalidInput(detail)) if detail == "Backend Job result exceeds 4 bytes")
        );
        let mut request = request();
        request.job_id = "".into();
        assert!(
            matches!(request.validate(), Err(Error::InvalidInput(detail)) if detail == "Backend Job job_id must be non-empty and trimmed")
        );
        request.job_id = "job-1".into();
        request.limits.timeout_seconds = 0;
        assert!(
            matches!(request.validate(), Err(Error::InvalidInput(detail)) if detail == "Backend Job timeout_seconds must be in 1..=600")
        );
        // Preserve domain-before-input/limits error ordering as well.
        request.grants.subjektiv_consolidation = Some(SubjektivConsolidationGrant {
            subject_id: "".into(),
            candidate_ids: vec![],
        });
        assert!(
            matches!(request.validate(), Err(Error::InvalidInput(detail)) if detail == "Backend Job grant subject_id must be non-empty and trimmed")
        );
    }

    #[test]
    fn fingerprint_covers_input_profile_limits_and_notification_provenance() {
        let request = request();
        let first = request.fingerprint().unwrap();
        assert_eq!(first, request.fingerprint().unwrap());
        for mutate in [
            |request: &mut BackendJobRequest| {
                request.input = serde_json::json!({"title":"changed"})
            },
            |request: &mut BackendJobRequest| request.purpose = "alternate_check".to_string(),
            |request: &mut BackendJobRequest| request.limits.max_attempts = 3,
            |request: &mut BackendJobRequest| request.notification_target = None,
        ] {
            let mut changed = request.clone();
            mutate(&mut changed);
            assert_ne!(first, changed.fingerprint().unwrap());
        }
    }

    #[test]
    fn registry_profile_syntax_accepts_configured_selectors_without_an_allowlist() {
        for profile in [
            "builtin:backend-job",
            "builtin:subjektiv-memory-consolidation",
            "project:custom",
            "user:custom",
            "custom",
            "default",
            "builtin:not-yet-configured",
        ] {
            let mut request = request();
            request.profile = profile.into();
            request.validate().unwrap();
        }
        for profile in [
            "",
            " builtin:backend-job",
            "path:custom",
            "./custom.toml",
            "/tmp/custom",
            "project:../custom",
            "project:custom.toml",
            "builtin:",
            "unknown:custom",
            "project:a:b",
            "C:\\custom",
            "{\"worker\":{}}",
            "inherit",
        ] {
            let mut request = request();
            request.profile = profile.into();
            assert!(request.validate().is_err(), "accepted {profile}");
        }
    }

    #[test]
    fn explicit_grants_are_immutable_bounded_and_derive_a_subject_fence() {
        let mut request = request();
        let original = request.fingerprint().unwrap();
        request.grants.subjektiv_consolidation = Some(SubjektivConsolidationGrant {
            subject_id: "subject-a".into(),
            candidate_ids: vec!["candidate-1".into()],
        });
        assert_ne!(original, request.fingerprint().unwrap());
        assert_eq!(
            request.resource_key(),
            Some(subjektiv_serialization_key("subject-a"))
        );
        let granted = request.fingerprint().unwrap();
        request
            .grants
            .subjektiv_consolidation
            .as_mut()
            .unwrap()
            .candidate_ids
            .push("candidate-2".into());
        assert_ne!(granted, request.fingerprint().unwrap());
        request.serialization_key = Some("another-subject".into());
        assert!(request.validate().is_err());
        request.serialization_key = None;
        request
            .grants
            .subjektiv_consolidation
            .as_mut()
            .unwrap()
            .candidate_ids
            .push("candidate-2".into());
        assert!(request.validate().is_err());
    }

    #[test]
    fn empty_consolidation_grant_keeps_subject_lock_without_candidate_authority() {
        let mut request = request();
        request.grants.subjektiv_consolidation = Some(SubjektivConsolidationGrant {
            subject_id: "subject-a".into(),
            candidate_ids: vec![],
        });
        request.validate().unwrap();
        assert!(
            !request.grants.is_empty(),
            "empty candidate scope still carries a subject grant"
        );
        assert_eq!(
            request.resource_key(),
            Some(subjektiv_serialization_key("subject-a"))
        );
        let encoded = serde_json::to_string(&request).unwrap();
        assert!(encoded.contains("\"candidate_ids\":[]"));
        let decoded: BackendJobRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, request);
        let surface_only = request.fingerprint().unwrap();
        request
            .grants
            .subjektiv_consolidation
            .as_mut()
            .unwrap()
            .candidate_ids = (0..256).map(|index| format!("candidate-{index}")).collect();
        request.validate().unwrap();
        assert_ne!(surface_only, request.fingerprint().unwrap());
        request
            .grants
            .subjektiv_consolidation
            .as_mut()
            .unwrap()
            .candidate_ids
            .push("candidate-256".into());
        assert!(
            request.validate().is_err(),
            "candidate batch remains bounded"
        );
    }

    #[test]
    fn request_without_optional_grants_or_resource_roundtrips_exactly() {
        let request = request();
        let original_json = serde_json::to_string(&request).unwrap();
        assert!(!original_json.contains("grants"));
        assert!(!original_json.contains("serialization_key"));
        let decoded: BackendJobRequest = serde_json::from_str(&original_json).unwrap();
        assert_eq!(decoded.grants, BackendJobGrants::default());
        assert_eq!(
            request.fingerprint().unwrap(),
            decoded.fingerprint().unwrap()
        );
    }

    #[test]
    fn tracked_runtime_ids_are_fixed_size_for_maximum_job_ids() {
        let job_id = "j".repeat(256);
        let attempt_id = attempt_id(&job_id, ABSOLUTE_MAX_ATTEMPTS);
        let run_id = runtime_run_id(&attempt_id);
        let notification_id = delivery_id(&job_id, &attempt_id);

        assert!(run_id.len() <= 128, "run id was {} bytes", run_id.len());
        assert!(
            notification_id.len() <= 128,
            "notification id was {} bytes",
            notification_id.len()
        );
        assert_eq!(run_id, runtime_run_id(&attempt_id));
        assert_eq!(notification_id, delivery_id(&job_id, &attempt_id));
        assert_ne!(run_id, runtime_run_id(&format!("{attempt_id}-other")));
        assert_ne!(
            notification_id,
            delivery_id(&job_id, &format!("{attempt_id}-other"))
        );
    }

    #[test]
    fn result_is_bounded_before_digesting() {
        let value = serde_json::json!({"ok": true});
        let (digest, encoded) = result_digest(&value, 128).unwrap();
        assert!(digest.starts_with("sha256:"));
        assert_eq!(encoded, r#"{"ok":true}"#);
        assert!(result_digest(&serde_json::json!({"body": "too long"}), 4).is_err());
    }

    #[test]
    fn failure_detail_is_bounded_by_utf8_bytes_without_splitting_code_points() {
        let detail = "界".repeat(MAX_JOB_FAILURE_BYTES);
        let bounded = bounded_failure_detail(&detail);
        assert!(bounded.len() <= MAX_JOB_FAILURE_BYTES);
        assert!(detail.starts_with(&bounded));
    }

    #[test]
    fn job_limits_reject_unbounded_execution_and_retry() {
        for limits in [
            BackendJobLimits {
                timeout_seconds: 0,
                ..Default::default()
            },
            BackendJobLimits {
                timeout_seconds: MAX_JOB_TIMEOUT_SECONDS + 1,
                ..Default::default()
            },
            BackendJobLimits {
                max_attempts: 0,
                ..Default::default()
            },
            BackendJobLimits {
                max_attempts: ABSOLUTE_MAX_ATTEMPTS + 1,
                ..Default::default()
            },
            BackendJobLimits {
                max_concurrent_jobs: 0,
                ..Default::default()
            },
        ] {
            assert!(limits.validate().is_err());
        }
    }
}
