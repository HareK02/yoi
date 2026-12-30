//! The signed Journal producer transfers a finite committed Session interval
//! to the catalog before a child may read it or a Worker may be allocated.
use std::sync::Arc;

use server_api::authorization::{PermissionResource, ScopedPermission};
use session_store::capture::{RecordingPosition, SessionCapture};
use subjektiv::{
    SubjectSessionAttribution, SubjektivStore,
    effect_admission::{SubjectEffectAdmission, SubjectEffectAuthority, SubjectEffectLease},
    journal::{
        JournalError, JournalHostContext,
        recording::{JournalInput, capture_ranges},
    },
};
use tokio_postgres::{GenericClient, Transaction};
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    backend_jobs,
    catalog::PostgresCatalog,
    recording_input,
    subject_lifecycle::{self, LegacySubjectUse, require_unfenced_subject_use},
    subject_session::{current_body, require_body_operation},
    unavailable, worker_ticket,
};
use crate::{
    Error, Result,
    backend_job::{
        BackendJobAttemptState, BackendJobRequest, BackendJobReservation, BackendJobState,
    },
    server::{
        backend_recording_job,
        subjektiv_journal::{domain, recording_request},
    },
    store::{BackendJobRecordingInput, BackendJobRecordingScope, WorkerSingletonLease},
    worker_source::VerifiedRuntimeRequestSource,
};

fn denied() -> Error {
    Error::WorkspacePermissionDenied(
        "Journal recording requires its exact Subject, Session and lifetime".into(),
    )
}

