//! Catalog-bound Journal Job effects. The native Journal owns generations,
//! delivery marks and completions; the catalog owns current attempt authority.

use std::sync::Arc;

use server_api::authorization::{PermissionResource, ScopedPermission};
use subjektiv::{
    SubjektivStore,
    api::JobAttemptBinding,
    effect_admission::{SubjectEffectAdmission, SubjectEffectAuthority, SubjectEffectLease},
    journal::{
        JournalAction, JournalError, JournalGeneration, JournalHostContext, JournalJobContext,
        recording::JournalInput,
        service,
        transport::{JournalJobCompletion, JournalJobRequest, JournalJobResponse},
    },
};
use tokio_postgres::GenericClient;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    backend_job_result, backend_jobs, catalog::PostgresCatalog,
    subject_session::require_body_operation, unavailable, worker_lifecycle::lock_worker_authority,
    worker_ticket::current_worker_origin,
};
use crate::{
    Error, Result,
    backend_job::{
        BackendJobAttemptRecord, BackendJobAttemptState, BackendJobRecord, BackendJobReservation,
        BackendJobResultAcceptance, BackendJobResultSubmission, BackendJobState,
        SubjektivJournalGrant, allocation_key, receipt_matches, runtime_run_id,
        validate_current_allocation_intent,
    },
    backend_job_host_effects::JobHostOwner,
    hosts::WorkerInputResult,
    server::subjektiv_store_error,
    worker_source::VerifiedRuntimeRequestSource,
};

const INPUT_OPERATIONS: &[&str] = &[
    "journal.job.input.read",
    PostgresCatalog::JOURNAL_JOB_INPUT_SUPPLY,
];
const FINISH: &str = "journal.finish";

/// Dispatch needs the native executor for attestation. Never hold a Subject
/// publication lock here: native Session and Memory operations can already be
/// in that executor while waiting for publication. This gate is only a handoff
/// for the exact attempt; the existing authorities still fence native effects.
async fn lock_journal_dispatch(
    tx: &impl GenericClient,
    workspace: &str,
    attempt: &str,
) -> Result<()> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array('yoi-journal-dispatch'::text, $1::text, $2::text)::text, 0))",
        &[&workspace, &attempt],
    ).await.map_err(unavailable)?;
    Ok(())
}

fn denied() -> Error {
    Error::WorkspacePermissionDenied("Current Journal Job attempt authority required".into())
}

fn domain(error: JournalError) -> Error {
    match error {
        JournalError::PermissionDenied(message) => Error::WorkspacePermissionDenied(message),
        JournalError::Conflict(message) => Error::RepositoryConflict(message),
        JournalError::Storage(error) => Error::SubjektivStorage(error),
        JournalError::Subject(error) => subjektiv_store_error(error),
        other => Error::Store(other.to_string()),
    }
}

fn input_supply_denial(error: JournalError) -> Error {
    match error {
        JournalError::PermissionDenied(_)
        | JournalError::Conflict(_)
        | JournalError::InvalidInput(_)
        | JournalError::NotFound(_) => denied(),
        other => domain(other),
    }
}

fn operation(request: &JournalJobRequest) -> &'static str {
    match request {
        JournalJobRequest::Execute { operation } => match &operation.action {
            JournalAction::Create { .. } => "journal.entry.create",
            JournalAction::Rewrite { .. } => "journal.entry.rewrite",
            JournalAction::Fix { .. } => "journal.entry.fix",
            JournalAction::UpdatePosition { .. } => "journal.position.update",
            JournalAction::ConfirmUnchanged => "journal.unchanged.confirm",
            JournalAction::Checkpoint { .. } => "journal.checkpoint",
        },
        JournalJobRequest::ReadState => "journal.state.read",
        JournalJobRequest::QueryOperation { .. } => "journal.operation.query",
        JournalJobRequest::ReadOperationCoverage { .. } => "journal.operation.coverage.read",
        JournalJobRequest::ListOperations { .. } => "journal.operation.list",
        JournalJobRequest::ReadText { .. } => "journal.text.read",
    }
}

struct Scope {
    job: BackendJobRecord,
    attempt: BackendJobAttemptRecord,
}

