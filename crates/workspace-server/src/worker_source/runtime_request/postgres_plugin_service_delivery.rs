//! Signed Service delivery only. No guest execution, effect dispatch, or nested
//! invocation capability is admitted here.

use super::*;
use crate::plugin_receipt::{InvocationRecord, postgres::InvocationLedger};
use server_api::{
    PluginConsumer, PluginServiceEventResult as Disposition, PluginServiceFailure,
    PluginServiceFailureAttachment, PluginServicePauseReason as Pause, PluginServiceResponse,
    PluginTicketEventEnvelope,
};
use sha2::{Digest, Sha256};
use tokio_postgres::Row;

const ATTEMPT_TIMEOUT_MS: i64 = 30_000;

fn fail(code: PluginHostErrorCode) -> crate::Error {
    failure(code)
}
fn conflict() -> crate::Error {
    fail(PluginHostErrorCode::Conflict)
}
fn denied() -> crate::Error {
    fail(PluginHostErrorCode::Denied)
}

/// This unlocked read selects a candidate immutable scope, never a lease or
/// authority decision. The consumer must be fenced after Plugin admission.
pub(in super::super) async fn selection(
    origin: &BoundWorkerPolicyEffect<'_, '_>,
    id: &str,
) -> Result<(String, String, String)> {
    if !service::valid(id, 512) {
        return Err(fail(PluginHostErrorCode::InvalidInput));
    }
    let worker = origin.worker();
    let row = origin
        .transaction()
        .query_opt(
            "SELECT plan_id,installation_id,service_name FROM plugin_service_consumers
         WHERE workspace_id=$1 AND consumer_id=$2 AND runtime_id=$3 AND worker_id=$4",
            &[
                &origin.workspace(),
                &id,
                &worker.runtime_id,
                &worker.worker_id,
            ],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(denied)?;
    Ok((
        row.try_get(0).map_err(unavailable)?,
        row.try_get(1).map_err(unavailable)?,
        row.try_get(2).map_err(unavailable)?,
    ))
}

async fn now(tx: &Transaction<'_>) -> Result<i64> {
    tx.query_one("SELECT plugin_service_now_ms()", &[])
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)
}

struct Fenced {
    consumer: service::Consumer,
    evidence: Option<String>,
    retry_base: u32,
}

async fn fence(
    tx: &Transaction<'_>,
    admitted: &AdmittedPluginOperation,
    name: &str,
    kinds: &[PluginTicketEventType],
    lease: &PluginServiceLease,
) -> Result<Fenced> {
    validate_lease(lease)?;
    let w = admitted.plan.plan.workspace_id();
    let row = tx.query_one(
        "SELECT consumer_id,runtime_id,worker_id,installation_id,plan_id,service_name,subscriptions_json,
            cursor,drain_through,pause_reason,current_sequence,current_event_id,invocation_id,
            attempt,retry_base,next_attempt_ms,lease_token,lease_until_ms,
            CASE WHEN octet_length(last_outcome_json)>$4 THEN '' ELSE last_outcome_json END AS evidence
         FROM plugin_service_fence($1,$2,$3)",
        &[&w,&lease.consumer_id,&lease.lease_token,&(service::MAX_OUTCOME_BYTES as i32)],
    ).await.map_err(owner_error)?;
    let decode_error = |_| fail(PluginHostErrorCode::Unavailable);
    let subscriptions =
        serde_json::from_str(row.try_get("subscriptions_json").map_err(unavailable)?)
            .map_err(decode_error)?;
    let pause = row
        .try_get::<_, Option<String>>("pause_reason")
        .map_err(unavailable)?
        .map(|s| serde_json::from_value(serde_json::Value::String(s)))
        .transpose()
        .map_err(decode_error)?;
    let c = service::Consumer {
        consumer_id: row.try_get("consumer_id").map_err(unavailable)?,
        workspace: w.into(),
        runtime_id: row.try_get("runtime_id").map_err(unavailable)?,
        worker_id: row.try_get("worker_id").map_err(unavailable)?,
        installation: row.try_get("installation_id").map_err(unavailable)?,
        plan_id: row.try_get("plan_id").map_err(unavailable)?,
        service: row.try_get("service_name").map_err(unavailable)?,
        subscriptions,
        cursor: row.try_get("cursor").map_err(unavailable)?,
        drain_through: row.try_get("drain_through").map_err(unavailable)?,
        pause,
        current_sequence: row.try_get("current_sequence").map_err(unavailable)?,
        current_event_id: row.try_get("current_event_id").map_err(unavailable)?,
        invocation_id: row.try_get("invocation_id").map_err(unavailable)?,
        attempt: u32::try_from(row.try_get::<_, i32>("attempt").map_err(unavailable)?)
            .map_err(|_| fail(PluginHostErrorCode::Unavailable))?,
        next_attempt_ms: row.try_get("next_attempt_ms").map_err(unavailable)?,
        lease_token: row.try_get("lease_token").map_err(unavailable)?,
        lease_until_ms: row.try_get("lease_until_ms").map_err(unavailable)?,
    };
    let execution = admitted.plan.plan.execution();
    if c.runtime_id != execution.runtime_id
        || c.worker_id != execution.worker_id
        || c.installation != admitted.pin.installation_id()
        || c.plan_id != admitted.plan.plan_id
        || c.service != name
        || c.subscriptions != kinds
    {
        return Err(denied());
    }
    Ok(Fenced {
        consumer: c,
        evidence: row.try_get("evidence").map_err(unavailable)?,
        retry_base: u32::try_from(row.try_get::<_, i32>("retry_base").map_err(unavailable)?)
            .map_err(|_| fail(PluginHostErrorCode::Unavailable))?,
    })
}

