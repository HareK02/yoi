//! Retained Merge Request storage reads. These are not authorization checks:
//! callers must enforce Workspace and applicable MR permissions in the same
//! transaction before exposing any result.

use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use merge_request::{
    MergeRequest, MergeRequestError, MergeRequestListPage, MergeRequestListQuery,
    MergeRequestPhase, MergeRequestStateFilter, MergeRequestThreadEvent,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::{Row, Transaction};

use super::unavailable;
use crate::Result;

// Keep candidates, links and full thread evidence in one statement snapshot,
// including when the caller's transaction uses READ COMMITTED. Do not decode
// the lookahead row: it establishes only whether there is another page.
const PROJECT_SELECTED: &str = r#"
    SELECT m.workspace_id, m.merge_request_id, m.repository_id,
           m.lifecycle, m.selector_from, m.selector_to, m.created_at, m.updated_at,
           m.has_more,
           ARRAY(SELECT l.ticket_id FROM merge_request_ticket_relations l
                 WHERE l.workspace_id=m.workspace_id AND l.merge_request_id=m.merge_request_id
                 ORDER BY l.ticket_id) AS ticket_ids,
           COALESCE((SELECT json_agg(json_build_object(
                         'kind', e.kind, 'payload', e.payload_json, 'sequence', e.sequence
                     ) ORDER BY e.sequence)::text
                     FROM merge_request_thread_events e
                     WHERE e.workspace_id=m.workspace_id AND e.merge_request_id=m.merge_request_id),
                    '[]') AS thread
    FROM selected m
    ORDER BY m.updated_at COLLATE "C" DESC, m.merge_request_id
"#;

static GET_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH selected AS (
             SELECT mr.*, false AS has_more FROM merge_requests mr
             WHERE mr.workspace_id=$1 AND mr.merge_request_id=$2
         ) {PROJECT_SELECTED}"
    )
});

