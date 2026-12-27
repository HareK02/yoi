//! Current Workspace Flow sources and their immutable, digest-addressed content.

use flow::{CompiledFlowDefinition, FlowSourceKind};
use server_api::ServerRequestContext;
use tokio_postgres::{Row, Transaction};
use uuid::Uuid;

use super::{catalog::PostgresCatalog, membership::workspace_access_in_transaction, unavailable};
use crate::{Error, Result, flow_source_failure::FlowSourceFailure, store::FlowSourceRecord};

const CURRENT: &str = "SELECT s.workspace_id,s.flow_id,s.name,s.path,c.content,s.content_digest,
                              s.created_at,s.updated_at
    FROM flow_sources s JOIN flow_source_contents c USING (workspace_id,flow_id,content_digest)
    WHERE s.workspace_id=$1";

impl PostgresCatalog {
    pub(crate) async fn with_flow_sources<T: Send>(
        &self,
        workspace: &str,
        context: &ServerRequestContext,
        owner_only: bool,
        operation: impl AsyncFnOnce(&Transaction<'_>) -> Result<T> + Send,
    ) -> Result<T> {
        self.pool().transact(async |tx| {
            if workspace.contains('\0') {
                return Err(Error::InvalidRecordId(workspace.to_owned()));
            }
            if let Some(source) = &context.runtime_source {
                let state: String = tx.query_opt(
                    "SELECT state FROM workspaces WHERE workspace_id=$1 FOR SHARE", &[&workspace],
                ).await.map_err(unavailable)?.ok_or_else(|| Error::InvalidRecordId(workspace.to_owned()))?
                    .try_get(0).map_err(unavailable)?;
                if state != "active" {
                    return Err(deleting());
                }
                super::worker_lifecycle::require_launch_binding(
                    tx, workspace, &source.runtime_id, &source.authentication_binding_id,
                ).await?;
                if let Some(worker) = &source.worker_id {
                    // Runtime identity is not authority to act as an arbitrary
                    // Worker. Pin its catalog membership and singleton lease.
                    super::worker_ticket::load_worker_origin(tx, workspace, &source.runtime_id,
                        worker, &source.authentication_binding_id, false).await?;
                }
            } else if let Some(actor) = &context.actor {
                if !workspace_access_in_transaction(tx, workspace, &actor.account_id).await? {
                    if super::membership::workspace_deleting_owner_in_transaction(
                        tx, workspace, &actor.account_id, &actor.user_id,
                    ).await? {
                        return Err(deleting());
                    }
                    return Err(Error::WorkspacePermissionDenied("Workspace membership required".into()));
                }
                if owner_only && tx.query_opt(
                    "SELECT 1 FROM workspaces WHERE workspace_id=$1 AND owner_account_id=$2",
                    &[&workspace, &actor.account_id.as_str()],
                ).await.map_err(unavailable)?.is_none() {
                    return Err(Error::WorkspacePermissionDenied("Workspace settings require the owner account".into()));
                }
            } else {
                return Err(Error::WorkspacePermissionDenied("authentication required".into()));
            }
            operation(tx).await
        }).await
    }

    pub(crate) async fn list_flow_sources_pg(
        tx: &Transaction<'_>,
        workspace: &str,
    ) -> Result<Vec<FlowSourceRecord>> {
        tx.query(
            &format!("{CURRENT} ORDER BY s.name COLLATE \"C\""),
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .iter()
        .map(read_source)
        .collect()
    }

    pub(crate) async fn get_flow_source_pg(
        tx: &Transaction<'_>,
        workspace: &str,
        flow_id: &str,
    ) -> Result<Option<FlowSourceRecord>> {
        if flow_id.contains('\0') {
            return Ok(None);
        }
        tx.query_opt(
            &format!("{CURRENT} AND s.flow_id=$2"),
            &[&workspace, &flow_id],
        )
        .await
        .map_err(unavailable)?
        .as_ref()
        .map(read_source)
        .transpose()
    }

    pub(crate) async fn resolve_flow_source_pg(
        tx: &Transaction<'_>,
        workspace: &str,
        name: &str,
    ) -> Result<(String, String, CompiledFlowDefinition)> {
        let row = tx.query_opt(
            "SELECT s.flow_id,s.content_digest,c.definition_json
             FROM flow_sources s LEFT JOIN flow_source_contents c USING (workspace_id,flow_id,content_digest)
             WHERE s.workspace_id=$1 AND s.name=$2", &[&workspace, &name],
        ).await.map_err(unavailable)?.ok_or(FlowSourceFailure::SelectorNotFound)?;
        let definition: Option<&str> = row.try_get(2).map_err(unavailable)?;
        let definition = definition.ok_or(FlowSourceFailure::SelectedContentMissing)?;
        let definition =
            serde_json::from_str(definition).map_err(|e| Error::Store(e.to_string()))?;
        Ok((
            row.try_get(0).map_err(unavailable)?,
            row.try_get(1).map_err(unavailable)?,
            definition,
        ))
    }

    pub(crate) async fn put_flow_source_pg(
        tx: &Transaction<'_>,
        workspace: &str,
        path: &str,
        content: &str,
        definition: &CompiledFlowDefinition,
        now: &str,
    ) -> Result<FlowSourceRecord> {
        let name = &definition.name;
        let digest = &definition.content_digest;
        let proposed_id = Uuid::now_v7().to_string();
        // The uniqueness claim and the row lock linearize writers to one slug,
        // including concurrent first creation. Distinct slugs do not share a write lock.
        let inserted = tx.execute(
            "INSERT INTO flow_sources (workspace_id,flow_id,name,path,content_digest,created_at,updated_at)
             VALUES ($1,$2,$3,$4,$5,$6,$6) ON CONFLICT (workspace_id,name) DO NOTHING",
            &[&workspace, &proposed_id, name, &path, digest, &now],
        ).await.map_err(unavailable)? != 0;
        let flow_id: String = if inserted {
            proposed_id
        } else {
            let row = tx.query_one(
                "SELECT flow_id,content_digest FROM flow_sources WHERE workspace_id=$1 AND name=$2 FOR UPDATE",
                &[&workspace, name],
            ).await.map_err(unavailable)?;
            let id: String = row.try_get(0).map_err(unavailable)?;
            if row.try_get::<_, &str>(1).map_err(unavailable)? == digest {
                return Self::get_flow_source_pg(tx, workspace, &id)
                    .await?
                    .ok_or_else(|| Error::Store("saved Flow source missing".into()));
            }
            id
        };
        let definition_json =
            serde_json::to_string(definition).map_err(|e| Error::Store(e.to_string()))?;
        tx.execute(
            "INSERT INTO flow_source_contents (workspace_id,flow_id,content_digest,content,definition_json,created_at)
             VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (workspace_id,flow_id,content_digest) DO NOTHING",
            &[&workspace,&flow_id,digest,&content.as_bytes(),&definition_json,&now],
        ).await.map_err(unavailable)?;
        if !inserted {
            tx.execute(
                "UPDATE flow_sources SET path=$3,content_digest=$4,updated_at=$5 WHERE workspace_id=$1 AND flow_id=$2",
                &[&workspace,&flow_id,&path,digest,&now],
            ).await.map_err(unavailable)?;
        }
        Self::get_flow_source_pg(tx, workspace, &flow_id)
            .await?
            .ok_or_else(|| Error::Store("saved Flow source missing".into()))
    }
}

fn deleting() -> Error {
    ticket::TicketError::Conflict("Workspace is deleting and no longer accepts requests".into())
        .into()
}

fn read_source(row: &Row) -> Result<FlowSourceRecord> {
    Ok(FlowSourceRecord {
        workspace_id: row.try_get(0).map_err(unavailable)?,
        flow_id: row.try_get(1).map_err(unavailable)?,
        source_kind: FlowSourceKind::Workspace,
        name: row.try_get(2).map_err(unavailable)?,
        path: row.try_get(3).map_err(unavailable)?,
        content: String::from_utf8(row.try_get(4).map_err(unavailable)?)
            .map_err(|_| Error::Store("stored Flow source is not valid UTF-8".into()))?,
        content_digest: row.try_get(5).map_err(unavailable)?,
        created_at: row.try_get(6).map_err(unavailable)?,
        updated_at: row.try_get(7).map_err(unavailable)?,
    })
}
