//! Finite recording input is executed by its owning Job. Bounded Worker Jobs
//! retain their immutable prefix/attempt contracts; completion never scans a Journal
//! or a removed producer to invent new work.
use super::*;
use crate::store::{
    BackendJobRecordingInput, BackendJobRecordingOutcome, BackendJobRecordingScope,
};
use session_store::capture::{CaptureBody, RecordingPosition, SessionCapture};
use subjektiv::journal::{JournalHostContext, recording::JournalInput};

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}
fn position(value: RecordingPosition) -> (u64, u64) {
    (value.canonical_order, value.byte_offset)
}
fn end(capture: &SessionCapture) -> Result<RecordingPosition> {
    let entry = capture
        .entries()
        .last()
        .ok_or_else(|| Error::RepositoryConflict("Recording capture made no progress".into()))?;
    let CaptureBody::CanonicalPublic {
        descriptor,
        byte_offset,
        text,
        ..
    } = &entry.body
    else {
        return Err(Error::InvalidInput(
            "Recording input is not canonical original material".into(),
        ));
    };
    let offset = byte_offset
        .checked_add(text.len() as u64)
        .ok_or_else(|| Error::InvalidInput("Recording source length overflow".into()))?;
    Ok(if offset == descriptor.total_bytes {
        RecordingPosition {
            canonical_order: entry
                .order
                .checked_add(1)
                .ok_or_else(|| Error::InvalidInput("Recording source order overflow".into()))?,
            byte_offset: 0,
        }
    } else {
        RecordingPosition {
            canonical_order: entry.order,
            byte_offset: offset,
        }
    })
}

/// Capture a finite view before accepting work. Every saved prefix is body-bearing;
/// an admission error never releases originals or claims an accepted Job.
pub(crate) fn capture_scope(
    mut start: RecordingPosition,
    fixed_end: Option<RecordingPosition>,
    mut capture: impl FnMut(u64, u64, usize) -> Result<SessionCapture>,
) -> Result<(RecordingPosition, Vec<SessionCapture>)> {
    let mut chunks = Vec::new();
    let mut bytes = 0usize;
    let mut stop = fixed_end;
    let mut segment = None;
    loop {
        if stop.is_some_and(|stop| position(start) >= position(stop)) {
            break;
        }
        let value = capture(
            start.canonical_order,
            start.byte_offset,
            JournalInput::capture_budget(),
        )?;
        let stop = *stop.get_or_insert(RecordingPosition {
            canonical_order: value.view_entry_count(),
            byte_offset: 0,
        });
        if position(start) == position(stop) {
            break;
        }
        if stop.byte_offset != 0 {
            return Err(Error::InvalidInput(
                "Recording snapshots must end at a committed source boundary".into(),
            ));
        }
        let entries = value
            .entries()
            .filter(|entry| entry.order < stop.canonical_order)
            .cloned()
            .collect();
        let value = SessionCapture::from_entries(
            value.session_id().to_owned(),
            value.segment_id().to_owned(),
            stop.canonical_order,
            entries,
            session_store::capture::CaptureLimits {
                max_bytes: crate::store::MAX_RECORDING_CHUNK_BYTES,
                max_text_bytes: crate::store::MAX_RECORDING_CHUNK_BYTES,
                ..Default::default()
            },
        )
        .map_err(|e| Error::InvalidInput(e.to_string()))?;
        if let Some(segment) = &segment {
            if value.segment_id() != segment {
                return Err(Error::RepositoryConflict(
                    "Source snapshot changed during recording admission".into(),
                ));
            }
        } else {
            segment = Some(value.segment_id().to_owned());
        }
        let next = end(&value)?;
        if position(next) <= position(start) || position(next) > position(stop) {
            return Err(Error::RepositoryConflict(
                "Recording capture escaped its finite scope".into(),
            ));
        }
        bytes = bytes
            .checked_add(
                serde_json::to_vec(&value)
                    .map_err(|e| Error::Store(e.to_string()))?
                    .len(),
            )
            .ok_or_else(|| Error::InvalidInput("Recording input size overflow".into()))?;
        if bytes > crate::store::MAX_RECORDING_INPUT_BYTES
            || chunks.len() >= crate::store::MAX_RECORDING_CHUNKS
        {
            return Err(Error::InvalidInput(
                "Finite recording input exceeds the admission limit; originals remain retained"
                    .into(),
            ));
        }
        chunks.push(value);
        start = next;
    }
    Ok((stop.unwrap_or(start), chunks))
}

