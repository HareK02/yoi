//! Authorized read of Ticket-owned facts persisted by the PostgreSQL writer.
//! This is not the browser detail response: Workspace-owned relations, MR
//! evidence, worker references and conversation projections have other owners.

use std::collections::BTreeMap;

use serde::Deserialize;
use server_api::RequestActor;
use ticket::{TicketCaseHistoryEntry, TicketError, TicketState, TicketTarget};

use super::{require_workspace_access, unavailable};
use crate::{Error, Result, worker_source::PostgresCatalog};

#[derive(Debug, Deserialize)]
pub(crate) struct TicketCore {
    pub(crate) id: String,
    pub(crate) resource_key: String,
    pub(crate) title: String,
    pub(crate) state: TicketState,
    pub(crate) priority: String,
    pub(crate) created_by: Option<String>,
    pub(crate) created_at: Option<String>,
    pub(crate) updated_at: Option<String>,
    pub(crate) readiness: Option<String>,
    pub(crate) queued_by: Option<String>,
    pub(crate) queued_at: Option<String>,
    pub(crate) resolution: Option<String>,
    pub(crate) risk_flags: Vec<String>,
    pub(crate) targets: Vec<TicketTarget>,
    pub(crate) initial_post: StoredEvent,
    pub(crate) events: Vec<StoredEvent>,
    pub(crate) closure_operation_key: Option<String>,
    pub(crate) case_history: Vec<TicketCaseHistoryEntry>,
    missing_repository: Option<String>,
}

/// Store facts, before author/reference and conversation projection.
#[derive(Debug, Deserialize)]
pub(crate) struct StoredEvent {
    pub(crate) event_ref: String,
    pub(crate) kind: String,
    pub(crate) author: Option<String>,
    pub(crate) at: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) from_state: Option<String>,
    pub(crate) to_state: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) state_field: Option<String>,
    pub(crate) heading: Option<String>,
    pub(crate) body: String,
    pub(crate) edited_at: Option<String>,
    pub(crate) edited_by: Option<String>,
    pub(crate) attributes: BTreeMap<String, String>,
}

impl PostgresCatalog {
    pub(crate) async fn read_ticket_core(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
    ) -> Result<TicketCore> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                // Resolve and materialize in one statement snapshot after the
                // authority locks. Never mix event/body, targets or case facts
                // from different committed states under READ COMMITTED.
                let row = tx
                    .query_opt(READ_TICKET_CORE, &[&workspace, &reference])
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(|| TicketError::NotFound(reference.to_owned()))?;
                let encoded: &str = row.try_get(0).map_err(unavailable)?;
                let core: TicketCore = serde_json::from_str(encoded)
                    .map_err(|_| Error::Store("incomplete or invalid stored Ticket core".into()))?;
                if let Some(repository) = &core.missing_repository {
                    return Err(Error::UnknownRepository(repository.clone()));
                }
                if core.initial_post.kind != "comment" {
                    return Err(Error::Store("invalid stored Ticket initial post".into()));
                }
                Ok(core)
            })
            .await
    }
}

// As with SQLite, a distinct ID, slug or resource key collision is not a
// unique reference. There is no legacy Objective import path in this catalog.
const READ_TICKET_CORE: &str = r#"
WITH candidates AS (
    SELECT ticket_id FROM typed_tickets WHERE workspace_id=$1 AND (ticket_id=$2 OR slug=$2)
    UNION SELECT resource_id FROM workspace_resource_keys
        WHERE workspace_id=$1 AND resource_kind='ticket' AND resource_key=$2
    LIMIT 2
), selected AS (
    SELECT t.* FROM candidates c JOIN typed_tickets t ON t.ticket_id=c.ticket_id
    WHERE t.workspace_id=$1 AND (SELECT count(*) FROM candidates)=1
), events AS (
    SELECT e.event_index, to_jsonb(e) || jsonb_build_object('attributes', COALESCE((
        SELECT jsonb_object_agg(a.key,a.value) FROM typed_ticket_event_attributes a
        WHERE a.workspace_id=$1 AND a.ticket_id=e.ticket_id AND a.event_index=e.event_index
    ), '{}'::jsonb)) AS fact
    FROM selected t JOIN typed_ticket_events e ON e.ticket_id=t.ticket_id
    WHERE e.workspace_id=$1 AND NOT e.archived
), targets AS (
    SELECT x.ordinal, x.repository_key, x.ref_selector, x.access, r.repository_id
    FROM selected t JOIN typed_ticket_targets x ON x.ticket_id=t.ticket_id
    LEFT JOIN repositories r ON r.workspace_id=x.workspace_id AND r.repository_key=x.repository_key
    WHERE x.workspace_id=$1
)
SELECT jsonb_build_object(
    'id', t.ticket_id,
    'resource_key', (SELECT resource_key FROM workspace_resource_keys
        WHERE workspace_id=$1 AND resource_kind='ticket' AND resource_id=t.ticket_id),
    'title',t.title, 'state',t.workflow_state, 'priority',t.priority, 'created_by',t.created_by,
    'created_at',t.created_at, 'updated_at',t.updated_at, 'readiness',t.readiness,
    'queued_by',t.queued_by, 'queued_at',t.queued_at, 'resolution',t.resolution,
    'risk_flags', COALESCE((SELECT jsonb_agg(risk_flag ORDER BY ordinal) FROM typed_ticket_risk_flags
        WHERE workspace_id=$1 AND ticket_id=t.ticket_id), '[]'::jsonb),
    'targets', COALESCE((SELECT jsonb_agg(jsonb_build_object(
        'repository_key',repository_key,'ref_selector',ref_selector,'access',access
    ) ORDER BY ordinal) FROM targets), '[]'::jsonb),
    'missing_repository', (SELECT repository_key FROM targets WHERE repository_id IS NULL ORDER BY ordinal LIMIT 1),
    'initial_post', (SELECT fact FROM events WHERE event_index=-1),
    'events', COALESCE((SELECT jsonb_agg(fact ORDER BY event_index) FROM events WHERE event_index>=0), '[]'::jsonb),
    'closure_operation_key', (SELECT closure_operation_key FROM typed_ticket_case_metadata
        WHERE workspace_id=$1 AND ticket_id=t.ticket_id),
    'case_history', COALESCE((SELECT jsonb_agg(judgment_json::jsonb ORDER BY ordinal)
        FROM typed_ticket_case_history WHERE workspace_id=$1 AND ticket_id=t.ticket_id), '[]'::jsonb)
)::text FROM selected t
"#;
