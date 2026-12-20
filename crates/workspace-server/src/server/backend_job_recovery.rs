//! Recovery belongs to the producer of the accepted attempt, not to callers replaying it.
//! Runtime receipts, domain completion and execution/Host termination are independent facts.
//! Only initial dispatch opens Host admission; a reconstructed empty map proves nothing.
use super::*;
use crate::backend_job::BackendJobRecord;
use crate::backend_job_host_effects::{
    JobHostDrain, JobHostEffects, JobHostOwner, JobHostRequestLease,
};
use feature_storage::FeatureStorageError;
use std::collections::HashSet;
use std::time::Duration;

pub(super) const SETTLEMENT_BACKOFF_MS: [u64; 5] = [100, 200, 400, 800, 1600];

#[derive(Default)]
pub(super) struct RecoveryOwners {
    pub(super) running: Mutex<HashSet<String>>,
    cleanup_running: Mutex<HashSet<String>>,
    gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    hosts: Mutex<HashMap<String, (JobHostOwner, Arc<JobHostEffects>)>>,
    results: Mutex<HashMap<String, (RuntimeWorkerRef, BackendJobResultSubmission)>>,
    submitted: Mutex<HashSet<String>>,
    pub(super) stopping: std::sync::atomic::AtomicBool,
    pub(super) changed: tokio::sync::Notify,
    // Already accepted owners take fair turns before entering the finite Host
    // lane. Immediate rejection plus independent retry timers otherwise lets
    // earlier reservations monopolize every slot after a large reopen.
    pub(super) step_admission: tokio::sync::Mutex<()>,
    #[cfg(test)]
    pub(super) recording_before_admission: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) storage_probe_started: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) domain_storage_settlement: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) nonjournal_lookup_pending: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) cleanup_storage_settlement: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) cleanup_stopped: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) cleanup_before_claim: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    #[cfg(test)]
    pub(super) cleanup_before_writer_fence: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) cleanup_after_claim: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    #[cfg(test)]
    pub(super) cleanup_claimed_writer: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) cleanup_run_observations: Mutex<Option<tokio::sync::mpsc::Sender<bool>>>,
    #[cfg(test)]
    pub(super) before_recovered_input_attestation: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl RecoveryOwners {
    #[cfg(test)]
    pub(super) fn resume_after_test_pause(&self) {
        self.stopping.store(false, Ordering::Release);
    }

    #[cfg(test)]
    pub(super) async fn pause_steps_for_test(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.step_admission.lock().await
    }

    #[cfg(test)]
    pub(super) fn recovery_owner_ids(&self) -> HashSet<String> {
        self.running.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub(super) fn cleanup_owner_ids(&self) -> HashSet<String> {
        self.cleanup_running.lock().unwrap().clone()
    }

    pub(super) async fn pause(&self, duration: Duration) {
        let notified = self.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        tokio::select! { _ = tokio::time::sleep(duration) => {}, _ = notified => {} }
    }

    pub(super) fn dispatch_gate(&self, attempt: &str) -> Arc<Mutex<()>> {
        self.gates
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(attempt.to_owned())
            .or_default()
            .clone()
    }

    pub(super) fn initially_admit(
        &self,
        owner: JobHostOwner,
        database: &std::path::Path,
    ) -> Result<()> {
        let mut hosts = self
            .hosts
            .lock()
            .map_err(|_| Error::Store("Job Host owners poisoned".into()))?;
        match hosts.get(&owner.attempt_id) {
            Some((existing, _)) if existing == &owner => Ok(()),
            Some(_) => Err(Error::RepositoryConflict("Job Host owner changed".into())),
            None => {
                hosts.insert(
                    owner.attempt_id.clone(),
                    (
                        owner.clone(),
                        JobHostEffects::initially_admit(owner, database)?,
                    ),
                );
                Ok(())
            }
        }
    }

    fn initial_submission_pending(&self, owner: &JobHostOwner) -> Result<bool> {
        self.effects(owner)?;
        Ok(!self
            .submitted
            .lock()
            .map_err(|_| Error::Store("Job submission ownership poisoned".into()))?
            .contains(&owner.attempt_id))
    }

    fn claim_initial_submission(&self, owner: &JobHostOwner) -> Result<bool> {
        self.effects(owner)?;
        // Set BEFORE the external call. Once set, even a lost response can only
        // be reconciled by receipt; restoring an empty owner never reaches here.
        Ok(self
            .submitted
            .lock()
            .map_err(|_| Error::Store("Job submission ownership poisoned".into()))?
            .insert(owner.attempt_id.clone()))
    }

    fn close_host_admission(&self, expected: &JobHostOwner) -> Result<()> {
        let hosts = self
            .hosts
            .lock()
            .map_err(|_| Error::Store("Job Host owners poisoned".into()))?;
        if let Some((_, effects)) = hosts.get(&expected.attempt_id) {
            effects.close_admission(expected)?;
        }
        // A missing live owner is not evidence. The original retained resource
        // below must independently fence every accepted Host and cleanup writer.
        Ok(())
    }

    pub(super) fn effects(&self, expected: &JobHostOwner) -> Result<Arc<JobHostEffects>> {
        self.hosts.lock().map_err(|_| Error::Store("Job Host owners poisoned".into()))?
            .get(&expected.attempt_id).filter(|(owner, _)| owner == expected)
            .map(|(_, effects)| effects.clone())
            .ok_or_else(|| Error::RepositoryConflict(
                "Original live Job Host owner unavailable; retained operation/writer fences required".into(),
            ))
    }
}

struct RecoveryLease {
    owners: Arc<RecoveryOwners>,
    attempt: String,
    cleanup: bool,
}
impl Drop for RecoveryLease {
    fn drop(&mut self) {
        let set = if self.cleanup {
            &self.owners.cleanup_running
        } else {
            &self.owners.running
        };
        set.lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.attempt);
        self.owners.changed.notify_waiters();
    }
}

fn input_request(attempt: &BackendJobAttemptRecord, content: String) -> WorkerInputRequest {
    WorkerInputRequest {
        source: None,
        kind: WorkerInputKind::User,
        content,
        submission_request_id: attempt.runtime_run_id.clone(),
        segments: None,
    }
}

fn receipt_matches(
    attempt: &BackendJobAttemptRecord,
    result: &crate::hosts::WorkerInputResult,
) -> bool {
    result.state == InternalWorkerOperationState::Accepted
        && result.disposition == WorkerInputDisposition::Accepted
        && attempt.worker.as_ref() == Some(&result.worker)
        && attempt.runtime_run_id.is_some()
        && result.runtime_run_id == attempt.runtime_run_id
}

fn transient_subjektiv_storage(error: &Error) -> bool {
    match error {
        Error::BackendJobFailure {
            primary, recording, ..
        } => {
            // A failed recording transaction retains its own Workspace probe path;
            // it does not turn the primary Feature operation into a DB failure.
            !recording.iter().any(workspace_storage_failure)
                && (transient_subjektiv_storage(primary)
                    || recording.iter().any(transient_subjektiv_storage))
        }
        Error::SubjektivStorage(FeatureStorageError::Sqlite(rusqlite::Error::SqliteFailure(
            error,
            _,
        ))) => matches!(
            error.code,
            rusqlite::ErrorCode::DatabaseBusy
                | rusqlite::ErrorCode::DatabaseLocked
                | rusqlite::ErrorCode::SystemIoFailure
                | rusqlite::ErrorCode::DiskFull
                | rusqlite::ErrorCode::CannotOpen
        ),
        // Feature I/O is bounded by the same operation's deadline, not a health flag.
        Error::SubjektivStorage(FeatureStorageError::Io(_)) => true,
        Error::SubjektivStorage(FeatureStorageError::OutcomeUnknown { .. }) => true,
        _ => false,
    }
}

pub(super) fn transient_storage(error: &Error) -> bool {
    transient_subjektiv_storage(error) || workspace_storage_failure(error)
}

fn cleanup_runtime_failure(error: &Error) -> bool {
    match error {
        Error::BackendJobFailure { primary, .. } => cleanup_runtime_failure(primary),
        Error::RuntimeOperationFailed { .. } | Error::RuntimeControlFailed { .. } => true,
        _ => false,
    }
}

