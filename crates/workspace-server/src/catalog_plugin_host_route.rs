//! Reuse the generated Plugin Host codec, admitting only request-bound Worker proofs.
use super::*;

#[derive(Clone)]
struct Admission {
    catalog: Arc<crate::worker_source::PostgresCatalog>,
    audience: String,
}

pub(in crate::server) fn router(
    catalog: Arc<crate::worker_source::PostgresCatalog>,
    listen: std::net::SocketAddr,
    control_plane_endpoints: Vec<String>,
) -> Router {
    mount(
        PostgresPluginHost::new(catalog, control_plane_endpoints),
        listen,
    )
}

#[cfg(test)]
pub(crate) fn postgres_plugin_host_test_router(
    catalog: Arc<crate::worker_source::PostgresCatalog>,
    listen: std::net::SocketAddr,
    transport: https::HttpsTransport,
) -> Router {
    let mut host = PostgresPluginHost::new(catalog, vec![format!("http://{listen}")]);
    host.transport_override = Some(Arc::new(transport));
    mount(host, listen)
}

fn mount(host: PostgresPluginHost, listen: std::net::SocketAddr) -> Router {
    let catalog = host.catalog.clone();
    super::router(Arc::new(ServerApiContractService::PostgresPluginHost(
        Arc::new(host),
    )))
    .route_layer(middleware::from_fn_with_state(
        Admission {
            catalog,
            audience: format!("http://{listen}"),
        },
        admit,
    ))
}

fn reject(code: PluginHostErrorCode) -> Response {
    let error = policy::map_error(policy::failure(code));
    let status =
        StatusCode::from_u16(api_macros::HttpError::status_code(&error)).expect("fixed status");
    (status, Json(error)).into_response()
}

async fn admit(
    State(admission): State<Admission>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
    next: middleware::Next,
) -> Response {
    let Some(proof) = request
        .headers()
        .get(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        .and_then(|proof| proof.to_str().ok())
        .map(str::to_owned)
    else {
        return reject(PluginHostErrorCode::Denied);
    };
    let path = signed_request_target(request.uri()).to_owned();
    let method = request.method().as_str().to_owned();
    let digest = match runtime_request_body_digest(&mut request).await {
        Ok(digest) => digest,
        Err(_) => return reject(PluginHostErrorCode::InvalidInput),
    };
    let source = match admission
        .catalog
        .verify_workspace_worker_source(
            &admission.audience,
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
            runtime_request_proof_rejection(&method, &path, &workspace_id, &error);
            return reject(if error.is_availability_error() {
                PluginHostErrorCode::Unavailable
            } else {
                PluginHostErrorCode::Denied
            });
        }
    };
    let context = server_request_context(
        None,
        None,
        Some(ServerRuntimeSource {
            runtime_id: source.runtime_id,
            worker_id: source.worker_id,
            authentication_binding_id: source.authentication_binding_id,
        }),
        None,
        request.headers(),
    );
    request.extensions_mut().insert(context);
    next.run(request).await
}
