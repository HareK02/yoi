use super::{RemoteWorkdirAuthorization, RemoteWorkerRuntime};
use workdir::http::{WorkdirHttpAuthorization, WorkdirTransportError};
use workdir::{
    FilesystemCapacityRequest, FilesystemCapacityResult, WorkdirError, WorkdirFailureReason,
};

pub(super) async fn remote(
    runtime: &RemoteWorkerRuntime,
    id: &str,
    request: FilesystemCapacityRequest,
) -> Result<FilesystemCapacityResult, WorkdirError> {
    super::validate_backend_identifier("working_directory_id", id)
        .map_err(|_| WorkdirError::InvalidArgument("invalid Workdir identity".into()))?;
    let path = format!("/v1/working-directories/{id}/filesystem-capacity");
    let body = serde_json::to_vec(&request)
        .map_err(|_| WorkdirError::InvalidArgument("invalid capacity request".into()))?;
    let authorization = RemoteWorkdirAuthorization {
        workspace_authorization: runtime.workspace_authorization.clone(),
        fallback_bearer_token: runtime.bearer_token.clone(),
    };
    // The deadline includes current signing authorization, dispatch and bounded response read.
    tokio::time::timeout(runtime.request_timeout, async {
        let token = authorization
            .bearer_token("POST".into(), path.clone(), body.clone())
            .await?;
        let mut response = runtime
            .async_http
            .post(format!("{}{path}", runtime.base_url.trim_end_matches('/')))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .bearer_auth(token)
            .body(body)
            .send()
            .await
            .map_err(transport)?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport)? {
            if chunk.len() > 65_536_usize.saturating_sub(bytes.len()) {
                return Err(
                    WorkdirError::Transport("capacity response exceeds limit".into())
                        .with_failure_reason(WorkdirFailureReason::HttpResponseTooLarge),
                );
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            if let Ok(error) = serde_json::from_slice::<WorkdirTransportError>(&bytes) {
                return Err(error.into_workdir_error());
            }
            // Runtime authentication is outside the Workdir dispatcher and uses
            // its own envelope. Status alone is sufficient; never expose its text.
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(WorkdirError::Denied(
                    "Runtime rejected capacity authorization".into(),
                ));
            }
            // Older providers have no such route. Never obtain host metrics or open a Worker.
            if status == reqwest::StatusCode::NOT_FOUND
                || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
            {
                return Err(WorkdirError::UnsupportedOperation(
                    "filesystem capacity".into(),
                ));
            }
            return Err(
                WorkdirError::Transport("invalid capacity error response".into())
                    .with_failure_reason(WorkdirFailureReason::HttpResponseInvalid),
            );
        }
        let result: FilesystemCapacityResult = serde_json::from_slice(&bytes).map_err(|_| {
            WorkdirError::Transport("invalid capacity response".into())
                .with_failure_reason(WorkdirFailureReason::HttpResponseInvalid)
        })?;
        if result.path != request.path {
            return Err(WorkdirError::Transport("capacity target mismatch".into())
                .with_failure_reason(WorkdirFailureReason::OperationResultMismatch));
        }
        Ok(result)
    })
    .await
    .map_err(|_| {
        WorkdirError::Unavailable("capacity request timed out".into())
            .with_failure_reason(WorkdirFailureReason::HttpTimeout)
    })?
}

fn transport(error: reqwest::Error) -> WorkdirError {
    let reason = if error.is_timeout() {
        WorkdirFailureReason::HttpTimeout
    } else if error.is_connect() {
        WorkdirFailureReason::HttpConnect
    } else {
        WorkdirFailureReason::HttpTransfer
    };
    WorkdirError::Transport("capacity transport unavailable".into()).with_failure_reason(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::{RemoteRuntimeConfig, WorkspaceWorkerRuntime};
    use axum::{Json, Router, routing::post};
    use std::time::Duration;

    // Only the provider response is substituted; the inventory HTTP client,
    // request authorization and typed failure projection are production code.
    #[tokio::test]
    async fn inventory_capacity_keeps_runtime_auth_refusal_distinct_from_protocol_faults() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runtime = RemoteWorkerRuntime::new(
            RemoteRuntimeConfig::new(
                "runtime-test",
                "Runtime",
                format!("http://{}", listener.local_addr().unwrap()),
                Some("rejected-capability".into()),
            )
            .with_timeout(Duration::from_secs(1)),
            "workspace-test".into(),
            "http://127.0.0.1:1".into(),
        )
        .unwrap();
        let app = Router::new().route("/v1/working-directories/workdir-test/filesystem-capacity", post(|| async {
            (axum::http::StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": {"code": "unauthorized", "message": "sensitive provider rejection"}})))
        }));
        let mut server = tokio::task::JoinSet::new();
        server.spawn(async move { axum::serve(listener, app).await.unwrap() });
        let error = runtime
            .filesystem_capacity(
                "workdir-test",
                FilesystemCapacityRequest {
                    path: workdir::WorkdirPath::root(),
                },
            )
            .await
            .unwrap_err();
        server.shutdown().await;
        assert!(
            matches!(error.classification_source(), WorkdirError::Denied(_)),
            "{error:?}"
        );
        assert!(!error.to_string().contains("sensitive"));
        assert_ne!(
            error.failure_reason(),
            Some(WorkdirFailureReason::HttpResponseInvalid)
        );
    }
}
