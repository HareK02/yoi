//! First-contact enrollment is proof of a Runtime key, not Runtime control authority.
//!
//! Discovery deliberately makes the existence and public signer of an exact active Workspace
//! observable without an account session; it offers no Workspace enumeration/list operation and
//! never provisions a signer. The established owner-only authenticated-copy endpoint is unchanged.
//! HTTPS authenticates the Server origin, not independent ownership of a Workspace key. First
//! contact therefore remains TOFU unless the operator compares the displayed fingerprint through
//! a separate trusted channel. Discovery is not a Server-global control identity.
//!
//! The enrollment signature binds the typed Workspace/key epoch, Runtime key and exact endpoint
//! with a short lifetime. It authenticates possession only. Identical signed intent is replayable
//! as an idempotent submission/status lookup; an owner decision and its binding receipt are atomic
//! and terminal. Submission performs no endpoint callback. Approval and status reuse the existing
//! binding conflicts, egress policy and current signed-ping path; no historical receipt bypasses
//! current request authentication or revocation.
//!
//! The signed immutable intent time limits admission to one hour; refreshing a proof never
//! extends it. SQL expires pending requests, bounds receipt retention and reclaims expired
//! history under pressure. A persisted clock high-water prevents deleted intents from becoming
//! admissible after clock rollback. Existing owner rejection frees pending slots; if every
//! retained receipt is still live, admission recovers as those fixed deadlines pass.
//! Caps do not prevent an attacker with arbitrary Runtime keys from repeatedly saturating
//! public admission. No fairness, request-rate limit or immediate bulk-reset guarantee is made.

use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use server_api::{
    RuntimeEnrollment, RuntimeEnrollmentDecision, RuntimeEnrollmentDecisionRequest,
    RuntimeEnrollmentFollowUp, RuntimeEnrollmentListResponse, RuntimeEnrollmentState,
    SignedRuntimeEnrollmentRequest,
};

const MAX_ENROLLMENT_BODY: usize = 8 * 1024;

pub(super) fn public_request(method: &Method, path: &str, workspace_id: &str) -> bool {
    (*method == Method::GET && path == format!("/api/w/{workspace_id}/runtime-enrollment/identity"))
        || (*method == Method::POST
            && (path == format!("/api/w/{workspace_id}/runtime-enrollment")
                || path == format!("/api/w/{workspace_id}/runtime-enrollment/status")))
}

pub(super) fn routes(service: Arc<ServerApiContractService>) -> Router {
    Router::new()
        .merge(server_api::server_api_axum::runtime_enrollment_identity(
            service.clone(),
        ))
        .merge(server_api::server_api_axum::runtime_enrollment_submit(
            service.clone(),
        ))
        .merge(server_api::server_api_axum::runtime_enrollment_status(
            service.clone(),
        ))
        .merge(server_api::server_api_axum::runtime_enrollment_list(
            service.clone(),
        ))
        .merge(server_api::server_api_axum::runtime_enrollment_decide(
            service,
        ))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_ENROLLMENT_BODY))
}

fn require_scope(api: &WorkspaceApi, workspace_id: &str) -> ApiResult<()> {
    if workspace_id != api.workspace_id() {
        return Err(Error::InvalidRecordId(workspace_id.to_owned()).into());
    }
    Ok(())
}

pub(super) async fn identity(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
) -> ApiResult<Json<WorkspacePublicIdentityBundle>> {
    require_scope(&api, &path.workspace_id)?;
    api.store
        .db_executor()
        .run(move || {
            let identity = api.signing_identities.get_validated(&path.workspace_id)?;
            let bundle = project_workspace_signing_identity(&api, identity)?
                .public_bundle
                .ok_or_else(|| {
                    settings_bad_request(
                        "workspace_signing_identity_unavailable",
                        "an existing active Workspace signer is required",
                    )
                })?;
            Ok(Json(bundle))
        })
        .await
}