#[derive(PartialEq, Eq)]
struct Head {
    sequence: i64,
    envelope: PluginTicketEventEnvelope,
}

const SELECT_HEAD: &str = "SELECT o.sequence,o.event_id,o.event_type,o.occurred_at,o.ticket_id,
    o.domain_event_ref,o.content_digest,o.correlation_id,o.causation_id
    FROM plugin_service_consumers c
    CROSS JOIN LATERAL (SELECT * FROM plugin_service_queue(c.workspace_id,c.cursor,c.subscriptions_json::jsonb)
        ORDER BY sequence LIMIT 1) h
    JOIN typed_ticket_service_outbox o ON o.workspace_id=c.workspace_id AND o.sequence=h.sequence AND o.event_id=h.event_id
    WHERE c.workspace_id=$1 AND c.consumer_id=$2 AND c.pause_reason IS NULL";

async fn head(tx: &Transaction<'_>, workspace: &str, consumer: &str) -> Result<Option<Head>> {
    tx.query_opt(SELECT_HEAD, &[&workspace, &consumer])
        .await
        .map_err(unavailable)?
        .map(|row| {
            let kind = match row.try_get::<_, &str>("event_type").map_err(unavailable)? {
                "changed" => PluginTicketEventType::Changed,
                "deleted" => PluginTicketEventType::Deleted,
                _ => return Err(fail(PluginHostErrorCode::Unavailable)),
            };
            Ok(Head {
                sequence: row.try_get("sequence").map_err(unavailable)?,
                envelope: PluginTicketEventEnvelope {
                    event_id: row.try_get("event_id").map_err(unavailable)?,
                    event_type: kind,
                    version: 1,
                    occurred_at: row.try_get("occurred_at").map_err(unavailable)?,
                    ticket_id: row.try_get("ticket_id").map_err(unavailable)?,
                    domain_event_ref: row.try_get("domain_event_ref").map_err(unavailable)?,
                    content_digest: row.try_get("content_digest").map_err(unavailable)?,
                    correlation_id: row.try_get("correlation_id").map_err(unavailable)?,
                    causation_id: row.try_get("causation_id").map_err(unavailable)?,
                    attempt: 0,
                },
            })
        })
        .transpose()
}

enum TicketAdmission {
    Allowed,
    Missing,
    Denied,
}