pub(super) fn admit(
    api: &WorkspaceApi,
    scope: BackendJobRecordingScope,
    chunks: &[SessionCapture],
) -> Result<String> {
    let request = recording_host_request(&scope, chunks)?;
    let id = request.job_id.clone();
    api.config_store.reserve_backend_job_recording_input(
        api.workspace_id(),
        &request,
        &scope,
        chunks,
        &now(),
    )?;
    own(api, &id);
    Ok(id)
}

pub(crate) fn recording_host_request(
    scope: &BackendJobRecordingScope,
    chunks: &[SessionCapture],
) -> Result<BackendJobRequest> {
    let input = scope.request_input(chunks)?;
    let digest = scope.recording_scope_digest(chunks)?;
    let id = format!("recording-scope:{digest}");
    Ok(BackendJobRequest {
        job_id: id,
        purpose: "journal_recording".into(),
        input_ref: format!(
            "subjektiv://{}/session/{}/recording",
            scope.subject_id, scope.session_id
        ),
        input,
        instruction: "Host-owned finite recording input; not a Worker submission".into(),
        profile: "builtin:backend-job".into(),
        grants: Default::default(),
        serialization_key: None,
        source_worker: None,
        notification_target: None,
        limits: Default::default(),
    })
}

pub(super) fn recover(api: &WorkspaceApi) -> Result<()> {
    let mut after = None;
    loop {
        let ids = api.config_store.list_active_backend_job_recording_ids(
            api.workspace_id(),
            after.as_deref(),
            100,
        )?;
        for id in &ids {
            own(api, id);
        }
        if ids.len() < 100 {
            break;
        }
        after = ids.last().cloned();
    }
    Ok(())
}

fn own(api: &WorkspaceApi, id: &str) {
    let key = format!("recording-host:{id}");
    {
        let mut owners = api
            .backend_job_recovery
            .running
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !owners.insert(key.clone()) {
            return;
        }
    }
    let api = api.clone();
    let id = id.to_owned();
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        api.backend_job_recovery
            .running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);
        return;
    };
    runtime.spawn(async move {
        let mut failures=0usize;
        loop {
            if api.backend_job_recovery.stopping.load(Ordering::Acquire) { break; }
            let worker=api.clone();let job=id.clone();
            #[cfg(test)]
            api.backend_job_recovery.recording_before_admission.notify_one();
            let admission=api.backend_job_recovery.step_admission.lock().await;
            if api.backend_job_recovery.stopping.load(Ordering::Acquire) { break; }
            let result=match api.host_executors.host() {
                Ok(executor)=>executor.run(move || step(&worker,&job)).await,
                Err(error)=>Err(error),
            };
            drop(admission);
            match result {
                Ok(true) => {
                    // Removal also waits for the finite parent, not just its
                    // child execution. Notify after the guarded step returned.
                    if let Err(error) = wake_source_removal(&api, &id).await {
                        tracing::warn!(job_id=%id, %error, "Saved Journal removal wakeup remains unconfirmed");
                    }
                    break;
                }
                Ok(false)=>failures=failures.saturating_add(1),
                Err(error)=>{
                    failures=failures.saturating_add(1);
                    tracing::warn!(job_id=%id,%error,"Recording Job retains its immutable input and unfinished effects");
                    // Storage faults are retried by the same owner. Other failures
                    // remain diagnosed without minting a replacement or dropping bytes.
                }
            }
            let delay=backend_job_recovery::SETTLEMENT_BACKOFF_MS[failures.min(4)];
            api.backend_job_recovery.pause(std::time::Duration::from_millis(delay)).await;
        }
        api.backend_job_recovery.running.lock().unwrap_or_else(|p|p.into_inner()).remove(&key);
        api.backend_job_recovery.changed.notify_waiters();
    });
}