fn workspace_storage_failure(error: &Error) -> bool {
    if let Error::BackendJobFailure {
        primary, recording, ..
    } = error
    {
        return workspace_storage_failure(primary)
            || recording.iter().any(workspace_storage_failure);
    }
    matches!(error, Error::Sqlite(rusqlite::Error::SqliteFailure(error, _))
        if matches!(error.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            | rusqlite::ErrorCode::SystemIoFailure | rusqlite::ErrorCode::DiskFull
            | rusqlite::ErrorCode::CannotOpen))
        // Lost DB responses are not definitive execution failures. Reconcile the
        // same owner through a serialized storage probe before refilling budget.
        || matches!(error, Error::DbCapacityExceeded | Error::DbOperationOutcomeUnknown)
}

impl WorkspaceApi {
    pub(super) async fn stop_backend_job_recovery(&self) {
        self.backend_job_recovery
            .stopping
            .store(true, Ordering::Release);
        self.backend_job_recovery.changed.notify_waiters();
        loop {
            let notified = self.backend_job_recovery.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let executions_empty = self
                .backend_job_recovery
                .running
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty();
            let cleanups_empty = self
                .backend_job_recovery
                .cleanup_running
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty();
            if executions_empty && cleanups_empty {
                return;
            }
            // Already-admitted Host/DB closures are awaited, never aborted/dropped
            // into a fabricated termination receipt. Stop only future producer steps.
            notified.await;
        }
    }