static LIST_SQL: LazyLock<String> = LazyLock::new(|| {
    // Select the latest assignment before applying the identity predicates. A
    // release (or a later assignment to someone else) excludes the former owner.
    format!(
        r#"WITH candidates AS MATERIALIZED (
            SELECT mr.* FROM merge_requests mr
            WHERE mr.workspace_id=$1
              AND ($2::text IS NULL OR CASE mr.lifecycle::json ->> 'kind'
                  WHEN 'implementation' THEN 'open' WHEN 'integration' THEN 'open'
                  WHEN 'completed' THEN 'merged' WHEN 'canceled' THEN 'closed' END=$2)
              AND ($3::text IS NULL OR mr.lifecycle::json ->> 'kind'=$3)
              AND ($4::text IS NULL OR mr.repository_id=$4)
              AND ($5::text IS NULL OR mr.selector_from=$5)
              AND ($6::text IS NULL OR CASE WHEN left(mr.selector_to,11)='refs/heads/'
                   THEN substr(mr.selector_to,12) ELSE mr.selector_to END=$6)
              AND ($7::text IS NULL OR EXISTS (
                  SELECT 1 FROM merge_request_ticket_relations l
                  WHERE l.workspace_id=mr.workspace_id AND l.merge_request_id=mr.merge_request_id
                    AND l.ticket_id=$7
              ))
              AND ($8::text IS NULL OR mr.updated_at COLLATE "C"<$8
                   OR (mr.updated_at COLLATE "C"=$8 AND mr.merge_request_id>$9::text))
              AND ($10::text IS NULL OR EXISTS (
                  SELECT 1 FROM (
                      SELECT e.payload_json::json AS payload FROM merge_request_thread_events e
                      WHERE e.workspace_id=mr.workspace_id AND e.merge_request_id=mr.merge_request_id
                        AND e.kind='worker_assigned'
                      ORDER BY e.sequence DESC LIMIT 1
                  ) owner
                  WHERE json_typeof(owner.payload #> '{{worker,runtime_id}}')='string'
                    AND json_typeof(owner.payload #> '{{worker,worker_id}}')='string'
                    AND owner.payload #>> '{{worker,runtime_id}}'=$10
                    AND owner.payload #>> '{{worker,worker_id}}'=$11::text
              ))
            ORDER BY mr.updated_at COLLATE "C" DESC, mr.merge_request_id
            LIMIT ($12::bigint + 1)
        ), selected AS (
            SELECT candidates.*, (SELECT count(*)>$12 FROM candidates) AS has_more
            FROM candidates
            ORDER BY updated_at COLLATE "C" DESC, merge_request_id
            LIMIT $12
        ) {PROJECT_SELECTED}"#
    )
});

/// Load by canonical MR ID (the SQLite `get_by_id`, not its Ticket lookup).
pub(crate) async fn get(tx: &Transaction<'_>, ws: &str, id: &str) -> Result<MergeRequest> {
    if ws.contains('\0') || id.contains('\0') {
        return Err(MergeRequestError::NotFound.into());
    }
    let row = tx
        .query_opt(GET_SQL.as_str(), &[&ws, &id])
        .await
        .map_err(unavailable)?
        .ok_or(MergeRequestError::NotFound)?;
    decode(&row)
}

pub(crate) async fn list(
    tx: &Transaction<'_>,
    ws: &str,
    query: &MergeRequestListQuery,
) -> Result<MergeRequestListPage> {
    let limit = query.limit.clamp(1, 100) as i64;
    let state = query.state.map(|state| match state {
        MergeRequestStateFilter::Open => "open",
        MergeRequestStateFilter::Merged => "merged",
        MergeRequestStateFilter::Closed => "closed",
    });
    let phase = query.phase.map(|phase| match phase {
        MergeRequestPhase::Implementation => "implementation",
        MergeRequestPhase::Integration => "integration",
        MergeRequestPhase::Completed => "completed",
        MergeRequestPhase::Canceled => "canceled",
    });
    let repository = query.repository_id.as_deref();
    let source = query.selector_from.as_deref();
    let target = query
        .selector_to
        .as_deref()
        .map(|value| value.strip_prefix("refs/heads/").unwrap_or(value));
    let ticket = query.ticket_id.as_deref();
    let runtime = query
        .assigned_worker
        .as_ref()
        .map(|w| w.runtime_id.as_str());
    let worker = query.assigned_worker.as_ref().map(|w| w.worker_id.as_str());
    // Preserve the SQLite cursor envelope and filter order. The original
    // updated_at text is the sort key, not the parsed/normalized timestamp.
    let filters = json!([
        state,
        phase,
        repository,
        source,
        target,
        ticket,
        query.assigned_worker
    ]);
    let position = match query.cursor.as_deref() {
        Some(cursor) => match cursor.strip_prefix("mr-page:") {
            Some(encoded) => Some(decode_cursor(encoded, ws, &filters)?),
            None => {
                // Older clients could retain a bare MR ID instead of a frozen position.
                if ws.contains('\0') || cursor.contains('\0') {
                    return Err(invalid_cursor().into());
                }
                let row = tx
                    .query_opt(
                        "SELECT updated_at, merge_request_id FROM merge_requests
                         WHERE workspace_id=$1 AND merge_request_id=$2",
                        &[&ws, &cursor],
                    )
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(invalid_cursor)?;
                Some((
                    row.try_get(0).map_err(unavailable)?,
                    row.try_get(1).map_err(unavailable)?,
                ))
            }
        },
        None => None,
    };
    // A NUL-containing literal identity/selector cannot match a PG TEXT row.
    if [
        Some(ws),
        repository,
        source,
        target,
        ticket,
        runtime,
        worker,
    ]
    .into_iter()
    .flatten()
    .any(|value| value.contains('\0'))
    {
        return Ok(MergeRequestListPage {
            items: Vec::new(),
            next_cursor: None,
        });
    }
    let after_updated = position.as_ref().map(|(updated, _)| updated.as_str());
    let after_id = position.as_ref().map(|(_, id)| id.as_str());
    let rows = tx
        .query(
            LIST_SQL.as_str(),
            &[
                &ws,
                &state,
                &phase,
                &repository,
                &source,
                &target,
                &ticket,
                &after_updated,
                &after_id,
                &runtime,
                &worker,
                &limit,
            ],
        )
        .await
        .map_err(unavailable)?;
    let mut items = Vec::with_capacity(rows.len());
    let mut next_cursor = None;
    for (index, row) in rows.iter().enumerate() {
        let mr = decode(row)?;
        if index + 1 == rows.len() && row.try_get::<_, bool>("has_more").map_err(unavailable)? {
            let updated: &str = row.try_get("updated_at").map_err(unavailable)?;
            next_cursor = Some(format!(
                "mr-page:{}",
                json!([ws, filters, updated, mr.merge_request_id])
            ));
        }
        items.push(mr);
    }
    Ok(MergeRequestListPage { items, next_cursor })
}

/// Page an existing MR's thread by exclusive sequence. Like the SQLite
/// by-ID read, validate the entire stored MR before returning any page.
pub(crate) async fn thread_page(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    after: Option<u64>,
    limit: usize,
) -> Result<Vec<MergeRequestThreadEvent>> {
    Ok(get(tx, ws, id)
        .await?
        .thread
        .into_iter()
        .skip_while(|event| event.sequence() <= after.unwrap_or(0))
        .take(limit.clamp(1, 200))
        .collect())
}

fn invalid_cursor() -> MergeRequestError {
    MergeRequestError::Validation("invalid merge request cursor".into())
}

fn decode_cursor(encoded: &str, ws: &str, filters: &Value) -> Result<(String, String)> {
    let (workspace, saved_filters, updated, id): (String, Value, String, String) =
        serde_json::from_str(encoded).map_err(|_| invalid_cursor())?;
    if workspace != ws || &saved_filters != filters || updated.is_empty() || id.is_empty() {
        return Err(MergeRequestError::Validation(
            "merge request cursor does not match Workspace/filters".into(),
        )
        .into());
    }
    if updated.contains('\0') || id.contains('\0') {
        return Err(invalid_cursor().into());
    }
    Ok((updated, id))
}

#[derive(Deserialize)]
struct StoredEvent {
    kind: String,
    payload: String,
    sequence: u64,
}

fn decode(row: &Row) -> Result<MergeRequest> {
    let state = serde_json::from_str(row.try_get("lifecycle").map_err(unavailable)?)
        .map_err(|_| MergeRequestError::Corrupt("invalid stored Merge Request lifecycle".into()))?;
    let time = |field| -> Result<DateTime<Utc>> {
        let value: &str = row.try_get(field).map_err(unavailable)?;
        Ok(DateTime::parse_from_rfc3339(value)
            .map_err(|_| MergeRequestError::Corrupt("invalid stored Merge Request time".into()))?
            .with_timezone(&Utc))
    };
    let stored: Vec<StoredEvent> =
        serde_json::from_str(row.try_get("thread").map_err(unavailable)?).map_err(|_| {
            MergeRequestError::Corrupt("invalid stored Merge Request thread".into())
        })?;
    let thread = stored
        .into_iter()
        .map(|stored| {
            let event = MergeRequestThreadEvent::decode_stored(&stored.kind, &stored.payload)
                .map_err(|_| {
                    MergeRequestError::Corrupt("invalid stored Merge Request thread event".into())
                })?;
            if event.sequence() != stored.sequence {
                return Err(MergeRequestError::Corrupt(
                    "inconsistent stored Merge Request thread sequence".into(),
                )
                .into());
            }
            Ok(event)
        })
        .collect::<Result<_>>()?;
    Ok(MergeRequest {
        workspace_id: row.try_get("workspace_id").map_err(unavailable)?,
        merge_request_id: row.try_get("merge_request_id").map_err(unavailable)?,
        repository_id: row.try_get("repository_id").map_err(unavailable)?,
        state,
        selector_from: row.try_get("selector_from").map_err(unavailable)?,
        selector_to: row.try_get("selector_to").map_err(unavailable)?,
        ticket_ids: row.try_get("ticket_ids").map_err(unavailable)?,
        created_at: time("created_at")?,
        updated_at: time("updated_at")?,
        thread,
    })
}
