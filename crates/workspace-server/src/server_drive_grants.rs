//! Drive effects use common execution authority, never legacy Drive grants.
//!
//! Checks before upload body reception only admit the request; handles retain no authority.
//! Each operation's metadata transaction rechecks Worker liveness, unrevoked grants, and write
//! permission. Human requests also check current User/Account and active Workspace. Incomplete
//! or contradictory Worker/Runtime sources do not fall back to Account authority.
//!
//! Legacy Drive grant rows remain listable/revocable for audit, but neither they
//! nor Profile activation authorize access, and no replacement grant is inferred.
//! Current Subject execution and frozen Worker issuance ceilings remain separate
//! from delegation. Account-root Workers keep their common provenance.
//!
//! Subject effects reserve native authority before Drive/attached Host admission;
//! independent query-only owners avoid inverse connection-mutex acquisition.
//! Standard shared-set holders see live read/delegation contributions, including
//! exclusions. Empty/custom assignments and frozen issued keys are not rewritten.
//! New async-chat resolution exposes Drive; restore retains its saved manifest,
//! so an existing body saved with Drive disabled stays disabled.
use super::*;
use rusqlite::params;
use server_api::{
    DriveApiErrorCode, DriveGrantCreateRequest, DriveGrantListQuery, DriveGrantListResponse,
    DriveGrantResponse, DriveHttpApiError, ServerRequestContext,
};

type DriveResult<T> = std::result::Result<T, DriveHttpApiError>;
fn fail(code: DriveApiErrorCode) -> DriveHttpApiError {
    DriveHttpApiError::new(code)
}

pub(super) fn pre_error(error: impl Into<ApiError>) -> DriveHttpApiError {
    let error = error.into();
    fail(match api_error_status(&error.error).as_u16() {
        401 | 403 => DriveApiErrorCode::Denied,
        404 => DriveApiErrorCode::NotFound,
        409 => DriveApiErrorCode::Conflict,
        413 => DriveApiErrorCode::Limit,
        500..=599 => DriveApiErrorCode::StorageUnavailable,
        _ => DriveApiErrorCode::Invalid,
    })
}
fn mutation_error(error: Error) -> DriveHttpApiError {
    if matches!(
        error,
        Error::Sqlite(_) | Error::Store(_) | Error::DbOperationOutcomeUnknown
    ) {
        fail(DriveApiErrorCode::OutcomeUnknown)
    } else {
        pre_error(error)
    }
}
fn worker_request(context: &ServerRequestContext) -> bool {
    context.runtime_source.is_some()
        || context.worker_source.is_some()
        || context.transport_headers.iter().any(|(name, _)| {
            name.eq_ignore_ascii_case("x-yoi-runtime-id")
                || name.eq_ignore_ascii_case("x-yoi-worker-id")
        })
}
pub(super) fn browser_actor(context: &ServerRequestContext) -> DriveResult<&RequestActor> {
    if worker_request(context) {
        return Err(fail(DriveApiErrorCode::Denied));
    }
    context
        .actor
        .as_ref()
        .ok_or_else(|| fail(DriveApiErrorCode::Denied))
}