/// Authorize the exact canonical Ticket before the outbox/consumer locks;
/// Ticket producers take their row before allocating an outbox sequence.
async fn lock_ticket(
    origin: &BoundWorkerPolicyEffect<'_, '_>,
    head: &Head,
) -> Result<TicketAdmission> {
    let ticket = &head.envelope.ticket_id;
    let read = OperationAuthorizationRequest {
        operation: "ticket.read".into(),
        resource: PermissionResource::Ticket {
            workspace_id: origin.workspace().into(),
            ticket_id: ticket.clone(),
        },
    };
    read.validate()
        .map_err(|_| fail(PluginHostErrorCode::Unavailable))?;
    match origin.require_validated(&[read]).await {
        Ok(_) => (),
        Err(crate::Error::PluginHost(e)) if e.code == PluginHostErrorCode::Denied => {
            return Ok(TicketAdmission::Denied);
        }
        Err(crate::Error::WorkspacePermissionDenied(_)) => return Ok(TicketAdmission::Denied),
        Err(e) => return Err(e),
    }
    if head.envelope.event_type == PluginTicketEventType::Deleted {
        // Authorize only the retained metadata. Nested Ticket/Data requests
        // still need their own live Ticket/resource authorization.
        return Ok(TicketAdmission::Allowed);
    }
    let exists = origin
        .transaction()
        .query_opt(
            "SELECT 1 FROM typed_tickets WHERE workspace_id=$1 AND ticket_id=$2 FOR SHARE",
            &[&origin.workspace(), ticket],
        )
        .await
        .map_err(unavailable)?
        .is_some();
    Ok(if exists {
        TicketAdmission::Allowed
    } else {
        TicketAdmission::Missing
    })
}

async fn pause(
    tx: &Transaction<'_>,
    c: &service::Consumer,
    reason: Pause,
) -> Result<Option<PluginServiceResponse>> {
    pause_on_head(tx, c, reason, None).await
}

/// Keep the unfetched head as owner-only recovery evidence, not a delivery.
async fn pause_on_head(
    tx: &Transaction<'_>,
    c: &service::Consumer,
    reason: Pause,
    head: Option<&Head>,
) -> Result<Option<PluginServiceResponse>> {
    let encoded =
        serde_json::to_value(reason).map_err(|_| fail(PluginHostErrorCode::Unavailable))?;
    let reason = encoded
        .as_str()
        .ok_or_else(|| fail(PluginHostErrorCode::Unavailable))?;
    let unfetched = head.filter(|_| c.current_event_id.is_none());
    let event = unfetched.map(|h| h.envelope.event_id.as_str());
    let sequence = unfetched.map(|h| h.sequence);
    tx.execute("UPDATE plugin_service_consumers SET pause_reason=$3,blocked_event_id=$4,blocked_sequence=$5
        WHERE workspace_id=$1 AND consumer_id=$2", &[&c.workspace,&c.consumer_id,&reason,&event,&sequence])
        .await.map_err(unavailable)?;
    Ok(None)
}

async fn renew(tx: &Transaction<'_>, c: &service::Consumer, now: i64) -> Result<()> {
    ensure_live(c, now)?;
    tx.execute("UPDATE plugin_service_consumers SET lease_until_ms=$3 WHERE workspace_id=$1 AND consumer_id=$2",
        &[&c.workspace,&c.consumer_id,&(now + service::LEASE_MS)]).await.map_err(unavailable)?;
    Ok(())
}
fn ensure_live(c: &service::Consumer, now: i64) -> Result<()> {
    if c.lease_until_ms <= now {
        return Err(conflict());
    }
    Ok(())
}

struct Attempt {
    seq: i32,
    invocation: String,
    same_lease: bool,
    completion: Option<Vec<u8>>,
    disposition: Option<AttemptDisposition>,
}

#[derive(PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum AttemptDisposition {
    Ack,
    RetryAfter,
    Reject,
    Indeterminate,
}

fn attempt_row(row: Row) -> Result<Attempt> {
    Ok(Attempt {
        seq: row.try_get(0).map_err(unavailable)?,
        invocation: row.try_get(1).map_err(unavailable)?,
        same_lease: row.try_get(2).map_err(unavailable)?,
        completion: row.try_get(3).map_err(unavailable)?,
        disposition: row
            .try_get::<_, Option<String>>(4)
            .map_err(unavailable)?
            .map(|kind| serde_json::from_value(serde_json::Value::String(kind)))
            .transpose()
            .map_err(|_| fail(PluginHostErrorCode::Unavailable))?,
    })
}

