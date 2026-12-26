//! Catalog HTTP boundaries common to normal startup and the migration slice.

#[cfg(unix)]
use super::catalog_worker_create::VerifiedWorkerRuntime;
use super::*;
#[cfg(unix)]
use crate::hosts::WorkspaceWorkerRuntime;
use api_macros::Operation;
use server_api::server_api_operations::{Health, HostingAccess};

#[cfg(unix)]
#[path = "catalog_drive_routes.rs"]
mod drive_routes;

#[cfg(unix)]
#[path = "catalog_membership_routes.rs"]
mod membership;
#[cfg(unix)]
#[path = "catalog_runtime_trust_route.rs"]
mod runtime_trust;

#[cfg(unix)]
#[path = "catalog_runtime_config_route.rs"]
mod runtime_config;
#[cfg(unix)]
pub(super) use runtime_config::postgres_runtime_config_router;
#[cfg(unix)]
#[path = "catalog_ticket_classification_routes.rs"]
mod ticket_classification;
#[cfg(unix)]
pub(super) use ticket_classification::postgres_ticket_classification_router;

#[cfg(unix)]
#[path = "catalog_worker_read_routes.rs"]
mod worker_read;
#[cfg(unix)]
pub(super) use worker_read::postgres_worker_read_router;

#[cfg(unix)]
#[path = "catalog_workdir_authorization.rs"]
mod workdir_authorization;
#[cfg(unix)]
pub(super) use workdir_authorization::postgres_workdir_authorization_router;

#[derive(Clone)]
pub(super) enum CatalogStore {
    Current(Arc<dyn ControlPlaneStore>),
    #[cfg(unix)]
    Postgres(Arc<crate::worker_source::PostgresCatalog>),
}

#[derive(Clone)]
struct AccessState {
    store: CatalogStore,
    cookie_name: String,
}

pub(super) async fn lookup_hosting_access(
    store: CatalogStore,
    headers: &HeaderMap,
    cookie_name: &str,
) -> ApiResult<server_api::HostingAccess> {
    let bearer = crate::auth::parse_bearer(headers);
    let session = parse_cookie(headers, cookie_name);
    let authenticated_role = if bearer.is_none() && session.is_none() {
        None
    } else {
        match store {
            CatalogStore::Current(store) => {
                store
                    .db_executor()
                    .run(move || {
                        crate::auth::resolve_request_actor_sync(store.as_ref(), bearer, session)?
                            .map(|actor| store.is_hosting_admin(&actor.user_id))
                            .transpose()
                    })
                    .await?
            }
            #[cfg(unix)]
            CatalogStore::Postgres(store) => store.hosting_access(bearer, session).await?,
        }
    };
    let is_admin = authenticated_role
        .ok_or_else(|| auth_error("auth_required", "current authentication required"))?;
    Ok(server_api::HostingAccess { is_admin })
}

// Use the existing operation metadata and response codec without requiring
// the partial catalog to implement the full ServerApi trait.
pub(super) fn access_router(store: CatalogStore, cookie_name: String) -> Router {
    Router::new()
        .route(HostingAccess::METADATA.path, axum::routing::get(access))
        .with_state(AccessState { store, cookie_name })
}

