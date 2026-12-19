//! Retained history assertion and separate, failure-only diagnostics for the MR fixture.
//! Neither is evidence of model processing or authorization.
use protocol::{SessionSnapshot, SessionSnapshotEntryData};
use serde::Serialize;
use uuid::Uuid;

/// Match both projections of the same committed Subject notification. A raw
/// receipt alone, or an unrelated wrapper mentioning this ID, is insufficient.
pub(crate) fn has_committed_notice(snapshot: &SessionSnapshot, notice: &str) -> bool {
    snapshot.entries.iter().any(|entry| {
        matches!(
            &entry.data,
            SessionSnapshotEntryData::SystemItem { item_kind, content, data: Some(data) }
                if item_kind == "notification" && content.contains(notice)
                    && data.pointer("/presentation/message").and_then(serde_json::Value::as_str)
                        .is_some_and(|message| message.contains(notice))
        )
    })
}

pub(crate) const PREFIX: &str = "MR notice failure checkpoint: ";
const ENTRY_CAP: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    Subject,
    MrWorker,
}

// Input is deliberately neither Debug nor Serialize: it borrows private material.
pub(crate) enum ReadSnapshot<'a> {
    Available {
        session_id: &'a str,
        segment_id: &'a str,
        snapshot: &'a SessionSnapshot,
    },
    Failed,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Invalid;

#[derive(Serialize)]
struct MatchingEntry {
    entry_id: Uuid,
    raw_contains_notice: Option<bool>,
    rendered_contains_notice: bool,
}

// Private fields prevent callers from retaining input prose in the output DTO.
#[derive(Serialize)]
pub(crate) struct WorkerCheckpoint {
    #[serde(skip)]
    notice_id: String,
    role: Role,
    worker_id: Uuid,
    read_failed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_session_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_segment_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matching_entries: Option<Vec<MatchingEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matching_count: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum EventKind {
    MrComment,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    AfterOriginalTimeout,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum InvalidStatus {
    Invalid,
}

#[derive(Serialize)]
#[serde(transparent)]
pub(crate) struct Checkpoint(CheckpointData);

#[derive(Serialize)]
#[serde(untagged)]
enum CheckpointData {
    Valid(ValidCheckpoint),
    Invalid { status: InvalidStatus },
}

#[derive(Serialize)]
struct ValidCheckpoint {
    notice_id: String,
    event_kind: EventKind,
    workers: [WorkerCheckpoint; 2],
    observation_phase: Phase,
    volatile_staging_observed: bool,
}

fn identifier(value: &str) -> Result<Uuid, Invalid> {
    let id = Uuid::parse_str(value).map_err(|_| Invalid)?;
    if value.len() != 36 || id.hyphenated().to_string() != value {
        return Err(Invalid);
    }
    Ok(id)
}

fn notice_identifier(value: &str) -> Result<String, Invalid> {
    let mut parts = value.split(':');
    if parts.next() != Some("mr-event") {
        return Err(Invalid);
    }
    let mr = identifier(parts.next().ok_or(Invalid)?)?;
    let event = identifier(parts.next().ok_or(Invalid)?)?;
    if parts.next().is_some() {
        return Err(Invalid);
    }
    // Reconstruct only validated identifiers, never copy arbitrary input text.
    Ok(format!("mr-event:{mr}:{event}"))
}

pub(crate) fn project_worker(
    notice: &str,
    role: Role,
    worker_id: &str,
    retained: ReadSnapshot<'_>,
) -> Result<WorkerCheckpoint, Invalid> {
    let notice = notice_identifier(notice)?;
    let worker_id = identifier(worker_id)?;
    let ReadSnapshot::Available {
        session_id,
        segment_id,
        snapshot,
    } = retained
    else {
        return Ok(WorkerCheckpoint {
            notice_id: notice,
            role,
            worker_id,
            read_failed: true,
            active_session_id: None,
            active_segment_id: None,
            matching_entries: None,
            matching_count: None,
        });
    };
    let session_id = identifier(session_id)?;
    let segment_id = identifier(segment_id)?;
    let mut entries = Vec::new();
    let mut count = 0_u64;
    for entry in &snapshot.entries {
        let SessionSnapshotEntryData::SystemItem {
            item_kind,
            content,
            data,
        } = &entry.data
        else {
            continue;
        };
        if item_kind != "notification" {
            continue;
        }
        let raw = data
            .as_ref()
            .and_then(|data| data.pointer("/presentation/message"))
            .and_then(serde_json::Value::as_str)
            .map(|message| message.contains(&notice));
        let rendered = content.contains(&notice);
        if raw == Some(true) || rendered {
            let entry_id = identifier(&entry.entry_id)?;
            count = count.checked_add(1).ok_or(Invalid)?;
            if entries.len() < ENTRY_CAP {
                entries.push(MatchingEntry {
                    entry_id,
                    raw_contains_notice: raw,
                    rendered_contains_notice: rendered,
                });
            }
        }
    }
    Ok(WorkerCheckpoint {
        notice_id: notice,
        role,
        worker_id,
        read_failed: false,
        active_session_id: Some(session_id),
        active_segment_id: Some(segment_id),
        matching_entries: Some(entries),
        matching_count: Some(count),
    })
}

/// Reads and emits only after the caller's original delivery wait failed.
/// The borrowed result is neither consumed nor rendered; the caller keeps its assertion.
pub(crate) fn emit_on_delivery_failure<T, E, W: ?Sized>(
    delivered: &Result<T, E>,
    notice: &str,
    workers: [&W; 2],
    mut read: impl FnMut(Role, &W) -> Result<WorkerCheckpoint, Invalid>,
    emit: impl FnOnce(String),
) {
    if delivered.is_ok() {
        return;
    }
    let checkpoints = [(Role::Subject, workers[0]), (Role::MrWorker, workers[1])]
        .map(|(role, worker)| read(role, worker));
    let checkpoint = project_checkpoint(notice, checkpoints);
    emit(format!(
        "{PREFIX}{}",
        serde_json::to_string(&checkpoint).unwrap()
    ));
}

pub(crate) fn project_checkpoint(
    notice: &str,
    workers: [Result<WorkerCheckpoint, Invalid>; 2],
) -> Checkpoint {
    let valid = || {
        let notice_id = notice_identifier(notice)?;
        let [subject, coder] = workers;
        let workers = [subject?, coder?];
        if workers[0].role != Role::Subject
            || workers[1].role != Role::MrWorker
            || workers[0].worker_id == workers[1].worker_id
            || workers.iter().any(|worker| worker.notice_id != notice_id)
        {
            return Err(Invalid);
        }
        Ok(ValidCheckpoint {
            notice_id,
            event_kind: EventKind::MrComment,
            workers,
            observation_phase: Phase::AfterOriginalTimeout,
            volatile_staging_observed: false,
        })
    };
    match valid() {
        Ok(checkpoint) => Checkpoint(CheckpointData::Valid(checkpoint)),
        Err(Invalid) => Checkpoint(CheckpointData::Invalid {
            status: InvalidStatus::Invalid,
        }),
    }
}