impl Scope {
    fn checked(
        workspace: &str,
        job: BackendJobRecord,
        attempt: BackendJobAttemptRecord,
    ) -> Result<Self> {
        validate_current_allocation_intent(workspace, &job, &attempt)?;
        job.load_executable_request()?;
        if job.request.grants.subjektiv_consolidation.is_some()
            || job.request.grants.subjektiv_journal.is_none()
            || job.request.source_worker.is_none()
            || job.request.source_worker == attempt.worker
        {
            return Err(denied());
        }
        Ok(Self { job, attempt })
    }

    fn grant(&self) -> &SubjektivJournalGrant {
        self.job
            .request
            .grants
            .subjektiv_journal
            .as_ref()
            .expect("checked Journal scope")
    }

    fn binding(&self) -> JobAttemptBinding {
        JobAttemptBinding {
            job_id: self.attempt.job_id.clone(),
            attempt_id: self.attempt.attempt_id.clone(),
        }
    }

    fn require_time(&self) -> Result<()> {
        let deadline = chrono::DateTime::parse_from_rfc3339(&self.attempt.deadline_at)
            .map_err(|_| Error::Store("Invalid Journal Job attempt deadline".into()))?;
        if chrono::Utc::now() >= deadline {
            return Err(denied());
        }
        Ok(())
    }

    fn dispatched(&self) -> bool {
        self.job.state == BackendJobState::Pending
            && self.attempt.state == BackendJobAttemptState::Dispatched
    }

    fn input(&self) -> Result<JournalInput> {
        let grant = self.grant();
        let input = JournalInput::decode(&self.job.request.input).map_err(domain)?;
        if input.subject_id != grant.subject_id
            || input.journal_id != grant.journal_id
            || input.capture.session_id() != grant.session_id
            || input.selected_ranges != grant.selected_ranges
        {
            return Err(denied());
        }
        Ok(input)
    }

    fn host(&self, store: &SubjektivStore) -> Result<JournalHostContext> {
        let grant = self.grant();
        let attribution = store
            .session_attribution(&grant.session_id)
            .map_err(subjektiv_store_error)?
            .filter(|attr| {
                attr.subject_id == grant.subject_id
                    && self.job.request.source_worker.as_ref()
                        == Some(&RuntimeWorkerRef::new(&attr.runtime_id, &attr.worker_id))
            })
            .ok_or_else(denied)?;
        // An original Session's attribution and writer-binding ID remain provenance
        // after ordinary release. Never borrow authority from a successor body.
        let session =
            JournalHostContext::validated_session(store, attribution.clone()).map_err(domain)?;
        if session.writer_binding_id() != Some(grant.binding_id.as_str())
            || store.journal_session_erased(&session).map_err(domain)?
            || store
                .subject_deletion(&grant.subject_id)
                .map_err(subjektiv_store_error)?
                .is_some()
        {
            return Err(denied());
        }
        JournalHostContext::validated_recording_job(
            store,
            attribution,
            &grant.journal_id,
            self.binding(),
        )
        .map_err(domain)
    }

    fn generation(
        &self,
        store: &SubjektivStore,
        host: &JournalHostContext,
        input: &JournalInput,
    ) -> Result<JournalGeneration> {
        self.retained_generation(store, host, input)?
            .ok_or_else(|| {
                Error::RepositoryConflict("Journal attempt has no prepared generation".into())
            })
    }

    fn retained_generation(
        &self,
        store: &SubjektivStore,
        host: &JournalHostContext,
        input: &JournalInput,
    ) -> Result<Option<JournalGeneration>> {
        let generation = store
            .retained_journal_generation(host, &self.grant().journal_id, &self.binding())
            .map_err(domain)?;
        if let Some(generation) = &generation {
            input.validate_generation(generation).map_err(domain)?;
        }
        Ok(generation)
    }

    async fn require_policy(
        &self,
        tx: &impl GenericClient,
        catalog: &PostgresCatalog,
        operations: &[&str],
    ) -> Result<()> {
        let subject = &self.grant().subject_id;
        for operation in operations {
            require_body_operation(
                tx,
                catalog,
                &self.job.workspace_id,
                subject,
                &ScopedPermission {
                    operation: (*operation).into(),
                    resource: PermissionResource::Subject {
                        workspace_id: self.job.workspace_id.clone(),
                        subject_id: subject.clone(),
                    },
                },
            )
            .await?;
        }
        Ok(())
    }
}

