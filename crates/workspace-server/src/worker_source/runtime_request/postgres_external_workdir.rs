//! External grant inspection uses the same catalog authority as Repository
//! Workdir attachments. Retired receipts cannot admit live operations.

use server_api::{ExternalWorkdirGrantResponse, RequestActor};
use tokio_postgres::{Row, Transaction};

use super::{catalog::PostgresCatalog, membership::workspace_access_in_transaction, unavailable};
use crate::{
    Error, Result,
    external_workdir_connection_observations::{ConnectionObservation, decode},
    store::ExternalWorkdirGrantRecord,
};

pub(crate) enum ExternalGrantInspection {
    Missing,
    NotCreator {
        retired: bool,
    },
    Live {
        grant: ExternalWorkdirGrantRecord,
        cleanup_state: String,
        cleanup_document: Option<String>,
        observations: Result<Vec<ConnectionObservation>>,
    },
    Retired {
        response: ExternalWorkdirGrantResponse,
        observations: Result<Vec<ConnectionObservation>>,
    },
}

impl PostgresCatalog {
    pub(crate) async fn inspect_external_workdir_grant(
        &self,
        workspace: &str,
        grant: &str,
        actor: &RequestActor,
    ) -> Result<ExternalGrantInspection> {
        self.pool()
            .transact(async |tx| {
                if !workspace_access_in_transaction(tx, workspace, &actor.account_id).await? {
                    return Err(Error::WorkspacePermissionDenied(
                        "Workspace membership required".into(),
                    ));
                }
                inspect_on(tx, workspace, grant, &actor.account_id).await
            })
            .await
    }
}

async fn inspect_on(
    tx: &Transaction<'_>,
    workspace: &str,
    grant_id: &str,
    account: &str,
) -> Result<ExternalGrantInspection> {
    use ExternalGrantInspection::*;
    // If retirement already holds the row, the live lookup either locks the
    // same grant or waits for its deletion before falling through to the receipt.
    let creator = tx
        .query_opt(
            "SELECT created_by FROM external_workdir_grants
             WHERE workspace_id=$1 AND grant_id=$2 FOR SHARE",
            &[&workspace, &grant_id],
        )
        .await
        .map_err(unavailable)?;
    if let Some(row) = creator {
        if row.try_get::<_, &str>(0).map_err(unavailable)? != account {
            return Ok(NotCreator { retired: false });
        }
        let row = tx
            .query_one(
                "SELECT workdir_id, provider_instance_id, display_name, permissions, created_at,
                    expires_at, generation, status, updated_at, cleanup_state, cleanup_error
             FROM external_workdir_grants WHERE workspace_id=$1 AND grant_id=$2",
                &[&workspace, &grant_id],
            )
            .await
            .map_err(unavailable)?;
        let grant = ExternalWorkdirGrantRecord {
            grant_id: grant_id.to_owned(),
            workspace_id: workspace.to_owned(),
            workdir_id: row.try_get("workdir_id").map_err(unavailable)?,
            provider_instance_id: row.try_get("provider_instance_id").map_err(unavailable)?,
            display_name: row.try_get("display_name").map_err(unavailable)?,
            permissions: row.try_get("permissions").map_err(unavailable)?,
            created_by: account.to_owned(),
            created_at: row.try_get("created_at").map_err(unavailable)?,
            expires_at: row.try_get("expires_at").map_err(unavailable)?,
            generation: u64::try_from(row.try_get::<_, i64>("generation").map_err(unavailable)?)
                .map_err(|_| {
                    Error::RegistryInconsistency("Invalid External Workdir generation".into())
                })?,
            status: row.try_get("status").map_err(unavailable)?,
            updated_at: row.try_get("updated_at").map_err(unavailable)?,
            // This read never selects session admission credentials.
            session_credential_digest: None,
            reconnect_deadline_at: None,
        };
        let observations = tx.query(
            "SELECT o.grant_generation, o.connection_generation, o.closed_reason, o.failures_json
             FROM external_workdir_connection_observations o
             JOIN external_workdir_grants g ON g.workspace_id=o.workspace_id AND g.grant_id=o.grant_id
               AND g.provider_instance_id=o.provider_instance_id AND g.generation=o.grant_generation
             WHERE g.workspace_id=$1 AND g.grant_id=$2 ORDER BY o.observation_id",
            &[&workspace, &grant_id],
        ).await.map_err(unavailable).and_then(decode_rows);
        return Ok(Live {
            grant,
            cleanup_state: row.try_get("cleanup_state").map_err(unavailable)?,
            cleanup_document: row.try_get("cleanup_error").map_err(unavailable)?,
            observations,
        });
    }
    let creator = tx.query_opt(
        "SELECT created_by FROM external_workdir_cleanup_receipts WHERE workspace_id=$1 AND grant_id=$2",
        &[&workspace, &grant_id],
    ).await.map_err(unavailable)?;
    let Some(creator) = creator else {
        return Ok(Missing);
    };
    if creator.try_get::<_, &str>(0).map_err(unavailable)? != account {
        return Ok(NotCreator { retired: true });
    }
    let row = tx
        .query_one(
            "SELECT response_json, connection_history_json, cleanup_document, workdir_id
         FROM external_workdir_cleanup_receipts
         WHERE workspace_id=$1 AND grant_id=$2 AND created_by=$3",
            &[&workspace, &grant_id, &account],
        )
        .await
        .map_err(unavailable)?;
    let response: ExternalWorkdirGrantResponse =
        serde_json::from_str(row.try_get(0).map_err(unavailable)?).map_err(|_| {
            Error::RegistryInconsistency("External cleanup receipt cannot be read".into())
        })?;
    if response.workspace_id != workspace
        || response.grant_id != grant_id
        || response.working_directory_id != row.try_get::<_, &str>(3).map_err(unavailable)?
        || !matches!(response.status.as_str(), "expired" | "revoked")
        || response.cleanup_state != "completed"
    {
        return Err(Error::RegistryInconsistency(
            "External cleanup receipt identity changed".into(),
        ));
    }
    let observations = read_retired_observations(
        row.try_get(1).map_err(unavailable)?,
        row.try_get(2).map_err(unavailable)?,
        response.generation,
    );
    Ok(Retired {
        response,
        observations,
    })
}