async fn prior_attempt(
    tx: &Transaction<'_>,
    c: &service::Consumer,
    lease: &PluginServiceLease,
    event: &str,
) -> Result<Option<Attempt>> {
    tx.query_opt(
        "SELECT attempt,invocation_id,lease_digest=sha256(convert_to($4,'UTF8')),completion_fingerprint,disposition
         FROM plugin_service_delivery_attempts WHERE workspace_id=$1 AND consumer_id=$2 AND event_id=$3 AND attempt=$5",
        &[&c.workspace,&c.consumer_id,&event,&lease.lease_token,&(c.attempt as i32)],
    ).await.map_err(unavailable)?.map(attempt_row).transpose()
}

fn consumer(c: &service::Consumer, event: &str) -> PluginConsumer {
    PluginConsumer::Consumer {
        consumer_id: c.consumer_id.clone(),
        event_id: event.into(),
        export_name: c.service.clone(),
    }
}

/// Bind a finite nested Host operation to the presently executing native
/// attempt. The retained consumer and invocation rows alone are insufficient.
pub(in super::super) async fn lock_host_invocation(
    tx: &Transaction<'_>,
    admitted: &AdmittedPluginOperation,
    name: &str,
    kinds: &[PluginTicketEventType],
    lease: &PluginServiceLease,
    invocation_id: &str,
) -> Result<InvocationRecord> {
    let c = fence(tx, admitted, name, kinds, lease).await?.consumer;
    let event = c.current_event_id.as_deref().ok_or_else(denied)?;
    if c.pause.is_some()
        || c.current_sequence.is_none()
        || c.invocation_id.as_deref() != Some(invocation_id)
    {
        return Err(denied());
    }
    let attempt = prior_attempt(tx, &c, lease, event)
        .await?
        .ok_or_else(denied)?;
    if !attempt.same_lease || attempt.completion.is_some() || attempt.invocation != invocation_id {
        return Err(denied());
    }
    let mut record = InvocationLedger::new(tx)
        .await?
        .lock_service_delivery(
            &admitted.plan,
            &c.installation,
            &consumer(&c, event),
            invocation_id,
        )
        .await?;
    let now_ms = now(tx).await?;
    ensure_live(&c, now_ms)?;
    if c.next_attempt_ms <= now_ms {
        return Err(conflict());
    }
    crate::plugin_data::active(&record, now_ms)?;
    record.service_lease = Some(lease.clone());
    Ok(record)
}

