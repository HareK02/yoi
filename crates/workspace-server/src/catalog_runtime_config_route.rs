//! The existing signed Runtime Config operation on a PostgreSQL catalog.

use super::*;
use axum::extract::Query;
use server_api::server_api_operations::WorkspaceRuntimeConfig;

#[derive(Clone)]
struct RuntimeConfigRoute {
    store: Arc<crate::worker_source::PostgresCatalog>,
    audience: String,
    cache: crate::prompt_settings::WorkspacePromptProjectionCache,
}

pub(in crate::server) fn postgres_runtime_config_router(
    store: Arc<crate::worker_source::PostgresCatalog>,
    listen: std::net::SocketAddr,
) -> Router {
    Router::new()
        .route(
            WorkspaceRuntimeConfig::METADATA.path,
            axum::routing::get(runtime_config),
        )
        .with_state(RuntimeConfigRoute {
            store,
            // The isolated selection serves only a direct loopback listener.
            // Never derive proof audience from Host/forwarding headers.
            audience: format!("http://{listen}"),
            cache: Default::default(),
        })
}

async fn runtime_config(
    State(route): State<RuntimeConfigRoute>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    query: std::result::Result<
        Query<server_api::WorkspaceRuntimeConfigQuery>,
        axum::extract::rejection::QueryRejection,
    >,
    mut request: Request,
) -> Response {
    let path = signed_request_target(request.uri()).to_owned();
    let method = request.method().as_str().to_owned();
    let Some(proof) = request
        .headers()
        .get(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        .and_then(|header| header.to_str().ok())
        .map(str::to_owned)
    else {
        return repository_api_rejection(
            request.uri().path(),
            StatusCode::FORBIDDEN,
            "runtime config requires an authenticated Runtime source",
        );
    };
    let digest = match runtime_request_body_digest(&mut request).await {
        Ok(digest) => digest,
        Err(rejection) => return rejection,
    };
    let source = match route
        .store
        .verify_runtime_config_source(
            &route.audience,
            &proof,
            &workspace_id,
            &method,
            &path,
            &digest,
        )
        .await
    {
        Ok(source) => source,
        Err(error) => {
            return runtime_request_proof_rejection(&method, &path, &workspace_id, &error);
        }
    };
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => return rejection.into_response(),
    };
    let (created_at, state, reserved) = match route
        .store
        .read_runtime_config(&workspace_id, &source, &query.profile)
        .await
    {
        Ok(config) => config,
        Err(error) => return catalog_error_response(contract_error(error)),
    };
    let if_none_match = request
        .headers()
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|header| header.to_str().ok())
        .map(str::to_owned);
    let result = tokio::task::spawn_blocking(move || {
        if let Some(bundle) = reserved {
            return Ok(runtime_config_bundle_response(bundle, if_none_match));
        }
        let schema = builtin_workspace_config_schema_registry()
            .compose()
            .map_err(contract_error)?;
        crate::config_source::validate_current_evaluation(&state, schema)
            .map_err(contract_error)?;
        project_workspace_runtime_config(
            &workspace_id,
            &created_at,
            &state,
            &route.cache,
            query,
            if_none_match,
        )
    })
    .await;
    use server_api::server_api_responses::WorkspaceRuntimeConfig as Config;
    let (mut response, etag, cache_control) = match result {
        Ok(Ok(Config::Status200 {
            body,
            header_etag,
            header_cache_control,
        })) => (
            api_macros::axum::json_response(StatusCode::OK, body),
            header_etag,
            header_cache_control,
        ),
        Ok(Ok(Config::Status304 {
            header_etag,
            header_cache_control,
        })) => (
            StatusCode::NOT_MODIFIED.into_response(),
            header_etag,
            header_cache_control,
        ),
        Ok(Err(error)) => return catalog_error_response(error),
        Err(_) => return server_error_response(Error::DbExecutorUnavailable),
    };
    if api_macros::axum::insert_response_header(response.headers_mut(), "etag", &etag).is_err()
        || api_macros::axum::insert_response_header(
            response.headers_mut(),
            "cache-control",
            &cache_control,
        )
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    response
}
