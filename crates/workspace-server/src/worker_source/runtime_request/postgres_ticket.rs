//! PostgreSQL boundary for canonical Ticket creation and reads.

use std::collections::HashSet;

use project_record::{
    MAX_COLLISION_PROBES, allocate_record_id, encode_unix_epoch_millis, unix_epoch_millis_now,
};
use server_api::RequestActor;
use ticket::{
    INITIAL_CLOSED_FINGERPRINT, NewTicket, TicketCreation, TicketError, TicketRef, TicketTarget,
    ticket_content_digest, validate_new_ticket,
};
use tokio_postgres::Transaction;
use uuid::Uuid;

use super::{
    catalog::PostgresCatalog,
    membership::{workspace_access_in_transaction, workspace_deleting_owner_in_transaction},
    unavailable,
};
use crate::{Error, Result};

#[path = "postgres_ticket_browse.rs"]
mod browse;
#[path = "postgres_ticket_list.rs"]
mod list;
#[path = "postgres_ticket_query.rs"]
mod query;
#[path = "postgres_ticket_read.rs"]
mod read;

#[path = "postgres_ticket_case.rs"]
mod case;
#[path = "postgres_ticket_comment.rs"]
mod comment;
#[path = "postgres_ticket_edit.rs"]
mod edit;

#[derive(Clone, Copy)]
pub(super) enum AmbiguousReference {
    ReportConflict,
    HideAsNotFound,
}

pub(super) async fn resolve_ticket_id(
    tx: &Transaction<'_>,
    workspace: &str,
    reference: &str,
    ambiguity: AmbiguousReference,
) -> Result<String> {
    let not_found = || TicketError::NotFound(reference.into());
    if reference.contains('\0') {
        return Err(not_found().into());
    }
    // Ordinary aliases take precedence over migrated Objective resource keys.
    let report = matches!(ambiguity, AmbiguousReference::ReportConflict);
    let matches = tx
        .query(
            "WITH ordinary AS (
             SELECT ticket_id FROM typed_tickets WHERE workspace_id=$1 AND (ticket_id=$2 OR slug=$2)
             UNION SELECT resource_id FROM workspace_resource_keys
                 WHERE workspace_id=$1 AND resource_kind='ticket' AND resource_key=$2
             LIMIT CASE WHEN $3::bool THEN NULL ELSE 2 END
         ), candidates AS (
             SELECT ticket_id FROM ordinary
             UNION ALL SELECT ticket_id FROM ticket_objective_origins
                WHERE workspace_id=$1 AND resource_key=$2 AND NOT EXISTS (SELECT 1 FROM ordinary)
         )
         SELECT ticket_id FROM candidates ORDER BY ticket_id",
            &[&workspace, &reference, &report],
        )
        .await
        .map_err(unavailable)?;
    match matches.as_slice() {
        [one] => one.try_get(0).map_err(unavailable),
        [] => Err(not_found().into()),
        _ if report => Err(TicketError::Ambiguous {
            query: reference.into(),
            matches: matches
                .iter()
                .map(|row| row.try_get::<_, String>(0).map(Into::into))
                .collect::<std::result::Result<_, _>>()
                .map_err(unavailable)?,
        }
        .into()),
        _ => Err(not_found().into()),
    }
}

async fn lock_ticket_row(
    tx: &Transaction<'_>,
    workspace: &str,
    reference: &str,
    ambiguity: AmbiguousReference,
) -> Result<tokio_postgres::Row> {
    let id = resolve_ticket_id(tx, workspace, reference, ambiguity).await?;
    let row = tx
        .query_opt(
            "SELECT ticket_id,workflow_state,title FROM typed_tickets
         WHERE workspace_id=$1 AND ticket_id=$2 FOR NO KEY UPDATE",
            &[&workspace, &id],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| TicketError::NotFound(reference.into()))?;
    // READ COMMITTED may have waited on the row. Re-check the alias in a
    // fresh statement before any write; the row lock alone does not lock aliases.
    if resolve_ticket_id(tx, workspace, reference, ambiguity).await? != id {
        return Err(TicketError::Conflict("Ticket reference changed during update".into()).into());
    }
    Ok(row)
}

