//! Authenticated HTTP projection and exact-item read operation. Target adapters
//! recheck current domain visibility; generic storage contains no body/title.
use super::*;
use crate::user_notifications::{Target, projection::*};
use rusqlite::{Connection, OptionalExtension, named_params, params};
use server_api::{UserNotification, UserNotificationsQuery, UserNotificationsResponse};

pub(super) fn routes(service: Arc<ServerApiContractService>) -> Router {
    server_api::server_api_axum::user_notifications(service.clone())
        .merge(server_api::server_api_axum::user_notification_read(
            service.clone(),
        ))
        .merge(server_api::server_api_axum::ticket_mentions(service))
}

#[cfg(unix)]
pub(super) fn catalog_error(error: Error) -> server_api::RepositoryApiError {
    match error {
        Error::WorkspaceIdMismatch => workspace_id_mismatch_error(),
        other => ApiError::from(other),
    }
    .into_repository_api_error()
}

pub(super) fn actor(context: &server_api::ServerRequestContext) -> ApiResult<String> {
    let headers =
        contract_request_headers(context).map_err(|error| Error::Config(error.message))?;
    if authenticated_ticket_worker_source(&headers, context)?.is_some() {
        return Err(Error::WorkspacePermissionDenied(
            "Personal notifications require an authenticated User, not Worker/Subject".into(),
        )
        .into());
    }
    Ok(context
        .actor
        .as_ref()
        .ok_or_else(|| {
            Error::WorkspacePermissionDenied(
                "Personal notifications require an authenticated User".into(),
            )
        })?
        .account_id
        .clone())
}

fn item(
    conn: &Connection,
    workspace: &str,
    account: &str,
    id: i64,
) -> Result<Option<UserNotification>> {
    let raw = conn
        .query_row(ITEM, params![workspace, account, id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some((target, at, read_at)) = raw else {
        return Ok(None);
    };
    let stored = StoredItem::new(target, at, read_at)?;
    let key = match &stored.target {
        Target::TicketPost {
            ticket_id,
            event_ref,
        } => conn
            .query_row(TICKET_POST, params![workspace, ticket_id, event_ref], |r| {
                r.get(0)
            })
            .optional()?,
    };
    Ok(stored.project(id, key))
}

fn page(
    conn: &Connection,
    workspace: &str,
    account: &str,
    query: UserNotificationsQuery,
) -> Result<UserNotificationsResponse> {
    let watermark = conn.query_row(WATERMARK, params![workspace, account], |r| r.get(0))?;
    let window = PageWindow::new(workspace, account, query, watermark)?;
    let mut statement = conn.prepare(window.sql())?;
    let rows = statement
        .query_map(
            params![
                workspace,
                account,
                window.position,
                window.through,
                window.fetch_count()
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut batch = window.batch(rows);
    for id in std::mem::take(&mut batch.ids) {
        batch.observe(id, item(conn, workspace, account, id)?);
    }
    batch.finish()
}

pub(super) async fn list(
    api: &WorkspaceApi,
    context: server_api::ServerRequestContext,
    workspace: String,
    query: UserNotificationsQuery,
) -> ApiResult<UserNotificationsResponse> {
    validate_workspace_scope(api, &workspace)?;
    let account = actor(&context)?;
    let store = api.config_store.clone();
    api.store
        .db_executor()
        .run(move || {
            store.with_conn(|conn| {
                let tx = conn.unchecked_transaction()?;
                crate::store::require_member(&tx, &workspace, &account)?;
                page(&tx, &workspace, &account, query)
            })
        })
        .await
        .map_err(Into::into)
}

pub(super) async fn read(
    api: &WorkspaceApi,
    context: server_api::ServerRequestContext,
    workspace: String,
    id: String,
) -> ApiResult<UserNotification> {
    validate_workspace_scope(api, &workspace)?;
    let account = actor(&context)?;
    let id = notification_id(&id)?;
    let store = api.config_store.clone();
    let recipient = (workspace.clone(), account.clone());
    let (item, changed) = api.store.db_executor().run(move || store.with_conn(|conn| {
        let tx = rusqlite::Transaction::new_unchecked(conn,rusqlite::TransactionBehavior::Immediate)?;
        crate::store::require_member(&tx,&workspace,&account)?;
        let mut current = item(&tx,&workspace,&account,id)?.ok_or_else(notification_unavailable)?;
        let changed = tx.execute(MARK_READ, named_params! {"$1":workspace,"$2":account,"$3":id,"$4":chrono::Utc::now().to_rfc3339()})? > 0;
        if changed { current = item(&tx,&workspace,&account,id)?.expect("visible within write transaction"); }
        tx.commit()?;
        Ok((current,changed))
    })).await?;
    if changed {
        api.user_notification_changes
            .publish(&recipient.0, &recipient.1);
    }
    Ok(item)
}