async fn access(State(state): State<AccessState>, headers: HeaderMap) -> Response {
    let result = lookup_hosting_access(state.store, &headers, &state.cookie_name).await;
    let mut response = match result {
        Ok(access) => api_macros::axum::json_response(StatusCode::OK, access),
        Err(error) => {
            let error = error.into_repository_api_error();
            let status = api_macros::HttpError::status_code(&error);
            api_macros::axum::http_error_response(api_macros::axum::status(status), error)
        }
    };
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(super) fn health() -> server_api::HealthResponse {
    server_api::HealthResponse {
        status: "ok".to_string(),
    }
}

pub(super) fn health_router() -> Router {
    Router::new().route(
        Health::METADATA.path,
        axum::routing::get(|| async { Json(health()) }),
    )
}

pub(super) fn catalog_router(store: CatalogStore, cookie_name: String) -> Router {
    health_router().merge(access_router(store, cookie_name))
}

/// Only the catalog capabilities whose storage has been wired are routable.
/// Full Workspace APIs still require the full Workspace server and stores.
#[derive(Clone)]
pub(super) enum WorkspaceCatalogRoutes {
    Current(WorkspaceServerApi),
    #[cfg(unix)]
    Postgres {
        store: Arc<crate::worker_source::PostgresCatalog>,
        signing_materials: Arc<dyn WorkspaceSigningMaterialStore>,
        browser_origins: Arc<[String]>,
        notification_changes: crate::user_notifications::Changes,
        ticket_source_runtime: Option<VerifiedWorkerRuntime>,
    },
}

impl WorkspaceCatalogRoutes {
    #[cfg(unix)]
    pub(super) fn postgres_external_workdir_inspection(&self) -> Router {
        use server_api::server_api_operations::ExternalWorkdirGrantGet;
        Router::new()
            .route(
                ExternalWorkdirGrantGet::METADATA.path,
                get(inspect_external_grant),
            )
            .route_layer(middleware::from_fn_with_state(
                self.clone(),
                authenticate_catalog,
            ))
            .with_state(self.clone())
    }

    #[cfg(unix)]
    pub(super) fn postgres_subject_policy_routes(
        &self,
        native: Option<super::catalog_worker_create::VerifiedWorkerRuntime>,
    ) -> Router {
        Router::new()
            .route(
                server_api::server_api_operations::SubjektivSubjectPolicyGet::METADATA.path,
                get(postgres_subject_policy_view).put(move |state, actor, path, headers, input| {
                    postgres_subject_policy_set(state, actor, path, headers, input, native.clone())
                }),
            )
            .route_layer(middleware::from_fn_with_state(
                self.clone(),
                authenticate_catalog,
            ))
            .with_state(self.clone())
    }

    fn store(&self) -> CatalogStore {
        match self {
            Self::Current(api) => CatalogStore::Current(api.store.clone()),
            #[cfg(unix)]
            Self::Postgres { store, .. } => CatalogStore::Postgres(store.clone()),
        }
    }

    pub(super) async fn actor(&self, headers: &HeaderMap) -> Result<Option<RequestActor>> {
        match self {
            Self::Current(api) => resolve_server_actor(api, headers).await,
            #[cfg(unix)]
            Self::Postgres { store, .. } => {
                let bearer = crate::auth::parse_bearer(headers);
                let session = parse_cookie(headers, crate::config::DEFAULT_AUTH_COOKIE_NAME);
                if bearer.is_none() && session.is_none() {
                    return Ok(None);
                }
                store.resolve_request_actor(bearer, session).await
            }
        }
    }

    pub(super) async fn list(
        &self,
        actor: Option<RequestActor>,
        query: server_api::WorkspaceListQuery,
    ) -> std::result::Result<WorkspaceCatalogListResponse, server_api::RepositoryApiError> {
        let Some(actor) = actor else {
            return if self
                .store()
                .workspaces()
                .await
                .map_err(contract_error)?
                .is_empty()
            {
                Ok(WorkspaceCatalogListResponse(Vec::new()))
            } else {
                Err(server_api::RepositoryApiError::new(
                    StatusCode::UNAUTHORIZED.as_u16(),
                    "Unauthorized",
                    "authentication required",
                    Vec::new(),
                ))
            };
        };
        let limit = query.limit.unwrap_or(100).try_into().unwrap_or(200);
        let workspaces = match self {
            Self::Current(api) => {
                let catalog = api.catalog.clone();
                api.store
                    .db_executor()
                    .run(move || catalog.list(&actor.account_id, limit))
                    .await
            }
            #[cfg(unix)]
            Self::Postgres { store, .. } => {
                store
                    .list_visible_workspaces(&actor.account_id, limit)
                    .await
            }
        }
        .map_err(contract_error)?;
        Ok(WorkspaceCatalogListResponse(
            workspaces.into_iter().map(workspace_summary).collect(),
        ))
    }

    pub(super) async fn create(
        &self,
        actor: Option<RequestActor>,
        request: WorkspaceCreateRequest,
    ) -> std::result::Result<WorkspaceCreateResponse, server_api::RepositoryApiError> {
        let actor = actor.ok_or_else(|| {
            server_api::RepositoryApiError::new(
                StatusCode::FORBIDDEN.as_u16(),
                "Forbidden",
                "Workspace creation requires an authenticated owner",
                Vec::new(),
            )
        })?;
        let created = match self {
            Self::Current(api) => {
                let catalog = api.catalog.clone();
                let created = api
                    .store
                    .db_executor()
                    .run(move || catalog.create(request, actor.account_id))
                    .await
                    .map_err(contract_error)?;
                api.router_for_workspace(&created.workspace.workspace_id)
                    .await
                    .map_err(contract_error)?;
                created
            }
            #[cfg(unix)]
            Self::Postgres {
                store,
                signing_materials,
                ..
            } => store
                .create_workspace(request, actor.account_id, signing_materials.clone())
                .await
                .map_err(contract_error)?,
        };
        Ok(workspace_create_response(created))
    }

    pub(super) fn router(self) -> Router {
        use server_api::server_api_operations::{WorkspaceCatalogCreate, WorkspaceCatalogList};
        Router::new()
            .route(
                WorkspaceCatalogList::METADATA.path,
                axum::routing::get(list_workspaces),
            )
            .route(
                WorkspaceCatalogCreate::METADATA.path,
                axum::routing::post(create_workspace),
            )
            .layer(middleware::from_fn_with_state(
                self.clone(),
                authenticate_catalog,
            ))
            .with_state(self)
    }
}

/// Ordinary Ticket operations backed by the selected PostgreSQL catalog.
#[cfg(unix)]
impl WorkspaceCatalogRoutes {
    pub(super) fn postgres_ticket_routes(&self) -> Router {
        use server_api::server_api_operations::{
            TicketBrowse, TicketCaseUpdate, TicketConversationComment, TicketCreateRecord,
            TicketEventAppend, TicketGet, TicketList, TicketPostGet, TicketQuery,
            TicketRecordItemEdit, TicketRecordPostEdit, TicketShow,
        };
        let Self::Postgres {
            store,
            notification_changes,
            ..
        } = self
        else {
            unreachable!("PostgreSQL Ticket routes require a PostgreSQL catalog");
        };
        let service = Arc::new(ServerApiContractService::PostgresUserNotifications(
            store.clone(),
            notification_changes.clone(),
        ));
        let notification_routes = server_api::server_support::websocket_route::<
            server_api::server_api_operations::WorkspaceProtocolWebSocket,
            _,
            _,
            _,
        >(Router::new(), upgrade_catalog_notifications)
        .with_state(self.clone())
        .merge(user_notifications::routes(service))
        .route_layer(middleware::from_fn_with_state(
            self.clone(),
            authenticate_notification_request,
        ));
        Router::new()
            .route(TicketList::METADATA.path, axum::routing::get(list_tickets))
            .route(
                TicketBrowse::METADATA.path,
                axum::routing::post(browse_tickets),
            )
            .route(
                TicketQuery::METADATA.path,
                axum::routing::post(query_tickets),
            )
            .route(
                TicketCreateRecord::METADATA.path,
                axum::routing::post(create_ticket),
            )
            .route(TicketGet::METADATA.path, axum::routing::patch(edit_ticket))
            .route(
                TicketRecordItemEdit::METADATA.path,
                axum::routing::patch(edit_record_item),
            )
            .route(
                TicketRecordPostEdit::METADATA.path,
                axum::routing::patch(edit_record_post),
            )
            .route(
                TicketPostGet::METADATA.path,
                axum::routing::get(get_post).patch(edit_post),
            )
            .route(
                TicketConversationComment::METADATA.path,
                axum::routing::post(post_comment),
            )
            .route(
                TicketEventAppend::METADATA.path,
                axum::routing::post(append_event),
            )
            .route(
                TicketCaseUpdate::METADATA.path,
                axum::routing::post(update_case),
            )
            .route(TicketShow::METADATA.path, axum::routing::post(show_ticket))
            .with_state(self.clone())
            .route_layer(middleware::from_fn_with_state(
                self.clone(),
                authenticate_ticket_request,
            ))
            .merge(notification_routes)
    }
}

#[cfg(unix)]
async fn authenticate_ticket_request(
    State(routes): State<WorkspaceCatalogRoutes>,
    request: Request,
    next: Next,
) -> Response {
    authenticate_catalog_user(routes, request, next, false).await
}

#[cfg(unix)]
async fn authenticate_notification_request(
    State(routes): State<WorkspaceCatalogRoutes>,
    request: Request,
    next: Next,
) -> Response {
    authenticate_catalog_user(routes, request, next, true).await
}

#[cfg(unix)]
async fn authenticate_catalog_user(
    routes: WorkspaceCatalogRoutes,
    mut request: Request,
    next: Next,
    notifications: bool,
) -> Response {
    let headers = request.headers();
    // A Runtime proof selects a distinct authentication path. Until Worker
    // grants are wired here, never let a proof or source hint select the human
    // path, even if a valid human credential was also supplied.
    if headers.contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        || headers.contains_key("x-yoi-runtime-id")
        || headers.contains_key("x-yoi-worker-id")
    {
        return repository_api_rejection(
            request.uri().path(),
            StatusCode::FORBIDDEN,
            "Runtime Ticket requests are not available on this PostgreSQL catalog",
        );
    }
    let actor = match catalog_actor_at_origin(
        &routes,
        headers,
        request.method(),
        notifications,
        notifications,
    )
    .await
    {
        Ok(Some(actor)) => actor,
        Ok(None) => {
            return repository_api_rejection(
                request.uri().path(),
                StatusCode::UNAUTHORIZED,
                "authentication required",
            );
        }
        Err(rejection) => return *rejection,
    };
    let context = server_request_context(
        Some(actor.clone()),
        None,
        None,
        request_origin(headers),
        headers,
    );
    request.extensions_mut().insert(context);
    request.extensions_mut().insert(CatalogTicketActor(actor));
    next.run(request).await
}

#[cfg(unix)]
#[derive(Clone)]
struct CatalogTicketActor(RequestActor);

#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct CatalogNotificationConnection {
    routes: WorkspaceCatalogRoutes,
    workspace: String,
    account: String,
    headers: HeaderMap,
}

