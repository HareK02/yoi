//! Native catalog persistence for a finite recording snapshot. The caller owns
//! authorization, the physical Feature fence, and commit/rollback of the transaction.

use session_store::capture::{CaptureBody, RecordingPosition, SessionCapture};
use tokio_postgres::{GenericClient, Row, Transaction};

use super::{backend_job_settlement::execution_finished, backend_jobs, unavailable};
use crate::{
    Error, Result,
    backend_job::{
        BackendJobAttemptState, BackendJobRecord, BackendJobRequest, BackendJobReservation,
        BackendJobState, JobResultApplicationDisposition,
    },
    store::backend_job_recording_input::{
        BackendJobRecordingInput, BackendJobRecordingReservation, BackendJobRecordingScope,
        MAX_RECORDING_CHUNK_BYTES, MAX_RECORDING_CHUNK_PAGE, MAX_RECORDING_CHUNKS,
        MAX_RECORDING_INPUT_BYTES, digest, prepare, scope_digest_input,
    },
};
use subjektiv::journal::recording::JournalInput;

fn invalid(message: &str) -> Error {
    Error::InvalidInput(message.into())
}

fn conflict(message: &str) -> Error {
    Error::RepositoryConflict(message.into())
}

fn corrupt(message: &str) -> Error {
    Error::Store(message.into())
}

fn native_scope(workspace: &str, scope: &BackendJobRecordingScope) -> bool {
    // Only the caller holding the Feature fence can prove the *physical*
    // identity. Here we reject cross-Workspace or non-Journal coordinates.
    scope.database.scope == workspace && scope.database.feature == subjektiv::SUBJEKTIV_FEATURE_ID
}

fn require_host(job: &BackendJobRecord) -> Result<()> {
    // The catalog FK prohibits attaching any Worker attempt to attempt zero.
    if job.current_attempt != 0
        || !job.request.grants.is_empty()
        || job.request.source_worker.is_some()
        || job.request.notification_target.is_some()
        || job.request.resource_key().is_some()
    {
        return Err(conflict("Job is not a Host recording Job"));
    }
    Ok(())
}