fn pos(p: RecordingPosition) -> (u64, u64) {
    (p.canonical_order, p.byte_offset)
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

async fn require_recording_policy(
    tx: &impl GenericClient,
    catalog: &PostgresCatalog,
    workspace: &str,
    subject: &str,
) -> Result<()> {
    require_body_operation(
        tx,
        catalog,
        workspace,
        subject,
        &ScopedPermission {
            operation: "journal.recording.request".into(),
            resource: PermissionResource::Subject {
                workspace_id: workspace.into(),
                subject_id: subject.into(),
            },
        },
    )
    .await
}

async fn signed_body(
    tx: &impl GenericClient,
    catalog: &PostgresCatalog,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
) -> Result<(WorkerSingletonLease, String)> {
    let (lease, subject) = current_body(tx, workspace, source).await?;
    require_unfenced_subject_use(
        tx,
        workspace,
        LegacySubjectUse {
            subject: Some(&subject),
            ..LegacySubjectUse::for_lease(&lease)
        },
    )
    .await?;
    worker_ticket::current_worker_origin(
        tx,
        workspace,
        &source.runtime_id,
        &lease.worker.worker_id,
        &source.authentication_binding_id,
        true,
    )
    .await?;
    if subject_lifecycle::subject_release_pending(tx, workspace, &lease.worker).await? {
        return Err(denied());
    }
    require_recording_policy(tx, catalog, workspace, &subject).await?;
    Ok((lease, subject))
}

async fn require_enabled(
    tx: &impl GenericClient,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<()> {
    let row = tx.query_opt(
        "SELECT r.profile,w.created_at FROM worker_registry r JOIN workspaces w USING(workspace_id)
          WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3
            AND r.retention_state='normal' AND w.state='active' FOR SHARE OF r,w",
        &[&workspace, &worker.runtime_id, &worker.worker_id],
    ).await.map_err(unavailable)?.ok_or_else(denied)?;
    let profile: Option<&str> = row.try_get(0).map_err(unavailable)?;
    let profile = profile.ok_or_else(denied)?;
    let created: &str = row.try_get(1).map_err(unavailable)?;
    let config = super::workspace_bootstrap::read_config(tx, workspace).await?;
    let profiles =
        crate::profile_settings::project_profiles_from_workspace_config(workspace, &config)?;
    let prompts = crate::prompt_settings::WorkspacePromptProjectionCache::default()
        .resolve(workspace, &config)?;
    let bundle =
        crate::profile_settings::build_virtual_profile_config_bundle_with_prompt_projection(
            &profiles,
            &config,
            workspace,
            created,
            profile,
            prompts.as_ref(),
        )?
        .ok_or_else(denied)?;
    let manifest =
        crate::profile_settings::resolve_profile_manifest_from_config_bundle(&bundle, profile)?;
    if !manifest.feature.subjektiv.enabled() {
        return Err(denied());
    }
    Ok(())
}

fn session_host(
    store: &SubjektivStore,
    attr: SubjectSessionAttribution,
) -> Result<JournalHostContext> {
    let host = JournalHostContext::validated_session(store, attr).map_err(domain)?;
    if store.journal_session_erased(&host).map_err(domain)? {
        return Err(denied());
    }
    Ok(host)
}

fn cursor(store: &SubjektivStore, host: &JournalHostContext) -> Result<RecordingPosition> {
    let Some(id) = store.journal_for_session(host).map_err(domain)? else {
        return Ok(RecordingPosition::default());
    };
    let journal = store.read_journal(host, &id).map_err(domain)?;
    Ok(RecordingPosition {
        canonical_order: journal.process_order,
        byte_offset: journal.process_byte,
    })
}

async fn accepted_end(
    tx: &Transaction<'_>,
    workspace: &str,
    scope: &BackendJobRecordingScope,
) -> Result<RecordingPosition> {
    let row = tx
        .query_opt(
            "SELECT scope_json FROM backend_job_recording_inputs WHERE workspace_id=$1
          AND scope_json::jsonb->>'subject_id'=$2 AND scope_json::jsonb->>'session_id'=$3
          AND scope_json::jsonb->>'binding_id'=$4
         ORDER BY (scope_json::jsonb#>>'{end,canonical_order}')::numeric DESC,
                  (scope_json::jsonb#>>'{end,byte_offset}')::numeric DESC LIMIT 1",
            &[
                &workspace,
                &scope.subject_id,
                &scope.session_id,
                &scope.binding_id,
            ],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = row else {
        return Ok(scope.start);
    };
    let raw: &str = row.try_get(0).map_err(unavailable)?;
    let saved: BackendJobRecordingScope = serde_json::from_str(raw)
        .map_err(|_| Error::Store("Invalid saved Journal recording scope".into()))?;
    if saved.worker != scope.worker || saved.database != scope.database {
        return Err(denied());
    }
    Ok(if pos(saved.end) > pos(scope.start) {
        saved.end
    } else {
        scope.start
    })
}

impl PostgresCatalog {
    pub(crate) fn job_host_storage_available(&self) -> bool {
        self.native_subjects.is_some()
    }
    pub(crate) async fn capture_journal_parents(
        self: &Arc<Self>,
        workspace: String,
        source: VerifiedRuntimeRequestSource,
        runtime_client: crate::hosts::RemoteWorkerRuntime,
    ) -> Result<Vec<String>> {
        use crate::hosts::WorkspaceWorkerRuntime as _;
        let (body, subject) = self
            .pool()
            .transact(async |tx| {
                let (body, subject) = signed_body(tx, self, &workspace, &source).await?;
                require_enabled(tx, &workspace, &body.worker).await?;
                Ok((body, subject))
            })
            .await?;
        let catalog = self.clone();
        let handle = tokio::runtime::Handle::current();
        let placement = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?;
        placement.executor()?.run(move || {
            let placement = catalog.native_subjects.as_ref().ok_or(Error::DbExecutorUnavailable)?;
            let store = placement.open(&workspace)?;
            let attrs = store.subject_session_attributions(&subject).map_err(crate::server::subjektiv_store_error)?;
            let mut parents = Vec::new();
            for attr in attrs.into_iter().filter(|a| a.runtime_id == body.worker.runtime_id && a.worker_id == body.worker.worker_id) {
                let host = session_host(&store, attr.clone())?;
                let start = cursor(&store, &host)?;
                let mut scope = BackendJobRecordingScope {
                    subject_id: subject.clone(), session_id: attr.session_id.clone(), worker: body.worker.clone(),
                    binding_id: host.writer_binding_id().ok_or_else(denied)?.into(),
                    database: placement.database(&workspace)?.identity().clone(), start, end: start,
                };
                let (start, source_ref) = handle.block_on(catalog.pool().transact(async |tx| {
                    let start = accepted_end(tx, &workspace, &scope).await?;
                    let archive = tx.query_opt("SELECT archive_id FROM worker_session_archives WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND session_id=$4",
                        &[&workspace,&attr.runtime_id,&attr.worker_id,&attr.session_id]).await.map_err(unavailable)?;
                    let source_ref = match archive {
                        Some(row) => runtime_api::SessionPublicSource::Archived { archive_id: row.try_get(0).map_err(unavailable)? },
                        None => runtime_api::SessionPublicSource::Retained {
                            worker_id: worker_runtime::identity::WorkerId::parse(&attr.worker_id).ok_or_else(denied)?,
                        },
                    };
                    Ok((start, source_ref))
                }))?;
                let (end, chunks) = backend_recording_job::capture_scope(start, None, |order, offset, budget| {
                    let capture = runtime_client.session_recording_capture(runtime_api::SessionRecordingCaptureRequest {
                        workspace_id: workspace.clone(), source: source_ref.clone(), expected_session_id: attr.session_id.clone(),
                        start: RecordingPosition { canonical_order: order, byte_offset: offset },
                        max_entries: subjektiv::journal::MAX_JOURNAL_RANGES, max_serialized_bytes: budget,
                    }).map_err(|_| Error::RepositoryConflict("Original Journal Session capture unavailable".into()))?;
                    crate::server::subjektiv_journal::validate_recording_capture(capture, &attr.session_id, order, offset, budget)
                })?;
                if chunks.is_empty() { continue; }
                scope.start = start;
                scope.end = end;
                let request = backend_recording_job::recording_host_request(&scope, &chunks)?;
                // No catalog or Feature lock crossed the read transport. At commit
                // recheck the body, policy, writer, cursor and complete preimage.
                placement.with_writer_fence(&workspace, |reader| {
                    let current = session_host(reader, attr.clone())?;
                    if current.writer_binding_id() != Some(&scope.binding_id) { return Err(denied()); }
                    let cursor = cursor(reader, &current)?;
                    handle.block_on(catalog.pool().transact(async |tx| {
                        if signed_body(tx, &catalog, &workspace, &source).await? != (body.clone(), subject.clone()) { return Err(denied()); }
                        require_enabled(tx, &workspace, &body.worker).await?;
                        let mut observed = scope.clone(); observed.start = cursor;
                        if accepted_end(tx, &workspace, &observed).await? != start {
                            return Err(Error::RepositoryConflict("Journal accepted cursor advanced during capture".into()));
                        }
                        backend_jobs::require_unfenced_job(tx, &workspace, &request.job_id).await?;
                        recording_input::reserve(tx, &workspace, &request, &scope, &chunks, &now()).await.map(|_| ())
                    }))
                })?;
                parents.push(request.job_id);
            }
            Ok(parents)
        }).await
    }

    /// Return one exact Reserved child. The common runner is the only owner
    /// permitted to claim it. In particular Dispatched/Dispatching and Finalizing
    /// do not authorize another prefix or another Submit.
    pub(crate) async fn advance_recording_parent(
        self: &Arc<Self>,
        workspace: String,
        parent: String,
    ) -> Result<Option<BackendJobReservation>> {
        let catalog = self.clone();
        let placement = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?;
        let handle = tokio::runtime::Handle::current();
        placement
            .executor()?
            .run(move || {
                let placement = catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?;
                let Some((input, child, count, chunks)) = handle.block_on(
                    catalog
                        .pool()
                        .transact(async |tx| inspect_parent(tx, &workspace, &parent).await),
                )?
                else {
                    return Ok(None);
                };
                if let Some(child) = child {
                    return Ok(Some(child));
                }
                if placement.database(&workspace)?.identity() != &input.scope.database {
                    return Err(denied());
                }
                let store = placement.open(&workspace)?;
                let attr = require_scope_attribution(&store, &input)?;
                let host = JournalHostContext::validated_recording_source(&store, attr.clone())
                    .map_err(domain)?;
                let start = cursor(&store, &host)?;
                if pos(start) < pos(input.scope.start) {
                    catalog.reconcile_blocked_parent(&handle, &input)?;
                    return Ok(None);
                }
                if pos(start) >= pos(input.scope.end) {
                    placement.with_writer_fence(&workspace, |reader| {
                        let attr = require_scope_attribution(reader, &input)?;
                        let host = JournalHostContext::validated_recording_source(reader, attr)
                            .map_err(domain)?;
                        if pos(cursor(reader, &host)?) < pos(input.scope.end) {
                            return Err(denied());
                        }
                        handle.block_on(
                            catalog
                                .pool()
                                .transact(async |tx| finish_parent(tx, &workspace, &input).await),
                        )
                    })?;
                    return Ok(None);
                }
                let source_chunk = saved_prefix(&chunks, start.canonical_order, start.byte_offset)?;
                let ranges = capture_ranges(&source_chunk).map_err(domain)?;
                let authority = Arc::new(SourceAuthority {
                    catalog: catalog.clone(),
                    handle: handle.clone(),
                    input: input.clone(),
                });
                let journal = store
                    .clone()
                    .with_subject_effect_authority(authority)
                    .accept_journal_sources(&host, "Session activity", &ranges)
                    .map_err(domain)?;
                placement.with_writer_fence(&workspace, |reader| {
                    let attr = require_scope_attribution(reader, &input)?;
                    let host = JournalHostContext::validated_recording_source(reader, attr.clone())
                        .map_err(domain)?;
                    let journal_input =
                        JournalInput::build(reader, &host, &journal, |order, offset, _| {
                            saved_prefix(&chunks, order, offset)
                                .map_err(|error| JournalError::Conflict(error.to_string()))
                        })
                        .map_err(domain)?;
                    let mut request = recording_request(reader, attr, &journal, journal_input)?;
                    request.job_id = format!("{}:prefix:{}", input.job_id, count + 1);
                    handle.block_on(catalog.pool().transact(async |tx| {
                        require_recording_policy(tx, &catalog, &workspace, &input.scope.subject_id)
                            .await?;
                        recording_input::reserve_child(
                            tx,
                            &workspace,
                            &parent,
                            input.current_child_job_id.as_deref(),
                            &request,
                            &now(),
                        )
                        .await
                        .map(Some)
                    }))
                })
            })
            .await
    }

    fn reconcile_blocked_parent(
        &self,
        handle: &tokio::runtime::Handle,
        input: &BackendJobRecordingInput,
    ) -> Result<()> {
        if input.current_child_job_id.is_some() {
            return Ok(());
        }
        self.native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?
            .with_writer_fence(&input.workspace_id, |reader| {
                let database = reader
                    .database_identity()
                    .map_err(crate::server::subjektiv_store_error)?;
                if database != subjektiv::DatabaseIdentity::from(&input.scope.database) {
                    return Err(denied());
                }
                let attr = require_scope_attribution(reader, input)?;
                let host =
                    JournalHostContext::validated_recording_source(reader, attr).map_err(domain)?;
                let start = cursor(reader, &host)?;
                if pos(start) >= pos(input.scope.start) {
                    return Ok(());
                }
                handle.block_on(self.pool().transact(async |tx| {
                    recording_input::fail_blocked_parent(tx, input, start, &now()).await
                }))
            })
    }

    /// The periodic pass can settle an already accepted, childless dependent;
    /// unlike continuation it cannot select sources, reserve or return a child.
    pub(crate) async fn reconcile_blocked_journal_parents(
        self: &Arc<Self>,
        workspace: &str,
    ) -> Result<()> {
        let Some(placement) = &self.native_subjects else {
            return Ok(());
        };
        let mut after: Option<String> = None;
        loop {
            let parents = self
                .pool()
                .transact(async |tx| {
                    recording_input::blocked_parent_candidates(tx, workspace, after.as_deref())
                        .await
                })
                .await?;
            for parent in &parents {
                let result = async {
                    let Some(input) = self
                        .pool()
                        .transact(async |tx| recording_input::read(tx, workspace, parent).await)
                        .await?
                    else {
                        return Ok(());
                    };
                    let catalog = self.clone();
                    let handle = tokio::runtime::Handle::current();
                    placement
                        .executor()?
                        .run(move || catalog.reconcile_blocked_parent(&handle, &input))
                        .await
                }
                .await;
                if let Err(error) = result {
                    tracing::debug!(workspace, parent, %error, "Journal dependency remains held");
                }
            }
            if parents.len() < 100 {
                return Ok(());
            }
            after = parents.into_iter().last();
        }
    }

    /// Unlike startup/recording continuation, the periodic queue never selects
    /// a new prefix. These IDs are hints; the parent link and attempt are
    /// checked again under the canonical locks before use.
    pub(crate) async fn next_unsent_journal_children(
        &self,
        workspace: &str,
        after: Option<&str>,
    ) -> Result<Vec<(String, String, String)>> {
        self.pool().transact(async |tx| {
            tx.query(
                "SELECT p.job_id,c.job_id,a.attempt_id FROM backend_job_recording_inputs i
                  JOIN backend_jobs p USING (workspace_id,job_id)
                  JOIN backend_jobs c ON (c.workspace_id,c.job_id)=(i.workspace_id,i.current_child_job_id)
                  JOIN backend_job_attempts a ON (a.workspace_id,a.job_id,a.attempt)=(c.workspace_id,c.job_id,c.current_attempt)
                 WHERE i.workspace_id=$1 AND p.state='pending' AND c.state='pending'
                   AND c.input_disposition='available' AND a.attempt=1 AND a.state='reserved'
                   AND a.runtime_id IS NULL AND a.worker_id IS NULL AND a.runtime_run_id IS NULL
                   AND a.dispatched_at IS NULL AND a.allocation_precluded_at IS NULL
                   AND NOT yoi_catalog.is_legacy_subject_job(p.workspace_id,p.job_id,p.request_json)
                   AND NOT yoi_catalog.is_legacy_subject_job(c.workspace_id,c.job_id,c.request_json)
                   AND ($2::text IS NULL OR p.job_id COLLATE \"C\">$2)
                 ORDER BY p.job_id COLLATE \"C\" LIMIT 100",
                &[&workspace,&after],
            ).await.map_err(unavailable)?.iter().map(|row| Ok((
                row.try_get(0).map_err(unavailable)?,
                row.try_get(1).map_err(unavailable)?,
                row.try_get(2).map_err(unavailable)?,
            ))).collect()
        }).await
    }

    pub(crate) async fn read_unsent_journal_child(
        &self,
        workspace: &str,
        parent: &str,
        child: &str,
        attempt_id: &str,
    ) -> Result<Option<BackendJobReservation>> {
        self.pool()
            .transact(async |tx| {
                let Some(job) = backend_jobs::read_job_inner(tx, workspace, parent, true).await?
                else {
                    return Ok(None);
                };
                if job.state != BackendJobState::Pending || job.current_attempt != 0 {
                    return Ok(None);
                }
                let input = recording_input::read(tx, workspace, parent)
                    .await?
                    .ok_or_else(denied)?;
                if input.current_child_job_id.as_deref() != Some(child) {
                    return Ok(None);
                }
                inspect_reserved_child(tx, workspace, parent, child, attempt_id).await
            })
            .await
    }

    pub(crate) async fn pending_journal_parents(
        &self,
        workspace: &str,
        after: Option<&str>,
    ) -> Result<Vec<String>> {
        self.pool().transact(async |tx| {
            tx.query("SELECT i.job_id FROM backend_job_recording_inputs i JOIN backend_jobs j USING(workspace_id,job_id)
                WHERE i.workspace_id=$1 AND j.state='pending'
                  AND NOT is_legacy_backend_job(j.workspace_id,j.job_id)
                  AND NOT yoi_catalog.is_legacy_subject_job(j.workspace_id,j.job_id,j.request_json)
                  AND NOT EXISTS (
                      SELECT 1 FROM backend_jobs child
                      WHERE child.workspace_id=i.workspace_id AND child.job_id=i.current_child_job_id
                        AND yoi_catalog.is_legacy_subject_job(child.workspace_id,child.job_id,child.request_json)
                  )
                  AND ($2::text IS NULL OR i.job_id COLLATE \"C\">$2)
                ORDER BY i.job_id COLLATE \"C\" LIMIT 100", &[&workspace,&after]).await.map_err(unavailable)?
                .iter().map(|r| r.try_get(0).map_err(unavailable)).collect()
        }).await
    }
}

fn require_scope_attribution(
    store: &SubjektivStore,
    input: &BackendJobRecordingInput,
) -> Result<SubjectSessionAttribution> {
    let scope = &input.scope;
    let attr = store
        .session_attribution(&scope.session_id)
        .map_err(crate::server::subjektiv_store_error)?
        .filter(|attr| {
            attr.subject_id == scope.subject_id
                && attr.runtime_id == scope.worker.runtime_id
                && attr.worker_id == scope.worker.worker_id
        })
        .ok_or_else(denied)?;
    let host = session_host(store, attr.clone())?;
    if host.writer_binding_id() != Some(&scope.binding_id) {
        return Err(denied());
    }
    Ok(attr)
}

fn saved_prefix(chunks: &[SessionCapture], order: u64, offset: u64) -> Result<SessionCapture> {
    for chunk in chunks {
        if let Some(slice) = backend_recording_job::slice_recording_chunk(chunk, order, offset)? {
            return Ok(slice);
        }
    }
    Err(Error::RepositoryConflict(
        "Original Journal input does not cover cursor".into(),
    ))
}

async fn inspect_parent(
    tx: &Transaction<'_>,
    workspace: &str,
    parent: &str,
) -> Result<
    Option<(
        BackendJobRecordingInput,
        Option<BackendJobReservation>,
        i64,
        Vec<SessionCapture>,
    )>,
> {
    let Some(job) = backend_jobs::read_job_inner(tx, workspace, parent, true).await? else {
        return Ok(None);
    };
    if job.state != BackendJobState::Pending {
        return Ok(None);
    }
    let input = recording_input::read(tx, workspace, parent)
        .await?
        .ok_or_else(denied)?;
    if let Some(id) = &input.current_child_job_id {
        if backend_jobs::is_subject_job_fenced(tx, workspace, id).await? {
            return Ok(None);
        }
        let (job, attempt) = backend_jobs::read_current_job_attempt(tx, workspace, id)
            .await?
            .ok_or_else(denied)?;
        if job.state == BackendJobState::Pending
            && attempt.state == BackendJobAttemptState::Reserved
        {
            let child =
                inspect_reserved_child(tx, workspace, parent, id, &attempt.attempt_id).await?;
            return Ok(child.map(|child| (input, Some(child), 0, vec![])));
        }
        // A child must have a closed generation and domain receiver receipt
        // before another bounded prefix is selected. No stop claim is made here.
        if job.state != BackendJobState::Completed || !receiver_finished(tx, workspace, id).await? {
            return Ok(None);
        }
    }
    let count: i64 = tx.query_one("SELECT count(*) FROM backend_job_recording_children WHERE workspace_id=$1 AND host_job_id=$2",
        &[&workspace,&parent]).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
    let chunks = recording_input::read_chunks(tx, workspace, &input).await?;
    Ok(Some((input, None, count, chunks)))
}

/// The caller holds the finite parent's Job lock and has checked its current
/// link. Take the child Job lock next, as allocation and binding do.
async fn inspect_reserved_child(
    tx: &Transaction<'_>,
    workspace: &str,
    parent: &str,
    child: &str,
    expected_attempt_id: &str,
) -> Result<Option<BackendJobReservation>> {
    if backend_jobs::read_job_inner(tx, workspace, child, true)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let Some((job, attempt)) = backend_jobs::read_current_job_attempt(tx, workspace, child).await?
    else {
        return Ok(None);
    };
    if attempt.attempt_id != expected_attempt_id
        || job.state != BackendJobState::Pending
        || job.request.grants.subjektiv_journal.is_none()
        || job.request.grants.subjektiv_consolidation.is_some()
        || !backend_jobs::journal_attempt_unclaimed(tx, workspace, &attempt).await?
    {
        return Ok(None);
    }
    let at = now();
    if backend_jobs::reserved_deadline_elapsed(&attempt, &at)? {
        if backend_jobs::expire_unsent_job(
            tx,
            workspace,
            &job,
            &attempt,
            &at,
            backend_jobs::JobDomain::Journal,
        )
        .await?
        {
            // End the finite parent in the same transaction as the proof. Keep
            // the link and captured interval intact; expiry is not application
            // and does not authorize a successor prefix, Submit, or Stop.
            let changed = tx.execute(
                "UPDATE backend_jobs SET state='failed',failure_category='deadline_exceeded',
                    failure_detail='Journal recording expired before child dispatch',completed_at=$4,updated_at=$4
                  WHERE workspace_id=$1 AND job_id=$2 AND state='pending' AND current_attempt=0
                    AND EXISTS (SELECT 1 FROM backend_job_recording_inputs i
                            WHERE i.workspace_id=$1 AND i.job_id=$2 AND i.current_child_job_id=$3)",
                &[&workspace, &parent, &child, &at],
            ).await.map_err(unavailable)?;
            if changed != 1 {
                return Err(Error::Store(
                    "Journal parent expiry compare-and-set failed".into(),
                ));
            }
        }
        return Ok(None);
    }
    job.load_executable_request()?;
    Ok(Some(BackendJobReservation {
        job,
        attempt,
        replayed: true,
        resource_reused: false,
    }))
}

async fn receiver_finished(tx: &Transaction<'_>, workspace: &str, child: &str) -> Result<bool> {
    if backend_jobs::is_subject_job_fenced(tx, workspace, child).await? {
        return Ok(false);
    }
    let history = backend_jobs::list_backend_job_attempts(tx, workspace, child).await?;
    if history.is_empty() {
        return Ok(false);
    }
    for attempt in &history {
        if !super::backend_job_settlement::execution_finished(tx, workspace, &history, attempt).await? ||
            tx.query_opt("SELECT 1 FROM backend_job_result_handling WHERE workspace_id=$1 AND job_id=$2 AND attempt_id=$3 AND state='completed'",
                &[&workspace,&child,&attempt.attempt_id]).await.map_err(unavailable)?.is_none()
        { return Ok(false); }
    }
    Ok(true)
}

async fn finish_parent(
    tx: &Transaction<'_>,
    workspace: &str,
    expected: &BackendJobRecordingInput,
) -> Result<()> {
    let job = backend_jobs::read_job_inner(tx, workspace, &expected.job_id, true)
        .await?
        .ok_or_else(denied)?;
    if job.state != BackendJobState::Pending {
        return Ok(());
    }
    if recording_input::read(tx, workspace, &expected.job_id)
        .await?
        .as_ref()
        != Some(expected)
    {
        return Err(denied());
    }
    let Some(child) = &expected.current_child_job_id else {
        return Ok(());
    };
    if !receiver_finished(tx, workspace, child).await? {
        return Ok(());
    }
    let result = serde_json::json!({"application":"applied"});
    let (digest, value) =
        crate::backend_job::result_digest(&result, job.request.limits.max_result_bytes)?;
    tx.execute("UPDATE backend_jobs SET state='completed',result_json=$3,result_digest=$4,completed_at=$5,updated_at=$5
        WHERE workspace_id=$1 AND job_id=$2 AND state='pending'", &[&workspace,&expected.job_id,&value,&digest,&now()])
        .await.map_err(unavailable)?;
    Ok(())
}

struct SourceAuthority {
    catalog: Arc<PostgresCatalog>,
    handle: tokio::runtime::Handle,
    input: BackendJobRecordingInput,
}

impl SubjectEffectAuthority for SourceAuthority {
    fn enter<'a>(
        &'a self,
        _: &SubjectEffectAdmission<'_>,
    ) -> subjektiv::Result<Box<dyn 'a + SubjectEffectLease>> {
        let input = &self.input;
        let workspace = &input.workspace_id;
        let lease = self
            .handle
            .block_on(self.catalog.pool().retain_admission(async |tx| {
                let job = backend_jobs::read_job_inner(tx, workspace, &input.job_id, true)
                    .await?
                    .ok_or_else(denied)?;
                if job.state != BackendJobState::Pending
                    || recording_input::read(tx, workspace, &input.job_id)
                        .await?
                        .as_ref()
                        != Some(input)
                {
                    return Err(denied());
                }
                require_recording_policy(tx, &self.catalog, workspace, &input.scope.subject_id)
                    .await
            }))
            .map_err(|error| match error {
                Error::WorkspacePermissionDenied(_) => {
                    subjektiv::SubjektivError::AuthorizationDenied(error.to_string())
                }
                _ => feature_storage::FeatureStorageError::operation(
                    "Journal recording authority unavailable",
                )
                .into(),
            })?;
        Ok(Box::new(lease))
    }
}

/// Validates association with the retained finite input before a Journal child
/// is allowed to allocate or bind. A scope derived from a Worker name is useless.
pub(super) async fn require_linked_child(
    tx: &Transaction<'_>,
    catalog: &PostgresCatalog,
    workspace: &str,
    request: &BackendJobRequest,
) -> Result<BackendJobRecordingInput> {
    backend_jobs::require_unfenced_job(tx, workspace, &request.job_id).await?;
    let grant = request
        .grants
        .subjektiv_journal
        .as_ref()
        .ok_or_else(denied)?;
    let parent: String = tx.query_opt("SELECT host_job_id FROM backend_job_recording_children WHERE workspace_id=$1 AND child_job_id=$2",
        &[&workspace,&request.job_id]).await.map_err(unavailable)?.ok_or_else(denied)?.try_get(0).map_err(unavailable)?;
    let job = backend_jobs::read_job_inner(tx, workspace, &parent, true)
        .await?
        .ok_or_else(denied)?;
    let input = recording_input::read(tx, workspace, &parent)
        .await?
        .ok_or_else(denied)?;
    let scope = &input.scope;
    let frozen = JournalInput::decode(&request.input).map_err(domain)?;
    if frozen.subject_id != grant.subject_id
        || frozen.journal_id != grant.journal_id
        || frozen.capture.session_id() != grant.session_id
        || frozen.selected_ranges != grant.selected_ranges
        || frozen.selected_ranges.iter().any(|range| {
            (range.source.order, range.bytes.start) < pos(scope.start)
                || (range.source.order, range.bytes.end) > pos(scope.end)
        })
        || job.state != BackendJobState::Pending
        || input.current_child_job_id.as_deref() != Some(&request.job_id)
        || scope.subject_id != grant.subject_id
        || scope.session_id != grant.session_id
        || scope.binding_id != grant.binding_id
        || request.source_worker.as_ref() != Some(&scope.worker)
    {
        return Err(denied());
    }
    require_recording_policy(tx, catalog, workspace, &scope.subject_id).await?;
    Ok(input)
}