#[cfg(unix)]
impl CatalogNotificationConnection {
    pub(crate) fn notifications(&self) -> crate::user_notifications::ChangeSubscription {
        let WorkspaceCatalogRoutes::Postgres {
            notification_changes,
            ..
        } = &self.routes
        else {
            unreachable!("catalog subscription requires PostgreSQL");
        };
        notification_changes.subscribe(&self.workspace, &self.account)
    }

    pub(crate) async fn revalidate(&self) -> Result<()> {
        // Recheck the same credentials rather than retaining a successful
        // upgrade as authority. A queued invalidation cannot outlive revocation.
        let Some(actor) = self.routes.actor(&self.headers).await? else {
            return Err(Error::WorkspacePermissionDenied(
                "Workspace credentials were revoked".into(),
            ));
        };
        if actor.account_id != self.account
            || !catalog_browser_origin_allowed(&self.routes, &actor, &self.headers)
        {
            return Err(Error::WorkspacePermissionDenied(
                "Workspace connection authorization changed".into(),
            ));
        }
        let WorkspaceCatalogRoutes::Postgres { store, .. } = &self.routes else {
            unreachable!("catalog subscription requires PostgreSQL");
        };
        store
            .authorize_notification_subscription(&self.workspace, &self.account)
            .await
            .map_err(|error| match error {
                Error::WorkspaceIdMismatch => {
                    Error::WorkspacePermissionDenied("Workspace access was removed".into())
                }
                other => other,
            })
    }
}

