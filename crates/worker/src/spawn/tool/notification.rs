//! A delivery failure is not a child restore failure. Only report the failed
//! boundary; the original Session sources, parent receipts and registry cursor
//! remain authoritative. Never send a probe to resolve an uncertain outcome.
//! With current store access, match the child UUID and active Session to the
//! saved source and cursor by SHA-256 of their UTF-8 IDs. The same source ID
//! is the parent receipt request ID in that SubWorker Session namespace.
//! Missing (including expired) receipts do not establish non-acceptance.
use super::ParentNotificationTarget;
use crate::feature::builtin::sub_worker::persistence::SubWorkerPersistence;
use session_store::{Store, WorkerMetadataStore};
use std::io;
use uuid::Uuid;

#[derive(Debug)]
pub(super) enum NotificationRoute {
    Live,
    Stopped,
    Existing,
    Restored,
    RestoreFailed,
}

#[derive(Debug)]
enum Stage {
    Registry,
    ChildStore,
    Metadata,
    Session,
    Sources,
    CursorLookup,
    ParentAcceptance,
    CursorSave,
}

// Source IDs and store/decoder errors can contain arbitrary input. Correlate
// opaque identifiers by digest, never by printing a payload or an error chain.
fn fingerprint(source: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(source)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) fn flush_child_notifications(
    persistence: &SubWorkerPersistence,
    id: Uuid,
    target: &ParentNotificationTarget,
    route: NotificationRoute,
) {
    let mut stage = Stage::Registry;
    let mut session = None;
    let mut cursor = None;
    let mut source = None;
    let result = (|| -> io::Result<()> {
        let _guard = persistence.notification_guard()?;
        let row = persistence.row(id)?;
        cursor = row.last_notified_source;
        stage = Stage::ChildStore;
        let store = persistence.child_store(id, false)?;
        stage = Stage::Metadata;
        let metadata = store
            .read_by_name(&row.name)
            .map_err(io::Error::other)?
            .ok_or(io::ErrorKind::NotFound)?;
        stage = Stage::Session;
        let active = metadata.active.ok_or(io::ErrorKind::NotFound)?;
        session = Some(active.session_id.to_string());
        let mut segments = store
            .list_segments(active.session_id)
            .map_err(io::Error::other)?;
        segments.reverse();
        let mut entries = Vec::new();
        for segment in segments {
            entries.extend(
                store
                    .read_all(active.session_id, segment)
                    .map_err(io::Error::other)?,
            );
        }
        stage = Stage::Sources;
        let events =
            crate::internal_worker::recovered_sources(&active.session_id.to_string(), &entries)?;
        stage = Stage::CursorLookup;
        let start = match &cursor {
            Some(saved) => events
                .iter()
                .position(|event| &event.source_id == saved)
                .map(|index| index + 1)
                .ok_or(io::ErrorKind::NotFound)?,
            None => 0,
        };
        for event in events.into_iter().skip(start) {
            stage = Stage::ParentAcceptance;
            source = Some(event.source_id.clone());
            target.notify_lifecycle_once(&row.name, &event)?;
            stage = Stage::CursorSave;
            persistence.mark_notified(id, &event.source_id)?;
            cursor = Some(event.source_id);
        }
        Ok(())
    })();
    if let Err(error) = result {
        // The cursor is the last *confirmed* position, not a claim about
        // publication after an error. Acceptance is not history commit.
        let acceptance = match stage {
            Stage::CursorSave => "confirmed",
            Stage::ParentAcceptance => "unconfirmed",
            _ => "not_attempted",
        };
        tracing::warn!(
            child_id = %id, child_session_id = session.as_deref(), ?route, ?stage,
            source_sha256 = source.as_deref().map(fingerprint),
            cursor_sha256 = cursor.as_deref().map(fingerprint),
            acceptance, error_kind = ?error.kind(),
            "SubWorker lifecycle notification reconciliation failed"
        );
    }
}