#[derive(Clone, Copy)]
enum TicketWritePreimage<'a> {
    Item,
    Scoped,
    RecordPost { event_ref: &'a str },
}

async fn lock_ticket(
    tx: &Transaction<'_>,
    workspace: &str,
    reference: &str,
    preimage: TicketWritePreimage<'_>,
) -> Result<read::TicketCore> {
    let ambiguity = match preimage {
        TicketWritePreimage::Item => AmbiguousReference::ReportConflict,
        TicketWritePreimage::Scoped | TicketWritePreimage::RecordPost { .. } => {
            AmbiguousReference::HideAsNotFound
        }
    };
    let missing = |error| match (preimage, error) {
        (
            TicketWritePreimage::RecordPost { event_ref },
            Error::Ticket(TicketError::NotFound(_)),
        ) => TicketError::NotFound(event_ref.into()).into(),
        (_, error) => error,
    };
    let id: String = lock_ticket_row(tx, workspace, reference, ambiguity)
        .await
        .map_err(missing)?
        .try_get(0)
        .map_err(unavailable)?;
    // The alias was checked after acquiring the fence. The transaction now
    // works on that ID. Only this read can establish preimage-unavailable.
    read::load_core_by_id(tx, workspace, &id)
        .await
        .map_err(|error| match (preimage, error) {
            (
                TicketWritePreimage::RecordPost { event_ref },
                Error::Ticket(TicketError::NotFound(_)),
            ) => TicketError::NotFound(event_ref.into()).into(),
            (TicketWritePreimage::RecordPost { .. }, _) => Error::TicketPostPreimageUnavailable,
            (_, error) => error,
        })
}

// Conversation receipts look across all events in a Workspace. Order their
// observation against even the Ticket-local case writers without serializing
// different keys or imposing new Workspace-wide uniqueness on case receipts.
async fn lock_operation_key(tx: &Transaction<'_>, workspace: &str, key: &str) -> Result<()> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array($1::text,$2::text)::text, 4850181373283756372))",
        &[&workspace, &key],
    ).await.map_err(unavailable)?;
    Ok(())
}

const RECORD_AUTHORITY: &str = "workspace-postgres";

async fn resolve_parent_filter(
    tx: &Transaction<'_>,
    workspace: &str,
    parent: &mut Option<ticket::TicketParentFilter>,
) -> Result<()> {
    if let Some(ticket::TicketParentFilter::Parent { ticket }) = parent {
        *ticket =
            resolve_ticket_id(tx, workspace, ticket, AmbiguousReference::HideAsNotFound).await?;
    }
    Ok(())
}

impl PostgresCatalog {
    pub(crate) async fn create_ticket(
        &self,
        workspace: &str,
        actor: &RequestActor,
        input: NewTicket,
    ) -> Result<TicketRef> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                validate_targets(tx, workspace, &input.targets).await?;
                validate_new_ticket(&input)?;
                insert_creation(tx, workspace, actor, input).await
            })
            .await
    }
}

pub(super) async fn require_workspace_access(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &RequestActor,
) -> Result<()> {
    if workspace_access_in_transaction(tx, workspace, &actor.account_id).await? {
        return Ok(());
    }
    if workspace_deleting_owner_in_transaction(tx, workspace, &actor.account_id, &actor.user_id)
        .await?
    {
        return Err(TicketError::Conflict(
            "Workspace is deleting and no longer accepts requests".into(),
        )
        .into());
    }
    Err(Error::WorkspacePermissionDenied(
        "Workspace membership required".into(),
    ))
}

async fn validate_targets(
    tx: &Transaction<'_>,
    workspace: &str,
    targets: &[TicketTarget],
) -> Result<()> {
    let mut seen = HashSet::new();
    for target in targets {
        let key = &target.repository_key;
        server_api::validate_repository_key(key)
            .map_err(|error| Error::InvalidInput(format!("invalid Repository key: {error}")))?;
        if tx.query_opt(
            "SELECT repository_id FROM repositories WHERE workspace_id=$1 AND repository_key=$2 FOR SHARE",
            &[&workspace, key],
        ).await.map_err(unavailable)?.is_none() {
            return Err(Error::UnknownRepository(key.clone()));
        }
        if !seen.insert(key) {
            return Err(Error::InvalidInput(format!(
                "Ticket target Repository `{key}` appears more than once"
            )));
        }
    }
    Ok(())
}