#[cfg(unix)]
async fn upgrade_catalog_notifications(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(workspace): AxumPath<String>,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    let WorkspaceCatalogRoutes::Postgres { store, .. } = &routes else {
        unreachable!("catalog upgrade requires PostgreSQL");
    };
    if let Err(error) = store
        .authorize_notification_subscription(&workspace, &actor.account_id)
        .await
    {
        return server_error_response(error);
    }
    let connection = CatalogNotificationConnection {
        routes,
        workspace,
        account: actor.account_id,
        headers,
    };
    ws.on_upgrade(move |socket| {
        crate::workspace_subscription::serve_catalog_subscription(connection, socket)
    })
    .into_response()
}

#[cfg(unix)]
async fn create_ticket(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    Json(server_api::CreateTicketRecordRequest(mut input)): Json<
        server_api::CreateTicketRecordRequest,
    >,
) -> Response {
    let WorkspaceCatalogRoutes::Postgres { store, .. } = routes else {
        return server_error_response(Error::Config(
            "PostgreSQL Ticket router has no PostgreSQL store".into(),
        ));
    };
    input.author = match ticket_user_author(&actor) {
        Ok(author) => Some(author),
        Err(error) => return catalog_error_response(contract_error(error)),
    };
    match store.create_ticket(&workspace_id, &actor, input).await {
        Ok(body) => {
            api_macros::axum::json_response(StatusCode::OK, server_api::TicketRecordRef(body))
        }
        Err(error) => catalog_error_response(contract_error(error)),
    }
}

fn contract_error(error: Error) -> server_api::RepositoryApiError {
    ApiError::from(error).into_repository_api_error()
}