async fn wake_source_removal(api: &WorkspaceApi, id: &str) -> Result<()> {
    let reader = api.clone();
    let id = id.to_owned();
    let source = api
        .host_executors
        .host()?
        .run(move || -> Result<_> {
            Ok(reader
                .config_store
                .get_backend_job_recording_input(reader.workspace_id(), &id)?
                .map(|input| input.scope.worker))
        })
        .await?;
    if let Some(source) = source {
        subjektiv_journal::wake_removal_for_worker(api, &source).await?;
    }
    Ok(())
}

fn domain_store(
    api: &WorkspaceApi,
    input: &BackendJobRecordingInput,
) -> Result<crate::subjektiv::SubjektivStore> {
    let db = api
        .feature_storage
        .open_existing(&api.subjektiv_registration, &input.scope.database)
        .map_err(Error::SubjektivStorage)?;
    crate::subjektiv::SubjektivStore::from_database(db).map_err(subjektiv_store_error)
}

fn target_erased(api: &WorkspaceApi, input: &BackendJobRecordingInput) -> Result<bool> {
    if subjektiv_deletion::pending(api, &input.scope.subject_id)? {
        return Ok(true);
    }
    let store = domain_store(api, input)?;
    if store
        .subject_deletion(&input.scope.subject_id)
        .map_err(subjektiv_store_error)?
        .is_some()
    {
        return Ok(true);
    }
    let attr = store
        .session_attribution(&input.scope.session_id)
        .map_err(subjektiv_store_error)?
        .filter(|a| {
            a.subject_id == input.scope.subject_id
                && a.runtime_id == input.scope.worker.runtime_id
                && a.worker_id == input.scope.worker.worker_id
        })
        .ok_or_else(|| {
            Error::WorkspacePermissionDenied("Recording Job source attribution changed".into())
        })?;
    let host =
        JournalHostContext::validated_session(&store, attr).map_err(subjektiv_journal::domain)?;
    if host.writer_binding_id() != Some(input.scope.binding_id.as_str()) {
        return Err(Error::WorkspacePermissionDenied(
            "Recording Job source lifetime changed".into(),
        ));
    }
    store
        .journal_session_erased(&host)
        .map_err(subjektiv_journal::domain)
}

fn captured_prefix(
    api: &WorkspaceApi,
    input: &BackendJobRecordingInput,
    order: u64,
    offset: u64,
    _budget: usize,
) -> Result<SessionCapture> {
    let mut index = 0;
    loop {
        let page = api.config_store.get_backend_job_recording_chunks(
            api.workspace_id(),
            &input.job_id,
            index,
            1,
        )?;
        for chunk in page.chunks {
            if let Some(capture) = slice_recording_chunk(&chunk.capture, order, offset)? {
                return Ok(capture);
            }
        }
        let Some(next) = page.next_index else {
            return Err(Error::RepositoryConflict(
                "Saved recording input does not cover the unprocessed cursor".into(),
            ));
        };
        index = next;
    }
}