async fn insert_creation(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &RequestActor,
    input: NewTicket,
) -> Result<TicketRef> {
    // The counter row locks only this Workspace's Ticket allocators. Unlike a
    // database sequence it rolls back with rejected creation. The held lock
    // also covers the internal-ID existence probe below.
    let sequence: i64 = tx.query_one(
        "INSERT INTO workspace_resource_key_counters (workspace_id, resource_kind, next_sequence)
         VALUES ($1, 'ticket', 2)
         ON CONFLICT (workspace_id, resource_kind) DO UPDATE
           SET next_sequence=workspace_resource_key_counters.next_sequence+1
         RETURNING next_sequence-1",
        &[&workspace],
    ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
    let resource_key = format!("T-{sequence}");
    let id = allocate_ticket_id(tx, workspace).await?;
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    // The canonical Server create path does not set a record-language override.
    let creation = TicketCreation::prepare_validated(input, id.clone(), now.clone(), None);
    let meta = &creation.ticket.meta;
    let state = meta.workflow_state.as_str();
    let status = meta.status.as_str();
    tx.execute(
        "INSERT INTO typed_tickets (workspace_id,ticket_id,slug,title,status,kind,priority,
            created_by,created_at,updated_at,readiness,workflow_state,workflow_state_explicit,queued_by,queued_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$9,$10,$11,TRUE,$12,$13)",
        &[&workspace,&id,&meta.slug,&meta.title,&status,&meta.kind,&meta.priority,
            &meta.created_by,&now,&meta.readiness,&state,&meta.queued_by,&meta.queued_at],
    ).await.map_err(unavailable)?;
    tx.execute(
        "INSERT INTO workspace_resource_keys (workspace_id,resource_kind,resource_id,sequence,resource_key,allocated_at)
         VALUES ($1,'ticket',$2,$3,$4,$5)",
        &[&workspace,&id,&sequence,&resource_key,&now],
    ).await.map_err(unavailable)?;

    let keys = meta
        .targets
        .iter()
        .map(|target| target.repository_key.as_str())
        .collect::<Vec<_>>();
    let selectors = meta
        .targets
        .iter()
        .map(|target| target.ref_selector.as_deref())
        .collect::<Vec<_>>();
    let access = meta
        .targets
        .iter()
        .map(|target| target.access.as_str())
        .collect::<Vec<_>>();
    tx.execute(
        "INSERT INTO typed_ticket_targets (workspace_id,ticket_id,ordinal,repository_key,ref_selector,access)
         SELECT $1,$2,n-1,repository_key,selector,access
         FROM unnest($3::text[], $4::text[], $5::text[]) WITH ORDINALITY AS t(repository_key,selector,access,n)",
        &[&workspace,&id,&keys,&selectors,&access],
    ).await.map_err(unavailable)?;
    tx.execute(
        "INSERT INTO typed_ticket_labels (workspace_id,ticket_id,ordinal,label)
         SELECT $1,$2,n-1,label FROM unnest($3::text[]) WITH ORDINALITY AS t(label,n)",
        &[&workspace, &id, &meta.labels],
    )
    .await
    .map_err(unavailable)?;
    tx.execute(
        "INSERT INTO typed_ticket_risk_flags (workspace_id,ticket_id,ordinal,risk_flag)
         SELECT $1,$2,n-1,flag FROM unnest($3::text[]) WITH ORDINALITY AS t(flag,n)",
        &[&workspace, &id, &meta.risk_flags],
    )
    .await
    .map_err(unavailable)?;

    let initial = &creation.ticket.events[0];
    let event_ref = format!("{id}:-1");
    let body = initial.body.as_str();
    tx.execute(
        "INSERT INTO typed_ticket_events (workspace_id,ticket_id,event_index,event_ref,kind,author,at,body)
         VALUES ($1,$2,-1,$3,'comment',$4,$5,$6)",
        &[&workspace,&id,&event_ref,&initial.author,&now,&body],
    ).await.map_err(unavailable)?;
    tx.execute(
        "INSERT INTO typed_ticket_event_attributes (workspace_id,ticket_id,event_index,key,value)
         VALUES ($1,$2,-1,'source_account_id',$3),($1,$2,-1,'source_user_id',$4)",
        &[&workspace, &id, &actor.account_id, &actor.user_id],
    )
    .await
    .map_err(unavailable)?;

    if let Some(entry) = &creation.initial_closure {
        let judgment = serde_json::to_string(entry).map_err(|error| {
            Error::Store(format!("cannot encode initial case judgment: {error}"))
        })?;
        tx.execute(
            "INSERT INTO typed_ticket_case_history (workspace_id,ticket_id,ordinal,operation_key,request_fingerprint,judgment_json)
             VALUES ($1,$2,0,$3,$4,$5)",
            &[&workspace,&id,&entry.operation_key,&INITIAL_CLOSED_FINGERPRINT,&judgment],
        ).await.map_err(unavailable)?;
        tx.execute(
            "INSERT INTO typed_ticket_case_metadata (workspace_id,ticket_id,closure_operation_key)
             VALUES ($1,$2,$3)",
            &[&workspace, &id, &entry.operation_key],
        )
        .await
        .map_err(unavailable)?;
    }
    let digest = ticket_content_digest(&creation.ticket);
    record_changed(tx, workspace, &id, &now, &event_ref, &digest).await?;
    Ok(creation.reference(resource_key))
}

