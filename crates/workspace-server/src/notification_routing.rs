//! Domain writes capture facts atomically; this module alone interprets notification intent.
//! Runtime acceptance and execution authority remain independent. Explicit user
//! communication, internal child notifications and Web subscriptions are not business routes.
use super::*;
#[path = "job_notification_routing.rs"]
pub(super) mod jobs;
#[path = "mr_notification_capture.rs"]
pub(super) mod merge_requests;
pub use jobs::{JobNotificationFacts, JobNotificationSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationPurpose {
    Attention,
    Result,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationEventKind {
    Comment,
    Result,
    MergeRequest,
    WorkerLifecycle,
    Unknown,
}
impl NotificationEventKind {
    fn from_source(kind: &str) -> Self {
        match kind {
            "comment" | "comment_edit" => Self::Comment,
            "worker_lifecycle" => Self::WorkerLifecycle,
            "backend_job_result" => Self::Result,
            "implementation_result" => Self::Result,
            "mr_review_requested"
            | "mr_review"
            | "mr_review_revoked"
            | "mr_review_cancelled"
            | "mr_merge"
            | "mr_comment"
            | "mr_worker_assigned"
            | "mr_publication_unconfirmed"
            | "mr_publication_not_published"
            | "mr_publication_published"
            | "mr_source_changed" => Self::MergeRequest,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationReason {
    Attention,
    Result,
    NoRecipient,
    NoFindings,
    StaleContent,
    SourceUnavailable,
    UnsupportedRecipient,
    SelfNotification,
    UnknownEvent,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationFailureCode {
    ConfigurationUnavailable,
    RenderingFailed,
    ContentTooLarge,
    InvalidResult,
    SourceLookupFailed,
    SourceNotFound,
    TargetUnavailable,
    TargetStopped,
    WorkspaceMismatch,
    BindingRevoked,
    AssignmentChanged,
    // Only emitted after the request commit, before calling Runtime.
    BeforeSendShutdown,
    BeforeSendRegistryCheckFailed,
    BeforeSendBodyChanged,
    BeforeSendBodyCheckFailed,
    BeforeSendTargetChanged,
    BeforeSendTargetUnavailable,
    BeforeSendTargetStopped,
    BeforeSendWorkspaceMismatch,
    BeforeSendBindingRevoked,
    BeforeSendBindingCheckFailed,
    BeforeSendAuthorizationDenied,
    BeforeSendAuthorizationCheckFailed,
    BeforeSendAdmissionConflict,
    BeforeSendAdmissionDenied,
    BeforeSendAdmissionCheckFailed,
    RuntimeRejected,
    AcceptanceUnknown,
    PreparationFailed,
    AcknowledgementFailed,
    RuntimeUnsupported,
    RuntimeUnavailable,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationDeliveryKey {
    WorkerNotification { delivery_id: String },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketWorkerNotification {
    pub ticket_id: String,
    /// MR Worker ownership operation, checked again at send admission.
    pub assignment_id: String,
    pub input_event_id: String,
    pub delivery_id: String,
    pub request_id: String,
    pub worker: RuntimeWorkerRef,
    pub purpose: NotificationPurpose,
    pub merge_request_id: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketWorkerNotificationTarget {
    pub worker: RuntimeWorkerRef,
    pub authentication_binding_id: String,
}
fn json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|e| Error::Store(e.to_string()))
}
fn code<T: Serialize>(value: T) -> Result<String> {
    Ok(json(&value)?.trim_matches('"').to_owned())
}
fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|e| Error::Store(e.to_string()))
}
pub(super) fn install(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("notification_routing.sql"))?;
    for table in [
        "notification_sources",
        "notification_requests",
        "notification_acknowledgements",
        "notification_failures",
    ] {
        for action in ["update", "delete"] {
            conn.execute_batch(&format!("CREATE TRIGGER {table}_no_{action} BEFORE {action} ON {table} BEGIN SELECT RAISE(ABORT,'Notification evidence is immutable'); END;"))?;
        }
    }
    conn.execute_batch("CREATE TRIGGER notification_decisions_no_delete BEFORE DELETE ON notification_decisions BEGIN SELECT RAISE(ABORT,'Notification decision is retained'); END;
 CREATE TRIGGER notification_decisions_identity_no_update BEFORE UPDATE OF source_sequence,workspace_id,delivery_id,disposition,reason,purpose ON notification_decisions BEGIN SELECT RAISE(ABORT,'Notification decision is immutable'); END;")?;
    Ok(())
}

pub(super) fn install_business_events(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("implementation_result.sql"))?;
    conn.execute_batch(include_str!("implementation_result_reports.sql"))?;
    Ok(())
}
impl SqliteWorkspaceStore {
    /// Record a provider-resolved source observation, not approval. Git has no local
    /// transactional event log: transitions are captured when the existing MR paths
    /// observe them. Identical observations (including concurrent scans) are deduplicated.
    pub(crate) fn observe_merge_request_source(
        &self,
        workspace: &str,
        repository: &str,
        selector: &str,
        subject: &str,
    ) -> Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let ids = tx.prepare("SELECT merge_request_id FROM merge_requests WHERE workspace_id=?1 AND repository_id=?2 AND selector_from=?3 AND json_extract(state,'$.kind') IN ('implementation','integration')")?.query_map(params![workspace,repository,selector],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for id in ids {
                let previous: Option<String> = tx.query_row("SELECT subject_ref FROM merge_request_source_observations WHERE workspace_id=?1 AND merge_request_id=?2 ORDER BY sequence DESC LIMIT 1", params![workspace,id], |r|r.get(0)).optional()?;
                // New MRs may already have a review before the first observation.
                let previous = match previous {
                    Some(previous) => Some(previous),
                    None => tx.query_row("SELECT json_extract(payload_json,'$.subject_ref') FROM merge_request_thread_events WHERE workspace_id=?1 AND merge_request_id=?2 AND json_extract(payload_json,'$.subject_ref') IS NOT NULL ORDER BY sequence DESC LIMIT 1",params![workspace,id],|r|r.get(0)).optional()?,
                };
                if previous.as_deref() != Some(subject) {
                    tx.execute("INSERT INTO merge_request_source_observations(workspace_id,merge_request_id,subject_ref,previous_subject_ref,observed_at) VALUES(?1,?2,?3,?4,?5)",params![workspace,id,subject,previous,chrono::Utc::now().to_rfc3339()])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }
}

pub(super) fn verify(conn: &Connection) -> Result<()> {
    let mut names = vec![];
    for table in [
        "notification_sources",
        "notification_requests",
        "notification_acknowledgements",
        "notification_failures",
    ] {
        names.push(table.to_owned());
        for action in ["update", "delete"] {
            names.push(format!("{table}_no_{action}"));
        }
    }
    for name in [
        "notification_decisions",
        "notification_decisions_no_delete",
        "notification_decisions_identity_no_update",
        "ticket_implementation_results",
        "implementation_results_no_update",
        "implementation_results_no_delete",
        "notification_mr_event",
        "notification_implementation_result",
        "notification_mr_source",
        "merge_request_source_observations",
        "mr_source_observations_no_update",
        "mr_source_observations_no_delete",
    ] {
        names.push(name.to_owned());
    }
    for name in names {
        let present: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
            [&name],
            |r| r.get(0),
        )?;
        if !present {
            return Err(Error::Store(format!(
                "Notification routing constraint {name} is missing"
            )));
        }
    }
    Ok(())
}

// Only MR owners use this recovery queue. In particular, a one-shot conversation
// source must never be offered again, even if its acknowledgement is missing.
fn route_pending(conn: &Connection, workspace: &str) -> Result<()> {
    let mut stmt=conn.prepare("SELECT s.sequence,s.ticket_id,s.input_event_id,s.mr_owner_operation_id,s.kind,s.actor,
        json_extract(s.facts_json,'$.principal_kind'),json_extract(s.facts_json,'$.runtime_id'),json_extract(s.facts_json,'$.worker_id')
        FROM notification_sources s LEFT JOIN notification_decisions d ON d.source_sequence=s.sequence
        WHERE s.workspace_id=?1 AND s.role='mr_worker' AND d.source_sequence IS NULL ORDER BY s.sequence LIMIT 500")?;
    let mut rows = stmt.query([workspace])?;
    while let Some(row) = rows.next()? {
        let sequence: i64 = row.get(0)?;
        let ticket: String = row.get(1)?;
        let input: String = row.get(2)?;
        let owner: String = row.get(3)?;
        let kind: String = row.get(4)?;
        let actor: Option<String> = row.get(5)?;
        let principal: Option<String> = row.get(6)?;
        let runtime: Option<String> = row.get(7)?;
        let worker: Option<String> = row.get(8)?;
        let is_self = match (actor, runtime, worker) {
            (Some(a), Some(r), Some(w)) => {
                a == format!("worker:{r}/{w}") || a == format!("authenticated-worker:{r}/{w}")
            }
            _ => false,
        };
        use NotificationReason as R;
        let (disposition, reason) =
            if NotificationEventKind::from_source(&kind) != NotificationEventKind::MergeRequest {
                ("defer", R::UnknownEvent)
            } else if owner.is_empty() {
                ("suppress", R::NoRecipient)
            } else if principal.as_deref() != Some("worker") {
                ("suppress", R::UnsupportedRecipient)
            } else if is_self {
                ("suppress", R::SelfNotification)
            } else {
                ("deliver", R::Attention)
            };
        // Same identity as already committed MR sources and Runtime receipts.
        let identities = json(&(workspace, ticket, "mr_worker", owner, input))?;
        let hex = Sha256::digest(identities.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let id = format!("worker-notification:{hex}");
        conn.execute("INSERT INTO notification_decisions(source_sequence,workspace_id,delivery_id,disposition,reason,purpose) VALUES(?1,?2,?3,?4,?5,'attention')",params![sequence,workspace,id,disposition,code(reason)?])?;
    }
    Ok(())
}

fn require_current(conn: &Connection, workspace: &str, id: &str) -> Result<()> {
    let current:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM notification_sources s
        JOIN notification_decisions d ON d.source_sequence=s.sequence
        JOIN merge_request_thread_events owner ON owner.workspace_id=s.workspace_id AND owner.merge_request_id=json_extract(s.facts_json,'$.merge_request_id')
        JOIN merge_request_ticket_relations r ON r.workspace_id=s.workspace_id AND r.merge_request_id=owner.merge_request_id AND r.ticket_id=s.ticket_id
        WHERE s.workspace_id=?1 AND d.delivery_id=?2 AND d.workspace_id=s.workspace_id AND s.role='mr_worker'
          AND owner.operation_id=s.mr_owner_operation_id AND owner.kind='worker_assigned'
          AND json_extract(owner.payload_json,'$.worker.worker_id')=json_extract(s.facts_json,'$.worker_id')
          AND json_extract(owner.payload_json,'$.worker.runtime_id')=json_extract(s.facts_json,'$.runtime_id')
          AND NOT EXISTS(SELECT 1 FROM merge_request_thread_events later WHERE later.workspace_id=owner.workspace_id AND later.merge_request_id=owner.merge_request_id AND later.kind='worker_assigned' AND later.sequence>owner.sequence))",
         params![workspace,id],|row|row.get(0))?;
    if !current {
        return Err(Error::RepositoryConflict(
            "MR notification owner changed".into(),
        ));
    }
    Ok(())
}

fn pending_sources(
    conn: &Connection,
    workspace: &str,
    limit: usize,
) -> Result<Vec<(String, String, String, String)>> {
    route_pending(conn, workspace)?;
    let mut stmt=conn.prepare("SELECT s.ticket_id,s.mr_owner_operation_id,s.input_event_id,d.delivery_id FROM notification_sources s
        JOIN notification_decisions d ON d.source_sequence=s.sequence AND d.workspace_id=s.workspace_id
        WHERE s.workspace_id=?1 AND s.role='mr_worker' AND d.disposition='deliver'
          AND NOT EXISTS(SELECT 1 FROM notification_acknowledgements a WHERE a.workspace_id=?1 AND a.delivery_id=d.delivery_id)
        ORDER BY d.last_offered,s.sequence LIMIT ?2")?;
    let candidates = stmt
        .query_map(params![workspace, limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let tick: i64 = conn.query_row(
        "SELECT COALESCE(MAX(last_offered),0)+1 FROM notification_decisions WHERE workspace_id=?1",
        [workspace],
        |r| r.get(0),
    )?;
    let mut result = Vec::new();
    for row in candidates {
        conn.execute("UPDATE notification_decisions SET last_offered=?3 WHERE workspace_id=?1 AND delivery_id=?2",params![workspace,row.3,tick])?;
        match require_current(conn, workspace, &row.3) {
            Ok(()) => result.push((row.0, row.1, row.2, row.3)),
            Err(Error::RepositoryConflict(_)) => {
                save_failure(
                    conn,
                    workspace,
                    &row.3,
                    NotificationFailureCode::AssignmentChanged,
                )?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(result)
}
fn save_failure(
    conn: &Connection,
    workspace: &str,
    id: &str,
    failure: NotificationFailureCode,
) -> Result<()> {
    let value = code(failure)?;
    conn.execute("INSERT INTO notification_failures(workspace_id,delivery_id,code) SELECT ?1,?2,?3 WHERE NOT EXISTS(SELECT 1 FROM notification_failures WHERE sequence=(SELECT MAX(sequence) FROM notification_failures WHERE workspace_id=?1 AND delivery_id=?2) AND code=?3)",params![workspace,id,value])?;
    Ok(())
}
pub(super) fn failure(
    store: &SqliteWorkspaceStore,
    workspace: &str,
    key: &NotificationDeliveryKey,
    failure: NotificationFailureCode,
) -> Result<()> {
    let NotificationDeliveryKey::WorkerNotification { delivery_id } = key;
    store.with_conn_mut(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        save_failure(&tx, workspace, delivery_id, failure)?;
        tx.commit()?;
        Ok(())
    })
}
pub(super) fn list_workers(
    store: &SqliteWorkspaceStore,
    workspace: &str,
    limit: usize,
) -> Result<Vec<TicketWorkerNotification>> {
    if limit == 0 || limit > 100 {
        return Err(Error::InvalidInput(
            "Notification limit must be 1..100".into(),
        ));
    }
    store.with_conn_mut(|conn| {let tx=crate::store::notification_scan::begin(conn)?;
        let mut result=Vec::new();
        for (ticket_id,assignment_id,input_event_id,delivery_id) in pending_sources(&tx,workspace,limit)? {
            let (runtime,worker,merge_request_id):(String,String,Option<String>)=tx.query_row("SELECT json_extract(s.facts_json,'$.runtime_id'),json_extract(s.facts_json,'$.worker_id'),json_extract(s.facts_json,'$.merge_request_id') FROM notification_sources s JOIN notification_decisions d ON d.source_sequence=s.sequence WHERE d.workspace_id=?1 AND d.delivery_id=?2",params![workspace,delivery_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            result.push(TicketWorkerNotification{ticket_id,assignment_id,input_event_id,request_id:delivery_id.clone(),delivery_id,worker:RuntimeWorkerRef::new(runtime,worker),purpose:NotificationPurpose::Attention,merge_request_id});
        }
        tx.commit()?;Ok(result)
    })
}
fn worker_guard(
    conn: &Connection,
    workspace: &str,
    id: &str,
    target: &TicketWorkerNotificationTarget,
) -> Result<()> {
    let (runtime,worker):(String,String)=conn.query_row("SELECT json_extract(s.facts_json,'$.runtime_id'),json_extract(s.facts_json,'$.worker_id') FROM notification_sources s JOIN notification_decisions d ON d.source_sequence=s.sequence WHERE d.workspace_id=?1 AND d.delivery_id=?2 AND s.role='mr_worker' AND d.disposition='deliver'",params![workspace,id],|r|Ok((r.get(0)?,r.get(1)?)))?;
    require_current(conn, workspace, id)?;
    if target.worker != RuntimeWorkerRef::new(runtime, worker) {
        return Err(Error::WorkspacePermissionDenied(
            "Notification target differs from captured MR owner".into(),
        ));
    }
    let valid:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM worker_registry w JOIN workspace_runtime_bindings b ON b.workspace_id=w.workspace_id AND b.runtime_id=w.runtime_id WHERE w.workspace_id=?1 AND w.runtime_id=?2 AND w.worker_id=?3 AND b.binding_id=?4 AND b.revoked_at IS NULL AND NOT EXISTS(SELECT 1 FROM worker_removal_operations r WHERE r.workspace_id=w.workspace_id AND r.runtime_id=w.runtime_id AND r.worker_id=w.worker_id AND r.state IN ('executing','failed','succeeded')))",params![workspace,target.worker.runtime_id,target.worker.worker_id,target.authentication_binding_id],|r|r.get(0))?;
    if !valid {
        return Err(Error::WorkspacePermissionDenied(
            "Notification target binding is unavailable or revoked".into(),
        ));
    }
    Ok(())
}
fn worker_acknowledged(conn: &Connection, workspace: &str, id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM notification_acknowledgements WHERE workspace_id=?1 AND delivery_id=?2)",
        params![workspace, id], |row| row.get(0),
    )?)
}

pub(super) fn prepare_worker(
    store: &SqliteWorkspaceStore,
    workspace: &str,
    id: &str,
    content: &str,
    target: &TicketWorkerNotificationTarget,
) -> Result<String> {
    if content.is_empty() || content.len() > 262144 || content.contains('\0') {
        return Err(Error::InvalidInput(
            "Notification content must be nonempty, NUL-free and at most 262144 bytes".into(),
        ));
    }
    store.with_conn_mut(|conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        worker_guard(&tx,workspace,id,target)?;
        if worker_acknowledged(&tx,workspace,id)? { return Err(Error::RepositoryConflict("Worker notification already has Runtime acceptance; new send admission is closed".into())); }
        let saved:Option<(String,String)>=tx.query_row("SELECT content,target_json FROM notification_requests WHERE workspace_id=?1 AND delivery_id=?2",params![workspace,id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        let result=if let Some((saved,binding))=saved {
            if binding!=json(target)? { return Err(Error::RepositoryConflict("Prepared notification target binding changed".into())); }
            saved
        } else {tx.execute("INSERT INTO notification_requests VALUES(?1,?2,?3,?4)",params![workspace,id,content,json(target)?])?;content.to_owned()};
        tx.commit()?;Ok(result)
    })
}
/// Authorize a new Runtime send, not a historical receipt read. The Host must
/// additionally check live recipient policy before supply and immediately before
/// I/O. An ACK closes admission without erasing the pinned request or receipt.
pub(super) fn admit_worker_send(
    store: &SqliteWorkspaceStore,
    workspace: &str,
    id: &str,
    target: &TicketWorkerNotificationTarget,
) -> Result<Option<String>> {
    store.with_conn_mut(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        worker_guard(&tx, workspace, id, target)?;
        let (content, saved_target): (String, String) = tx.query_row(
            "SELECT content,target_json FROM notification_requests WHERE workspace_id=?1 AND delivery_id=?2",
            params![workspace, id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or_else(|| Error::RepositoryConflict("Worker notification send requires a persisted request".into()))?;
        if saved_target != json(target)? {
            return Err(Error::RepositoryConflict("Worker notification send target differs from prepared request".into()));
        }
        let content = if worker_acknowledged(&tx, workspace, id)? { None } else { Some(content) };
        tx.commit()?;
        Ok(content)
    })
}

pub(super) fn ack_worker(
    store: &SqliteWorkspaceStore,
    workspace: &str,
    id: &str,
    target: &TicketWorkerNotificationTarget,
) -> Result<()> {
    store.with_conn_mut(|conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Acceptance is evidence about the prepared target, even if responsibility changed during I/O.
        let saved:String=tx.query_row("SELECT target_json FROM notification_requests WHERE workspace_id=?1 AND delivery_id=?2",params![workspace,id],|r|r.get(0))?;
        if saved!=json(target)? {return Err(Error::RepositoryConflict("Acknowledgement target differs from prepared notification".into()));}
        tx.execute("INSERT OR IGNORE INTO notification_acknowledgements VALUES(?1,?2,?3)",params![workspace,id,saved])?;
        tx.commit()?;Ok(())
    })
}

#[cfg(test)]
#[path = "notification_registration_tests.rs"]
mod registration_tests;
