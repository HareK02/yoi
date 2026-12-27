//! Legacy manual Complete over a signed Runtime Worker request. An account
//! session or Reviewer capability is not a Worker proof for this route.

use super::*;
use server_api::server_api_operations::MergeRequestComplete;

pub(super) fn routes() -> Router<MrRoutes> {
    Router::new().route(
        MergeRequestComplete::METADATA.path,
        axum::routing::post(complete),
    )
}

async fn complete(
    State(routes): State<MrRoutes>,
    AxumPath((ws, id)): AxumPath<(String, String)>,
    mut request: Request,
) -> Response {
    let source = match routes.worker(&ws, &mut request).await {
        Ok(value) => value,
        Err(error) => return error,
    };
    let input = match payload(request).await {
        Ok(body) => body,
        Err(error) => return error,
    };
    let native = routes.native.clone();
    let result = routes
        .store
        .complete_catalog_mr(
            &ws,
            &id,
            &source,
            input,
            move |repo, digest, selector, ancestor| {
                let native = native.clone();
                async move {
                    let workspace = repo.workspace_id.clone();
                    let repository = configured_repository(repo);
                    match ancestor.as_deref() {
                        None => {
                            catalog_mr_provider::observe_published_source_ref(
                                &native,
                                &workspace,
                                &repository,
                                &selector,
                                &digest,
                            )
                            .await
                        }
                        Some(ancestor) => {
                            catalog_mr_provider::observe_published_ref(
                                &native,
                                &workspace,
                                &repository,
                                &selector,
                                &digest,
                                Some(ancestor),
                            )
                            .await
                        }
                    }
                    .map_err(|error| error.error)
                }
            },
        )
        .await;
    match result {
        Ok(event) => Json(public_merge_event(event)).into_response(),
        Err(error) => api_macros::axum::http_error_response(
            api_error_status(&error),
            ApiError::from(error).into_repository_api_error(),
        ),
    }
}
