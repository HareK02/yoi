//! The isolated catalog's signed authorization check for Runtime-local Workdirs.
//!
//! A proof authenticates one request; the catalog still owns the current Worker
//! grant and attachment. Runtime still owns path resolution, scope, and dispatch.

use super::*;
use api_macros::Operation;
use axum::extract::FromRequest;
use server_api::{
    authorization::{
        OperationAuthorizationRequest, OperationAuthorizationResponse, PermissionResource,
    },
    server_api_operations::{CurrentWorkerWorkdirAttachmentList, OperationAuthorize},
};
use workdir::{WorkdirSessionCapabilities, authorization::HostAuthorizationVerification};

#[derive(Clone)]
struct WorkdirAuthorizationRoute {
    store: Arc<crate::worker_source::PostgresCatalog>,
    audience: String,
}

pub(in crate::server) fn postgres_workdir_authorization_router(
    store: Arc<crate::worker_source::PostgresCatalog>,
    listen: std::net::SocketAddr,
) -> Router {
    Router::new()
        .route(
            OperationAuthorize::METADATA.path,
            axum::routing::post(authorize),
        )
        .route(
            CurrentWorkerWorkdirAttachmentList::METADATA.path,
            axum::routing::get(list_attachments),
        )
        .with_state(WorkdirAuthorizationRoute {
            store,
            // The isolated catalog is served only by its direct loopback listener.
            audience: format!("http://{listen}"),
        })
}