/// None is an intentionally opaque committed pause (or an already paused
/// consumer). Never expose human diagnostics from the Worker Poll response.
pub(in super::super) async fn poll(
    origin: &BoundWorkerPolicyEffect<'_, '_>,
    admitted: &AdmittedPluginOperation,
    name: &str,
    kinds: &[PluginTicketEventType],
    lease: &PluginServiceLease,
) -> Result<Option<PluginServiceResponse>> {
    let tx = origin.transaction();
    let w = origin.workspace();
    let candidate = head(tx, w, &lease.consumer_id).await?;
    let ticket_admission = match &candidate {
        Some(h) => Some(lock_ticket(origin, h).await?),
        None => None,
    };
    tx.query_one("SELECT plugin_service_lock_outbox($1)", &[&w])
        .await
        .map_err(unavailable)?;
    let Fenced {
        consumer: c,
        evidence,
        retry_base,
    } = fence(tx, admitted, name, kinds, lease).await?;
    if c.pause.is_some() {
        return Ok(None);
    }
    tx.query_one(
        "SELECT plugin_service_prune($1,plugin_service_tail($1))",
        &[&w],
    )
    .await
    .map_err(owner_error)?;
    let pressure:Option<String> = tx.query_one(
        "SELECT plugin_service_backpressure(c) FROM plugin_service_consumers c WHERE workspace_id=$1 AND consumer_id=$2",
        &[&w,&c.consumer_id],
    ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
    let now_ms = now(tx).await?;
    ensure_live(&c, now_ms)?;
    let queue_full = match pressure.as_deref() {
        Some("retention_gap") => return pause(tx, &c, Pause::RetentionGap).await,
        Some("queue_full") => true,
        None => false,
        _ => return Err(fail(PluginHostErrorCode::Unavailable)),
    };
    let selected = head(tx, w, &c.consumer_id).await?;
    if let Some(event) = &c.current_event_id
        && !selected.as_ref().is_some_and(|h| {
            &h.envelope.event_id == event && Some(h.sequence) == c.current_sequence
        })
    {
        return pause(tx, &c, Pause::RetentionGap).await;
    }
    if selected != candidate {
        // The earlier Ticket check cannot authorize a different concurrent head.
        return Err(conflict());
    }
    let Some(mut h) = selected else {
        renew(tx, &c, now_ms).await?;
        return Ok(Some(PluginServiceResponse::Idle));
    };
    let reason = match ticket_admission {
        // Persist a definite policy refusal, but never turn a storage failure
        // into a decision. The policy result is for this exact fenced head.
        Some(TicketAdmission::Denied) => Some(Pause::Authorization),
        _ if queue_full => Some(Pause::QueueFull),
        Some(TicketAdmission::Missing) => Some(Pause::Authorization),
        Some(TicketAdmission::Allowed) => None,
        None => return Err(conflict()),
    };
    if let Some(reason) = reason {
        return pause_on_head(tx, &c, reason, Some(&h)).await;
    }
    let event = &h.envelope.event_id;
    let ledger = InvocationLedger::new(tx).await?;
    let consumer = consumer(&c, event);
    let record: InvocationRecord = if c.current_event_id.is_some() {
        let Some(last) = prior_attempt(tx, &c, lease, event).await? else {
            // Archive rows carry history, not positive native delivery provenance.
            return pause(tx, &c, Pause::Indeterminate).await;
        };
        if Some(&last.invocation) != c.invocation_id.as_ref() {
            return Err(conflict());
        }
        let record = ledger
            .lock_service_delivery(&admitted.plan, &c.installation, &consumer, &last.invocation)
            .await?;
        let now_ms = now(tx).await?;
        ensure_live(&c, now_ms)?;
        if ledger.service_effect_uncertain(&record, now_ms).await? {
            return pause(tx, &c, Pause::Indeterminate).await;
        }
        if last.completion.is_none() {
            // Never infer that a guest did not execute from a lost Poll/Complete
            // acknowledgement; do not redeliver an unconfirmed attempt.
            if !last.same_lease || c.next_attempt_ms <= now_ms {
                return pause(tx, &c, Pause::Indeterminate).await;
            }
            renew(tx, &c, now_ms).await?;
            return Ok(Some(PluginServiceResponse::Idle));
        }
        match last.disposition {
            Some(AttemptDisposition::RetryAfter) => (),
            // Only an audited Resume can cross a completed Reject. A retry
            // budget reset identifies the previously completed attempt.
            Some(AttemptDisposition::Reject) if retry_base == c.attempt => (),
            _ => return Err(conflict()),
        }
        if c.attempt - retry_base >= service::MAX_ATTEMPTS {
            return pause(tx, &c, Pause::AttemptsExhausted).await;
        }
        if c.next_attempt_ms > now_ms {
            renew(tx, &c, now_ms).await?;
            return Ok(Some(PluginServiceResponse::Idle));
        }
        // Complete does not carry an attempt number. A new attempt for this
        // event requires a different lease, not merely a new signed request.
        service::require_known_evidence_for_delivery(evidence)?;
        if last.same_lease {
            // Commit exact release evidence before the parked driver stops this
            // lifetime and observes diagnostics. Unknown attempts never get here.
            tx.execute(
                "INSERT INTO plugin_service_released_proofs (workspace_id,consumer_id,lease_token,released_at_ms)
                 VALUES($1,$2,$3,$4)",
                &[&w, &c.consumer_id, &lease.lease_token, &now_ms],
            ).await.map_err(unavailable)?;
            tx.execute(
                "UPDATE plugin_service_consumers SET lease_token=NULL, lease_until_ms=0
                 WHERE workspace_id=$1 AND consumer_id=$2",
                &[&w, &c.consumer_id],
            )
            .await
            .map_err(unavailable)?;
            return Ok(None);
        }
        record
    } else {
        if c.attempt != 0 || c.invocation_id.is_some() {
            return Err(conflict());
        }
        service::require_known_evidence_for_delivery(evidence)?;
        let Some(record) = ledger
            .begin_fresh_service(
                &admitted.plan,
                &c.installation,
                &consumer,
                now_ms,
                service::RETENTION_MS,
            )
            .await?
        else {
            // The ledger may outlive a pre-migration cursor disposition. An
            // existing invocation is not delivery provenance. Keep the exact
            // undisclosed head for manager recovery without attaching it.
            return pause_on_head(tx, &c, Pause::Indeterminate, Some(&h)).await;
        };
        record
    };
    let now_ms = now(tx).await?;
    ensure_live(&c, now_ms)?;
    let attempt =
        i32::try_from(c.attempt + 1).map_err(|_| fail(PluginHostErrorCode::Unavailable))?;
    tx.execute(
        "INSERT INTO plugin_service_delivery_attempts (workspace_id,consumer_id,event_id,attempt,invocation_id,lease_digest)
         VALUES($1,$2,$3,$4,$5,sha256(convert_to($6,'UTF8')))",
        &[&w,&c.consumer_id,event,&attempt,&record.invocation_id,&lease.lease_token],
    ).await.map_err(unavailable)?;
    tx.execute(
        "UPDATE plugin_service_consumers SET current_sequence=$3,current_event_id=$4,invocation_id=$5,
            attempt=$6,next_attempt_ms=$7,lease_until_ms=$8 WHERE workspace_id=$1 AND consumer_id=$2",
        &[&w,&c.consumer_id,&h.sequence,event,&record.invocation_id,&attempt,&(now_ms + ATTEMPT_TIMEOUT_MS),&(now_ms + service::LEASE_MS)],
    ).await.map_err(unavailable)?;
    h.envelope.attempt = attempt as u32;
    Ok(Some(PluginServiceResponse::Delivery {
        envelope: h.envelope,
        invocation_id: record.invocation_id,
        expires_at_ms: record.expires_at_ms,
    }))
}

pub(in super::super) async fn complete(
    tx: &Transaction<'_>,
    admitted: &AdmittedPluginOperation,
    name: &str,
    kinds: &[PluginTicketEventType],
    lease: &PluginServiceLease,
    event: &str,
    requested: Disposition,
    cause: Option<&PluginServiceFailureAttachment>,
) -> Result<()> {
    if event.len() != 32
        || !event
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || matches!(requested,Disposition::RetryAfter{delay_ms} if delay_ms > service::MAX_RETRY_MS)
    {
        return Err(fail(PluginHostErrorCode::InvalidInput));
    }
    let cause = service::complete_attachment(cause)?;
    let fingerprint = Sha256::digest(
        serde_json::to_vec(&(&requested, &cause))
            .map_err(|_| fail(PluginHostErrorCode::InvalidInput))?,
    );
    let fp: &[u8] = &fingerprint;
    let Fenced {
        consumer: c,
        evidence,
        retry_base,
    } = fence(tx, admitted, name, kinds, lease).await?;
    let stopping = matches!(requested, Disposition::Indeterminate);
    // Ordinary dispositions and their replays require the delivery lease.
    // A successor's stop receipt is looked up independently of that proof.
    let exact = tx.query_opt(
        "SELECT attempt,invocation_id,lease_digest=sha256(convert_to($4,'UTF8')),completion_fingerprint,disposition
         FROM plugin_service_delivery_attempts WHERE workspace_id=$1 AND consumer_id=$2 AND event_id=$3
           AND (lease_digest=sha256(convert_to($4,'UTF8')) OR
              ($5 AND completion_lease_digest=sha256(convert_to($4,'UTF8'))))",
        &[&c.workspace,&c.consumer_id,&event,&lease.lease_token,&stopping],
    ).await.map_err(unavailable)?.map(attempt_row).transpose()?;
    let (attempt, reconcile) = match exact {
        Some(attempt) => {
            if let Some(saved) = attempt.completion {
                return if saved == fp { Ok(()) } else { Err(conflict()) };
            }
            (attempt, false)
        }
        None if stopping && c.current_event_id.as_deref() == Some(event) => {
            // A lost Complete must not require Poll. Reconcile only the exact,
            // unfinished native head; never synthesize an attempt or invoke it.
            let attempt = prior_attempt(tx, &c, lease, event)
                .await?
                .ok_or_else(conflict)?;
            if attempt.completion.is_some() {
                return Err(conflict());
            }
            (attempt, true)
        }
        None => return Err(conflict()),
    };
    if c.pause.is_some()
        || c.current_event_id.as_deref() != Some(event)
        || c.current_sequence.is_none()
        || c.invocation_id.as_ref() != Some(&attempt.invocation)
        || c.attempt as i32 != attempt.seq
    {
        return Err(conflict());
    }
    let ledger = InvocationLedger::new(tx).await?;
    let record = ledger
        .lock_service_delivery(
            &admitted.plan,
            &c.installation,
            &consumer(&c, event),
            &attempt.invocation,
        )
        .await?;
    let now_ms = now(tx).await?;
    ensure_live(&c, now_ms)?;
    let result = if ledger.service_effect_uncertain(&record, now_ms).await? {
        Disposition::Indeterminate
    } else {
        requested
    };
    let cause = if matches!(result, Disposition::Indeterminate) && cause.is_none() {
        Some(
            PluginServiceFailureAttachment::from_cause(PluginServiceFailure::EffectIndeterminate)
                .map_err(|_| fail(PluginHostErrorCode::Unavailable))?,
        )
    } else {
        cause
    };
    let evidence = service::encode_invocation_outcome(evidence, &c, &result, cause)?;
    let (ack, disposition, pause, next) = match result {
        Disposition::Ack => (true, "ack", None, 0),
        Disposition::RetryAfter { delay_ms } if c.attempt - retry_base < service::MAX_ATTEMPTS => {
            (false, "retry_after", None, now_ms + i64::from(delay_ms))
        }
        Disposition::RetryAfter { .. } => (
            false,
            "retry_after",
            Some("attempts_exhausted"),
            c.next_attempt_ms,
        ),
        Disposition::Reject => (false, "reject", Some("rejected"), c.next_attempt_ms),
        Disposition::Indeterminate => (
            false,
            "indeterminate",
            Some("indeterminate"),
            c.next_attempt_ms,
        ),
    };
    tx.execute(
        "UPDATE plugin_service_consumers SET cursor=CASE WHEN $3 THEN current_sequence ELSE cursor END,
            last_ack_event_id=CASE WHEN $3 THEN current_event_id ELSE last_ack_event_id END,
            current_sequence=CASE WHEN $3 THEN NULL ELSE current_sequence END,
            current_event_id=CASE WHEN $3 THEN NULL ELSE current_event_id END,
            invocation_id=CASE WHEN $3 THEN NULL ELSE invocation_id END,attempt=CASE WHEN $3 THEN 0 ELSE attempt END,
            retry_base=CASE WHEN $3 THEN 0 ELSE retry_base END,
            pause_reason=$4,next_attempt_ms=$5,last_outcome_json=$6 WHERE workspace_id=$1 AND consumer_id=$2",
        &[&c.workspace,&c.consumer_id,&ack,&pause,&next,&evidence],
    ).await.map_err(unavailable)?;
    tx.execute(
        "UPDATE plugin_service_delivery_attempts SET completion_fingerprint=$5,disposition=$6,
            completion_lease_digest=sha256(convert_to($7,'UTF8'))
         WHERE workspace_id=$1 AND consumer_id=$2 AND event_id=$3 AND attempt=$4",
        &[
            &c.workspace,
            &c.consumer_id,
            &event,
            &attempt.seq,
            &fp,
            &disposition,
            &reconcile.then_some(lease.lease_token.as_str()),
        ],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}
