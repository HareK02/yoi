//! Qualified retained descendant observations shared by live Stop and reopen.

use std::{io, sync::Arc};

use super::registry::{InternalSpawnedWorkerRecord, SpawnedWorkerRegistry};
use crate::feature::builtin::sub_worker::persistence::RetainedSubWorkerView;
use crate::internal_worker::{
    InternalWorkerSessionHandle, InternalWorkerSessionStatus, InternalWorkerVisibility,
};
use session_store::{Store, WorkerMetadataStore};

pub(super) fn child(
    view: &RetainedSubWorkerView,
    id: uuid::Uuid,
    error: Option<String>,
) -> io::Result<InternalSpawnedWorkerRecord> {
    descendant(view, id, error, false)
}

fn descendant(
    view: &RetainedSubWorkerView,
    id: uuid::Uuid,
    error: Option<String>,
    stopped_ancestor: bool,
) -> io::Result<InternalSpawnedWorkerRecord> {
    let row = view.row(id)?;
    let store = view.child_store(id)?;
    let metadata = store
        .read_by_name(&row.name)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("retained metadata missing"))?;
    let active = metadata
        .active
        .ok_or_else(|| io::Error::other("retained active Session missing"))?;
    let segment = active
        .segment_id
        .ok_or_else(|| io::Error::other("retained active Segment missing"))?;
    let entries = store
        .read_all(active.session_id, segment)
        .map_err(io::Error::other)?;
    let stopped = stopped_ancestor || row.stop_requested;
    let children = SpawnedWorkerRegistry::new_for_internal_services();
    let child_view = view.child(id)?;
    for saved in child_view.rows()? {
        if !saved.registered && !saved.creation_started {
            continue;
        }
        match descendant(&child_view, saved.id, saved.last_error.clone(), stopped) {
            Ok(record) => children.retain_internal_observation(record),
            Err(_) => children.record_sub_worker_restore_diagnostic(
                saved.id, &saved.name,
                "Saved descendant metadata, Session or history is unavailable; execution is disabled.",
            ),
        }
    }
    let session = InternalWorkerSessionHandle::retained(
        store,
        active.session_id,
        segment,
        entries,
        error,
        if stopped {
            InternalWorkerSessionStatus::Stopped
        } else {
            InternalWorkerSessionStatus::Failed
        },
        InternalWorkerVisibility::ParentClient,
    )
    .with_retained_descendants(children.clone());
    // These registries contain retained readers only. They have neither actors,
    // live names, persistence mutation bindings nor delegated Workdir leases.
    children.attach_parent_protocol(session.protocol_sender(), session.session_id_string());
    let mut record = InternalSpawnedWorkerRecord::new(
        row.name,
        Vec::new(),
        Arc::new(workdir::WorkdirScopeLeaseSet::empty()),
        #[cfg(test)]
        Vec::new(),
        session,
        children,
        None,
    );
    record.durable_id = Some(row.id);
    Ok(record)
}