pub(super) fn catalog_error_response(error: server_api::RepositoryApiError) -> Response {
    let status = api_macros::HttpError::status_code(&error);
    api_macros::axum::http_error_response(api_macros::axum::status(status), error)
}

#[derive(Clone)]
struct CatalogActor(Option<RequestActor>);

async fn authenticate_catalog(
    State(catalog): State<WorkspaceCatalogRoutes>,
    mut request: Request,
    next: Next,
) -> Response {
    match catalog_actor_for_request(&catalog, request.headers(), request.method()).await {
        Ok(actor) => request.extensions_mut().insert(CatalogActor(actor)),
        Err(rejection) => return *rejection,
    };
    next.run(request).await
}

pub(super) async fn catalog_actor_for_request(
    catalog: &WorkspaceCatalogRoutes,
    headers: &HeaderMap,
    method: &Method,
) -> std::result::Result<Option<RequestActor>, Box<Response>> {
    catalog_actor_at_origin(catalog, headers, method, false, false).await
}

#[cfg(unix)]
pub(super) async fn catalog_actor_for_browser_mutation(
    catalog: &WorkspaceCatalogRoutes,
    headers: &HeaderMap,
    method: &Method,
) -> std::result::Result<Option<RequestActor>, Box<Response>> {
    catalog_actor_at_origin(catalog, headers, method, true, false).await
}

fn catalog_browser_origin_allowed(
    catalog: &WorkspaceCatalogRoutes,
    actor: &RequestActor,
    headers: &HeaderMap,
) -> bool {
    !matches!(actor.auth_method, ActorAuthMethod::BrowserSession)
        || match catalog {
            WorkspaceCatalogRoutes::Current(api) => allowed_request_origin(&api.template, headers),
            #[cfg(unix)]
            WorkspaceCatalogRoutes::Postgres {
                browser_origins, ..
            } => allowed_request_origin_from(browser_origins, headers),
        }
}

async fn catalog_actor_at_origin(
    catalog: &WorkspaceCatalogRoutes,
    headers: &HeaderMap,
    method: &Method,
    configured_postgres_origin: bool,
    protect_upgrade: bool,
) -> std::result::Result<Option<RequestActor>, Box<Response>> {
    let actor = catalog
        .actor(headers)
        .await
        .map_err(|error| Box::new(server_error_response(error)))?;
    // Explicitly opt in per route group; configuring an origin does not enable
    // unrelated catalog mutations or upgrades.
    let check_origin =
        !method.is_safe() || (protect_upgrade && headers.contains_key(axum::http::header::UPGRADE));
    if let Some(actor) = &actor
        && check_origin
        && matches!(actor.auth_method, ActorAuthMethod::BrowserSession)
        && ((!configured_postgres_origin && !matches!(catalog, WorkspaceCatalogRoutes::Current(_)))
            || !catalog_browser_origin_allowed(catalog, actor, headers))
    {
        return Err(Box::new(forbidden_server_response(if protect_upgrade {
            "cookie-authenticated mutations and upgrades require the configured Browser origin"
        } else {
            "cookie-authenticated mutations require the configured Browser origin"
        })));
    }
    Ok(actor)
}