pub(super) async fn authorized_drive(
    api: &WorkspaceApi,
    context: &ServerRequestContext,
    workspace_id: &str,
    write: bool,
    requests: Vec<server_api::authorization::OperationAuthorizationRequest>,
) -> DriveResult<workspace_drive::Drive> {
    validate_workspace_scope(api, workspace_id).map_err(pre_error)?;
    let workspace = workspace_id.to_owned();
    let drive = if worker_request(context) {
        // Never fall back to an actor when a Worker/Runtime source is present,
        // incomplete, or inconsistent with its transport identity.
        let headers = current_worker_contract_headers(context)
            .map_err(|_| fail(DriveApiErrorCode::Denied))?;
        let worker = authenticate_worker_mutation_source_owned(api, workspace_id, &headers)
            .await
            .map_err(pre_error)?;
        if context.worker_source.as_ref().is_some_and(|source| {
            source.runtime_id != worker.runtime_id || source.worker_id != worker.worker_id
        }) {
            return Err(fail(DriveApiErrorCode::Denied));
        }
        let source = context
            .runtime_source
            .clone()
            .ok_or_else(|| fail(DriveApiErrorCode::Denied))?;
        // Drive's attached IMMEDIATE transaction fences Host policy, lineage,
        // bindings and ownership through the effect/commit. Nested checks use an
        // independent query-only connection: the ordinary mutex may be held by
        // a writer waiting for that same reservation.
        let reader = Arc::new(
            api.config_store
                .transaction_query_reader()
                .map_err(pre_error)?,
        );
        // Immutable core provenance selects the additional native reservation;
        // this is not an allow verdict. Account-root Workers need no Subject DB.
        let native =
            if subject_authorization::has_subject_authority(api, &worker).map_err(pre_error)? {
                Some(
                    api.feature_storage
                        .open(&api.subjektiv_registration)
                        .map_err(Error::from)
                        .map_err(pre_error)?,
                )
            } else {
                None
            };
        let subjects = native
            .as_ref()
            .map(|native| {
                let database = native
                    .query_reader()
                    .map_err(Error::from)
                    .map_err(pre_error)?;
                crate::subjektiv::SubjektivStore::from_database(database)
                    .map_err(subjektiv_store_error)
                    .map_err(pre_error)
            })
            .transpose()?;
        let mut authority_api = api.clone();
        authority_api.config_store = reader.clone();
        authority_api.store = reader;
        authority_api.subject_authority_store = subjects;
        // Keep nested refreshes off the shared registry mutex. The live Host
        // catalog is fenced below; each check rebuilds this private projection.
        authority_api.permission_registry = Arc::new(RwLock::new(
            api.permission_registry
                .read()
                .map_err(|_| fail(DriveApiErrorCode::StorageUnavailable))?
                .clone(),
        ));
        let drive = api
            .drive()
            .await
            .map_err(pre_error)?
            .with_authority_fence(move || {
                Ok(native
                    .as_ref()
                    .map(|native| native.writer_fence())
                    .transpose()?)
            });
        drive.with_authorizer(move |conn, checking_write| {
            if !crate::store::drive_worker_is_live(conn, true, &workspace, &worker)? {
                return Err(workspace_drive::Error::Denied);
            }
            let authorize = || -> ApiResult<()> {
                authority_api.config_store.with_conn(|connection| {
                    crate::SqliteWorkspaceStore::require_authenticated_subject_request(
                        connection, &workspace, &source, &worker,
                    )
                })?;
                for request in &requests {
                    subject_authorization::authorize(&authority_api, &worker, request)?;
                }
                // A conservative Workspace-wide capability projection, never
                // an execution grant or a union with Subject delegation.
                if checking_write && !write {
                    for operation in [
                        "drive.create_folder",
                        "drive.create_text",
                        "drive.update_text",
                        "drive.delete",
                        "drive.relocate",
                        "drive.upload",
                    ] {
                        subject_authorization::authorize(
                            &authority_api,
                            &worker,
                            &server_api::authorization::OperationAuthorizationRequest {
                                operation: operation.into(),
                                resource:
                                    server_api::authorization::PermissionResource::Workspace {
                                        workspace_id: workspace.clone(),
                                    },
                            },
                        )?;
                    }
                }
                Ok(())
            };
            authorize().map_err(|error| match error.error {
                Error::WorkspacePermissionDenied(_) => workspace_drive::Error::Denied,
                error => workspace_drive::Error::Storage(
                    feature_storage::FeatureStorageError::operation(error.to_string()),
                ),
            })
        })
    } else {
        let actor = browser_actor(context)?;
        let account = actor.account_id.clone();
        let user = actor.user_id.clone();
        let drive = api.drive().await.map_err(pre_error)?;
        // Attached-authority transactions recheck membership, including after body reception.
        drive.with_authorizer(move |conn, _write| {
            let member: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM yoi_workspace_authority.workspaces ws
                CROSS JOIN yoi_workspace_authority.users u
                WHERE ws.workspace_id=?1 AND ws.state='active' AND u.account_id=?2 AND u.user_id=?3
                AND (ws.owner_account_id=?2 OR EXISTS(SELECT 1 FROM yoi_workspace_authority.workspace_members m WHERE m.workspace_id=ws.workspace_id AND m.account_id=?2))
                AND NOT EXISTS(SELECT 1 FROM yoi_workspace_authority.user_activations p WHERE p.user_id=u.user_id))",
                params![workspace,account,user],|row|row.get(0))?;
            if !member { return Err(workspace_drive::Error::Denied); }
            Ok(())
        })
    };
    check_authorized(api.store.db_executor(), drive, write).await
}

