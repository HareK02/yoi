//! Authorized read of Ticket-owned facts and graph from the shared PostgreSQL
//! catalog. MR, live Worker and conversation authorities are not part of this read.

use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;
use server_api::RequestActor;
use ticket::{
    TicketCaseHistoryEntry, TicketError, TicketParentLink, TicketReference, TicketRelation,
    TicketState, TicketTarget, WorkspaceTag, relation_view_from_records,
};

use super::{require_workspace_access, unavailable};
use crate::{Error, Result, records, worker_source::PostgresCatalog};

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
    pub(crate) parent_link: TicketParentLink,
    pub(crate) tags: Vec<WorkspaceTag>,
    pub(crate) artifacts: Vec<String>,
    pub(crate) related_workers: server_api::TicketRelatedWorkersResponse,
    relation_facts: Vec<RelationFact>,
    missing_repository: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RelationFact {
    record: TicketRelation,
    peer_id: String,
    peer_state: Option<TicketState>,
    peer_resource_key: Option<String>,
}

impl TicketCore {
    pub(crate) fn relations(&self) -> records::TicketRelationView {
        let states = self
            .relation_facts
            .iter()
            .filter_map(|fact| Some((fact.peer_id.clone(), fact.peer_state?)))
            .collect::<HashMap<_, _>>();
        let forward = self
            .relation_facts
            .iter()
            .map(|fact| fact.record.clone())
            .collect::<Vec<_>>();
        let keys = self
            .relation_facts
            .iter()
            .filter_map(|fact| Some((fact.peer_id.as_str(), fact.peer_resource_key.as_deref()?)))
            .collect::<HashMap<_, _>>();
        let resolve = |id: &str| keys.get(id).map(|key| (*key).to_owned());
        let mut view = records::ticket_relation_view_from_domain(relation_view_from_records(
            &self.id, &forward, &states,
        ));
        for edge in &mut view.outgoing {
            edge.target_resource_key = resolve(&edge.target);
        }
        for edge in &mut view.incoming {
            edge.source_resource_key = resolve(&edge.source_ticket);
        }
        for blocker in &mut view.blockers {
            blocker.blocking_resource_key = resolve(&blocker.blocking_ticket);
        }
        view
    }
}

/// Store facts, before author and conversation presentation.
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
    pub(crate) references: Vec<TicketReference>,
}

// Match the unparameterized Worker participation page in SQLite Ticket detail.
const DETAIL_RELATED_WORKERS_LIMIT: i64 = 50;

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
                // Resolve and materialize one statement snapshot after the
                // authority locks. Related case states, keys and links must
                // not come from different commits under READ COMMITTED.
                let row = tx
                    .query_opt(
                        include_str!("postgres_ticket_read.sql"),
                        &[&workspace, &reference, &DETAIL_RELATED_WORKERS_LIMIT],
                    )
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
                if core.parent_link.observation.parent_ticket_id.as_deref()
                    != core
                        .parent_link
                        .parent
                        .as_ref()
                        .map(|parent| parent.id.as_str())
                {
                    return Err(Error::Store("incomplete stored Ticket parent link".into()));
                }
                Ok(core)
            })
            .await
    }
}