    /// Retain a bounded result on its original live producer when storage fails.
    /// Reconciliation re-enters all domain/source/CAS checks; memory is not acceptance.
    pub fn accept_backend_job_result(
        &self,
        source: &RuntimeWorkerRef,
        submission: &BackendJobResultSubmission,
    ) -> Result<BackendJobResultAcceptance> {
        let result = self.accept_backend_job_result_inner(source, submission);
        if result.as_ref().is_err_and(|error| {
            transient_storage(error) || matches!(error, Error::DbOperationOutcomeUnknown)
        }) {
            let bytes = serde_json::to_vec(submission)
                .map_err(|error| Error::InvalidInput(error.to_string()))?;
            if bytes.len()
                <= usize::try_from(crate::backend_job::ABSOLUTE_MAX_RESULT_BYTES)
                    .unwrap_or(usize::MAX)
                    + 4096
            {
                let valid = self
                    .backend_job_recovery
                    .hosts
                    .lock()
                    .map_err(|_| Error::Store("Job Host owners poisoned".into()))?
                    .get(&submission.attempt_id)
                    .is_some_and(|(owner, _)| {
                        &owner.worker == source
                            && owner.job_id == submission.job_id
                            && owner.input_digest == submission.input_digest
                    });
                if valid {
                    let mut results = self
                        .backend_job_recovery
                        .results
                        .lock()
                        .map_err(|_| Error::Store("Job retained results poisoned".into()))?;
                    if let Some((saved_source, saved)) = results.get(&submission.attempt_id) {
                        if saved_source != source
                            || serde_json::to_value(saved).ok()
                                != serde_json::to_value(submission).ok()
                        {
                            return Err(Error::RepositoryConflict(
                                "Different result already retained for this execution".into(),
                            ));
                        }
                    } else {
                        results.insert(
                            submission.attempt_id.clone(),
                            (source.clone(), submission.clone()),
                        );
                    }
                }
            }
        }
        if result.is_ok() {
            self.backend_job_recovery
                .results
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&submission.attempt_id);
        }
        result
    }

    pub(super) fn retain_backend_job_recovery(
        &self,
        attempt: &BackendJobAttemptRecord,
        category: &str,
        detail: &str,
        next: &str,
    ) -> Result<BackendJobAttemptRecord> {
        let cause = crate::backend_job::BackgroundJobCause::ReconciliationRequired
            .storage()
            .map_err(Error::BackendJobCauseProjection)?;
        self.retain_backend_job_recovery_with_cause(attempt, category, detail, next, Some(&cause))
    }

    pub(super) fn retain_backend_job_recovery_with_cause(
        &self,
        attempt: &BackendJobAttemptRecord,
        category: &str,
        detail: &str,
        next: &str,
        cause: Option<&crate::backend_job::BackgroundFailure>,
    ) -> Result<BackendJobAttemptRecord> {
        let cause = crate::backend_job::prefer_retained_primary_cause(
            attempt.failure_cause.as_ref(),
            cause,
        )
        .map_err(Error::BackendJobCauseProjection)?;
        self.store.record_backend_job_reconciliation_with_cause(
            self.workspace_id(),
            attempt,
            category,
            detail,
            next,
            cause.as_ref(),
            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        )
    }

    pub(super) fn submit_initial_backend_job_input(
        &self,
        job: &BackendJobRecord,
        attempt: &BackendJobAttemptRecord,
        content: String,
    ) -> Result<()> {
        let worker = attempt
            .worker
            .as_ref()
            .ok_or_else(|| Error::Store("Job input missing Worker".into()))?;
        let request = input_request(attempt, content);
        if !self
            .backend_job_recovery
            .claim_initial_submission(&JobHostOwner::try_from(attempt)?)?
        {
            let receipt = self.runtime.reconcile_worker_input(worker, request);
            if receipt
                .as_ref()
                .is_ok_and(|receipt| receipt_matches(attempt, receipt))
            {
                return Ok(());
            }
            let (primary, cause) = match receipt {
                Err(error) => {
                    let primary = error.into_error();
                    let cause = crate::backend_job::operation_failure_cause(
                        &primary,
                        crate::backend_job::BackgroundJobCause::ReconciliationRequired,
                    );
                    (primary, cause)
                }
                Ok(receipt) => (
                    Error::RepositoryConflict(
                        "Previously attempted Job input requires exact receipt reconciliation"
                            .into(),
                    ),
                    crate::backend_job::diagnostic_failure_cause(
                        &receipt.diagnostics,
                        crate::backend_job::BackgroundJobCause::ReconciliationRequired,
                    ),
                ),
            };
            let detail = primary.to_string();
            return Err(crate::backend_job::record_operation_failure(
                primary,
                cause,
                |cause| {
                    let current = self
                        .store
                        .get_backend_job_attempt(
                            self.workspace_id(),
                            &attempt.job_id,
                            &attempt.attempt_id,
                        )?
                        .ok_or_else(|| Error::Store("Job receipt owner disappeared".into()))?;
                    if !current.state.terminal() {
                        self.retain_backend_job_recovery_with_cause(&current, "submission_receipt_unconfirmed", &detail,
                        "Read exact Runtime submission and domain receipts; never resubmit non-idempotent input", cause)?;
                    }
                    Ok(())
                },
            ));
        }
        // Allocation may have crossed a slow Runtime/Host boundary. Recheck the
        // frozen Job's current authority before sending its protected input to
        // canonical Session admission, not merely before the later model call.
        if let Err(error) = subject_authorization::authorize_job_input(self, &job.request) {
            let primary = error.error;
            let detail = primary.to_string();
            let cause = crate::backend_job::operation_failure_cause(
                &primary,
                crate::backend_job::BackgroundJobCause::InputFailed,
            );
            return Err(crate::backend_job::record_operation_failure(
                primary,
                cause,
                |cause| {
                    self.finish_backend_job_attempt_with_cause(
                        &attempt.job_id,
                        &attempt.attempt_id,
                        BackendJobAttemptState::Failed,
                        "input_authorization_denied",
                        &detail,
                        cause,
                    )
                },
            ));
        }
        let dispatched = self.runtime.send_input(worker, request.clone());
        if let Ok(result) = &dispatched {
            if receipt_matches(attempt, result) {
                return Ok(());
            }
            if result.worker == *worker && result.disposition == WorkerInputDisposition::Rejected {
                let detail = runtime_diagnostics_message(&result.diagnostics);
                let cause = crate::backend_job::diagnostic_failure_cause(
                    &result.diagnostics,
                    crate::backend_job::BackgroundJobCause::InputFailed,
                );
                let primary = Error::RuntimeOperationFailed {
                    runtime_id: worker.runtime_id.clone(),
                    code: "backend_job_input_rejected".into(),
                    message: "Runtime definitively rejected Job input".into(),
                };
                return Err(crate::backend_job::record_operation_failure(
                    primary,
                    cause,
                    |cause| {
                        self.finish_backend_job_attempt_with_cause(
                            &attempt.job_id,
                            &attempt.attempt_id,
                            BackendJobAttemptState::Failed,
                            "input_rejected",
                            &detail,
                            cause,
                        )
                    },
                ));
            }
        }
        // Lost/mismatched acknowledgements require read-only receipt lookup, never Submit replay.
        let receipt = self.runtime.reconcile_worker_input(worker, request);
        if receipt
            .as_ref()
            .is_ok_and(|result| receipt_matches(attempt, result))
        {
            return Ok(());
        }
        let (primary, cause, detail) = match dispatched {
            Err(error) => {
                let detail = error.message();
                let primary = error.into_error();
                let cause = crate::backend_job::operation_failure_cause(
                    &primary,
                    crate::backend_job::BackgroundJobCause::InputFailed,
                );
                (primary, cause, detail)
            }
            Ok(result) => {
                let detail = runtime_diagnostics_message(&result.diagnostics);
                let cause = crate::backend_job::diagnostic_failure_cause(
                    &result.diagnostics,
                    crate::backend_job::BackgroundJobCause::ReconciliationRequired,
                );
                (
                    Error::RuntimeOperationFailed {
                        runtime_id: worker.runtime_id.clone(),
                        code: "backend_job_submission_receipt_unconfirmed".into(),
                        message: detail.clone(),
                    },
                    cause,
                    detail,
                )
            }
        };
        Err(crate::backend_job::record_operation_failure(
            primary,
            cause,
            |cause| {
                let current = self
                    .store
                    .get_backend_job_attempt(
                        self.workspace_id(),
                        &job.request.job_id,
                        &attempt.attempt_id,
                    )?
                    .ok_or_else(|| Error::Store("Job input owner disappeared".into()))?;
                if !current.state.terminal() {
                    self.retain_backend_job_recovery_with_cause(
                    &current, "submission_receipt_unconfirmed", &detail,
                    "Read exact Runtime submission and domain receipts; never resubmit non-idempotent input", cause,
                )?;
                }
                Ok(())
            },
        ))
    }

    pub(super) fn own_backend_job_recovery(&self, attempt: &BackendJobAttemptRecord) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut running = self
            .backend_job_recovery
            .running
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.backend_job_recovery.stopping.load(Ordering::Acquire)
            || !running.insert(attempt.attempt_id.clone())
        {
            return;
        }
        drop(running);
        let lease = RecoveryLease {
            owners: self.backend_job_recovery.clone(),
            attempt: attempt.attempt_id.clone(),
            cleanup: false,
        };
        let api = self.clone();
        let expected = attempt.clone();
        handle.spawn(async move {
            let _lease = lease;
            if let Err(error) = api.run_backend_job_recovery(expected.clone()).await {
                crate::backend_job::observation::observe(
                    &expected.job_id,
                    &expected.attempt_id,
                    "recovery",
                    &error,
                );
            }
        });
    }

    pub(super) fn own_backend_job_cleanup(&self, attempt: &BackendJobAttemptRecord) -> bool {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let mut running = self
            .backend_job_recovery
            .cleanup_running
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.backend_job_recovery.stopping.load(Ordering::Acquire)
            || !running.insert(attempt.attempt_id.clone())
        {
            return false;
        }
        drop(running);
        let lease = RecoveryLease {
            owners: self.backend_job_recovery.clone(),
            attempt: attempt.attempt_id.clone(),
            cleanup: true,
        };
        let api = self.clone();
        let expected = attempt.clone();
        // Tokio tasks do not inherit OPERATION_LIFETIME. Admitting cleanup from
        // inside the result's Job lease would make close_and_drain wait on itself.
        runtime.spawn(async move {
            let _lease = lease;
            #[cfg(test)]
            {
                let gate = api
                    .backend_job_recovery
                    .cleanup_before_claim
                    .lock()
                    .unwrap()
                    .clone();
                if let Some(gate) = gate {
                    let Ok(permit) = gate.acquire().await else {
                        return;
                    };
                    drop(permit);
                }
            }
            match api.run_backend_job_cleanup(expected.clone()).await {
                Ok(()) if !api.backend_job_recovery.stopping.load(Ordering::Acquire) => {
                    // Wake the removal only after the exact Host writer lease has
                    // returned, not from the result callback or completion write.
                    if let Err(error) = api.wake_removal_after_journal_cleanup(&expected).await {
                        crate::backend_job::observation::observe(
                            &expected.job_id,
                            &expected.attempt_id,
                            "journal_removal_wakeup",
                            &error,
                        );
                    }
                }
                Ok(()) => {}
                Err(error) => {
                    crate::backend_job::observation::observe(
                        &expected.job_id,
                        &expected.attempt_id,
                        "cleanup",
                        &error,
                    );
                    #[cfg(test)]
                    api.backend_job_recovery.cleanup_stopped.notify_one();
                }
            }
        });
        true
    }

    async fn wake_removal_after_journal_cleanup(
        &self,
        expected: &BackendJobAttemptRecord,
    ) -> Result<()> {
        let api = self.clone();
        let job_id = expected.job_id.clone();
        let source = self
            .host_executors
            .host()?
            .run(move || -> Result<_> {
                Ok(api
                    .store
                    .get_backend_job(api.workspace_id(), &job_id)?
                    .filter(|job| job.request.grants.subjektiv_journal.is_some())
                    .and_then(|job| job.request.source_worker))
            })
            .await?;
        if let Some(source) = source {
            subjektiv_journal::wake_removal_for_worker(self, &source).await?;
        }
        Ok(())
    }

    pub(super) async fn run_backend_job_cleanup(
        &self,
        expected: BackendJobAttemptRecord,
    ) -> Result<()> {
        // Pin the observed canonical operation across this owner's storage retries.
        let removal_owner = Arc::new(Mutex::new(None::<(String, String)>));
        let mut failures = 0usize;
        loop {
            if self.backend_job_recovery.stopping.load(Ordering::Acquire) {
                return Ok(());
            }
            let api = self.clone();
            let owner = expected.clone();
            let removal_owner = removal_owner.clone();
            let runtime = tokio::runtime::Handle::current();
            let result = self
                .host_executors
                .cleanup()?
                .run(move || {
                    let Some(job) = api.store.get_backend_job(api.workspace_id(), &owner.job_id)? else {
                        if subjektiv_deletion::job_erasure_confirmed(&api, &owner.job_id)? {
                            return Ok(());
                        }
                        return Err(Error::Store("Cleanup Job disappeared without canonical retirement evidence".into()));
                    };
                    if !matches!(job.state, BackendJobState::Finalizing | BackendJobState::Completed | BackendJobState::Failed) && job.current_attempt == owner.attempt {
                        return Err(Error::RepositoryConflict("Job has no accepted outcome to finalize".into()));
                    }
                    // Observe before preflight: a failure may diagnose only this
                    // exact row/history, never a successor or intervening progress.
                    let history = api
                        .store
                        .list_backend_job_attempts(api.workspace_id(), &owner.job_id)?;
                    let observed = history
                        .iter()
                        .find(|attempt| attempt.attempt_id == owner.attempt_id)
                        .ok_or_else(|| Error::Store("Cleanup owner disappeared".into()))?;
                    if !owner.state.terminal()
                        || !observed.state.terminal()
                        || observed.attempt != owner.attempt
                        || JobHostOwner::try_from(observed)? != JobHostOwner::try_from(&owner)?
                    {
                        return Err(Error::RepositoryConflict(
                            "Cleanup execution owner changed before preflight".into(),
                        ));
                    }
                    // Cleanup completion is a validated recovery checkpoint; reopening
                    // must not re-fence a released owner or require its removed Host resource.
                    if observed.worker_cleanup_state == Some(BackendJobWorkerCleanupState::Completed) {
                        return api.finish_backend_job_cleanup_retirement(&owner.job_id, &owner.attempt_id);
                    }
                    // Every cleanup caller, including its blocking descendants, holds
                    // the original admission resource exclusively through actual return.
                    // Recovery therefore fences the predecessor's writers rather than
                    // treating Executing, an empty map, or process exit as ownership.
                    let preflight = (|| {
                        api.backend_job_recovery
                            .close_host_admission(&JobHostOwner::try_from(observed)?)?;
                        #[cfg(test)]
                        api.backend_job_recovery
                            .cleanup_before_writer_fence
                            .notify_one();
                        JobHostEffects::fence_retained(&api.config.database_path, observed)
                    })();
                    let drain = match preflight {
                        Ok(drain) => drain,
                        Err(error) => {
                            let detail = format!(
                                "Host admission close/fence failed: {error}; execution and Host termination remain unconfirmed. Retain result/input and reconcile the original admission resource; never create replacement evidence."
                            );
                            return Err(crate::backend_job::record_operation_failure(error,
                                crate::backend_job::BackgroundJobCause::CleanupAdmissionUnconfirmed.storage(), |cause| {
                                    api.store.record_backend_job_cleanup_preflight_failure_with_cause(
                                        api.workspace_id(), &history, observed, &detail, cause,
                                        &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                                    )
                                }));
                        }
                    };
                    let current = api
                        .store
                        .get_backend_job_attempt(
                            api.workspace_id(),
                            &owner.job_id,
                            &owner.attempt_id,
                        )?
                        .ok_or_else(|| Error::Store("Cleanup owner disappeared".into()))?;
                    if !current.state.terminal()
                        || current.worker != owner.worker
                        || current.runtime_run_id != owner.runtime_run_id
                        || current.input_digest != owner.input_digest
                    {
                        return Err(Error::RepositoryConflict(
                            "Cleanup execution owner changed".into(),
                        ));
                    }
                    if current.worker_cleanup_state == Some(BackendJobWorkerCleanupState::Completed)
                    {
                        return api.finish_backend_job_cleanup_retirement(
                            &owner.job_id,
                            &owner.attempt_id,
                        );
                    }
                    let attempt = if current.worker_cleanup_state
                        == Some(BackendJobWorkerCleanupState::Executing)
                    {
                        // Exclusive original-writer fencing authorizes recovery,
                        // not the Executing marker. Canonical child continuity is
                        // checked under the removal service's own operation lock.
                        current
                    } else {
                        let history = api
                            .store
                            .list_backend_job_attempts(api.workspace_id(), &owner.job_id)?;
                        let (attempt, acquired) =
                            api.store.claim_backend_job_worker_cleanup_owned(
                                api.workspace_id(),
                                &history,
                                &current,
                                &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                            )?;
                        if !acquired {
                            return Err(Error::RepositoryConflict(
                                "Cleanup belongs to another admitted owner".into(),
                            ));
                        }
                        attempt
                    };
                    #[cfg(test)]
                    let after_claim = api
                        .backend_job_recovery
                        .cleanup_after_claim
                        .lock()
                        .unwrap()
                        .clone();
                    let result = runtime.block_on(async {
                        #[cfg(test)]
                        if let Some(gate) = after_claim {
                            api.backend_job_recovery.cleanup_claimed_writer.notify_one();
                            gate.acquire().await.unwrap().forget();
                        }
                        if attempt.state == BackendJobAttemptState::Completed
                            || attempt.failure_category.as_deref() == Some("invalid_result")
                        {
                            api.wait_for_backend_job_worker_run_teardown(&attempt)
                                .await?;
                        }
                        api.cleanup_backend_job_attempt_worker(attempt, &removal_owner, &drain)
                            .await
                    });
                    match result {
                        Err(error) if transient_subjektiv_storage(&error) => {
                            let cause = crate::backend_job::worker_cleanup_failure_cause(&error);
                            let detail = format!("{error}; original cleanup owner retains input and canonical child; reconcile the same Feature operation after backoff, never infer termination or resubmit input");
                            Err(crate::backend_job::record_operation_failure(error, cause, |cause| {
                                let history = api.store.list_backend_job_attempts(api.workspace_id(), &owner.job_id)?;
                                let current = history.iter().find(|attempt| attempt.attempt_id == owner.attempt_id)
                                    .ok_or_else(|| Error::Store("Feature cleanup owner disappeared".into()))?;
                                if JobHostOwner::try_from(current)? != JobHostOwner::try_from(&owner)?
                                    || !current.state.terminal()
                                {
                                    return Err(Error::RepositoryConflict("Feature cleanup diagnostic owner changed".into()));
                                }
                                api.store.finish_backend_job_worker_cleanup_owned_with_cause(
                                    api.workspace_id(), &history, current,
                                    BackendJobWorkerCleanupState::Failed,
                                    Some("backend_job_cleanup_feature_storage_unavailable"), Some(&detail), cause,
                                    &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                                )
                            }))
                        }
                        result => result,
                    }
                })
                .await;
            #[cfg(test)]
            if failures >= 5
                && result
                    .as_ref()
                    .is_err_and(|error| transient_storage(error) || cleanup_runtime_failure(error))
            {
                self.backend_job_recovery
                    .cleanup_storage_settlement
                    .notify_one();
            }
            match result {
                Ok(()) => return Ok(()),
                Err(error)
                    if failures < 5
                        && (transient_storage(&error) || cleanup_runtime_failure(&error)) =>
                {
                    self.backend_job_recovery
                        .pause(Duration::from_millis(100 << failures))
                        .await;
                    failures += 1;
                }
                Err(error) if transient_subjektiv_storage(&error) => {
                    // This is the original Feature operation, not a healthy Workspace
                    // probe. Re-enter its owner/history, retained-writer and canonical
                    // child checks; no new execution or replacement removal is allowed.
                    // Terminal Job deadlines do not authorize discarding failed cleanup.
                    let delay =
                        Duration::from_secs((1u64 << failures.saturating_sub(5).min(5)).min(30));
                    failures = failures.saturating_add(1);
                    self.backend_job_recovery.pause(delay).await;
                }
                Err(error) if workspace_storage_failure(&error) => {
                    crate::backend_job::observation::observe(
                        &expected.job_id,
                        &expected.attempt_id,
                        "cleanup_settlement",
                        &error,
                    );
                    let mut delay = Duration::from_secs(1);
                    loop {
                        if self.backend_job_recovery.stopping.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        self.backend_job_recovery.pause(delay).await;
                        let api = self.clone();
                        let owner = expected.clone();
                        let probe = self
                            .host_executors
                            .cleanup()?
                            .run(move || {
                                let current = api
                                    .store
                                    .get_backend_job_attempt(
                                        api.workspace_id(),
                                        &owner.job_id,
                                        &owner.attempt_id,
                                    )?
                                    .ok_or_else(|| {
                                        Error::Store("Cleanup probe owner disappeared".into())
                                    })?;
                                api.store
                                    .probe_backend_job_recovery(api.workspace_id(), &current)
                            })
                            .await;
                        match probe {
                            Ok(true) => {
                                failures = 0;
                                break;
                            }
                            Ok(false) => {
                                return Err(Error::RepositoryConflict(
                                    "Cleanup probe owner changed".into(),
                                ));
                            }
                            Err(error) if transient_storage(&error) => {
                                delay = (delay * 2).min(Duration::from_secs(30));
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn run_backend_job_recovery(&self, expected: BackendJobAttemptRecord) -> Result<()> {
        // Workspace write probes never refill a Feature operation's settlement budget.
        // Feature failures reconcile the original operation until its original deadline.
        let mut storage_failures = 0;
        let mut domain_failures = 0usize;
        let deadline = chrono::DateTime::parse_from_rfc3339(&expected.deadline_at)
            .map_err(|error| Error::Store(error.to_string()))?;
        let mut definitive_failure: Option<(Arc<Error>, crate::backend_job::BackgroundJobCause)> =
            None;
        let mut domain_failure: Option<Arc<Error>> = None;
        loop {
            if self.backend_job_recovery.stopping.load(Ordering::Acquire) {
                return Ok(());
            }
            if Utc::now() >= deadline
                && let Some(error) = domain_failure.take()
            {
                definitive_failure = Some((
                    error,
                    crate::backend_job::BackgroundJobCause::DeadlineExceeded,
                ));
            }
            let api = self.clone();
            let owner = expected.clone();
            let failure = definitive_failure.clone();
            let admission = self.backend_job_recovery.step_admission.lock().await;
            if self.backend_job_recovery.stopping.load(Ordering::Acquire) {
                return Ok(());
            }
            let step = self
                .host_executors
                .host()?
                .run(move || {
                    if let Some((primary, fallback)) = failure {
                        api.fail_backend_job_recovery(&owner, &primary, fallback)
                    } else {
                        match api.recover_backend_job_step(&owner) {
                            Err(error) if transient_subjektiv_storage(&error) => {
                                let cause = crate::backend_job::operation_failure_cause(
                                    &error, crate::backend_job::BackgroundJobCause::ReconciliationRequired,
                                );
                                let detail = error.to_string();
                                Err(crate::backend_job::record_operation_failure(error, cause, |cause| {
                                    let current = api.store.get_backend_job_attempt(api.workspace_id(),
                                        &owner.job_id, &owner.attempt_id)?
                                        .ok_or_else(|| Error::Store("Domain reconciliation owner disappeared".into()))?;
                                    api.retain_backend_job_recovery_with_cause(&current, "domain_storage_unavailable",
                                        &detail,
                                        "Reconcile the same Feature operation and receipt until the original attempt deadline; do not resubmit or probe another database", cause)
                                }))
                            }
                            result => result,
                        }
                    }
                })
                .await;
            drop(admission);
            match step {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    domain_failure = None;
                    self.backend_job_recovery
                        .pause(Duration::from_millis(250))
                        .await;
                }
                Err(error) if transient_subjektiv_storage(&error) => {
                    domain_failure = Some(Arc::new(error));
                    if Utc::now() >= deadline {
                        continue;
                    }
                    if domain_failures >= SETTLEMENT_BACKOFF_MS.len() {
                        #[cfg(test)]
                        self.backend_job_recovery
                            .domain_storage_settlement
                            .notify_one();
                    }
                    let delay = SETTLEMENT_BACKOFF_MS
                        .get(domain_failures)
                        .copied()
                        .map(Duration::from_millis)
                        .unwrap_or_else(|| {
                            Duration::from_secs(
                                (1u64 << domain_failures.saturating_sub(5).min(5)).min(30),
                            )
                        });
                    domain_failures = domain_failures.saturating_add(1);
                    let remaining = (deadline.with_timezone(&Utc) - Utc::now())
                        .to_std()
                        .unwrap_or_default();
                    self.backend_job_recovery.pause(delay.min(remaining)).await;
                }
                Err(error) if workspace_storage_failure(&error) => {
                    if let Some(delay) = SETTLEMENT_BACKOFF_MS.get(storage_failures) {
                        storage_failures += 1;
                        self.backend_job_recovery
                            .pause(Duration::from_millis(*delay))
                            .await;
                        continue;
                    }
                    crate::backend_job::observation::observe(
                        &expected.job_id,
                        &expected.attempt_id,
                        "job_settlement",
                        &error,
                    );
                    let mut delay = Duration::from_secs(1);
                    loop {
                        if self.backend_job_recovery.stopping.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        self.backend_job_recovery.pause(delay).await;
                        let api = self.clone();
                        let owner = expected.clone();
                        let admission = self.backend_job_recovery.step_admission.lock().await;
                        if self.backend_job_recovery.stopping.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        let probe = self
                            .host_executors
                            .host()?
                            .run(move || api.probe_backend_job_storage(&owner))
                            .await;
                        drop(admission);
                        match probe {
                            Ok(()) => {
                                storage_failures = 0;
                                break;
                            }
                            Err(error) if transient_storage(&error) => {
                                delay = (delay * 2).min(Duration::from_secs(30));
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
                Err(error) if definitive_failure.is_none() => {
                    definitive_failure = Some((
                        Arc::new(error),
                        crate::backend_job::BackgroundJobCause::ExecutionFailed,
                    ));
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn fail_backend_job_recovery(
        &self,
        owner: &BackendJobAttemptRecord,
        primary: &Arc<Error>,
        fallback: crate::backend_job::BackgroundJobCause,
    ) -> Result<bool> {
        let current = self
            .store
            .get_backend_job_attempt(self.workspace_id(), &owner.job_id, &owner.attempt_id)?
            .ok_or_else(|| Error::Store("Failed recovery attempt disappeared".into()))?;
        let job = self
            .store
            .get_backend_job(self.workspace_id(), &owner.job_id)?
            .ok_or_else(|| Error::Store("Failed recovery Job disappeared".into()))?;
        if job.current_attempt != owner.attempt || job.input_digest != owner.input_digest {
            return Ok(true);
        }
        if !current.state.terminal() {
            let cause = crate::backend_job::operation_failure_cause(primary, fallback);
            let detail = primary.to_string();
            let error = crate::backend_job::record_retained_operation_failure(
                primary.clone(),
                cause,
                |cause| {
                    self.finish_backend_job_attempt_with_cause(
                        &owner.job_id,
                        &owner.attempt_id,
                        BackendJobAttemptState::Failed,
                        "recovery_cannot_continue",
                        &detail,
                        cause,
                    )
                },
            );
            if matches!(&error, Error::BackendJobFailure { recording, .. } if !recording.is_empty())
            {
                return Err(error);
            }
        }
        self.schedule_backend_job_worker_cleanup(&current);
        Ok(true)
    }

    fn probe_backend_job_storage(&self, owner: &BackendJobAttemptRecord) -> Result<()> {
        #[cfg(test)]
        self.backend_job_recovery.storage_probe_started.notify_one();
        let current = self
            .store
            .get_backend_job_attempt(self.workspace_id(), &owner.job_id, &owner.attempt_id)?
            .ok_or_else(|| Error::Store("Job storage probe owner disappeared".into()))?;
        // A read or another Job's commit cannot declare this accepted operation
        // recoverable. The Store commits an exact-owner probe without rewriting
        // the saved result or original cause, including terminal cleanup owners.
        if self
            .store
            .probe_backend_job_recovery(self.workspace_id(), &current)?
        {
            Ok(())
        } else {
            Err(Error::RepositoryConflict(
                "Job storage probe owner changed".into(),
            ))
        }
    }

    fn finish_backend_job_deadline(
        &self,
        attempt: &BackendJobAttemptRecord,
        detail: &str,
    ) -> Result<()> {
        let primary = Error::RuntimeOperationFailed {
            runtime_id: crate::backend_job::BACKEND_JOB_RUNTIME_ID.into(),
            code: "backend_job_deadline_exceeded".into(),
            message: detail.into(),
        };
        let error = crate::backend_job::record_operation_failure(
            primary,
            crate::backend_job::BackgroundJobCause::DeadlineExceeded.storage(),
            |cause| {
                self.finish_backend_job_attempt_with_cause(
                    &attempt.job_id,
                    &attempt.attempt_id,
                    BackendJobAttemptState::Failed,
                    "timeout",
                    detail,
                    cause,
                )
            },
        );
        if matches!(&error, Error::BackendJobFailure { recording, .. } if recording.is_empty()) {
            Ok(())
        } else {
            Err(error)
        }
    }

    fn recover_backend_job_step(&self, expected: &BackendJobAttemptRecord) -> Result<bool> {
        let Some(attempt) = self.store.get_backend_job_attempt(
            self.workspace_id(),
            &expected.job_id,
            &expected.attempt_id,
        )?
        else {
            if subjektiv_deletion::job_erasure_confirmed(self, &expected.job_id)? {
                return Ok(true);
            }
            return Err(Error::Store(
                "Accepted Job attempt missing without canonical retirement evidence".into(),
            ));
        };
        let job = self
            .store
            .get_backend_job(self.workspace_id(), &attempt.job_id)?
            .ok_or_else(|| Error::Store("Accepted Job missing".into()))?;
        if job.current_attempt != attempt.attempt || job.input_digest != expected.input_digest {
            return Err(Error::RepositoryConflict(
                "Recovery owner no longer current".into(),
            ));
        }
        if let Some(subject) = subjektiv_deletion::job_subject(&job.request) {
            let gate = subjektiv_journal::lifecycle_lock(self, subject)?;
            let _guard = gate
                .lock()
                .map_err(|_| Error::Store("Subject lifecycle lock poisoned".into()))?;
            if backend_job_application::target_not_required(self, &job.request)? {
                backend_job_application::settle_not_required(self, &job, &attempt)?;
                return Ok(attempt.state.terminal());
            }
        }
        let retained = self
            .backend_job_recovery
            .results
            .lock()
            .map_err(|_| Error::Store("Job retained results poisoned".into()))?
            .get(&attempt.attempt_id)
            .cloned();
        if let Some((source, submission)) = retained {
            match self.accept_backend_job_result(&source, &submission) {
                Ok(_) => return Ok(false),
                Err(error) if transient_storage(&error) => return Err(error),
                Err(error @ Error::DbOperationOutcomeUnknown) => return Err(error),
                Err(error) => {
                    self.backend_job_recovery
                        .results
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&attempt.attempt_id);
                    if !attempt.state.terminal() {
                        let detail = error.to_string();
                        let cause = crate::backend_job::operation_failure_cause(
                            &error,
                            crate::backend_job::BackgroundJobCause::ExecutionFailed,
                        );
                        crate::backend_job::record_failure_observation(error, cause, |cause| {
                            self.finish_backend_job_attempt_with_cause(
                                &attempt.job_id,
                                &attempt.attempt_id,
                                BackendJobAttemptState::Failed,
                                "retained_result_rejected",
                                &detail,
                                cause,
                            )
                        })?;
                    }
                    return Ok(false);
                }
            }
        }
        if attempt.state.terminal() {
            self.schedule_backend_job_worker_cleanup(&attempt);
            self.drain_reserved_backend_jobs();
            return Ok(true);
        }
        if attempt.state == BackendJobAttemptState::Reserved {
            let deadline = chrono::DateTime::parse_from_rfc3339(&attempt.deadline_at)
                .map_err(|error| Error::Store(error.to_string()))?;
            if Utc::now() >= deadline {
                self.finish_backend_job_deadline(&attempt,
                    "Original attempt deadline exceeded before dispatch; no execution termination is inferred")?;
                return Ok(false);
            }
            self.dispatch_backend_job_reservation(BackendJobReservation {
                job,
                attempt,
                replayed: true,
                resource_reused: false,
            })?;
            return Ok(false);
        }
        let gate = self.backend_job_recovery.dispatch_gate(&attempt.attempt_id);
        let _guard = gate
            .lock()
            .map_err(|_| Error::Store("Job recovery dispatch gate poisoned".into()))?;
        // Reread after acquiring the producer gate: initial dispatch might have bound/finished it.
        let mut attempt = self
            .store
            .get_backend_job_attempt(self.workspace_id(), &attempt.job_id, &attempt.attempt_id)?
            .ok_or_else(|| Error::Store("Job receipt owner missing".into()))?;
        if attempt.state.terminal() {
            return Ok(false);
        }
        if job.request.grants.subjektiv_journal.is_some() {
            if let Err(error) = subjektiv_journal::reconcile_attempt(self, &job, &attempt) {
                if transient_storage(&error) {
                    return Err(error);
                }
                tracing::debug!(job_id=%attempt.job_id, attempt_id=%attempt.attempt_id, %error,
                    "Journal exact receipt reconciliation remains held");
                // Incomplete generation/missing termination evidence is not a
                // rejected dispatch or permission to reselect Journal input.
                let detail = error.to_string();
                let cause = crate::backend_job::operation_failure_cause(
                    &error,
                    crate::backend_job::BackgroundJobCause::ReconciliationRequired,
                );
                crate::backend_job::record_failure_observation(error, cause, |cause| {
                    self.retain_backend_job_recovery_with_cause(&attempt, "journal_receipt_reconciliation",
                        &detail, "Read retained generation/checkpoints and exact execution fences until deadline", cause)
                })?;
            }
            attempt = self
                .store
                .get_backend_job_attempt(self.workspace_id(), &attempt.job_id, &attempt.attempt_id)?
                .ok_or_else(|| Error::Store("Journal receipt owner missing".into()))?;
            if attempt.state.terminal() {
                return Ok(false);
            }
        }
        if job.request.grants.subjektiv_consolidation.is_some()
            && let Some(result) = subjektiv_job::lookup_result(self, &job, &attempt)?
        {
            let current = self.store.reconcile_backend_job_domain_result(
                self.workspace_id(),
                &attempt,
                &BackendJobResultSubmission {
                    job_id: attempt.job_id.clone(),
                    attempt_id: attempt.attempt_id.clone(),
                    input_digest: attempt.input_digest.clone(),
                    result,
                },
                &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            )?;
            let saved = self
                .store
                .get_backend_job(self.workspace_id(), &attempt.job_id)?
                .ok_or_else(|| Error::Store("Reconciled consolidation Job missing".into()))?;
            notification_delivery::deliver_job_result(
                self,
                &BackendJobResultAcceptance {
                    job: saved,
                    attempt: current.clone(),
                    replayed: false,
                },
            );
            self.schedule_backend_job_worker_cleanup(&current);
            return Ok(false);
        }
        #[cfg(test)]
        if job.request.grants.subjektiv_consolidation.is_some() {
            self.backend_job_recovery
                .nonjournal_lookup_pending
                .notify_waiters();
        }
        let deadline = chrono::DateTime::parse_from_rfc3339(&attempt.deadline_at)
            .map_err(|error| Error::Store(error.to_string()))?;
        if Utc::now() >= deadline {
            self.finish_backend_job_deadline(&attempt,
                "Attempt deadline exceeded while reconciling exact Runtime/domain receipts; termination and Host cleanup remain independent")?;
            return Ok(false);
        }
        match attempt.state {
            BackendJobAttemptState::Dispatching => {
                self.reconcile_backend_job_allocation(&job, &attempt)?
            }
            BackendJobAttemptState::Dispatched => {
                let owner = JobHostOwner::try_from(&attempt)?;
                if self
                    .backend_job_recovery
                    .initial_submission_pending(&owner)
                    .unwrap_or(false)
                {
                    // A failed binding save can precede the first send. Only the
                    // original live producer's never-sent claim permits that send;
                    // restored/reconciled allocations cannot create this authority.
                    if let Err(error) = self.submit_initial_backend_job_input(
                        &job,
                        &attempt,
                        job.load_executable_request()?
                            .worker_input(&attempt.attempt_id)?,
                    ) {
                        if transient_storage(&error) {
                            return Err(error);
                        }
                    }
                    return Ok(false);
                }
                let worker = attempt
                    .worker
                    .as_ref()
                    .ok_or_else(|| Error::Store("Dispatched Job Worker missing".into()))?;
                let receipt = self.runtime.reconcile_worker_input(
                    worker,
                    input_request(
                        &attempt,
                        job.load_executable_request()?
                            .worker_input(&attempt.attempt_id)?,
                    ),
                );
                match receipt {
                    Ok(result) if receipt_matches(&attempt, &result) => {
                        #[cfg(test)]
                        if let Some(gate) = self
                            .backend_job_recovery
                            .before_recovered_input_attestation
                            .lock()
                            .unwrap()
                            .take()
                        {
                            gate();
                        }
                        subjektiv_journal::recover_delivery(
                            self,
                            &BackendJobReservation {
                                job,
                                attempt,
                                replayed: true,
                                resource_reused: false,
                            },
                        )?;
                    }
                    Ok(result) => {
                        let detail = runtime_diagnostics_message(&result.diagnostics);
                        let cause = crate::backend_job::diagnostic_failure_cause(
                            &result.diagnostics,
                            crate::backend_job::BackgroundJobCause::ReconciliationRequired,
                        );
                        let primary = Error::RuntimeOperationFailed {
                            runtime_id: worker.runtime_id.clone(),
                            code: "submission_receipt_unconfirmed".into(),
                            message: "Exact Runtime submission receipt is unconfirmed".into(),
                        };
                        crate::backend_job::record_failure_observation(primary, cause, |cause| {
                            self.retain_backend_job_recovery_with_cause(&attempt, "submission_receipt_unconfirmed", &detail,
                                "Read same submission/domain receipts until deadline; never blindly repeat input", cause)
                        })?;
                    }
                    Err(error) => {
                        let detail = error.message();
                        let primary = error.into_error();
                        let cause = crate::backend_job::operation_failure_cause(
                            &primary,
                            crate::backend_job::BackgroundJobCause::ReconciliationRequired,
                        );
                        crate::backend_job::record_failure_observation(primary, cause, |cause| {
                            self.retain_backend_job_recovery_with_cause(&attempt, "submission_receipt_unavailable", &detail,
                                "Read same submission/domain receipts until deadline; keep execution and input owned", cause)
                        })?;
                    }
                }
            }
            _ => {}
        }
        Ok(false)
    }

    /// Only initial dispatch resolves the live Profile and constructs create intent.
    /// Accepted-allocation receipt recovery reads the immutable saved reservation instead.
    pub(super) fn backend_job_spawn_request(
        &self,
        job: &BackendJobRecord,
        attempt: &BackendJobAttemptRecord,
    ) -> Result<WorkerSpawnRequest> {
        let request = job.load_executable_request()?;
        let (profile, config_bundle) = self.resolve_backend_job_profile(&request)?;
        Ok(WorkerSpawnRequest {
            requested_worker_name: Some(format!("job:{}", request.purpose)),
            singleton_key: None,
            intent: WorkerSpawnIntent::BackendJob {
                job_id: request.job_id.clone(),
                attempt_id: attempt.attempt_id.clone(),
                purpose: request.purpose.clone(),
                input_digest: request.input_digest()?,
                subjektiv_consolidation: request.grants.subjektiv_consolidation.is_some(),
                subjektiv_journal: request.grants.subjektiv_journal.is_some(),
            },
            acceptance: WorkerSpawnAcceptanceRequirement::RunAccepted {
                expected_segments: 0,
            },
            profile,
            initial_submit: Vec::new(),
            workdir_attachment_requests: Vec::new(),
            resolved_workdir_attachment_requests: Vec::new(),
            resolved_workdir_attachments: Vec::new(),
            resolved_config_bundle: Some(config_bundle),
            resolved_worker_observation_enabled: false,
            resolved_worker_observation_grants: Vec::new(),
            resolved_workspace_api: None,
            resolved_subjektiv_memory_settings: None,

            // Journal Jobs use their independent frozen Job Host grant, not the
            // main-Subject/Memory attachment or its resident/extraction policy.
            feature_connections: Default::default(),
            resolved_feature_initialization: match request.grants.subjektiv_consolidation.as_ref() {
                Some(grant) => subjektiv_worker_initialization::consolidation_connection(
                    self.workspace_id(),
                    grant.subject_id.clone(),
                )?,
                None => Default::default(),
            },
            resolved_control_operation: Some(WorkerControlOperation {
                operation_id: allocation_key(&attempt.attempt_id),
                input_fingerprint: job.intent_fingerprint.clone(),
            }),
            resolved_execution_grant: None,
            authorization: None,
            resolved_core_execution_grant: None,
        })
    }

    fn reconcile_backend_job_allocation(
        &self,
        job: &BackendJobRecord,
        attempt: &BackendJobAttemptRecord,
    ) -> Result<()> {
        let allocation =
            self.config_store
                .lookup_backend_job_allocation(self.workspace_id(), job, attempt)?;
        let Some((allocation, runtime_id)) = allocation else {
            let primary = Error::RepositoryConflict(
                "Original create reservation is not yet available".into(),
            );
            crate::backend_job::record_failure_observation(
                primary,
                crate::backend_job::BackgroundJobCause::ReconciliationRequired.storage(),
                |cause| {
                    self.retain_backend_job_recovery_with_cause(attempt, "allocation_receipt_unconfirmed",
                        "Original create reservation is not yet available",
                        "Read the original reservation until deadline; never allocate a replacement", cause)
                },
            )?;
            return Ok(());
        };
        let worker = RuntimeWorkerRef::new(runtime_id, allocation.worker_id.to_string());
        // Removed catalog entries and foreign bindings cannot be resurrected from
        // Runtime metadata. Before attempt binding, a Job projection may be absent.
        if let Some(projection) = self
            .store
            .worker_registry_projection(self.workspace_id(), &worker)?
        {
            if projection.registry.retention_state == "removed"
                || projection.job.as_ref().is_some_and(|bound| {
                    bound.job_id != attempt.job_id || bound.attempt_id != attempt.attempt_id
                })
            {
                return Err(Error::RepositoryConflict(
                    "Original Job allocation was removed or rebound".into(),
                ));
            }
        }
        let request = job.load_executable_request()?;
        let binding = worker_runtime::catalog::BackendJobExecutionBinding {
            job_id: attempt.job_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            input_digest: Some(attempt.input_digest.clone()),
            subjektiv_consolidation: request.grants.subjektiv_consolidation.is_some(),
            subjektiv_journal: request.grants.subjektiv_journal.is_some(),
        };
        match self.runtime.lookup_job_worker_creation(
            &worker,
            &allocation.create_fingerprint,
            &binding,
        ) {
            Ok(Some(receipt)) if receipt.worker == worker => {
                // This read never activates/restores the Worker, submits input, or
                // creates a Host owner from a reconstructed empty effects map.
                self.worker_projection.publish_ordered(|| {
                    self.store
                        .bind_backend_job_attempt_worker(
                            self.workspace_id(),
                            &attempt.job_id,
                            &attempt.attempt_id,
                            &worker,
                            Some(&crate::backend_job::runtime_run_id(&attempt.attempt_id)),
                            &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                        )
                        .map(|(commit, bound)| (bound, commit))
                })?;
            }
            outcome => {
                let (primary, detail) = match outcome {
                    Err(error) => {
                        let detail = error.message();
                        (error.into_error(), detail)
                    }
                    _ => {
                        let detail = "No exact Runtime Job creation receipt available".to_string();
                        (
                            Error::RuntimeOperationFailed {
                                runtime_id: worker.runtime_id.clone(),
                                code: "allocation_receipt_unconfirmed".into(),
                                message: detail.clone(),
                            },
                            detail,
                        )
                    }
                };
                let cause = crate::backend_job::operation_failure_cause(
                    &primary,
                    crate::backend_job::BackgroundJobCause::ReconciliationRequired,
                );
                crate::backend_job::record_failure_observation(primary, cause, |cause| {
                    self.retain_backend_job_recovery_with_cause(attempt, "allocation_receipt_unconfirmed", &detail,
                        "Read original allocation receipt until attempt deadline; do not allocate a replacement", cause)
                })?;
            }
        }
        Ok(())
    }

    pub(super) fn finish_backend_job_cleanup_retirement(
        &self,
        job_id: &str,
        attempt_id: &str,
    ) -> Result<()> {
        let current = self
            .store
            .get_backend_job_attempt(self.workspace_id(), job_id, attempt_id)?
            .ok_or_else(|| Error::Store("Cleaned Job attempt disappeared".into()))?;
        if !current.state.terminal() {
            return Err(Error::RepositoryConflict(
                "Job result remains unresolved".into(),
            ));
        }
        let observed = self
            .store
            .get_backend_job(self.workspace_id(), job_id)?
            .ok_or_else(|| Error::Store("Execution result Job missing".into()))?;
        let job = if observed.current_attempt == current.attempt {
            self.store.finalize_backend_job(
                self.workspace_id(),
                job_id,
                &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            )?
        } else {
            observed
        };
        job_result_consumers::schedule(self, job_id, attempt_id);
        if matches!(
            job.state,
            BackendJobState::Completed | BackendJobState::Failed
        ) {
            notification_delivery::deliver_job_result(
                self,
                &crate::backend_job::BackendJobResultAcceptance {
                    job: job.clone(),
                    attempt: current.clone(),
                    replayed: false,
                },
            );
        }

        // Only after durable execution fencing may live bookkeeping be forgotten.
        self.backend_job_recovery
            .hosts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(attempt_id);
        self.backend_job_recovery
            .submitted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(attempt_id);
        self.backend_job_recovery
            .gates
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(attempt_id);
        Ok(())
    }

    /// Nonblocking consumer boundary; terminal status/cleanup markers are not proof.
    pub(super) fn require_backend_job_attempt_effects_ended(
        &self,
        attempt: &BackendJobAttemptRecord,
    ) -> Result<()> {
        if self
            .store
            .has_backend_job_execution_fence(self.workspace_id(), attempt)?
        {
            return Ok(());
        }
        Err(Error::RepositoryConflict(
            "Exact Controller/Feature/background and Host writer/drain evidence missing".into(),
        ))
    }

    /// This Runtime receipt proves only scope termination, never Host drain.
    pub(super) fn backend_job_scope_termination(
        &self,
        attempt: &BackendJobAttemptRecord,
    ) -> Result<worker_runtime::execution::WorkerExecutionTermination> {
        self.backend_job_execution_termination(attempt)?
            .ok_or_else(|| {
                Error::RepositoryConflict("Actual Runtime scope termination receipt missing".into())
            })
    }

    /// Actual Runtime termination can settle an execution outcome before Host cleanup.
    /// It cannot by itself certify Host drain or authorize another attempt.
    pub(super) fn backend_job_execution_termination(
        &self,
        attempt: &BackendJobAttemptRecord,
    ) -> Result<Option<worker_runtime::execution::WorkerExecutionTermination>> {
        let Some(worker) = attempt.worker.as_ref() else {
            return Ok(None);
        };
        let Some(termination) = self
            .runtime
            .backend_job_termination(worker)
            .map_err(RuntimeRegistryError::into_error)?
        else {
            return Ok(None);
        };
        let feature_failures = termination.feature_failures.len();
        let controller_scope = termination.scope
            == worker_runtime::execution::WorkerExecutionTerminationScope::Controller;
        let worker_matches = termination.worker_ref.worker_id.to_string() == worker.worker_id;
        let submission_matches = termination.submissions.iter().any(|submission| {
            Some(&submission.submission_request_id) == attempt.runtime_run_id.as_ref()
        });
        if !submission_matches {
            tracing::warn!(event = "backend_job_input_provenance_unconfirmed", job_id=%attempt.job_id, attempt_id=%attempt.attempt_id,
                "Stopped execution has no matching retained input provenance; original termination evidence is retained");
        }
        if feature_failures != 0 || !controller_scope || !worker_matches {
            tracing::warn!(
                event = "backend_job_termination_evidence_rejected",
                job_id = %attempt.job_id, attempt_id = %attempt.attempt_id,
                stage = "scope_termination", feature_failures, controller_scope,
                worker_matches, submission_matches,
                "Runtime receipt does not prove exact Controller/Feature/background termination"
            );
            return Err(Error::RepositoryConflict(
                "Runtime receipt does not prove exact Controller/Feature/background termination"
                    .into(),
            ));
        }
        Ok(Some(termination))
    }

    pub(super) async fn fence_backend_job_effects(
        &self,
        attempt: &BackendJobAttemptRecord,
        drain: &JobHostDrain,
    ) -> Result<()> {
        if drain.owner() != &JobHostOwner::try_from(attempt)? {
            return Err(Error::RepositoryConflict(
                "Job cleanup admission owner changed".into(),
            ));
        }
        if self
            .store
            .has_backend_job_execution_fence(self.workspace_id(), attempt)?
        {
            return Ok(());
        }
        let job = self
            .store
            .get_backend_job(self.workspace_id(), &attempt.job_id)?
            .ok_or_else(|| Error::Store("Job fence intent missing".into()))?;
        let worker = attempt
            .worker
            .as_ref()
            .ok_or_else(|| Error::Store("Job fence Worker missing".into()))?;
        let (allocation, runtime_id) = self
            .config_store
            .lookup_backend_job_allocation(self.workspace_id(), &job, attempt)?
            .ok_or_else(|| {
                Error::RepositoryConflict("Original Job allocation identity missing".into())
            })?;
        if runtime_id != worker.runtime_id || allocation.worker_id.to_string() != worker.worker_id {
            return Err(Error::RepositoryConflict(
                "Job fence allocation mismatch".into(),
            ));
        }
        let binding = worker_runtime::catalog::BackendJobExecutionBinding {
            job_id: attempt.job_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            input_digest: Some(attempt.input_digest.clone()),
            subjektiv_consolidation: job.request.grants.subjektiv_consolidation.is_some(),
            subjektiv_journal: job.request.grants.subjektiv_journal.is_some(),
        };
        let current = self
            .runtime
            .lookup_job_worker_creation(worker, &allocation.create_fingerprint, &binding)
            .map_err(RuntimeRegistryError::into_error)?
            .ok_or_else(|| {
                Error::RepositoryConflict("Original Job Worker binding unconfirmed".into())
            })?;
        let token = current
            .restore_observation_token
            .as_deref()
            .ok_or_else(|| {
                Error::RepositoryConflict("Current Job lifecycle generation missing".into())
            })?;
        // The Runtime operation lock spans the durable fence/result commit. A
        // Restore between identity lookup and this call makes the token stale.
        self.runtime.with_stopped_job_execution(worker, token, &mut |termination| {
            if !termination.as_ref().is_some_and(|ended| ended.submissions.iter().any(|s| Some(&s.submission_request_id)==attempt.runtime_run_id.as_ref())) {
                tracing::warn!(event="backend_job_input_provenance_unconfirmed",job_id=%attempt.job_id,attempt_id=%attempt.attempt_id,
                    "Normal Stopped has incomplete original-input provenance; evidence retained separately");
            }
            let evidence = serde_json::json!({"normal_stopped":true,"worker":worker,"observation_token":token,"termination":termination});
            self.store.record_backend_job_execution_fence(self.workspace_id(), attempt,
                &evidence.to_string(),
                &serde_json::to_string(drain.owner()).map_err(|error|Error::Store(error.to_string()))?,
                &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos,true))?;
            self.store.finalize_backend_job(self.workspace_id(), &attempt.job_id, &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos,true))?;
            Ok(())
        }).map_err(RuntimeRegistryError::into_error)??;
        Ok(())
    }
}

#[cfg(test)]
mod cause_classification_tests {
    use super::*;

    #[test]
    fn recording_storage_failure_uses_workspace_probe_without_replacing_feature_primary() {
        let primary = Error::SubjektivStorage(FeatureStorageError::Io(std::io::Error::other(
            "original feature operation",
        )));
        let error = crate::backend_job::record_operation_failure::<()>(
            primary,
            crate::backend_job::BackgroundJobCause::ReconciliationRequired.storage(),
            |_| Err(Error::DbOperationOutcomeUnknown),
        );
        assert!(workspace_storage_failure(&error));
        assert!(transient_storage(&error));
        assert!(
            !transient_subjektiv_storage(&error),
            "Workspace save failure must not be treated as Feature settlement"
        );
        assert!(matches!(error, Error::BackendJobFailure { primary, .. }
            if matches!(primary.as_ref(), Error::SubjektivStorage(_))));
    }

    #[test]
    fn saved_feature_failure_and_runtime_cleanup_keep_existing_retry_classification() {
        let error = crate::backend_job::record_operation_failure(
            Error::SubjektivStorage(FeatureStorageError::Io(std::io::Error::other(
                "original feature operation",
            ))),
            crate::backend_job::BackgroundJobCause::CleanupFailed.storage(),
            |_| Ok(()),
        );
        assert!(transient_subjektiv_storage(&error));
        assert!(!workspace_storage_failure(&error));
        let error = crate::backend_job::record_operation_failure(
            Error::RuntimeOperationFailed {
                runtime_id: "runtime".into(),
                code: "unconfirmed".into(),
                message: "Stop unconfirmed".into(),
            },
            crate::backend_job::BackgroundJobCause::CleanupFailed.storage(),
            |_| Ok(()),
        );
        assert!(cleanup_runtime_failure(&error));
        assert!(!transient_storage(&error));
    }
}

/// All authenticated Job callbacks retain the exact live attempt lease through Host/DB
/// work, including accepted synchronous descendants and discarded response cleanup.
/// Identity hints are never admission authority; the outer request proof supplies source.
pub(super) async fn admit_host_request(
    State(api): State<WorkspaceApi>,
    request: Request,
    next: Next,
) -> Response {
    let Some(source) = request
        .extensions()
        .get::<crate::worker_source::VerifiedRuntimeRequestSource>()
        .cloned()
    else {
        return next.run(request).await;
    };
    let Some(worker_id) = source.worker_id else {
        return next.run(request).await;
    };
    let worker = RuntimeWorkerRef::new(source.runtime_id, worker_id);
    let lookup = api.clone();
    let admission = api
        .store
        .db_executor()
        .run(move || -> Result<Option<JobHostRequestLease>> {
            let Some(job) = lookup
                .store
                .get_active_backend_job_for_worker(lookup.workspace_id(), &worker)?
            else {
                // Completed/failed Jobs must not become ordinary Workers and bypass
                // their closed admission fence. The projection retains Job provenance.
                if lookup
                    .store
                    .worker_registry_projection(lookup.workspace_id(), &worker)?
                    .is_some_and(|p| p.job.is_some())
                {
                    return Err(Error::WorkspacePermissionDenied(
                        "Backend Job execution is no longer admitted".into(),
                    ));
                }
                return Ok(None);
            };
            let id = crate::backend_job::attempt_id(&job.request.job_id, job.current_attempt);
            let attempt = lookup
                .store
                .get_backend_job_attempt(lookup.workspace_id(), &job.request.job_id, &id)?
                .ok_or_else(|| Error::Store("Job Host attempt missing".into()))?;
            let owner = JobHostOwner::try_from(&attempt)?;
            let lease = lookup.backend_job_recovery.effects(&owner)?.admit(&owner)?;
            // Close the stale-read window: cleanup's exclusive admission fence and
            // terminal row must preclude every later callback, including another Host.
            let current_job = lookup
                .store
                .get_active_backend_job_for_worker(lookup.workspace_id(), &worker)?
                .ok_or_else(|| {
                    Error::WorkspacePermissionDenied(
                        "Job admission closed before callback acquisition".into(),
                    )
                })?;
            let current = lookup
                .store
                .get_backend_job_attempt(lookup.workspace_id(), &job.request.job_id, &id)?
                .ok_or_else(|| Error::Store("Job Host attempt disappeared".into()))?;
            if current_job.request.job_id != owner.job_id
                || current_job.current_attempt != current.attempt
                || current.state != BackendJobAttemptState::Dispatched
                || JobHostOwner::try_from(&current)? != owner
            {
                return Err(Error::WorkspacePermissionDenied(
                    "Job callback owner changed during admission".into(),
                ));
            }
            Ok(Some(lease))
        })
        .await;
    match admission {
        Ok(Some(lease)) => {
            crate::db_executor::with_operation_lifetime(Arc::new(lease), next.run(request)).await
        }
        Ok(None) => next.run(request).await,
        Err(error) => server_error_response(error),
    }
}