pub(super) async fn check_authorized(
    executor: crate::db_executor::DbExecutor,
    drive: workspace_drive::Drive,
    write: bool,
) -> DriveResult<workspace_drive::Drive> {
    // Reject missing/read-only grants before upload body reception. This check
    // is admission only: every later operation rechecks under its own lock.
    executor
        .run(move || {
            Ok::<_, Error>((|| {
                drive.check_authorized(write)?;
                Ok::<_, workspace_drive::Error>(drive)
            })())
        })
        .await
        .map_err(|_| fail(DriveApiErrorCode::StorageUnavailable))?
        .map_err(|error| {
            fail(match error {
                workspace_drive::Error::Denied => DriveApiErrorCode::Denied,
                workspace_drive::Error::Fenced | workspace_drive::Error::Conflict => {
                    DriveApiErrorCode::Conflict
                }
                workspace_drive::Error::NotFound => DriveApiErrorCode::NotFound,
                workspace_drive::Error::Invalid(_) => DriveApiErrorCode::Invalid,
                _ => DriveApiErrorCode::StorageUnavailable,
            })
        })
}

#[derive(Clone, Copy)]
pub(super) enum AuditBackend<'a> {
    Sqlite(&'a WorkspaceApi),
    #[cfg(unix)]
    Postgres(&'a crate::worker_source::PostgresCatalog),
}

impl AuditBackend<'_> {
    async fn require_owner(&self, workspace: &str, actor: &RequestActor) -> DriveResult<()> {
        match self {
            Self::Sqlite(api) => require_workspace_owner(api, workspace, actor, "Drive grants")
                .await
                .map_err(pre_error),
            #[cfg(unix)]
            Self::Postgres(store) => store
                .authorize_drive_grant_owner(workspace, actor)
                .await
                .map_err(pre_error),
        }
    }
}

pub(super) async fn create_grant(
    backend: AuditBackend<'_>,
    context: &ServerRequestContext,
    workspace_id: &str,
    request: DriveGrantCreateRequest,
) -> DriveResult<DriveGrantResponse> {
    let actor = browser_actor(context)?;
    backend.require_owner(workspace_id, actor).await?;
    let _ = request;
    // Retain historical list/revoke for audit, but issue no inert legacy grants.
    // Neither retained rows nor their read/write bit can mint common authority.
    Err(fail(DriveApiErrorCode::Invalid))
}

pub(super) async fn revoke_grant(
    backend: AuditBackend<'_>,
    context: &ServerRequestContext,
    workspace_id: &str,
    grant_id: &str,
) -> DriveResult<DriveGrantResponse> {
    let actor = browser_actor(context)?;
    backend.require_owner(workspace_id, actor).await?;
    let id = validate_grant_id(grant_id)?;
    let revoked = match backend {
        AuditBackend::Sqlite(api) => {
            let (workspace, grant, actor) = (
                workspace_id.to_owned(),
                grant_id.to_owned(),
                actor.account_id.clone(),
            );
            let store = api.store.clone();
            api.store
                .db_executor()
                .run(move || store.revoke_workspace_drive_grant(&workspace, &grant, &actor))
                .await
        }
        #[cfg(unix)]
        AuditBackend::Postgres(store) => store.revoke_drive_grant(workspace_id, actor, id).await,
    };
    #[cfg(not(unix))]
    let _ = id;
    revoked
        .map_err(mutation_error)?
        .ok_or_else(|| fail(DriveApiErrorCode::NotFound))
}

fn validate_grant_id(id: &str) -> DriveResult<i64> {
    id.parse::<i64>()
        .ok()
        .filter(|&n| n > 0 && n.to_string() == id)
        .ok_or_else(|| fail(DriveApiErrorCode::Invalid))
}

pub(super) async fn list_grants(
    backend: AuditBackend<'_>,
    context: &ServerRequestContext,
    workspace_id: &str,
    query: DriveGrantListQuery,
) -> DriveResult<DriveGrantListResponse> {
    let actor = browser_actor(context)?;
    backend.require_owner(workspace_id, actor).await?;
    let limit = query.limit.unwrap_or(100) as usize;
    if limit == 0 || limit > 200 {
        return Err(fail(DriveApiErrorCode::Invalid));
    }
    let after = query
        .after
        .as_deref()
        .map(validate_grant_id)
        .transpose()?
        .unwrap_or(0);
    let mut grants = match backend {
        AuditBackend::Sqlite(api) => {
            let workspace = workspace_id.to_owned();
            let store = api.store.clone();
            api.store
                .db_executor()
                .run(move || {
                    store.list_workspace_drive_grants(&workspace, limit + 1, query.after.as_deref())
                })
                .await
        }
        #[cfg(unix)]
        AuditBackend::Postgres(store) => {
            store
                .list_drive_grants(workspace_id, actor, limit as i64 + 1, after)
                .await
        }
    }
    .map_err(pre_error)?;
    #[cfg(not(unix))]
    let _ = after;
    let more = grants.len() > limit;
    grants.truncate(limit);
    let next_after = if more {
        grants.last().map(|g| g.grant_id.clone())
    } else {
        None
    };
    Ok(DriveGrantListResponse { grants, next_after })
}
