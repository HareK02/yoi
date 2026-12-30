//! Product adapter for ToolCall and Service Ticket and Data operations. The shared Plugin
//! invocation owner retains Worker, pin and ledger authority through commit.
use super::*;
use crate::{
    plugin_receipt::InvocationRecord,
    worker_source::{PostgresCatalog, postgres_plugin_data as pg},
};
use ticket::{TicketTarget, TicketTargetAccess};
use tokio_postgres::Transaction;

pub(in crate::server::plugin_host) async fn execute(
    catalog: &Arc<PostgresCatalog>,
    source: ServerRuntimeSource,
    workspace: String,
    request: PluginHostRequest,
    service_lease: Option<server_api::PluginServiceLease>,
) -> std::result::Result<PluginHostResponse, PluginHostError> {
    let (invocation_id, selector, action) = data_request(request)?;
    let settles_write = matches!(action, Action::Mutate(..) | Action::List(..));
    catalog
        .with_plugin_ticket_invocation_authority(
            workspace,
            source,
            invocation_id,
            service_lease,
            (selector, action.access()),
            move |tx, record, admitted, ticket_id| {
                Box::pin(async move { apply(tx, record, admitted, ticket_id, action).await })
            },
        )
        .await
        .map_err(|error| {
            // A lost COMMIT acknowledgement is not proof that the write (or
            // cursor issuance) did not happen. Do not retry here.
            let unknown = settles_write && matches!(error, Error::DbOperationOutcomeUnknown);
            let mut mapped = policy::map_error(error);
            if unknown {
                mapped.effect = PluginEffectObservation::Indeterminate;
            }
            mapped
        })
}

async fn apply(
    tx: &Transaction<'_>,
    record: InvocationRecord,
    admitted: policy::AdmittedPluginOperation,
    ticket_id: String,
    action: Action,
) -> crate::Result<PluginHostResponse> {
    if !access_granted(&admitted, action.access()) {
        return Err(policy::failure(PluginHostErrorCode::NotFound));
    }
    let now = now_ms();
    if record.cancelled {
        return Err(policy::failure(PluginHostErrorCode::Cancelled));
    }
    if !matches!(action, Action::Lookup(..)) {
        store::active(&record, now)?;
    }
    if let Some(collection) = action.collection() {
        let write = action.access() == PluginTicketAccess::ExtensionWrite;
        if !collection_granted(&admitted, collection, write) {
            return Err(policy::failure(PluginHostErrorCode::Denied));
        }
        schema(&admitted, collection)?;
    }
    let pin = pg::DataPin {
        installation_id: admitted.pin.installation_id(),
        artifact_digest: admitted.pin.artifact_digest(),
        package_digest: admitted.pin.package_digest(),
    };
    match action {
        Action::Resolve(_) => Ok(PluginHostResponse::TicketResolved { ticket_id }),
        Action::Read => {
            if !admitted
                .pin
                .projection()
                .grants
                .contains(&crate::plugin_plan::PluginGrant::TicketRead)
            {
                return Err(policy::failure(PluginHostErrorCode::Denied));
            }
            Ok(PluginHostResponse::TicketRead {
                snapshot: read_ticket(tx, &record.workspace_id, &ticket_id).await?,
            })
        }
        Action::Get(address) => Ok(PluginHostResponse::DataCell {
            cell: pg::get(
                tx,
                &record,
                &store::namespace(&record, &ticket_id, &address),
                &pin,
                &address.key,
                now,
            )
            .await?,
        }),
        Action::Mutate(address, operation_key, mutation) => {
            validate_value(schema(&admitted, &address.collection)?, &mutation)?;
            let ns = store::namespace(&record, &ticket_id, &address);
            let receipt = pg::mutate(
                tx,
                &record,
                &ns,
                &pin,
                &address.key,
                &operation_key,
                &mutation,
                now,
                effect_key_exists,
            )
            .await?;
            Ok(PluginHostResponse::DataMutated { receipt })
        }
        Action::List(collection, cursor, limit) => {
            let ns = store::Namespace {
                workspace_id: record.workspace_id.clone(),
                installation_id: record.installation_id.clone(),
                ticket_id,
                collection,
            };
            Ok(PluginHostResponse::DataListed {
                page: pg::list(tx, &record, &ns, &pin, cursor.as_deref(), limit, now).await?,
            })
        }
        Action::Lookup(address, key) => Ok(PluginHostResponse::DataMutationLookup {
            outcome: pg::lookup_mutation(
                tx,
                &record,
                &store::namespace(&record, &ticket_id, &address),
                &pin,
                &address.key,
                &key,
                now,
                effect_key_exists,
            )
            .await?,
        }),
    }
}

// Only called under the canonical invocation lock and the shared operation-key
// guard acquired by the Data store. Expired and pending effect keys both count.
async fn effect_key_exists(
    tx: &Transaction<'_>,
    record: &InvocationRecord,
    key: &str,
) -> crate::Result<bool> {
    crate::plugin_receipt::postgres::InvocationLedger::new(tx)
        .await?
        .has_effect_key(record, key)
        .await
}

fn pg_unavailable(_error: tokio_postgres::Error) -> Error {
    policy::failure(PluginHostErrorCode::Unavailable)
}

async fn read_ticket(
    tx: &Transaction<'_>,
    workspace: &str,
    ticket_id: &str,
) -> crate::Result<PluginTicketSnapshot> {
    let row = tx
        .query_opt(
            "SELECT t.title,t.workflow_state,e.body FROM typed_tickets t JOIN typed_ticket_events e
         ON e.workspace_id=t.workspace_id AND e.ticket_id=t.ticket_id AND e.event_index=-1
         WHERE t.workspace_id=$1 AND t.ticket_id=$2 AND NOT e.archived",
            &[&workspace, &ticket_id],
        )
        .await
        .map_err(pg_unavailable)?
        .ok_or_else(|| policy::failure(PluginHostErrorCode::NotFound))?;
    let title: String = row.try_get(0).map_err(pg_unavailable)?;
    let status: String = row.try_get(1).map_err(pg_unavailable)?;
    let body: String = row.try_get(2).map_err(pg_unavailable)?;
    let targets = tx
        .query(
            "SELECT repository_key,ref_selector,access FROM typed_ticket_targets
         WHERE workspace_id=$1 AND ticket_id=$2 ORDER BY ordinal",
            &[&workspace, &ticket_id],
        )
        .await
        .map_err(pg_unavailable)?;
    let targets = targets
        .into_iter()
        .map(|row| {
            let access: &str = row.try_get(2).map_err(pg_unavailable)?;
            Ok(TicketTarget {
                repository_key: row.try_get(0).map_err(pg_unavailable)?,
                ref_selector: row.try_get(1).map_err(pg_unavailable)?,
                access: match access {
                    "read_only" => TicketTargetAccess::ReadOnly,
                    "read_write" => TicketTargetAccess::ReadWrite,
                    _ => return Err(policy::failure(PluginHostErrorCode::Unavailable)),
                },
            })
        })
        .collect::<crate::Result<Vec<_>>>()?;
    let digest = ticket::ticket_content_digest_for_parts(ticket_id, &title, &body, &targets);
    ticket_snapshot(title, &status, body, digest)
}

#[cfg(all(test, feature = "postgres-catalog-validation"))]
#[path = "server_plugin_data_postgres_tests.rs"]
mod tests;