/// Atomically save the common Job and immutable recording body, without a
/// Worker attempt. A replay observes existing state but never rewrites it.
pub(super) async fn reserve(
    tx: &Transaction<'_>,
    workspace: &str,
    request: &BackendJobRequest,
    scope: &BackendJobRecordingScope,
    chunks: &[SessionCapture],
    now: &str,
) -> Result<BackendJobRecordingReservation> {
    let fingerprint = request.fingerprint()?;
    if !request.grants.is_empty()
        || request.source_worker.is_some()
        || request.notification_target.is_some()
        || request.resource_key().is_some()
    {
        return Err(invalid(
            "Host recording request cannot carry Worker references, grants or a Worker resource key",
        ));
    }
    if !native_scope(workspace, scope) {
        return Err(invalid(
            "Recording scope is not in the native Workspace Feature database",
        ));
    }
    let prepared = prepare(scope, chunks)?;
    if request.input != scope_digest_input(&prepared.digest) {
        return Err(invalid(
            "Host recording request does not bind the complete scope digest",
        ));
    }
    let request_json = serde_json::to_string(request)
        .map_err(|_| invalid("Could not serialize Host recording request"))?;
    let id = request.job_id.as_str();
    let input_digest = request.input_digest()?;
    // The common reservation helper takes this same Job-ID lock before
    // inspecting intent and Worker attempts. Preserve the shared namespace.
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(\
            jsonb_build_array('yoi-backend-job-id'::text,$1::text,$2::text)::text,0))",
        &[&workspace, &id],
    )
    .await
    .map_err(unavailable)?;
    if let Some(job) = backend_jobs::read_job(tx, workspace, id).await? {
        require_host(&job)?;
        let input = read(tx, workspace, id)
            .await?
            .ok_or_else(|| corrupt("Host recording Job input is missing"))?;
        if job.intent_fingerprint != fingerprint
            || input.scope != *scope
            || input.scope_digest != prepared.digest
            || input.chunk_count != chunks.len()
            || input.total_bytes != prepared.total_bytes
        {
            return Err(conflict(
                "Recording Job id reused with different immutable intent",
            ));
        }
        return Ok(BackendJobRecordingReservation {
            job,
            input,
            replayed: true,
        });
    }
    // Enforce the encoded row limit before starting writes as well as in DDL.
    if prepared
        .chunks
        .iter()
        .any(|value| value.len() > MAX_RECORDING_CHUNK_BYTES)
    {
        return Err(invalid("Encoded recording chunk exceeds finite limit"));
    }
    tx.execute(
        "INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,request_json,\
           intent_fingerprint,state,current_attempt,created_at,updated_at) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,'pending',0,$8,$8)",
        &[
            &workspace,
            &id,
            &request.purpose,
            &input_digest,
            &request.input_ref,
            &request_json,
            &fingerprint,
            &now,
        ],
    )
    .await
    .map_err(unavailable)?;
    tx.execute(
        "INSERT INTO backend_job_recording_inputs \
         (workspace_id,job_id,scope_json,scope_digest,chunk_count,total_bytes) \
         VALUES ($1,$2,$3,$4,$5,$6)",
        &[
            &workspace,
            &id,
            &prepared.scope_json,
            &prepared.digest,
            &(chunks.len() as i32),
            &(prepared.total_bytes as i32),
        ],
    )
    .await
    .map_err(unavailable)?;
    // Send bounded batches rather than one parameter array containing the entire snapshot.
    for (page, values) in prepared.chunks.chunks(MAX_RECORDING_CHUNK_PAGE).enumerate() {
        let first = (page * MAX_RECORDING_CHUNK_PAGE) as i32;
        let hashes: Vec<_> = values
            .iter()
            .map(|value| digest(value.as_bytes()))
            .collect();
        tx.execute(
            "INSERT INTO backend_job_recording_chunks \
             (workspace_id,job_id,chunk_index,capture_json,capture_digest) \
             SELECT $1,$2,$3 + (n-1)::integer,value,digest \
             FROM unnest($4::text[],$5::text[]) WITH ORDINALITY AS t(value,digest,n)",
            &[&workspace, &id, &first, &values, &hashes],
        )
        .await
        .map_err(unavailable)?;
    }
    let job = backend_jobs::read_job(tx, workspace, id)
        .await?
        .ok_or_else(|| corrupt("Reserved Host recording Job is missing"))?;
    Ok(BackendJobRecordingReservation {
        job,
        input: BackendJobRecordingInput {
            workspace_id: workspace.into(),
            job_id: id.into(),
            scope: scope.clone(),
            scope_digest: prepared.digest,
            chunk_count: chunks.len(),
            total_bytes: prepared.total_bytes,
            current_child_job_id: None,
        },
        replayed: false,
    })
}

const INPUT_COLUMNS: &str = "scope_json,scope_digest,chunk_count,total_bytes,current_child_job_id";

fn decode_input(row: Row, workspace: &str, id: &str) -> Result<BackendJobRecordingInput> {
    let scope_json: &str = row.try_get(0).map_err(unavailable)?;
    let scope: BackendJobRecordingScope =
        serde_json::from_str(scope_json).map_err(|_| corrupt("Invalid saved recording scope"))?;
    if serde_json::to_string(&scope).as_deref().ok() != Some(scope_json) {
        return Err(corrupt("Saved recording scope encoding is not canonical"));
    }
    if !native_scope(workspace, &scope) {
        return Err(corrupt(
            "Saved recording scope is not native to the Workspace",
        ));
    }
    let count: i32 = row.try_get(2).map_err(unavailable)?;
    let bytes: i32 = row.try_get(3).map_err(unavailable)?;
    if !(0..=MAX_RECORDING_CHUNKS as i32).contains(&count)
        || !(0..=MAX_RECORDING_INPUT_BYTES as i32).contains(&bytes)
    {
        return Err(corrupt("Saved recording input exceeds finite limits"));
    }
    Ok(BackendJobRecordingInput {
        workspace_id: workspace.into(),
        job_id: id.into(),
        scope,
        scope_digest: row.try_get(1).map_err(unavailable)?,
        chunk_count: count as usize,
        total_bytes: bytes as usize,
        current_child_job_id: row.try_get(4).map_err(unavailable)?,
    })
}