async fn locked_scope(tx: &impl GenericClient, workspace: &str, job_id: &str) -> Result<Scope> {
    backend_jobs::read_job_inner(tx, workspace, job_id, true)
        .await?
        .ok_or_else(denied)?;
    let (job, attempt) = backend_jobs::read_current_job_attempt(tx, workspace, job_id)
        .await?
        .ok_or_else(denied)?;
    Scope::checked(workspace, job, attempt)
}

async fn signed_scope(
    tx: &impl GenericClient,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    receipts: bool,
) -> Result<Scope> {
    let id = source.worker_id.as_deref().ok_or_else(denied)?;
    let worker = RuntimeWorkerRef::new(&source.runtime_id, id);
    let scope = worker_scope(
        tx,
        workspace,
        &worker,
        &source.authentication_binding_id,
        receipts,
    )
    .await?;
    scope.require_time()?;
    Ok(scope)
}

/// Validate durable ownership without authorizing any new Worker callback.
async fn worker_scope(
    tx: &impl GenericClient,
    workspace: &str,
    worker: &RuntimeWorkerRef,
    runtime_binding: &str,
    receipts: bool,
) -> Result<Scope> {
    let id = &worker.worker_id;
    lock_worker_authority(tx, workspace, id).await?;
    let origin =
        current_worker_origin(tx, workspace, &worker.runtime_id, id, runtime_binding, true).await?;
    let binding = backend_jobs::read_worker_job_binding(tx, workspace, worker)
        .await?
        .ok_or_else(denied)?;
    let scope = locked_scope(tx, workspace, &binding.job_id).await?;
    let saved = receipts
        && scope.attempt.state == BackendJobAttemptState::Completed
        && matches!(
            scope.job.state,
            BackendJobState::Finalizing | BackendJobState::Completed
        );
    if !(scope.dispatched() || saved)
        || origin.singleton.is_some()
        || origin.allocation != allocation_key(&binding.attempt_id)
        || scope.attempt.attempt_id != binding.attempt_id
        || scope.attempt.worker.as_ref() != Some(worker)
        || scope.attempt.runtime_run_id.as_deref()
            != Some(runtime_run_id(&binding.attempt_id).as_str())
    {
        return Err(denied());
    }
    Ok(scope)
}

/// Receipt lookup authorizes only the catalog projection. Acceptance performs
/// the additional native original-Session and saved-completion checks below.
pub(super) async fn require_journal_receipt_authority(
    tx: &impl GenericClient,
    catalog: &PostgresCatalog,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    job: &BackendJobRecord,
    attempt: &BackendJobAttemptRecord,
) -> Result<()> {
    let scope = signed_scope(tx, workspace, source, true).await?;
    if scope.job != *job || scope.attempt != *attempt {
        return Err(denied());
    }
    scope.require_policy(tx, catalog, INPUT_OPERATIONS).await
}

enum Principal {
    Signed {
        source: VerifiedRuntimeRequestSource,
        permission: &'static str,
    },
    Prepare,
    Attest,
}

struct Admission {
    catalog: Arc<PostgresCatalog>,
    runtime: tokio::runtime::Handle,
    expected: Scope,
    principal: Principal,
}

impl Admission {
    async fn recheck(&self, tx: &impl GenericClient) -> Result<()> {
        let workspace = &self.expected.job.workspace_id;
        let permissions: &[&str];
        let current = match &self.principal {
            Principal::Signed { source, permission } => {
                permissions = std::slice::from_ref(permission);
                signed_scope(tx, workspace, source, false).await?
            }
            Principal::Prepare | Principal::Attest => {
                permissions = INPUT_OPERATIONS;
                tx.query_opt(
                    "SELECT 1 FROM workspaces WHERE workspace_id=$1 AND state='active' FOR SHARE",
                    &[workspace],
                )
                .await
                .map_err(unavailable)?
                .ok_or_else(denied)?;
                let current = locked_scope(tx, workspace, &self.expected.attempt.job_id).await?;
                if matches!(self.principal, Principal::Prepare) {
                    current.require_time()?;
                    if current.job.state != BackendJobState::Pending
                        || !matches!(
                            current.attempt.state,
                            BackendJobAttemptState::Reserved | BackendJobAttemptState::Dispatching
                        )
                        || current.attempt.worker.is_some()
                    {
                        return Err(denied());
                    }
                } else if !current.dispatched() {
                    // Attest an already-received input even after the dispatch
                    // deadline, but never transfer it to another attempt.
                    return Err(denied());
                }
                current
            }
        };
        if current.job != self.expected.job || current.attempt != self.expected.attempt {
            return Err(denied());
        }
        current
            .require_policy(tx, &self.catalog, permissions)
            .await?;
        if !matches!(self.principal, Principal::Attest) {
            current.require_time()?;
        }
        Ok(())
    }
}