/// Slice a saved chunk at a canonical UTF-8 cursor without reading original Sessions.
pub(crate) fn slice_recording_chunk(
    capture: &SessionCapture,
    order: u64,
    offset: u64,
) -> Result<Option<SessionCapture>> {
    let mut entries: Vec<_> = capture
        .entries()
        .filter(|entry| {
            if entry.order < order {
                return false;
            }
            if entry.order > order {
                return true;
            }
            match &entry.body {
                CaptureBody::CanonicalPublic {
                    byte_offset, text, ..
                } => byte_offset.saturating_add(text.len() as u64) > offset,
                _ => false,
            }
        })
        .cloned()
        .collect();
    if let Some(first) = entries.first_mut() {
        if first.order == order {
            if let CaptureBody::CanonicalPublic {
                byte_offset, text, ..
            } = &mut first.body
            {
                if offset < *byte_offset {
                    return Err(Error::RepositoryConflict(
                        "Saved recording input has a cursor gap".into(),
                    ));
                }
                let skip = usize::try_from(offset - *byte_offset)
                    .map_err(|_| Error::InvalidInput("Recording offset overflow".into()))?;
                if !text.is_char_boundary(skip) {
                    return Err(Error::RepositoryConflict(
                        "Recording cursor is not a source scalar boundary".into(),
                    ));
                }
                text.drain(..skip);
                *byte_offset = offset;
            }
        }
        return SessionCapture::from_entries(
            capture.session_id().to_owned(),
            capture.segment_id().to_owned(),
            capture.view_entry_count(),
            entries,
            session_store::capture::CaptureLimits {
                max_bytes: crate::store::MAX_RECORDING_CHUNK_BYTES,
                max_text_bytes: crate::store::MAX_RECORDING_CHUNK_BYTES,
                ..Default::default()
            },
        )
        .map(Some)
        .map_err(|e| Error::InvalidInput(e.to_string()));
    }

    Ok(None)
}

// Legacy executions may predate finite-input adoption. A checkpoint or Failed
// state cannot let their importer publish completion ahead of common cleanup.
fn session_executions_released(api: &WorkspaceApi, session: &str) -> Result<bool> {
    let mut after = None;
    loop {
        let jobs = api.store.list_backend_journal_jobs(
            api.workspace_id(),
            session,
            after.as_deref(),
            100,
        )?;
        for job in &jobs {
            if matches!(
                job.state,
                BackendJobState::Pending | BackendJobState::Finalizing
            ) {
                return Ok(false);
            }
            let attempts = api
                .store
                .list_backend_job_attempts(api.workspace_id(), &job.request.job_id)?;
            if attempts.is_empty() {
                return Err(Error::Store(
                    "Journal execution is missing its attempt history".into(),
                ));
            }
            for attempt in &attempts {
                if !subjektiv_journal::execution_released(api, attempt)? {
                    return Ok(false);
                }
            }
        }
        if jobs.len() < 100 {
            return Ok(true);
        }
        after = jobs.last().map(|job| job.request.job_id.clone());
    }
}

fn session_prefix_can_resume(api: &WorkspaceApi, input: &BackendJobRecordingInput) -> Result<bool> {
    let mut after = None;
    loop {
        let jobs = api.store.list_backend_journal_jobs(
            api.workspace_id(),
            &input.scope.session_id,
            after.as_deref(),
            100,
        )?;
        for job in &jobs {
            if subjektiv_journal::can_resume_partial(job)
                && job
                    .request
                    .grants
                    .subjektiv_journal
                    .as_ref()
                    .is_some_and(|grant| {
                        grant.subject_id == input.scope.subject_id
                            && grant.binding_id == input.scope.binding_id
                    })
            {
                return Ok(true);
            }
        }
        if jobs.len() < 100 {
            return Ok(false);
        }
        after = jobs.last().map(|job| job.request.job_id.clone());
    }
}