/// Observe retained metadata; this does not grant authority to deliver the body.
pub(super) async fn read(
    tx: &impl GenericClient,
    workspace: &str,
    id: &str,
) -> Result<Option<BackendJobRecordingInput>> {
    if id.contains('\0') {
        return Ok(None);
    }
    tx.query_opt(
        &format!(
            "SELECT {INPUT_COLUMNS} FROM backend_job_recording_inputs \
                  WHERE workspace_id=$1 AND job_id=$2"
        ),
        &[&workspace, &id],
    )
    .await
    .map_err(unavailable)?
    .map(|row| decode_input(row, workspace, id))
    .transpose()
}

/// Periodic discovery is only a hint. Do not open the native store for
/// childless inputs that have no earlier failed owner in their exact lifetime.
pub(super) async fn blocked_parent_candidates(
    tx: &Transaction<'_>,
    workspace: &str,
    after: Option<&str>,
) -> Result<Vec<String>> {
    tx.query(
        "SELECT i.job_id FROM backend_job_recording_inputs i
         JOIN backend_jobs j USING (workspace_id,job_id)
         WHERE i.workspace_id=$1 AND j.state='pending' AND i.current_child_job_id IS NULL
           AND NOT is_legacy_backend_job(j.workspace_id,j.job_id)
           AND ($2::text IS NULL OR i.job_id COLLATE \"C\">$2)
           AND EXISTS (
             SELECT 1 FROM backend_job_recording_inputs p
             JOIN backend_jobs prior USING (workspace_id,job_id)
             WHERE p.workspace_id=i.workspace_id AND prior.state='failed'
               AND (p.scope_json::jsonb - 'start' - 'end')=(i.scope_json::jsonb - 'start' - 'end')
               AND ROW((p.scope_json::jsonb#>>'{start,canonical_order}')::numeric,
                       (p.scope_json::jsonb#>>'{start,byte_offset}')::numeric)
                 < ROW((i.scope_json::jsonb#>>'{start,canonical_order}')::numeric,
                       (i.scope_json::jsonb#>>'{start,byte_offset}')::numeric))
         ORDER BY i.job_id COLLATE \"C\" LIMIT 100",
        &[&workspace, &after],
    )
    .await
    .map_err(unavailable)?
    .iter()
    .map(|row| row.try_get(0).map_err(unavailable))
    .collect()
}

fn position(value: RecordingPosition) -> (u64, u64) {
    (value.canonical_order, value.byte_offset)
}

fn require_frozen_host(job: &BackendJobRecord, input: &BackendJobRecordingInput) -> Result<()> {
    require_host(job)?;
    if job.load_executable_request()?.input != scope_digest_input(&input.scope_digest) {
        return Err(corrupt(
            "Host Job no longer binds the saved recording input",
        ));
    }
    Ok(())
}

/// Reconcile metadata only. The caller holds the native writer fence across
/// the cursor read and this commit, so neither applying nor accepting a new
/// prefix can invalidate the prefix observation. Take the dependent parent,
/// then covering earlier parents, then their children; none of these locks
/// is held while entering the native fence or calling Runtime.
pub(super) async fn fail_blocked_parent(
    tx: &Transaction<'_>,
    expected: &BackendJobRecordingInput,
    cursor: RecordingPosition,
    now: &str,
) -> Result<()> {
    let workspace = expected.workspace_id.as_str();
    let id = expected.job_id.as_str();
    if expected.current_child_job_id.is_some() || position(cursor) >= position(expected.scope.start)
    {
        return Ok(());
    }
    let Some(job) = backend_jobs::read_job_inner(tx, workspace, id, true).await? else {
        return Ok(());
    };
    if job.state != BackendJobState::Pending
        || read(tx, workspace, id).await?.as_ref() != Some(expected)
    {
        return Ok(());
    }
    require_frozen_host(&job, expected)?;

    // Resolve at the native cursor, not at the latest accepted end or the
    // immediately preceding Job id. Several later accepts can share one gap.
    // Do not filter by state: live/ambiguous coverage must veto a failure.
    let scope = serde_json::to_string(&expected.scope)
        .map_err(|_| corrupt("Could not encode saved recording scope"))?;
    let order = cursor.canonical_order.to_string();
    let byte = cursor.byte_offset.to_string();
    let candidates = tx.query(
        "SELECT i.job_id FROM backend_job_recording_inputs i
         JOIN backend_jobs j USING (workspace_id,job_id)
         WHERE i.workspace_id=$1
           AND (i.scope_json::jsonb - 'start' - 'end')=($2::text::jsonb - 'start' - 'end')
           AND ROW((i.scope_json::jsonb#>>'{start,canonical_order}')::numeric,
                   (i.scope_json::jsonb#>>'{start,byte_offset}')::numeric) <= ROW($3::text::numeric,$4::text::numeric)
           AND ROW($3::text::numeric,$4::text::numeric) < ROW((i.scope_json::jsonb#>>'{end,canonical_order}')::numeric,
                                                             (i.scope_json::jsonb#>>'{end,byte_offset}')::numeric)
         ORDER BY i.job_id COLLATE \"C\" LIMIT 2 FOR UPDATE OF j",
        &[&workspace, &scope, &order, &byte],
    ).await.map_err(unavailable)?;
    // PG accepts non-overlapping intervals under the writer fence. Missing or
    // ambiguous coverage is not a terminal outcome for any particular owner.
    let [row] = candidates.as_slice() else {
        return Ok(());
    };
    let prefix_id: &str = row.try_get(0).map_err(unavailable)?;
    let Some(prefix_job) = backend_jobs::read_job(tx, workspace, prefix_id).await? else {
        return Ok(());
    };
    if prefix_job.state != BackendJobState::Failed || prefix_job.completed_at.is_none() {
        return Ok(());
    }
    let prefix = read(tx, workspace, prefix_id)
        .await?
        .ok_or_else(|| corrupt("Covering recording input is missing"))?;
    require_frozen_host(&prefix_job, &prefix)?;
    if position(prefix.scope.end) > position(expected.scope.start)
        || !prefix_children_settled(tx, workspace, &prefix).await?
    {
        return Ok(());
    }

    let detail = format!(
        "Earlier recording Job {prefix_id} failed before this input's start; retained inputs and checkpoints require recovery"
    );
    tx.execute(
        "UPDATE backend_jobs SET state='failed',failure_category='recording_prefix_failed',
                failure_detail=$3,completed_at=$4,updated_at=$4
         WHERE workspace_id=$1 AND job_id=$2 AND state='pending' AND current_attempt=0
           AND EXISTS (SELECT 1 FROM backend_job_recording_inputs
                       WHERE workspace_id=$1 AND job_id=$2 AND current_child_job_id IS NULL)
           AND NOT EXISTS (SELECT 1 FROM backend_job_recording_children
                           WHERE workspace_id=$1 AND host_job_id=$2)",
        &[&workspace, &id, &detail, &now],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

async fn prefix_children_settled(
    tx: &Transaction<'_>,
    workspace: &str,
    prefix: &BackendJobRecordingInput,
) -> Result<bool> {
    let rows = tx
        .query(
            "SELECT c.child_job_id FROM backend_job_recording_children c JOIN backend_jobs j
           ON (j.workspace_id,j.job_id)=(c.workspace_id,c.child_job_id)
         WHERE c.workspace_id=$1 AND c.host_job_id=$2
         ORDER BY c.child_job_id COLLATE \"C\" FOR UPDATE OF j",
            &[&workspace, &prefix.job_id],
        )
        .await
        .map_err(unavailable)?;
    if rows.is_empty() != prefix.current_child_job_id.is_none() {
        return Ok(false);
    }
    for row in rows {
        let id: &str = row.try_get(0).map_err(unavailable)?;
        let Some((job, current)) =
            backend_jobs::read_current_job_attempt(tx, workspace, id).await?
        else {
            return Ok(false);
        };
        let Some(grant) = &job.request.grants.subjektiv_journal else {
            return Ok(false);
        };
        // Preserve the legacy partial-prefix recovery window; observing it
        // does not grant PostgreSQL authority to reserve a retry.
        let may_resume = job.state == BackendJobState::Failed
            && matches!(
                job.failure_category.as_deref(),
                Some("journal_attempt_fenced" | "journal_execution_terminated")
            )
            && job.input_disposition == crate::backend_job::JobInputDisposition::Available
            && job.current_attempt < job.request.limits.max_attempts;
        let scope = &prefix.scope;
        if grant.subject_id != scope.subject_id
            || grant.session_id != scope.session_id
            || grant.binding_id != scope.binding_id
            || job.request.source_worker.as_ref() != Some(&scope.worker)
            || grant.selected_ranges.iter().any(|range| {
                (range.source.order, range.bytes.start) < position(scope.start)
                    || (range.source.order, range.bytes.end) > position(scope.end)
            })
            || !matches!(
                (job.state, current.state),
                (BackendJobState::Failed, BackendJobAttemptState::Failed)
                    | (
                        BackendJobState::Completed,
                        BackendJobAttemptState::Completed
                    )
            )
            || may_resume
        {
            return Ok(false);
        }
        let attempts = backend_jobs::list_backend_job_attempts(tx, workspace, id).await?;
        if attempts.len() != usize::from(job.current_attempt) {
            return Ok(false);
        }
        for attempt in &attempts {
            if attempt.input_digest != job.input_digest
                || !execution_finished(tx, workspace, &attempts, attempt).await?
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Return the whole finite snapshot only if the exact persisted body verifies.
/// The mutable child pointer is not part of the input identity.
pub(super) async fn read_chunks(
    tx: &Transaction<'_>,
    workspace: &str,
    input: &BackendJobRecordingInput,
) -> Result<Vec<SessionCapture>> {
    if input.workspace_id != workspace {
        return Err(invalid("Recording input belongs to a different Workspace"));
    }
    let id = input.job_id.as_str();
    let saved = read(tx, workspace, id)
        .await?
        .ok_or_else(|| conflict("Host recording input is missing"))?;
    if input.scope != saved.scope
        || input.scope_digest != saved.scope_digest
        || input.chunk_count != saved.chunk_count
        || input.total_bytes != saved.total_bytes
    {
        return Err(conflict(
            "Recording input no longer matches the saved snapshot",
        ));
    }
    let host = backend_jobs::read_job(tx, workspace, id)
        .await?
        .ok_or_else(|| corrupt("Host recording Job is missing"))?;
    require_frozen_host(&host, input)?;

    let mut captures = Vec::with_capacity(input.chunk_count);
    let mut chunk_digests = Vec::with_capacity(input.chunk_count);
    let mut total_bytes = 0;
    // Read one extra row (including for the empty interval) to reject oversized
    // or appended inputs rather than accepting a valid prefix of corrupt rows.
    loop {
        let index = captures.len() as i32;
        let limit = (input.chunk_count - captures.len() + 1).min(MAX_RECORDING_CHUNK_PAGE) as i64;
        let rows = tx
            .query(
                "SELECT chunk_index,capture_json,capture_digest FROM backend_job_recording_chunks \
             WHERE workspace_id=$1 AND job_id=$2 AND chunk_index >= $3 \
             ORDER BY chunk_index LIMIT $4",
                &[&workspace, &id, &index, &limit],
            )
            .await
            .map_err(unavailable)?;
        let row_count = rows.len();
        for row in rows {
            let index: i32 = row.try_get(0).map_err(unavailable)?;
            let value: &str = row.try_get(1).map_err(unavailable)?;
            let hash: String = row.try_get(2).map_err(unavailable)?;
            if captures.len() == input.chunk_count
                || index != captures.len() as i32
                || value.len() > MAX_RECORDING_CHUNK_BYTES
                || total_bytes + value.len() > input.total_bytes
                || digest(value.as_bytes()) != hash
            {
                return Err(corrupt("Saved recording chunk integrity mismatch"));
            }
            total_bytes += value.len();
            captures.push(
                serde_json::from_str(value)
                    .map_err(|_| corrupt("Invalid saved recording capture"))?,
            );
            chunk_digests.push(hash);
        }
        if row_count < limit as usize {
            break;
        }
    }
    if captures.len() != input.chunk_count || total_bytes != input.total_bytes {
        return Err(corrupt("Saved recording chunk count or size mismatch"));
    }
    let prepared = prepare(&input.scope, &captures)
        .map_err(|_| corrupt("Saved recording input does not cover the exact finite scope"))?;
    if prepared.digest != input.scope_digest
        || prepared.total_bytes != input.total_bytes
        || prepared
            .chunks
            .iter()
            .zip(chunk_digests)
            .any(|(value, hash)| digest(value.as_bytes()) != hash)
    {
        return Err(corrupt("Saved recording input digest mismatch"));
    }
    Ok(captures)
}

/// Verify a body-bearing selection against the exact Host fragments, including
/// metadata and bytes for partial entries (a descriptor hash alone is not proof).
fn require_selection(capture: &SessionCapture, frozen: &[SessionCapture]) -> Result<()> {
    let mismatch = || invalid("Journal child capture is not part of the frozen Host input");
    if frozen.first().is_none_or(|first| {
        capture.segment_id() != first.segment_id()
            || capture.view_entry_count() != first.view_entry_count()
    }) {
        return Err(mismatch());
    }
    let mut host = frozen.iter().flat_map(SessionCapture::entries).peekable();
    for child in capture.entries() {
        let CaptureBody::CanonicalPublic {
            descriptor,
            byte_offset,
            text,
            boundary,
        } = &child.body
        else {
            return Err(mismatch());
        };
        let mut offset = *byte_offset;
        let end = offset + text.len() as u64; // bounded by JournalInput::decode
        while offset < end {
            let prior = host.peek().ok_or_else(mismatch)?;
            let CaptureBody::CanonicalPublic {
                descriptor: saved_descriptor,
                byte_offset: start,
                text: saved,
                boundary: saved_boundary,
            } = &prior.body
            else {
                return Err(mismatch());
            };
            let stop = *start + saved.len() as u64; // bounded by prepare
            if prior.order < child.order || (prior.order == child.order && stop <= offset) {
                host.next();
                continue;
            }
            if prior.order != child.order
                || *start > offset
                || saved_descriptor != descriptor
                || saved_boundary != boundary
                || prior.entry_id != child.entry_id
                || prior.source != child.source
                || prior.policy != child.policy
            {
                return Err(mismatch());
            }
            let next = stop.min(end);
            if saved.as_bytes()[((offset - *start) as usize)..((next - *start) as usize)]
                != text.as_bytes()
                    [((offset - *byte_offset) as usize)..((next - *byte_offset) as usize)]
            {
                return Err(mismatch());
            }
            offset = next;
        }
    }
    Ok(())
}

async fn require_settled_child(
    tx: &Transaction<'_>,
    workspace: &str,
    prior: &str,
    journal_id: &str,
) -> Result<()> {
    let job = backend_jobs::read_job(tx, workspace, prior)
        .await?
        .ok_or_else(|| corrupt("Linked recording child is missing"))?;
    if job
        .request
        .grants
        .subjektiv_journal
        .as_ref()
        .is_none_or(|g| g.journal_id != journal_id)
    {
        return Err(invalid("Recording child Journal identity changed"));
    }
    let history = backend_jobs::list_backend_job_attempts(tx, workspace, prior).await?;
    if job.state != BackendJobState::Completed
        || !history.iter().any(|attempt| {
            attempt.attempt == job.current_attempt
                && attempt.state == BackendJobAttemptState::Completed
                && attempt.result_application_disposition
                    == Some(JobResultApplicationDisposition::Applied)
                && attempt.result_application_recorded_at.is_some()
        })
    {
        return Err(conflict(
            "Prior recording child has no saved applied outcome",
        ));
    }
    for attempt in &history {
        if !execution_finished(tx, workspace, &history, attempt).await? {
            return Err(conflict("Prior recording child execution is not settled"));
        }
    }
    Ok(())
}

/// Reserve and attach only the exact requested Journal child. A resource owner
/// returned by common reservation is never adopted in place of the requested Job.
pub(super) async fn reserve_child(
    tx: &Transaction<'_>,
    workspace: &str,
    host_id: &str,
    expected_current: Option<&str>,
    request: &BackendJobRequest,
    now: &str,
) -> Result<BackendJobReservation> {
    let fingerprint = request.fingerprint()?;
    let grant = request
        .grants
        .subjektiv_journal
        .as_ref()
        .ok_or_else(|| invalid("Recording child requires a Journal grant"))?;
    let host = backend_jobs::read_job_inner(tx, workspace, host_id, true)
        .await?
        .ok_or_else(|| conflict("Host recording Job is missing"))?;
    require_host(&host)?;
    let input = read(tx, workspace, host_id)
        .await?
        .ok_or_else(|| corrupt("Host recording Job input is missing"))?;
    let id = request.job_id.as_str();
    if id == host_id
        || grant.subject_id != input.scope.subject_id
        || grant.session_id != input.scope.session_id
        || grant.binding_id != input.scope.binding_id
        || request.source_worker.as_ref() != Some(&input.scope.worker)
    {
        return Err(invalid("Recording child Journal source identity mismatch"));
    }
    let journal = JournalInput::decode(&request.input)
        .map_err(|_| invalid("Invalid recording child Journal input"))?;
    if journal.subject_id != grant.subject_id
        || journal.journal_id != grant.journal_id
        || journal.capture.session_id() != grant.session_id
        || journal.selected_ranges != grant.selected_ranges
    {
        return Err(invalid(
            "Recording child Journal input does not match the grant",
        ));
    }
    if input.current_child_job_id.as_deref() == Some(id) {
        let (job, attempt) = backend_jobs::read_current_job_attempt(tx, workspace, id)
            .await?
            .ok_or_else(|| corrupt("Current recording child attempt is missing"))?;
        if job.intent_fingerprint != fingerprint {
            return Err(conflict(
                "Recording child id reused with different immutable intent",
            ));
        }
        return Ok(BackendJobReservation {
            job,
            attempt,
            replayed: true,
            resource_reused: false,
        });
    }
    if input.current_child_job_id.as_deref() != expected_current {
        return Err(conflict("Recording child CAS conflict"));
    }
    if host.state != BackendJobState::Pending {
        return Err(conflict(
            "Non-pending recording Host cannot bind a new child",
        ));
    }
    if let Some(prior) = expected_current {
        require_settled_child(tx, workspace, prior, &grant.journal_id).await?;
    }
    let row = tx
        .query_one(
            "SELECT count(*), coalesce(bool_or(child_job_id=$3),false) \
         FROM backend_job_recording_children WHERE workspace_id=$1 AND host_job_id=$2",
            &[&workspace, &host_id, &id],
        )
        .await
        .map_err(unavailable)?;
    if row.try_get::<_, i64>(0).map_err(unavailable)? >= MAX_RECORDING_CHUNKS as i64 {
        return Err(conflict("Recording child history exceeds finite limit"));
    }
    if row.try_get::<_, bool>(1).map_err(unavailable)? {
        return Err(conflict(
            "A previous recording child cannot become current again",
        ));
    }
    require_selection(&journal.capture, &read_chunks(tx, workspace, &input).await?)?;
    let reservation = backend_jobs::reserve_journal_child(tx, workspace, request, now).await?;
    if reservation.resource_reused || reservation.replayed {
        return Err(conflict(
            "Cannot adopt an existing Job as this recording child",
        ));
    }
    // The Host-row lock serializes CAS across callers; the unique child FK
    // enforces single parentage. No Host Job state is changed by this operation.
    tx.execute(
        "INSERT INTO backend_job_recording_children (workspace_id,host_job_id,child_job_id) \
         VALUES ($1,$2,$3)",
        &[&workspace, &host_id, &id],
    )
    .await
    .map_err(unavailable)?;
    let updated = tx
        .execute(
            "UPDATE backend_job_recording_inputs SET current_child_job_id=$3 \
         WHERE workspace_id=$1 AND job_id=$2 AND current_child_job_id IS NOT DISTINCT FROM $4",
            &[&workspace, &host_id, &id, &expected_current],
        )
        .await
        .map_err(unavailable)?;
    if updated != 1 {
        return Err(conflict("Recording child CAS conflict"));
    }
    Ok(reservation)
}