fn validate_proof_input(
    workspace_id: &str,
    request: &SignedRuntimeEnrollmentRequest,
    now: i64,
) -> ApiResult<()> {
    let intent = &request.intent;
    if intent.workspace_id != workspace_id {
        return Err(settings_bad_request(
            "runtime_enrollment_scope_mismatch",
            "enrollment Workspace must match the request path",
        ));
    }
    if intent.workspace_key_id.is_empty()
        || intent.workspace_key_id.len() > 256
        || intent.endpoint.len() > 2048
        || intent.public_bundle.public_key.len() > 128
        || intent
            .display_name
            .as_ref()
            .is_some_and(|name| name.len() > 256)
        || request.signature.len() != 86
    {
        return Err(settings_bad_request(
            "invalid_runtime_enrollment",
            "enrollment input exceeds its bounds",
        ));
    }
    validate_public_runtime_id(&intent.public_bundle.identity_id)?;
    if intent.public_bundle.identity_id == EMBEDDED_WORKER_RUNTIME_ID {
        return Err(settings_bad_request(
            "embedded_runtime_not_config_managed",
            "the embedded Runtime cannot enroll as a remote Runtime",
        ));
    }
    let lifetime = request.expires_at_unix.checked_sub(request.issued_at_unix);
    if !lifetime.is_some_and(|seconds| (1..=300).contains(&seconds))
        || request.issued_at_unix > now.saturating_add(30)
        || request.expires_at_unix < now.saturating_sub(30)
    {
        return Err(settings_bad_request(
            "runtime_enrollment_expired",
            "enrollment proof must be current with a lifetime of at most 300 seconds (30 second clock skew)",
        ));
    }
    let public_key = worker_runtime::auth::decode_public_key(&intent.public_bundle.public_key)
        .map_err(|_| {
            settings_bad_request(
                "invalid_runtime_enrollment_proof",
                "invalid Runtime public key",
            )
        })?;
    // Reject alternative encodings of the same key/signature; exact intent is durable.
    if worker_runtime::auth::encode_public_key(&public_key) != intent.public_bundle.public_key {
        return Err(settings_bad_request(
            "invalid_runtime_enrollment_proof",
            "Runtime public key must be canonical",
        ));
    }
    let signature = URL_SAFE_NO_PAD.decode(&request.signature).map_err(|_| {
        settings_bad_request(
            "invalid_runtime_enrollment_proof",
            "invalid enrollment signature encoding",
        )
    })?;
    if signature.len() != 64 || URL_SAFE_NO_PAD.encode(&signature) != request.signature {
        return Err(settings_bad_request(
            "invalid_runtime_enrollment_proof",
            "enrollment signature must be base64url without padding",
        ));
    }
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
        .verify(
            &server_api::runtime_enrollment_signing_bytes(
                intent,
                request.issued_at_unix,
                request.expires_at_unix,
            ),
            &signature,
        )
        .map_err(|_| {
            settings_bad_request(
                "invalid_runtime_enrollment_proof",
                "enrollment signature verification failed",
            )
        })?;
    Ok(())
}

async fn verify_proof(
    api: &WorkspaceApi,
    workspace_id: &str,
    request: &SignedRuntimeEnrollmentRequest,
) -> ApiResult<()> {
    require_scope(api, workspace_id)?;
    validate_proof_input(workspace_id, request, Utc::now().timestamp())?;
    let identities = api.signing_identities.clone();
    let workspace_id = workspace_id.to_owned();
    let key_id = request.intent.workspace_key_id.clone();
    api.store
        .db_executor()
        .run(move || {
            let signer = identities.get_validated(&workspace_id)?;
            if signer.state != "active" || signer.key_id != key_id {
                return Err(settings_bad_request(
                    "runtime_enrollment_signer_changed",
                    "enrollment must name the current active Workspace signer",
                ));
            }
            Ok(())
        })
        .await
}

pub(super) async fn submit(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
    Json(request): Json<SignedRuntimeEnrollmentRequest>,
) -> ApiResult<Json<RuntimeEnrollment>> {
    verify_proof(&api, &path.workspace_id, &request).await?;
    // No endpoint callback, binding mutation, or Runtime registration on submission.
    // Full current egress validation happens on owner approval, before binding creation.
    validate_enrollment_metadata(&request.intent)?;
    let store = api.config_store.clone();
    api.store
        .db_executor()
        .run(move || {
            store
                .submit_runtime_enrollment(request.intent)
                .map(Json)
                .map_err(Into::into)
        })
        .await
}