#[cfg(unix)]
async fn inspect_external_grant(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogActor(actor)): axum::Extension<CatalogActor>,
    AxumPath((workspace, grant_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    use workdir::management_failure::WorkdirManagementOperation as Op;
    let WorkspaceCatalogRoutes::Postgres { store, .. } = routes else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if headers.contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        || headers.contains_key("x-yoi-runtime-id")
        || headers.contains_key("x-yoi-worker-id")
    {
        return repository_api_rejection(
            "",
            StatusCode::FORBIDDEN,
            "External Workdir inspection requires an authenticated account",
        );
    }
    let Some(actor) = actor else {
        return repository_api_rejection("", StatusCode::UNAUTHORIZED, "authentication required");
    };
    let result = external_workdir_inspection(&store, &workspace, &grant_id, &actor).await;
    match result {
        Ok(response) => api_macros::axum::json_response(StatusCode::OK, response),
        Err(error) => {
            let error = error.into_workdir_management_api_error(Op::GrantInspect);
            let status = api_macros::HttpError::status_code(&error);
            api_macros::axum::http_error_response(api_macros::axum::status(status), error)
        }
    }
}

#[cfg(unix)]
pub(super) async fn external_workdir_inspection(
    store: &crate::worker_source::PostgresCatalog,
    workspace: &str,
    grant_id: &str,
    actor: &RequestActor,
) -> ApiResult<ExternalWorkdirGrantResponse> {
    use crate::worker_source::ExternalGrantInspection;
    match store
        .inspect_external_workdir_grant(workspace, grant_id, actor)
        .await?
    {
        ExternalGrantInspection::Missing => Err(external_workdir_inspection_missing()),
        ExternalGrantInspection::NotCreator { retired } => {
            Err(external_workdir_inspection_creator_error(retired))
        }
        ExternalGrantInspection::Live {
            grant,
            cleanup_state,
            cleanup_document,
            observations,
        } => {
            let failures = cleanup_document
                .as_deref()
                .map(crate::grant_cleanup_operation::diagnostic_failures)
                .unwrap_or_default();
            Ok(project_external_workdir_grant(
                &grant,
                cleanup_state,
                failures
                    .iter()
                    .filter_map(external_grant_failure::publish)
                    .collect(),
                external_grant_failure::project_connection_observations(
                    observations,
                    grant.generation,
                ),
            )?)
        }
        ExternalGrantInspection::Retired {
            mut response,
            observations,
        } => {
            response.connection_observations =
                external_grant_failure::project_connection_observations(
                    observations,
                    response.generation,
                );
            Ok(response)
        }
    }
}

async fn list_workspaces(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogActor(actor)): axum::Extension<CatalogActor>,
    axum::extract::Query(query): axum::extract::Query<server_api::WorkspaceListQuery>,
) -> Response {
    match routes.list(actor, query).await {
        Ok(body) => api_macros::axum::json_response(StatusCode::OK, body),
        Err(error) => catalog_error_response(error),
    }
}

async fn create_workspace(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogActor(actor)): axum::Extension<CatalogActor>,
    Json(request): Json<WorkspaceCreateRequest>,
) -> Response {
    match routes.create(actor, request).await {
        Ok(body) => api_macros::axum::json_response(
            api_macros::axum::status(api_macros::HttpSuccess::status_code(&body)),
            body,
        ),
        Err(error) => catalog_error_response(error),
    }
}

#[cfg(unix)]
async fn show_ticket(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(path): AxumPath<ScopedRecordPath>,
    Json(request): Json<server_api::TicketShowRequest>,
) -> Response {
    ticket_detail(routes, actor, path, request).await
}

#[cfg(unix)]
async fn ticket_detail(
    routes: WorkspaceCatalogRoutes,
    actor: RequestActor,
    path: ScopedRecordPath,
    request: server_api::TicketShowRequest,
) -> Response {
    let WorkspaceCatalogRoutes::Postgres {
        store,
        ticket_source_runtime,
        ..
    } = routes
    else {
        return server_error_response(Error::Config(
            "PostgreSQL Ticket router has no PostgreSQL store".into(),
        ));
    };
    match store
        .read_ticket_detail_with_source(
            &path.workspace_id,
            &actor,
            &path.id,
            request,
            ticket_source_runtime.as_ref().map(|native| &native.binding),
            |repository, digest, selector| {
                observe_ticket_source(ticket_source_runtime.as_ref(), repository, digest, selector)
            },
        )
        .await
    {
        Ok(detail) => api_macros::axum::json_response(StatusCode::OK, detail),
        Err(error) => catalog_error_response(contract_error(error)),
    }
}

#[cfg(unix)]
#[derive(serde::Deserialize)]
struct TicketPostPath {
    workspace_id: String,
    id: String,
    event_ref: String,
}

#[cfg(unix)]
async fn edit_ticket(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(path): AxumPath<ScopedRecordPath>,
    Json(request): Json<server_api::BrowserEditTicketRequest>,
) -> Response {
    let edit = match browser_item_edit(request) {
        Ok(edit) => edit,
        Err(error) => return catalog_error_response(error.into_repository_api_error()),
    };
    postgres_ticket_page(routes, async |store| {
        store
            .edit_ticket_detail(&path.workspace_id, &actor, &path.id, edit)
            .await
    })
    .await
}

#[cfg(unix)]
async fn edit_record_item(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(path): AxumPath<ScopedRecordPath>,
    Json(request): Json<server_api::EditTicketRecordItemRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .edit_ticket_item(&path.workspace_id, &actor, &path.id, request.0)
            .await
            .map(server_api::TicketRecord)
    })
    .await
}

