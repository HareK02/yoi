//! The ordinary receipt operations share Ticket admission and the catalog
//! transaction used by other Ticket effects. A receipt grants no access.

use serde::Deserialize;
use server_api::{
    TicketImplementationResultReceipt as Receipt, TicketImplementationResultRequest as Request,
};
use tokio_postgres::Row;

use super::*;
use crate::store::implementation_result::{decode_result_request, encode_result_request};

const READ: &str = "ticket.implementation_result.read";
const WRITE: &str = "ticket.implementation_result.write";

fn missing() -> Error {
    Error::InvalidInput("Implementation result not found in this Ticket".into())
}

impl PostgresCatalog {
    pub(crate) async fn read_ticket_implementation_result(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: String,
        result_id: String,
    ) -> Result<Receipt> {
        self.classification(
            workspace,
            actor,
            false,
            move |_, tx, workspace, admission| {
                Box::pin(async move {
                    let ticket =
                        resolve_ticket_id(tx, workspace, &reference, HideAsNotFound).await?;
                    admission
                        .require(tx, workspace, &[(READ, Some(&ticket))])
                        .await?;
                    if result_id.contains('\0') {
                        return Err(missing());
                    }
                    let row = tx
                        .query_opt(
                            "SELECT request_json,created_at FROM ticket_implementation_results
                     WHERE workspace_id=$1 AND ticket_id=$2 AND result_id=$3",
                            &[&workspace, &ticket, &result_id],
                        )
                        .await
                        .map_err(unavailable)?
                        .ok_or_else(missing)?;
                    Ok(Receipt {
                        result_id,
                        ticket_id: ticket,
                        request: decode_result_request(row.try_get(0).map_err(unavailable)?)?,
                        created_at: row.try_get(1).map_err(unavailable)?,
                    })
                })
            },
        )
        .await
    }

    pub(crate) async fn record_ticket_implementation_result(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: String,
        request: Request,
    ) -> Result<Receipt> {
        let TicketClassificationActor::Worker(source) = actor else {
            return Err(Error::WorkspacePermissionDenied(
                "Implementation results require an authenticated Runtime Worker".into(),
            ));
        };
        let worker = TicketClassificationActor::worker_ref(source)?;
        self.classification(
            workspace,
            actor,
            false,
            move |_, tx, workspace, admission| {
                Box::pin(async move {
                    let ticket =
                        resolve_ticket_id(tx, workspace, &reference, HideAsNotFound).await?;
                    admission
                        .require(tx, workspace, &[(WRITE, Some(&ticket))])
                        .await?;
                    record(tx, workspace, &ticket, &worker, request).await
                })
            },
        )
        .await
    }
}

async fn record(
    tx: &Transaction<'_>,
    workspace: &str,
    ticket: &str,
    worker: &RuntimeWorkerRef,
    request: Request,
) -> Result<Receipt> {
    let encoded = encode_result_request(&request)?;
    // Serialize only matching workspace/operation keys, including replays
    // against a different Ticket. The unique key remains the storage backstop.
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(
            json_build_array('ticket-implementation-result', $1::text, $2::text)::text, 0))",
        &[&workspace, &request.operation_key],
    )
    .await
    .map_err(unavailable)?;
    if let Some(row) = tx
        .query_opt(
            "SELECT result_id,ticket_id,request_json,runtime_id,worker_id,created_at
         FROM ticket_implementation_results WHERE workspace_id=$1 AND operation_key=$2",
            &[&workspace, &request.operation_key],
        )
        .await
        .map_err(unavailable)?
    {
        return replay(row, ticket, worker, request);
    }
    if let Some(mr) = &request.merge_request
        && !retained_mr_evidence(tx, workspace, ticket, mr).await?
    {
        return Err(Error::InvalidInput(
            "MR/source reference does not identify retained evidence for this Ticket".into(),
        ));
    }
    let result_id = uuid::Uuid::now_v7().to_string();
    let created_at = chrono::Utc::now().to_rfc3339();
    // Its AFTER INSERT trigger captures the settled, no-recipient fact in
    // this transaction. Replays never enter the trigger or a delivery path.
    tx.execute(
        "INSERT INTO ticket_implementation_results
            (workspace_id,ticket_id,operation_key,result_id,runtime_id,worker_id,request_json,created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
        &[&workspace, &ticket, &request.operation_key, &result_id,
          &worker.runtime_id, &worker.worker_id, &encoded, &created_at],
    ).await.map_err(unavailable)?;
    Ok(Receipt {
        result_id,
        ticket_id: ticket.into(),
        request,
        created_at,
    })
}

fn replay(row: Row, ticket: &str, worker: &RuntimeWorkerRef, request: Request) -> Result<Receipt> {
    if row.try_get::<_, &str>(1).map_err(unavailable)? != ticket
        || decode_result_request(row.try_get(2).map_err(unavailable)?)? != request
        || row.try_get::<_, &str>(3).map_err(unavailable)? != worker.runtime_id
        || row.try_get::<_, &str>(4).map_err(unavailable)? != worker.worker_id
    {
        return Err(Error::RepositoryConflict(
            "Implementation result operation key was used for different input or source".into(),
        ));
    }
    Ok(Receipt {
        result_id: row.try_get(0).map_err(unavailable)?,
        ticket_id: ticket.into(),
        request,
        created_at: row.try_get(5).map_err(unavailable)?,
    })
}

async fn retained_mr_evidence(
    tx: &Transaction<'_>,
    workspace: &str,
    ticket: &str,
    mr: &server_api::MergeRequestReviewSubject,
) -> Result<bool> {
    if mr.merge_request_id.contains('\0') || mr.subject_ref.contains('\0') {
        return Ok(false);
    }
    if tx
        .query_opt(
            "SELECT 1 FROM merge_request_ticket_relations
         WHERE workspace_id=$1 AND ticket_id=$2 AND merge_request_id=$3 FOR SHARE",
            &[&workspace, &ticket, &mr.merge_request_id],
        )
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return Ok(false);
    }
    if tx
        .query_opt(
            "SELECT 1 FROM merge_request_source_observations
         WHERE workspace_id=$1 AND merge_request_id=$2 AND subject_ref=$3 LIMIT 1",
            &[&workspace, &mr.merge_request_id, &mr.subject_ref],
        )
        .await
        .map_err(unavailable)?
        .is_some()
    {
        return Ok(true);
    }
    // Decode retained text, not jsonb: old payloads can contain escaped NULs
    // in unrelated fields. Evidence is not required to be today's source.
    #[derive(Deserialize)]
    struct SubjectRefs {
        subject_ref: Option<String>,
        approved_source_ref: Option<String>,
    }
    for row in tx.query(
        "SELECT payload_json FROM merge_request_thread_events WHERE workspace_id=$1 AND merge_request_id=$2",
        &[&workspace, &mr.merge_request_id],
    ).await.map_err(unavailable)? {
        let refs: SubjectRefs = serde_json::from_str(row.try_get(0).map_err(unavailable)?)
            .map_err(|_| Error::Store("Invalid retained MR evidence payload".into()))?;
        if [refs.subject_ref, refs.approved_source_ref].iter().flatten().any(|e| e == &mr.subject_ref) {
            return Ok(true);
        }
    }
    Ok(false)
}