async fn allocate_ticket_id(tx: &Transaction<'_>, workspace: &str) -> Result<String> {
    let conflict =
        |error| TicketError::Conflict(format!("failed to allocate unique ticket id: {error}"));
    let base = unix_epoch_millis_now().map_err(|error| {
        TicketError::Conflict(format!("failed to read ticket id timestamp: {error}"))
    })?;
    let first = encode_unix_epoch_millis(base);
    let last = encode_unix_epoch_millis(
        base.checked_add(MAX_COLLISION_PROBES - 1)
            .ok_or_else(|| conflict(project_record::RecordIdError::TimestampOverflow))?,
    );
    let existing = tx.query(
        "SELECT ticket_id FROM typed_tickets WHERE workspace_id=$1 AND ticket_id BETWEEN $2 AND $3",
        &[&workspace,&first,&last],
    ).await.map_err(unavailable)?.into_iter().map(|row| row.try_get::<_, String>(0))
        .collect::<std::result::Result<HashSet<_>, _>>().map_err(unavailable)?;
    Ok(allocate_record_id(base, |candidate| existing.contains(candidate)).map_err(conflict)?)
}

async fn record_changed(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
    at: &str,
    event_ref: &str,
    digest: &str,
) -> Result<()> {
    // Consumers advance a Workspace-local cursor using sequence > cursor. Every
    // PG producer (including future edit/delete writers) must acquire this same
    // transaction lock *before* the identity allocation. A lower sequence in
    // this workspace cannot become visible after a higher committed one. Other
    // workspaces and other domains do not take this lock. Acquire it late, after
    // domain locks, and let transaction end release it.
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 6073457817536718164))",
        &[&workspace],
    )
    .await
    .map_err(unavailable)?;
    let event_id = Uuid::new_v4().simple().to_string();
    tx.execute(
        "INSERT INTO typed_ticket_service_outbox (event_id,workspace_id,ticket_id,event_type,occurred_at,
            domain_event_ref,content_digest,correlation_id,causation_id)
         VALUES ($1,$2,$3,'changed',$4,$5,$6,$1,$5)",
        &[&event_id,&workspace,&id,&at,&event_ref,&digest],
    ).await.map_err(unavailable)?;
    Ok(())
}

#[cfg(test)]
#[path = "postgres_ticket_tests.rs"]
mod tests;

#[path = "postgres_ticket_classification.rs"]
mod classification;
pub(crate) use classification::classification_authorization_pair;
#[path = "postgres_ticket_links.rs"]
mod links;
#[path = "postgres_ticket_tags.rs"]
mod tags;

#[cfg(unix)]
pub(super) async fn mr_ticket_digest(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
) -> Result<String> {
    let core = read::load_core_by_id(tx, workspace, id).await?;
    Ok(ticket::ticket_content_digest(&core.into_ticket()))
}