#[cfg(unix)]
async fn edit_record_post(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(path): AxumPath<ScopedRecordPath>,
    Json(request): Json<server_api::EditTicketPostRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .edit_ticket_post(&path.workspace_id, &actor, &path.id, request.0)
            .await
            .map(server_api::TicketPostSnapshots)
    })
    .await
}

#[cfg(unix)]
async fn get_post(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(path): AxumPath<TicketPostPath>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .read_ticket_post(&path.workspace_id, &actor, &path.id, &path.event_ref)
            .await
    })
    .await
}

#[cfg(unix)]
async fn edit_post(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(path): AxumPath<TicketPostPath>,
    Json(request): Json<server_api::TicketPostEditRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .edit_ticket_post_detail(
                &path.workspace_id,
                &actor,
                &path.id,
                &path.event_ref,
                request,
            )
            .await
    })
    .await
}

#[cfg(unix)]
async fn post_comment(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(path): AxumPath<ScopedRecordPath>,
    Json(request): Json<server_api::TicketConversationCommentRequest>,
) -> Response {
    let WorkspaceCatalogRoutes::Postgres {
        notification_changes,
        ..
    } = &routes
    else {
        unreachable!("catalog post requires PostgreSQL");
    };
    let changes = notification_changes.clone();
    postgres_ticket_page(routes, async |store| {
        store
            .post_ticket_comment(
                &path.workspace_id,
                &actor,
                &path.id,
                ticket::TicketConversationComment {
                    operation_key: request.operation_key,
                    body: MarkdownText::new(request.body),
                    mentions: request.mentions,
                    reply_to: request.reply_to,
                    author: None,
                },
            )
            .await
            .map(|(receipt, inserted)| {
                if inserted {
                    changes.publish_user_mentions(&path.workspace_id, &receipt.mentions);
                }
                server_api::TicketConversationCommentResponse(receipt)
            })
    })
    .await
}

#[cfg(unix)]
async fn append_event(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(path): AxumPath<ScopedRecordPath>,
    Json(request): Json<server_api::BrowserAppendTicketEventRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        if !matches!(request.role, server_api::BrowserTicketThreadRole::Comment) {
            return Err(Error::InvalidInput(
                "Only ordinary comment events are supported on this PostgreSQL catalog".into(),
            ));
        }
        store
            .add_ticket_comment(
                &path.workspace_id,
                &actor,
                &path.id,
                NewTicketEvent::new(TicketEventKind::Comment, request.body),
            )
            .await
    })
    .await
}

#[cfg(unix)]
async fn update_case(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath((workspace, reference)): AxumPath<(String, String)>,
    Json(request): Json<server_api::TicketCaseUpdateRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        let updated = store
            .update_ticket_case(
                &workspace,
                &actor,
                &reference,
                ticket::TicketCaseUpdate {
                    expected_content_digest: request.expected_content_digest,
                    expected_state: request.expected_state,
                    expected_closure_operation_key: request.expected_closure_operation_key,
                    operation_key: request.operation_key,
                    action: request.action,
                    explanation: request.explanation,
                    references: request.references,
                    author: None,
                },
            )
            .await?;
        Ok(ticket_case_response(updated, None))
    })
    .await
}

#[cfg(unix)]
async fn list_tickets(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    Query(query): Query<server_api::TicketListHttpQuery>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store.list_tickets(&workspace_id, &actor, query).await
    })
    .await
}

#[cfg(unix)]
async fn browse_tickets(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    Json(query): Json<server_api::TicketBrowseQueryRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store.browse_tickets(&workspace_id, &actor, query).await
    })
    .await
}

#[cfg(unix)]
async fn query_tickets(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    Json(query): Json<server_api::TicketQueryRequest>,
) -> Response {
    let ticket_source_runtime = match &routes {
        WorkspaceCatalogRoutes::Postgres {
            ticket_source_runtime,
            ..
        } => ticket_source_runtime.as_ref(),
        _ => None,
    }
    .cloned();
    postgres_ticket_page(routes, async |store| {
        store
            .query_tickets(
                &workspace_id,
                &actor,
                query,
                ticket_source_runtime.as_ref().map(|native| &native.binding),
                |repository, digest, selector| {
                    observe_ticket_source(
                        ticket_source_runtime.as_ref(),
                        repository,
                        digest,
                        selector,
                    )
                },
            )
            .await
    })
    .await
}