fn validate_enrollment_metadata(intent: &server_api::RuntimeEnrollmentIntent) -> ApiResult<()> {
    let endpoint = Url::parse(&intent.endpoint).map_err(|_| {
        settings_bad_request(
            "invalid_remote_runtime_endpoint",
            "endpoint must be an absolute HTTP or HTTPS URL",
        )
    })?;
    if endpoint.host_str().is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || endpoint.path() != "/"
        || (!is_loopback_runtime_origin(endpoint.as_str()) && endpoint.scheme() != "https")
        || intent.endpoint.trim() != intent.endpoint
        || intent.display_name.as_ref().is_some_and(|name| {
            name.trim().is_empty() || name.trim() != name || name.chars().any(char::is_control)
        })
    {
        return Err(settings_bad_request(
            "invalid_runtime_enrollment_metadata",
            "enrollment requires a valid Runtime origin and bounded display name",
        ));
    }
    Ok(())
}

pub(super) async fn status(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
    Json(request): Json<SignedRuntimeEnrollmentRequest>,
) -> ApiResult<Json<RuntimeEnrollment>> {
    verify_proof(&api, &path.workspace_id, &request).await?;
    let id = server_api::runtime_enrollment_id(&request.intent);
    let store = api.config_store.clone();
    let workspace_id = path.workspace_id.clone();
    let mut enrollment = api
        .store
        .db_executor()
        .run(move || {
            let enrollment = store
                .get_runtime_enrollment(&workspace_id, &id)?
                .filter(|enrollment| enrollment.intent == request.intent)
                .ok_or_else(|| Error::InvalidRecordId(id))?;
            Ok::<_, ApiError>(enrollment)
        })
        .await?;
    if enrollment.binding_current {
        // The enrollment receipt and the attempt to observe its exact live binding are
        // separate. An observational failure cannot turn a saved approval into an error.
        match observe_enrollment_connection(&api, &enrollment).await {
            Ok(Some(test)) => enrollment.connection_test = Some(test),
            Ok(None) => enrollment.binding_current = false,
            Err(follow_up) => enrollment.follow_up = Some(follow_up),
        }
    }
    Ok(Json(enrollment))
}

async fn current_enrollment_binding(
    api: &WorkspaceApi,
    enrollment: &RuntimeEnrollment,
) -> Result<Option<WorkspaceRuntimeBinding>> {
    Ok(api
        .store
        .get_workspace_runtime_binding(
            api.workspace_id(),
            &enrollment.intent.public_bundle.identity_id,
        )
        .await?
        .filter(|binding| {
            binding.revoked_at.is_none()
                && Some(&binding.binding_id) == enrollment.binding_id.as_ref()
        }))
}

async fn observe_enrollment_connection(
    api: &WorkspaceApi,
    enrollment: &RuntimeEnrollment,
) -> std::result::Result<Option<RuntimeConnectionTestResponse>, RuntimeEnrollmentFollowUp> {
    let binding_unavailable = RuntimeEnrollmentFollowUp::BindingObservationUnavailable;
    #[cfg(test)]
    api.runtime_outcome_checkpoint(RuntimeOutcomeFault::EnrollmentStatusObservation)
        .map_err(|_| binding_unavailable)?;
    let Some(binding) = current_enrollment_binding(api, enrollment)
        .await
        .map_err(|_| binding_unavailable)?
    else {
        return Ok(None);
    };
    match test_runtime_connection_binding(api, binding).await {
        Ok(Json(test)) if Some(&test.binding_id) == enrollment.binding_id.as_ref() => {
            Ok(Some(test))
        }
        // The check fences both sides of the ping. Never publish a result for a successor.
        Err(ApiError {
            error: Error::RuntimeBindingConflict(_),
            ..
        }) => Ok(None),
        _ => Err(RuntimeEnrollmentFollowUp::ConnectionObservationUnavailable),
    }
}

pub(super) async fn list(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
    Extension(actor): Extension<RequestActor>,
) -> ApiResult<Json<RuntimeEnrollmentListResponse>> {
    require_workspace_owner(
        &api,
        &path.workspace_id,
        &actor,
        "manage Workspace Runtime enrollments",
    )
    .await?;
    let store = api.config_store.clone();
    api.store
        .db_executor()
        .run(move || {
            Ok(Json(RuntimeEnrollmentListResponse {
                items: store.list_pending_runtime_enrollments(&path.workspace_id)?,
            }))
        })
        .await
}