pub(super) fn step(api: &WorkspaceApi, id: &str) -> Result<bool> {
    let Some(input) = api
        .config_store
        .get_backend_job_recording_input(api.workspace_id(), id)?
    else {
        return if subjektiv_deletion::job_erasure_confirmed(api, id)? {
            Ok(true)
        } else {
            Err(Error::Store(
                "Recording Job input is missing without retirement evidence".into(),
            ))
        };
    };
    if let Some(child) = &input.current_child_job_id {
        if let Some(job) = api.store.get_backend_job(api.workspace_id(), child)? {
            if matches!(
                job.state,
                BackendJobState::Completed | BackendJobState::Failed
            ) {
                job_result_consumers::consume(
                    api,
                    child,
                    &crate::backend_job::attempt_id(child, job.current_attempt),
                )?;
            }
        }
    }
    let gate = subjektiv_journal::lifecycle_lock(api, &input.scope.subject_id)?;
    let _guard = gate
        .lock()
        .map_err(|_| Error::Store("Recording Job lifecycle lock poisoned".into()))?;
    let job = api
        .store
        .get_backend_job(api.workspace_id(), id)?
        .ok_or_else(|| Error::Store("Recording Host Job is missing".into()))?;
    if matches!(
        job.state,
        BackendJobState::Completed | BackendJobState::Failed
    ) {
        return Ok(true);
    }
    // Approval is a permanent admission fence, not a successful recording result.
    // Inspect it under lifecycle ownership before retrying a child or continuing
    // any prefix. Cleanup and receipt consumption above remain recoverable.
    let discarded = api.config_store.with_conn(|connection| {
        crate::store::recording_body_discard_approved(
            connection,
            api.workspace_id(),
            &input.scope.subject_id,
            &input.scope.worker,
            &input.scope.binding_id,
        )
    })?;
    if discarded {
        if job.state != BackendJobState::Pending
            || !session_executions_released(api, &input.scope.session_id)?
        {
            return Ok(false);
        }
        api.config_store.finish_backend_job_recording(
            api.workspace_id(),
            id,
            &BackendJobRecordingOutcome::Failed {
                category: "recording_discard_approved".into(),
                detail: "Source body discard was approved; original recording input and checkpoints remain retained".into(),
            },
            &now(),
        )?;
        return Ok(true);
    }
    if let Some(child) = &input.current_child_job_id {
        let child = api
            .store
            .get_backend_job(api.workspace_id(), child)?
            .ok_or_else(|| {
                Error::Store("Recording child is missing without retirement evidence".into())
            })?;
        if matches!(
            child.state,
            BackendJobState::Pending | BackendJobState::Finalizing
        ) {
            return Ok(false);
        }
        let attempts = api
            .store
            .list_backend_job_attempts(api.workspace_id(), &child.request.job_id)?;
        for attempt in &attempts {
            if !subjektiv_journal::execution_released(api, attempt)? {
                return Ok(false);
            }
        }
        if child.state == BackendJobState::Failed && !target_erased(api, &input)? {
            if subjektiv_journal::can_resume_partial(&child) {
                subject_authorization::authorize_job_input(api, &child.request)
                    .map_err(|e| e.error)?;
                let reservation = api.store.reserve_backend_job_retry(
                    api.workspace_id(),
                    &child.request.job_id,
                    &now(),
                )?;
                api.own_backend_job_recovery(&reservation.attempt);
                return Ok(false);
            }
            api.config_store.finish_backend_job_recording(api.workspace_id(),id,&BackendJobRecordingOutcome::Failed {
                category:child.failure_category.unwrap_or_else(||"recording_child_failed".into()),
                detail:"The bounded recording execution failed; its original input/checkpoints remain owned by this Job".into(),
            },&now())?;
            return Ok(true);
        }
    }
    if target_erased(api, &input)? {
        if !session_executions_released(api, &input.scope.session_id)? {
            return Ok(false);
        }
        api.config_store.finish_backend_job_recording(
            api.workspace_id(),
            id,
            &BackendJobRecordingOutcome::Completed {
                result: serde_json::json!({"application":"not_required"}),
            },
            &now(),
        )?;
        return Ok(true);
    }
    let store = domain_store(api, &input)?;
    let store = subject_authorization::recording_job_source_store(api, &store, &input)
        .map_err(|error| error.error)?;
    let attr = store
        .session_attribution(&input.scope.session_id)
        .map_err(subjektiv_store_error)?
        .ok_or_else(|| {
            Error::WorkspacePermissionDenied("Recording source attribution missing".into())
        })?;
    let host = JournalHostContext::validated_recording_source(&store, attr.clone())
        .map_err(subjektiv_journal::domain)?;
    let journal = store
        .journal_for_session(&host)
        .map_err(subjektiv_journal::domain)?;
    let cursor = if let Some(id) = &journal {
        let j = store
            .read_journal(&host, id)
            .map_err(subjektiv_journal::domain)?;
        (j.process_order, j.process_byte)
    } else {
        position(input.scope.start)
    };
    if cursor >= position(input.scope.end) {
        if !session_executions_released(api, &input.scope.session_id)? {
            return Ok(false);
        }
        api.config_store.finish_backend_job_recording(
            api.workspace_id(),
            id,
            &BackendJobRecordingOutcome::Completed {
                result: serde_json::json!({"application":"applied"}),
            },
            &now(),
        )?;
        return Ok(true);
    }
    if cursor < position(input.scope.start) {
        let prefix = api.config_store.find_backend_job_recording_prefix(
            api.workspace_id(),
            &input.scope,
            RecordingPosition {
                canonical_order: cursor.0,
                byte_offset: cursor.1,
            },
        )?;
        if prefix.as_ref().is_some_and(|(_, state)| {
            matches!(
                state,
                BackendJobState::Pending | BackendJobState::Finalizing
            )
        }) || !session_executions_released(api, &input.scope.session_id)?
            || session_prefix_can_resume(api, &input)?
        {
            return Ok(false);
        }
        // A retained failed input is not progress. Stop this dependent owner
        // without skipping the Journal cursor, replacing work, or dropping bytes.
        let (category, detail) = if let Some((id, _)) = prefix {
            (
                "recording_prefix_failed",
                format!(
                    "Earlier recording Job {id} failed before this input's start; retained inputs and checkpoints require recovery"
                ),
            )
        } else {
            ("recording_prefix_missing", "No accepted recording input covers the unprocessed prefix; this Job's original input remains retained".into())
        };
        api.config_store.finish_backend_job_recording(
            api.workspace_id(),
            id,
            &BackendJobRecordingOutcome::Failed {
                category: category.into(),
                detail,
            },
            &now(),
        )?;
        return Ok(true);
    }
    let mut child_count = 0usize;
    let mut after = None;
    loop {
        let children = api.config_store.list_backend_job_recording_child_ids(
            api.workspace_id(),
            id,
            after.as_deref(),
            100,
        )?;
        child_count += children.len();
        if children.len() < 100 {
            break;
        }
        after = children.last().cloned();
    }
    let child_id = format!("{id}:prefix:{}", child_count + 1);
    if let Some(saved) = api.store.get_backend_job(api.workspace_id(), &child_id)? {
        api.config_store.set_backend_job_recording_child(
            api.workspace_id(),
            id,
            input.current_child_job_id.as_deref(),
            Some(&saved.request.job_id),
        )?;
        return Ok(false);
    }
    if let Some(journal) = &journal {
        if api
            .store
            .find_active_backend_job_for_resource(
                api.workspace_id(),
                &crate::backend_job::journal_serialization_key(journal),
            )?
            .is_some()
        {
            return Ok(false);
        }
    }
    let capture = captured_prefix(
        api,
        &input,
        cursor.0,
        cursor.1,
        JournalInput::capture_budget(),
    )?;
    let ranges = subjektiv::journal::recording::capture_ranges(&capture)
        .map_err(subjektiv_journal::domain)?;
    let journal = store
        .accept_journal_sources(&host, "Session activity", &ranges)
        .map_err(subjektiv_journal::domain)?;
    let body = JournalInput::build(&store, &host, &journal, |order, offset, budget| {
        captured_prefix(api, &input, order, offset, budget)
            .map_err(|error| subjektiv::journal::JournalError::Conflict(error.to_string()))
    })
    .map_err(subjektiv_journal::domain)?;
    let mut request = subjektiv_journal::recording_request(&store, attr, &journal, body)?;
    request.job_id = child_id;
    let (_, reservation) = api.config_store.reserve_backend_job_recording_child_with(
        api.workspace_id(),
        id,
        input.current_child_job_id.as_deref(),
        |tx| {
            crate::store::reserve_backend_job_in_transaction(
                tx,
                api.workspace_id(),
                &request,
                &now(),
            )
        },
    )?;
    // The prefix intent and parent binding are saved before eager dispatch.
    api.own_backend_job_recovery(&reservation.attempt);
    Ok(false)
}