#[cfg(unix)]
pub(super) async fn observe_ticket_source(
    native: Option<&VerifiedWorkerRuntime>,
    repository: crate::store::RepositoryRecord,
    digest: String,
    selector: String,
) -> std::result::Result<String, server_api::MergeRequestRefDiagnostic> {
    let native = native.ok_or_else(|| server_api::MergeRequestRefDiagnostic {
        code: "source_ref_runtime_unavailable".into(),
        message: "No Runtime source observer is configured".into(),
    })?;
    let workspace = repository.workspace_id.clone();
    let repository = super::catalog_mr_routes::configured_repository(repository);
    super::catalog_mr_provider::observe_published_source_ref(
        native,
        &workspace,
        &repository,
        &selector,
        &digest,
    )
    .await
    .map(|observation| observation.resolved_ref)
    .map_err(merge_ref_diagnostic)
}

#[cfg(unix)]
async fn postgres_ticket_page<T: serde::Serialize>(
    routes: WorkspaceCatalogRoutes,
    read: impl AsyncFnOnce(&Arc<crate::worker_source::PostgresCatalog>) -> Result<T>,
) -> Response {
    let WorkspaceCatalogRoutes::Postgres { store, .. } = routes else {
        return server_error_response(Error::Config(
            "PostgreSQL Ticket router has no PostgreSQL store".into(),
        ));
    };
    match read(&store).await {
        Ok(body) => api_macros::axum::json_response(StatusCode::OK, body),
        Err(error) => catalog_error_response(contract_error(error)),
    }
}

#[cfg(unix)]
async fn postgres_subject_policy_view(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogActor(actor)): axum::Extension<CatalogActor>,
    AxumPath((workspace, subject)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Ok(actor) = postgres_subject_policy_actor(actor, &headers) else {
        return postgres_subject_policy_actor_denied();
    };
    let WorkspaceCatalogRoutes::Postgres { store, .. } = routes else {
        unreachable!()
    };
    match store.subject_policy_view(workspace, subject, actor).await {
        Ok(body) => api_macros::axum::json_response(StatusCode::OK, body),
        Err(error) => catalog_error_response(contract_error(error)),
    }
}

#[cfg(unix)]
fn postgres_subject_policy_actor_denied() -> Response {
    catalog_error_response(contract_error(Error::WorkspacePermissionDenied(
        "Subject permission administration requires an authenticated non-Worker actor".into(),
    )))
}

#[cfg(unix)]
fn postgres_subject_policy_actor(
    actor: Option<RequestActor>,
    headers: &HeaderMap,
) -> std::result::Result<RequestActor, ()> {
    // A signed or ambiguous Worker request is not an administration actor.
    if headers.contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        || headers.contains_key("x-yoi-runtime-id")
        || headers.contains_key("x-yoi-worker-id")
    {
        return Err(());
    }
    actor.ok_or(())
}

#[cfg(unix)]
async fn postgres_subject_policy_set(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogActor(actor)): axum::Extension<CatalogActor>,
    AxumPath((workspace, subject)): AxumPath<(String, String)>,
    headers: HeaderMap,
    Json(input): Json<server_api::SubjectPermissionPolicyMutation>,
    native: Option<super::catalog_worker_create::VerifiedWorkerRuntime>,
) -> Response {
    let Ok(actor) = postgres_subject_policy_actor(actor, &headers) else {
        return postgres_subject_policy_actor_denied();
    };
    let WorkspaceCatalogRoutes::Postgres { store, .. } = routes else {
        unreachable!()
    };
    let (receipt, changed) = match store
        .set_subject_policy(&workspace, &subject, actor, input)
        .await
    {
        Ok(result) => result,
        Err(error) => return catalog_error_response(contract_error(error)),
    };
    if changed
        && let Some(native) = native.filter(|native| native.binding.workspace_id == workspace)
    {
        match store
            .subject_policy_interruption_targets(&workspace, &subject)
            .await
        {
            Ok(targets) => {
                let _ = tokio::task::spawn_blocking(move || {
                    for (runtime_id, worker_id) in targets {
                        if runtime_id == native.binding.runtime_id {
                            let _ = native.runtime.cancel_worker(&worker_id, WorkerLifecycleRequest {
                                stop_intent: None,
                                reason: Some("Subject permission assignment changed; new operations are fenced".into()),
                            });
                        }
                    }
                }).await;
            }
            Err(error) => {
                tracing::warn!(%error, "permissions committed; interruption targets unavailable")
            }
        }
    }
    api_macros::axum::json_response(StatusCode::OK, receipt)
}