#[derive(Deserialize)]
pub(super) struct DecisionPath {
    pub(super) workspace_id: String,
    pub(super) enrollment_id: String,
}

pub(super) async fn decide(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<DecisionPath>,
    Extension(actor): Extension<RequestActor>,
    Json(request): Json<RuntimeEnrollmentDecisionRequest>,
) -> ApiResult<Json<RuntimeEnrollment>> {
    require_workspace_owner(
        &api,
        &path.workspace_id,
        &actor,
        "manage Workspace Runtime enrollments",
    )
    .await?;
    if path.enrollment_id.len() != 64
        || !path
            .enrollment_id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(settings_bad_request(
            "invalid_runtime_enrollment_id",
            "enrollment_id must be a SHA256 hex identifier",
        ));
    }
    let store = api.config_store.clone();
    let workspace_id = path.workspace_id.clone();
    let id = path.enrollment_id.clone();
    let saved = api
        .store
        .db_executor()
        .run(move || {
            store
                .get_runtime_enrollment(&workspace_id, &id)?
                .ok_or_else(|| ApiError::from(Error::InvalidRecordId(id)))
        })
        .await?;
    let binding = if request.decision == RuntimeEnrollmentDecision::Approve
        && saved.state == RuntimeEnrollmentState::Pending
    {
        let intent = &saved.intent;
        validate_runtime_connection_request(&CreateRemoteRuntimeRequest {
            public_bundle: intent.public_bundle.clone(),
            display_name: intent.display_name.clone(),
            endpoint: intent.endpoint.clone(),
            expected_binding_id: None,
        })
        .await?;
        // This validates material as well as the public metadata. SQL rechecks the current
        // active signer together with the atomic decision and binding write below.
        let identities = api.signing_identities.clone();
        let workspace_id = path.workspace_id.clone();
        let key_id = intent.workspace_key_id.clone();
        api.store
            .db_executor()
            .run(move || {
                let identity = identities.get_validated(&workspace_id)?;
                if identity.state != "active" || identity.key_id != key_id {
                    return Err(settings_bad_request(
                        "runtime_enrollment_signer_changed",
                        "the enrollment Workspace signer is no longer active",
                    ));
                }
                Ok(())
            })
            .await?;
        let now = Utc::now().to_rfc3339();
        Some(WorkspaceRuntimeBinding {
            workspace_id: path.workspace_id.clone(),
            runtime_id: intent.public_bundle.identity_id.clone(),
            display_name: intent
                .display_name
                .clone()
                .unwrap_or_else(|| intent.public_bundle.identity_id.clone()),
            base_url: intent.endpoint.clone(),
            public_key: intent.public_bundle.public_key.clone(),
            public_key_fingerprint: String::new(),
            binding_id: Uuid::now_v7().to_string(),
            authentication_mode: StoredRuntimeAuthenticationMode::WorkspaceIdentity,
            created_at: now.clone(),
            updated_at: now,
            revoked_at: None,
        })
    } else {
        None
    };
    let mutation_api = api.clone();
    run_host_workflow(api.host_executors.host()?, async move {
        let store = mutation_api.config_store.clone();
        let workspace_id = path.workspace_id.clone();
        let id = path.enrollment_id.clone();
        let mut enrollment = mutation_api
            .store
            .db_executor()
            .run(move || {
                store
                    .decide_runtime_enrollment(
                        &workspace_id,
                        &id,
                        request.decision,
                        &actor.account_id,
                        binding,
                    )
                    .map_err(ApiError::from)
            })
            .await?;
        if enrollment.binding_current {
            let current = async {
                #[cfg(test)]
                mutation_api
                    .runtime_outcome_checkpoint(RuntimeOutcomeFault::EnrollmentBindingRead)?;
                current_enrollment_binding(&mutation_api, &enrollment).await
            }
            .await;
            match current {
                Ok(Some(binding)) => {
                    if publish_workspace_runtime_binding(&mutation_api, binding).is_err() {
                        enrollment.follow_up =
                            Some(RuntimeEnrollmentFollowUp::LocalRegistrationFailed);
                    }
                }
                Ok(None) => enrollment.binding_current = false,
                Err(_) => {
                    enrollment.follow_up =
                        Some(RuntimeEnrollmentFollowUp::BindingObservationUnavailable)
                }
            }
        }
        Ok(Json(enrollment))
    })
    .await
}