impl WorkdirAuthorizationRoute {
    async fn verify_worker(
        &self,
        workspace_id: &str,
        request: &mut Request,
    ) -> std::result::Result<crate::worker_source::VerifiedRuntimeRequestSource, Response> {
        let target = signed_request_target(request.uri()).to_owned();
        let method = request.method().as_str().to_owned();
        let Some(proof) = request
            .headers()
            .get(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
            .and_then(|header| header.to_str().ok())
            .map(str::to_owned)
        else {
            return Err(repository_api_rejection(
                &target,
                StatusCode::UNAUTHORIZED,
                "Workdir requests require a signed Runtime Worker request",
            ));
        };
        let digest = runtime_request_body_digest(request).await?;
        // The existing PG Worker profile is not Ticket-specific: it verifies the
        // exact audience, Workspace, method, target and body digest and consumes JTI.
        let source = match self
            .store
            .verify_ticket_worker_source(
                &self.audience,
                &proof,
                workspace_id,
                &method,
                &target,
                &digest,
            )
            .await
        {
            Ok(source) => source,
            Err(error) => {
                return Err(runtime_request_proof_rejection(
                    &method,
                    &target,
                    workspace_id,
                    &error,
                ));
            }
        };
        let Some(worker_id) = source.worker_id.as_deref() else {
            return Err(repository_api_rejection(
                &target,
                StatusCode::FORBIDDEN,
                "Workdir request does not match its verified Worker",
            ));
        };
        let hints = [
            ("x-yoi-runtime-id", source.runtime_id.as_str()),
            ("x-yoi-worker-id", worker_id),
        ];
        // Legacy headers can corroborate a proof, never select the Worker.
        if hints
            .iter()
            .any(|(name, _)| request.headers().contains_key(*name))
            && !hints.iter().all(|(name, expected)| {
                let headers = request.headers().get_all(*name);
                let mut values = headers.iter();
                values
                    .next()
                    .is_some_and(|value| value.as_bytes() == expected.as_bytes())
                    && values.next().is_none()
            })
        {
            return Err(repository_api_rejection(
                &target,
                StatusCode::FORBIDDEN,
                "Workdir request does not match its verified Worker",
            ));
        }
        Ok(source)
    }
}

async fn list_attachments(
    State(route): State<WorkdirAuthorizationRoute>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    Query(query): Query<server_api::CurrentWorkerWorkdirAttachmentListQuery>,
    mut request: Request,
) -> Response {
    let source = match route.verify_worker(&workspace_id, &mut request).await {
        Ok(source) => source,
        Err(response) => return response,
    };
    let result = async {
        let limit = query.limit.unwrap_or(50);
        let offset = query.offset.unwrap_or(0);
        validate_worker_attachment_page_limit(limit)?;
        let (links, digest) = route
            .store
            .current_worker_workdir_links_page(
                &workspace_id,
                &source,
                limit + 1,
                offset,
                query.connection_id.as_deref(),
            )
            .await?;
        project_worker_attachment_page(&workspace_id, links, digest, limit, offset)
    }
    .await;
    match result {
        Ok(page) => api_macros::axum::json_response(StatusCode::OK, page),
        Err(error) => catalog_error_response(error.into_repository_api_error()),
    }
}

async fn authorize(
    State(route): State<WorkdirAuthorizationRoute>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
) -> Response {
    let target = signed_request_target(request.uri()).to_owned();
    let source = match route.verify_worker(&workspace_id, &mut request).await {
        Ok(source) => source,
        Err(response) => return response,
    };
    let Some(worker_id) = source.worker_id.as_deref() else {
        return authority_error(denied());
    };
    let Json(input) = match Json::<OperationAuthorizationRequest>::from_request(request, &()).await
    {
        Ok(input) => input,
        Err(_) => {
            return repository_api_rejection(
                &target,
                StatusCode::BAD_REQUEST,
                "invalid authorization request body",
            );
        }
    };
    let (workdir_id, capability) = match required_capability(&input) {
        Ok(access) => access,
        Err(error) => return authority_error(error),
    };
    let result = route
        .store
        .with_current_account_workdir_authority(
            &workspace_id,
            &source,
            workdir_id,
            &input.operation,
            |grant, config, registry, link| {
                // The request only names a Workdir ID. Use the current catalog
                // link for this exact authenticated Worker, not a caller hint,
                // reservation alone, or the Workdir's existence in the catalog.
                if registry.workspace_id != workspace_id
                    || registry.workdir_id != workdir_id
                    || !matches!(&registry.source, WorkdirRegistrySource::Repository { runtime_id, .. }
                        if runtime_id == &source.runtime_id)
                    || link.workspace_id != workspace_id
                    || link.workdir_id != workdir_id
                    || link.worker.runtime_id != source.runtime_id
                    || link.worker.worker_id != worker_id
                    || link.unlinked_at.is_some()
                    || link.connection_id.is_empty()
                    || link.capabilities.intersection(capability) != capability
                {
                    return Err(denied());
                }
                if !account_grant_allows_operation(&workspace_id, config, &grant, &input.operation)? {
                    return Err(denied());
                }
                // The account grant grants a key, not a path prefix. Return only
                // the requested resource, as the existing core-grant check does.
                // Never return None, which would bypass Runtime's scoped path check.
                Ok(OperationAuthorizationResponse {
                    scope: Some(input.resource.clone()),
                })
            },
        )
        .await;
    match result {
        Ok(body) => api_macros::axum::json_response(StatusCode::OK, body),
        Err(error) => authority_error(error),
    }
}

fn denied() -> Error {
    Error::WorkspacePermissionDenied("Current Worker grant and Workdir attachment required".into())
}

fn authority_error(error: Error) -> Response {
    catalog_error_response(subject_authorization::http_authorization_error(
        error.into(),
        HostAuthorizationVerification::RequestVerified,
    ))
}

fn required_capability(
    input: &OperationAuthorizationRequest,
) -> Result<(&str, WorkdirSessionCapabilities)> {
    input.validate().map_err(|_| denied())?;
    let PermissionResource::Workdir {
        working_directory_id,
        path,
        recursive,
    } = &input.resource
    else {
        return Err(denied());
    };
    let capability = match input.operation.as_str() {
        "filesystem.read" => WorkdirSessionCapabilities::READ_ONLY,
        "filesystem.write" => WorkdirSessionCapabilities::WRITE_ONLY,
        // A shell may leave its cwd, so command authorization must cover the
        // whole attachment, just as in the existing Workdir operation mapper.
        "bash.execute" if path == "." && *recursive => WorkdirSessionCapabilities::COMMAND_ONLY,
        _ => return Err(denied()),
    };
    Ok((working_directory_id, capability))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(operation: &str, path: &str, recursive: bool) -> OperationAuthorizationRequest {
        OperationAuthorizationRequest {
            operation: operation.into(),
            resource: PermissionResource::Workdir {
                working_directory_id: "workdir".into(),
                path: path.into(),
                recursive,
            },
        }
    }

    #[test]
    fn checks_only_mapped_workdir_operations_and_capabilities() {
        for (operation, expected) in [
            ("filesystem.read", WorkdirSessionCapabilities::READ_ONLY),
            ("filesystem.write", WorkdirSessionCapabilities::WRITE_ONLY),
            ("bash.execute", WorkdirSessionCapabilities::COMMAND_ONLY),
        ] {
            let input = request(operation, ".", true);
            assert_eq!(required_capability(&input).unwrap(), ("workdir", expected));
        }
        assert!(required_capability(&request("filesystem", ".", true)).is_err());
        assert!(required_capability(&request("filesystem.read", "../outside", false)).is_err());
        assert!(required_capability(&request("bash.execute", "src", true)).is_err());
        assert!(required_capability(&request("bash.execute", ".", false)).is_err());
        assert!(
            required_capability(&OperationAuthorizationRequest {
                operation: "filesystem.read".into(),
                resource: PermissionResource::Workspace {
                    workspace_id: "workspace".into()
                },
            })
            .is_err()
        );
    }
}