impl SubjectEffectAuthority for Admission {
    fn enter<'a>(
        &'a self,
        _: &SubjectEffectAdmission<'_>,
    ) -> subjektiv::Result<Box<dyn 'a + SubjectEffectLease>> {
        // Acquire the catalog lease after the native writer is acquired, and
        // hold it through native commit/rollback, even if the HTTP waiter dies.
        let lease = self
            .runtime
            .block_on(
                self.catalog
                    .pool()
                    .retain_admission(async |tx| self.recheck(tx).await),
            )
            .map_err(|error| match error {
                Error::WorkspacePermissionDenied(_) => {
                    subjektiv::SubjektivError::AuthorizationDenied(error.to_string())
                }
                _ => feature_storage::FeatureStorageError::operation(
                    "Journal Job authority is unavailable",
                )
                .into(),
            })?;
        Ok(Box::new(lease))
    }
}

impl PostgresCatalog {
    async fn run_journal_effect<T: Send + 'static>(
        self: &Arc<Self>,
        expected: Scope,
        principal: Principal,
        run: impl FnOnce(&SubjektivStore, &Scope, &JournalHostContext, &JournalInput) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        let catalog = self.clone();
        let admission = Arc::new(Admission {
            catalog,
            runtime: tokio::runtime::Handle::current(),
            expected,
            principal,
        });
        // Fail closed before opening the native store, then recheck in every
        // authorized native transaction (including protected Journal reads).
        self.pool()
            .transact(async |tx| admission.recheck(tx).await)
            .await?;
        self.native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?
            .executor()?
            .run(move || {
                let expected = &admission.expected;
                let store = admission
                    .catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?
                    .open(&expected.job.workspace_id)?;
                let input = expected.input()?;
                let host = expected.host(&store)?;
                let store = store.with_subject_effect_authority(admission.clone());
                run(&store, expected, &host, &input)
            })
            .await
    }

    /// Wait across the tracked Submit and its native delivery attestation.
    /// No Job row or native writer is held while calling Runtime.
    pub(crate) async fn with_journal_child_dispatch_gate<T>(
        &self,
        workspace: &str,
        attempt_id: &str,
        dispatch: impl AsyncFnOnce() -> Result<T>,
    ) -> Result<T> {
        let _gate = self
            .pool()
            .retain_admission(async |tx| lock_journal_dispatch(tx, workspace, attempt_id).await)
            .await?;
        dispatch().await
    }

    async fn signed_journal_scope_after_dispatch(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
    ) -> Result<Scope> {
        let expected = self
            .pool()
            .transact(async |tx| signed_scope(tx, workspace, source, false).await)
            .await?;
        // Wait outside the native executor so an early callback cannot occupy
        // the writer lane that finishes attestation. The domain then rechecks.
        self.pool()
            .transact(async |tx| {
                lock_journal_dispatch(tx, workspace, &expected.attempt.attempt_id).await
            })
            .await?;
        Ok(expected)
    }

    async fn signed_journal_effect<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
        permission: &'static str,
        run: impl FnOnce(&SubjektivStore, &Scope, &JournalHostContext, &JournalInput) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        let expected = self
            .signed_journal_scope_after_dispatch(&workspace, &source)
            .await?;
        self.run_journal_effect(expected, Principal::Signed { source, permission }, run)
            .await
    }

    pub(crate) const JOURNAL_JOB_INPUT_SUPPLY: &'static str = "journal.job.input.supply";

    /// Resolve the existing signed bound-check without supplying any Journal
    /// data, preparing a generation, or recording a new delivery.
    pub(super) async fn authorize_journal_child_input_supply(
        self: &Arc<Self>,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
    ) -> Result<PermissionResource> {
        let expected = self
            .signed_journal_scope_after_dispatch(&workspace, &source)
            .await?;
        let runtime = tokio::runtime::Handle::current();
        let catalog = self.clone();
        self.native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?
            .executor()?
            .run(move || {
                let placement = catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?;
                placement.with_writer_fence(&workspace, |reader| {
                    runtime.block_on(catalog.pool().transact(async |tx| {
                        // Use the producer's native -> finite parent -> Worker
                        // -> child order and keep both stores fenced until the
                        // Subject scope has been projected.
                        let origin = super::journal_producer::require_linked_child(
                            tx,
                            &catalog,
                            &workspace,
                            &expected.job.request,
                        )
                        .await?;
                        let database = reader.database_identity().map_err(subjektiv_store_error)?;
                        if database != subjektiv::DatabaseIdentity::from(&origin.scope.database) {
                            return Err(denied());
                        }
                        let scope = signed_scope(tx, &workspace, &source, false).await?;
                        if scope.job != expected.job || scope.attempt != expected.attempt {
                            return Err(denied());
                        }
                        scope.require_policy(tx, &catalog, INPUT_OPERATIONS).await?;
                        let input = scope.input()?;
                        let host = scope.host(reader)?;
                        let generation = scope
                            .retained_generation(reader, &host, &input)?
                            .ok_or_else(denied)?;
                        let ctx = JournalJobContext::validated(
                            reader,
                            &host,
                            &generation.id,
                            scope.binding(),
                        )
                        .map_err(input_supply_denial)?;
                        service::verify_snapshot_delivery(
                            reader,
                            &ctx,
                            &scope.attempt.input_digest,
                        )
                        .map_err(input_supply_denial)?;
                        scope.require_time()?;
                        Ok(PermissionResource::Subject {
                            workspace_id: workspace.clone(),
                            subject_id: scope.grant().subject_id.clone(),
                        })
                    }))
                })
            })
            .await
    }

    pub(crate) async fn execute_journal_child(
        self: &Arc<Self>,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
        request: JournalJobRequest,
    ) -> Result<JournalJobResponse> {
        self.signed_journal_effect(
            workspace,
            source,
            operation(&request),
            |store, scope, host, input| {
                let g = scope.generation(store, host, input)?;
                let ctx =
                    JournalJobContext::validated(store, host, &g.id, g.job).map_err(domain)?;
                service::execute_snapshot(store, &ctx, &scope.attempt.input_digest, request)
                    .map_err(domain)
            },
        )
        .await
    }

    pub(crate) async fn finish_journal_child(
        self: &Arc<Self>,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
    ) -> Result<JournalJobCompletion> {
        self.signed_journal_effect(workspace, source, FINISH, |store, scope, host, input| {
            // This is a lookup, not prepare: a child cannot mint a generation.
            let g = scope.generation(store, host, input)?;
            let ctx =
                JournalJobContext::validated_recovery(store, host, &g.id, g.job).map_err(domain)?;
            service::finish_snapshot(store, &ctx, &scope.attempt.input_digest).map_err(domain)
        })
        .await
    }

    pub(crate) async fn prepare_journal_child(
        self: &Arc<Self>,
        workspace: String,
        reservation: BackendJobReservation,
    ) -> Result<()> {
        let expected = Scope::checked(&workspace, reservation.job, reservation.attempt)?;
        self.run_journal_effect(expected, Principal::Prepare, |store, scope, host, input| {
            let g = store
                .prepare_journal_input(host, input, scope.binding())
                .map_err(domain)?;
            input.validate_generation(&g).map_err(domain)
        })
        .await
    }

    /// Pass the post-bind snapshot and the matching receipt for the tracked
    /// submission/lookup of the rendered saved input, never a fresh Submit.
    pub(crate) async fn attest_journal_child_delivery(
        self: &Arc<Self>,
        workspace: String,
        reservation: BackendJobReservation,
        receipt: WorkerInputResult,
    ) -> Result<()> {
        let expected = Scope::checked(&workspace, reservation.job, reservation.attempt)?;
        if !expected.dispatched()
            || expected.attempt.runtime_run_id.as_deref()
                != Some(runtime_run_id(&expected.attempt.attempt_id).as_str())
            || !receipt_matches(&expected.attempt, &receipt)
        {
            return Err(denied());
        }
        self.run_journal_effect(expected, Principal::Attest, |store, scope, host, input| {
            let g = scope.generation(store, host, input)?;
            let ctx = JournalJobContext::validated(store, host, &g.id, g.job).map_err(domain)?;
            service::attest_input_delivery(
                store,
                &ctx,
                &scope.attempt.input_digest,
                &input.selected_ranges,
            )
            .map_err(domain)
        })
        .await
    }

    /// Recover a result already committed by native Journal `finish` without
    /// reopening admission or contacting Runtime. Settlement remains separate.
    pub(crate) async fn recover_unsent_journal_job_results(
        self: &Arc<Self>,
        workspace: &str,
    ) -> Result<()> {
        const PAGE: i64 = 100;
        let Some(native) = self.native_subjects.as_ref() else {
            return Ok(());
        };
        let mut after: Option<String> = None;
        loop {
            let ids: Vec<String> = self.pool().transact(async |tx| {
                tx.query(
                    "SELECT a.job_id FROM backend_job_attempts a JOIN backend_jobs j USING (workspace_id,job_id)
                     WHERE a.workspace_id=$1 AND a.attempt=j.current_attempt AND j.state='pending'
                       AND a.state='dispatched' AND a.worker_id IS NOT NULL AND a.runtime_run_id IS NOT NULL
                       AND j.input_disposition='available'
                       AND NOT is_legacy_backend_job(j.workspace_id,j.job_id)
                       AND NOT yoi_catalog.is_legacy_subject_job(j.workspace_id,j.job_id,j.request_json)
                       AND jsonb_typeof(j.request_json::jsonb #> '{grants,subjektiv_journal}')='object'
                       AND ($2::text IS NULL OR a.job_id COLLATE \"C\" > $2)
                     ORDER BY a.job_id COLLATE \"C\" LIMIT $3",
                    &[&workspace, &after, &PAGE],
                ).await.map_err(unavailable)?.iter().map(|row| row.try_get(0).map_err(unavailable)).collect()
            }).await?;
            for id in &ids {
                let catalog = self.clone();
                let runtime = tokio::runtime::Handle::current();
                let (workspace_id, job_id) = (workspace.to_owned(), id.clone());
                let recovered = native
                    .executor()?
                    .run(move || {
                        let placement = catalog
                            .native_subjects
                            .as_ref()
                            .ok_or(Error::DbExecutorUnavailable)?;
                        placement.with_writer_fence(&workspace_id, |reader| {
                            runtime.block_on(catalog.pool().transact(async |tx| {
                                reconcile_saved_completion(
                                    tx,
                                    &catalog,
                                    reader,
                                    &workspace_id,
                                    &job_id,
                                )
                                .await
                            }))
                        })
                    })
                    .await;
                match recovered {
                    Ok(true) => {
                        tracing::info!(workspace, job_id=%id, "Reconciled saved Journal completion without result replay")
                    }
                    Ok(false) => {}
                    Err(
                        Error::WorkspacePermissionDenied(_)
                        | Error::InvalidInput(_)
                        | Error::RepositoryConflict(_),
                    ) => {
                        tracing::warn!(workspace, job_id=%id, "Saved Journal authority or completion could not be reconciled; preserving attempt")
                    }
                    Err(error) => return Err(error),
                }
            }
            if ids.len() < PAGE as usize {
                return Ok(());
            }
            after = ids.into_iter().last();
        }
    }

    pub(crate) async fn accept_journal_child_result(
        self: &Arc<Self>,
        owner: JobHostOwner,
        source: VerifiedRuntimeRequestSource,
        submission: BackendJobResultSubmission,
    ) -> Result<BackendJobResultAcceptance> {
        let workspace = owner.workspace_id.clone();
        let check_owner =
            |scope: &Scope, owner: &JobHostOwner, submission: &BackendJobResultSubmission| {
                if JobHostOwner::try_from(&scope.attempt)? != *owner
                    || submission.job_id != owner.job_id
                    || submission.attempt_id != owner.attempt_id
                    || submission.input_digest != owner.input_digest
                {
                    return Err(denied());
                }
                Ok(())
            };
        self.pool()
            .transact(async |tx| {
                let scope = signed_scope(tx, &workspace, &source, false).await?;
                check_owner(&scope, &owner, &submission)?;
                scope.require_policy(tx, self, INPUT_OPERATIONS).await
            })
            .await?;
        let runtime = tokio::runtime::Handle::current();
        let catalog = self.clone();
        self.native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?
            .executor()?
            .run(move || {
                let placement = catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?;
                placement.with_writer_fence(&workspace, |reader| {
                    runtime.block_on(catalog.pool().transact(async |tx| {
                        let scope = signed_scope(tx, &workspace, &source, false).await?;
                        check_owner(&scope, &owner, &submission)?;
                        scope.require_policy(tx, &catalog, INPUT_OPERATIONS).await?;
                        verify_saved_completion(reader, &scope, &submission.result)?;
                        scope.require_time()?;
                        backend_job_result::accept(
                            tx,
                            &workspace,
                            &owner.worker,
                            &submission,
                            &chrono::Utc::now().to_rfc3339(),
                            Some(&scope.job.intent_fingerprint),
                        )
                        .await
                    }))
                })
            })
            .await
    }
}

async fn reconcile_saved_completion(
    tx: &tokio_postgres::Transaction<'_>,
    catalog: &PostgresCatalog,
    reader: &SubjektivStore,
    workspace: &str,
    job_id: &str,
) -> Result<bool> {
    let Some((job, attempt)) =
        backend_jobs::read_current_job_attempt(tx, workspace, job_id).await?
    else {
        return Ok(false);
    };
    if job.state != BackendJobState::Pending || attempt.state != BackendJobAttemptState::Dispatched
    {
        return Ok(false);
    }
    // Follow the producer's native writer -> finite parent -> Worker -> child
    // order. The parent row protects its current-child link through the CAS.
    let input =
        super::journal_producer::require_linked_child(tx, catalog, workspace, &job.request).await?;
    let database = reader.database_identity().map_err(subjektiv_store_error)?;
    if database != subjektiv::DatabaseIdentity::from(&input.scope.database) {
        return Err(denied());
    }
    let owner = JobHostOwner::try_from(&attempt)?;
    let runtime_binding: String = tx
        .query_opt(
            "SELECT binding_id FROM workspace_runtime_bindings
         WHERE workspace_id=$1 AND runtime_id=$2 AND revoked_at IS NULL",
            &[&workspace, &owner.worker.runtime_id],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(denied)?
        .try_get(0)
        .map_err(unavailable)?;
    // Take Worker and Job locks in the live acceptance order, then verify the
    // exact preimage. The writer fence is held through the PG commit.
    let scope = worker_scope(tx, workspace, &owner.worker, &runtime_binding, false).await?;
    if scope.job != job || scope.attempt != attempt {
        return Ok(false);
    }
    scope.require_policy(tx, catalog, INPUT_OPERATIONS).await?;
    scope.require_policy(tx, catalog, &[FINISH]).await?;
    let Some(completion) = lookup_saved_completion(reader, &scope)? else {
        return Ok(false);
    };
    // No live deadline or Host admission is renewed: the native writer already
    // committed this completion under the original exact attempt authority.
    let submission = BackendJobResultSubmission {
        job_id: owner.job_id,
        attempt_id: owner.attempt_id,
        input_digest: owner.input_digest,
        result: serde_json::to_value(completion)
            .map_err(|error| Error::Store(error.to_string()))?,
    };
    backend_job_result::accept(
        tx,
        workspace,
        &owner.worker,
        &submission,
        &chrono::Utc::now().to_rfc3339(),
        Some(&scope.job.intent_fingerprint),
    )
    .await?;
    Ok(true)
}

fn lookup_saved_completion(
    reader: &SubjektivStore,
    scope: &Scope,
) -> Result<Option<JournalJobCompletion>> {
    let host = scope.host(reader)?;
    let Some(generation) = scope.retained_generation(reader, &host, &scope.input()?)? else {
        return Ok(None);
    };
    let ctx = JournalJobContext::validated_recovery(reader, &host, &generation.id, scope.binding())
        .map_err(domain)?;
    service::lookup_saved_completion(reader, &ctx).map_err(domain)
}

fn verify_saved_completion(
    reader: &SubjektivStore,
    scope: &Scope,
    value: &serde_json::Value,
) -> Result<()> {
    let mismatch =
        || Error::InvalidInput("Journal result differs from saved checkpoint completion".into());
    let claimed: JournalJobCompletion = serde_json::from_value(value.clone())
        .map_err(|error| Error::InvalidInput(error.to_string()))?;
    let saved = lookup_saved_completion(reader, scope)?.ok_or_else(mismatch)?;
    if claimed != saved
        || *value != serde_json::to_value(saved).map_err(|error| Error::Store(error.to_string()))?
    {
        return Err(mismatch());
    }
    Ok(())
}