fn decode_rows(rows: Vec<Row>) -> Result<Vec<ConnectionObservation>> {
    let mut observations = Vec::with_capacity(rows.len());
    for row in rows {
        observations.extend(decode(
            row.try_get(0).map_err(unavailable)?,
            row.try_get(1).map_err(unavailable)?,
            row.try_get(2).map_err(unavailable)?,
            row.try_get(3).map_err(unavailable)?,
        ));
    }
    Ok(observations)
}

fn read_retired_observations(
    raw: &str,
    cleanup: &str,
    generation: u64,
) -> Result<Vec<ConnectionObservation>> {
    #[derive(serde::Deserialize)]
    struct SavedObservation {
        grant_generation: i64,
        connection_generation: i64,
        closed_reason: String,
        failures_json: Option<String>,
    }
    let cleanup: serde_json::Value = serde_json::from_str(cleanup).map_err(|_| {
        Error::RegistryInconsistency("External Workdir cleanup evidence cannot be read".into())
    })?;
    if cleanup
        .pointer("/request/grant_generation")
        .and_then(serde_json::Value::as_u64)
        != Some(generation)
    {
        return Ok(Vec::new());
    }
    let entries: Vec<SavedObservation> = serde_json::from_str(raw).map_err(|_| {
        Error::RegistryInconsistency("External Workdir connection history cannot be read".into())
    })?;
    Ok(entries
        .into_iter()
        .filter_map(|entry| {
            let observation = decode(
                entry.grant_generation,
                entry.connection_generation,
                entry.closed_reason,
                entry.failures_json,
            )?;
            (observation.grant_generation == generation).then_some(observation)
        })
        .collect())
}
