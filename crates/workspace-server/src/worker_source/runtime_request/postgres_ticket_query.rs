//! Rich TicketQuery from the shared PostgreSQL catalog. Candidate selection and
//! detail/evidence facts use one statement snapshot after authority is locked.

use std::future::Future;

use server_api::{RequestActor, TicketQueryRequest, TicketQueryResponse};
use tokio_postgres::types::ToSql;

use super::{
    RECORD_AUTHORITY,
    read::{
        DETAIL_RELATED_WORKERS_LIMIT, TicketCore, TicketSourceObservation, TicketSourceReads,
        candidate_core_sql,
    },
    require_workspace_access, resolve_parent_filter, unavailable,
};
use crate::{
    Error, Result,
    authority::{
        TicketQueryCandidate, TicketQueryDialect, TicketQueryPage, TicketQueryParam,
        ticket_query_candidate_sql,
    },
    store::{RepositoryRecord, WorkspaceRuntimeBinding},
    worker_source::PostgresCatalog,
};

impl PostgresCatalog {
    pub(crate) async fn query_tickets<F>(
        &self,
        workspace: &str,
        actor: &RequestActor,
        mut query: TicketQueryRequest,
        binding: Option<&WorkspaceRuntimeBinding>,
        observe: impl Fn(RepositoryRecord, String, String) -> F + Sync,
    ) -> Result<TicketQueryResponse>
    where
        F: Future<Output = TicketSourceObservation> + Send,
    {
        let mut sources = TicketSourceReads::new(binding, self.pool().budget);
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                resolve_parent_filter(tx, workspace, &mut query.parent).await?;
                let mut page = TicketQueryPage::new(&query, Some(workspace))?;
                let (candidates, values) = ticket_query_candidate_sql(
                    workspace,
                    &query,
                    &page,
                    TicketQueryDialect::Postgres {
                        worker_limit: DETAIL_RELATED_WORKERS_LIMIT,
                    },
                )?;
                let args = values
                    .iter()
                    .map(|value| -> &(dyn ToSql + Sync) {
                        match value {
                            TicketQueryParam::Text(text) => text,
                            TicketQueryParam::Integer(number) => number,
                        }
                    })
                    .collect::<Vec<_>>();
                let order = page.sort.candidate_order();
                let core_sql = candidate_core_sql();
                // SQL selects a capped window and hydrates all but the lookahead
                // row. In particular, corrupt evidence on a lookahead row does not
                // fail a page which did not scan that row.
                let sql = format!(
                    "WITH candidates AS MATERIALIZED ({candidates}),
                          scanned AS MATERIALIZED (SELECT * FROM candidates ORDER BY {order} LIMIT $2)
                     SELECT candidate.ticket_id,candidate.sort_key,candidate.sort_rank,core.fact,
                            (SELECT count(*)>$2 FROM candidates)
                     FROM scanned candidate
                     LEFT JOIN LATERAL ({core_sql}) AS core(fact) ON TRUE
                     ORDER BY {order}"
                );
                let rows = tx.query(&sql, &args).await.map_err(unavailable)?;
                for row in rows {
                    let position = TicketQueryCandidate::new(
                        page.sort,
                        row.try_get(0).map_err(unavailable)?,
                        row.try_get(1).map_err(unavailable)?,
                        row.try_get(2).map_err(unavailable)?,
                    );
                    let fact: Option<&str> = row.try_get(3).map_err(unavailable)?;
                    let fact = fact.ok_or_else(|| Error::Store("missing Ticket query core".into()))?;
                    let (detail, body, events) = TicketCore::decode(fact)?
                        .into_query_detail(tx, workspace, &mut sources, &observe)
                        .await?;
                    page.source_truncated = row.try_get(4).map_err(unavailable)?;
                    page.scan(position, &query, &detail, &body, &events);
                }
                sources.flush(tx, workspace).await?;
                Ok(page.finish(RECORD_AUTHORITY))
            })
            .await
    }
}
