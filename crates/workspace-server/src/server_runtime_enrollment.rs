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
    public_routes(service.clone())
        .merge(owner_routes(service))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_ENROLLMENT_BODY))
}

fn public_routes(service: Arc<ServerApiContractService>) -> Router {
    Router::new()
        .merge(server_api::server_api_axum::runtime_enrollment_identity(
            service.clone(),
        ))
        .merge(server_api::server_api_axum::runtime_enrollment_submit(
            service.clone(),
        ))
        .merge(server_api::server_api_axum::runtime_enrollment_status(
            service,
        ))
}

fn owner_routes(service: Arc<ServerApiContractService>) -> Router {
    Router::new()
        .merge(server_api::server_api_axum::runtime_enrollment_list(
            service.clone(),
        ))
        .merge(server_api::server_api_axum::runtime_enrollment_decide(
            service,
        ))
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
    validate_enrollment_id(&path.enrollment_id)?;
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
    let binding = if preparing_approval(request.decision, &saved) {
        let intent = &saved.intent;
        validate_enrollment_endpoint(intent).await?;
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
        Some(proposed_binding(intent))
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

fn validate_enrollment_id(id: &str) -> ApiResult<()> {
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(settings_bad_request(
            "invalid_runtime_enrollment_id",
            "enrollment_id must be a SHA256 hex identifier",
        ));
    }
    Ok(())
}

fn preparing_approval(decision: RuntimeEnrollmentDecision, saved: &RuntimeEnrollment) -> bool {
    decision == RuntimeEnrollmentDecision::Approve && saved.state == RuntimeEnrollmentState::Pending
}

async fn validate_enrollment_endpoint(
    intent: &server_api::RuntimeEnrollmentIntent,
) -> ApiResult<()> {
    validate_runtime_connection_request(&CreateRemoteRuntimeRequest {
        public_bundle: intent.public_bundle.clone(),
        display_name: intent.display_name.clone(),
        endpoint: intent.endpoint.clone(),
        expected_binding_id: None,
    })
    .await?;
    Ok(())
}

fn proposed_binding(intent: &server_api::RuntimeEnrollmentIntent) -> WorkspaceRuntimeBinding {
    let now = Utc::now().to_rfc3339();
    WorkspaceRuntimeBinding {
        workspace_id: intent.workspace_id.clone(),
        runtime_id: intent.public_bundle.identity_id.clone(),
        display_name: intent
            .display_name
            .clone()
            .unwrap_or_else(|| intent.public_bundle.identity_id.clone()),
        base_url: intent.endpoint.clone(),
        public_key: intent.public_bundle.public_key.clone(),
        public_key_fingerprint: String::new(),
        binding_id: String::new(),
        authentication_mode: StoredRuntimeAuthenticationMode::WorkspaceIdentity,
        created_at: now.clone(),
        updated_at: now,
        revoked_at: None,
    }
}

#[cfg(unix)]
pub(super) use postgres::PostgresRuntimeEnrollment;

#[cfg(unix)]
mod postgres {
    use super::super::catalog_hosting_routes::{
        WorkspaceCatalogRoutes, catalog_actor_for_browser_mutation,
    };
    use super::*;
    use crate::worker_source::{EnrollmentReader, PostgresCatalog};

    pub(in super::super) struct PostgresRuntimeEnrollment {
        catalog: Arc<PostgresCatalog>,
        materials: Arc<dyn WorkspaceSigningMaterialStore>,
        backend_url: String,
    }

    impl PostgresRuntimeEnrollment {
        pub(in super::super) fn router(
            routes: WorkspaceCatalogRoutes,
            catalog: Arc<PostgresCatalog>,
            materials: Arc<dyn WorkspaceSigningMaterialStore>,
            listen: std::net::SocketAddr,
        ) -> Router {
            let service = Arc::new(ServerApiContractService::PostgresRuntimeEnrollment(
                Arc::new(Self {
                    catalog,
                    materials,
                    backend_url: format!("http://{listen}"),
                }),
            ));
            public_routes(service.clone())
                .merge(
                    owner_routes(service).route_layer(middleware::from_fn_with_state(
                        routes,
                        authenticate_owner_request,
                    )),
                )
                .layer(axum::extract::DefaultBodyLimit::max(MAX_ENROLLMENT_BODY))
        }

        pub(in super::super) async fn identity(
            &self,
            workspace: &str,
        ) -> ApiResult<WorkspacePublicIdentityBundle> {
            let identity = self
                .catalog
                .enrollment_identity(workspace, self.materials.as_ref())
                .await?;
            project_workspace_signing_identity_at_url(Some(&self.backend_url), identity)?
                .public_bundle
                .ok_or_else(|| {
                    settings_bad_request(
                        "workspace_signing_identity_unavailable",
                        "an existing active Workspace signer is required",
                    )
                })
        }

        async fn verify(
            &self,
            workspace: &str,
            request: &SignedRuntimeEnrollmentRequest,
        ) -> ApiResult<()> {
            validate_proof_input(workspace, request, Utc::now().timestamp())?;
            let identity = self
                .catalog
                .enrollment_identity(workspace, self.materials.as_ref())
                .await?;
            if identity.key_id != request.intent.workspace_key_id {
                return Err(settings_bad_request(
                    "runtime_enrollment_signer_changed",
                    "enrollment must name the current active Workspace signer",
                ));
            }
            Ok(())
        }

        pub(in super::super) async fn submit(
            &self,
            workspace: &str,
            request: SignedRuntimeEnrollmentRequest,
        ) -> ApiResult<RuntimeEnrollment> {
            self.verify(workspace, &request).await?;
            validate_enrollment_metadata(&request.intent)?;
            Ok(self
                .catalog
                .submit_runtime_enrollment(request.intent)
                .await?)
        }

        pub(in super::super) async fn status(
            &self,
            workspace: &str,
            request: SignedRuntimeEnrollmentRequest,
        ) -> ApiResult<RuntimeEnrollment> {
            self.verify(workspace, &request).await?;
            let intent = request.intent;
            let id = server_api::runtime_enrollment_id(&intent);
            let mut saved = self
                .catalog
                .load_runtime_enrollment(workspace, &id, EnrollmentReader::Signer(&intent))
                .await?
                .filter(|saved| saved.intent == intent)
                .ok_or(Error::InvalidRecordId(id))?;
            if saved.binding_current {
                match self.observe(&saved).await {
                    Ok(Some(test)) => saved.connection_test = Some(test),
                    Ok(None) => saved.binding_current = false,
                    Err(follow_up) => saved.follow_up = Some(follow_up),
                }
            }
            Ok(saved)
        }

        async fn observe(
            &self,
            saved: &RuntimeEnrollment,
        ) -> std::result::Result<Option<RuntimeConnectionTestResponse>, RuntimeEnrollmentFollowUp>
        {
            let unavailable = RuntimeEnrollmentFollowUp::BindingObservationUnavailable;
            let connection_failed = RuntimeEnrollmentFollowUp::ConnectionObservationUnavailable;
            let workspace = &saved.intent.workspace_id;
            let Some(binding) = self
                .catalog
                .list_startup_bindings(workspace)
                .await
                .map_err(|_| unavailable.clone())?
                .into_iter()
                .find(|binding| Some(&binding.binding_id) == saved.binding_id.as_ref())
            else {
                return Ok(None);
            };
            if !crate::hosts::is_local_catalog_runtime_origin(&binding.base_url) {
                return Err(connection_failed);
            }
            let mut remote = remote_runtime_config_from_binding(&binding)
                .map_err(|_| connection_failed.clone())?;
            remote.workspace_authorization = Some(WorkspaceRuntimeAuthorization::postgres(
                self.catalog.clone(),
                self.materials.clone(),
                self.backend_url.clone(),
                binding.clone(),
            ));
            let runtime = crate::hosts::RemoteWorkerRuntime::new(
                remote,
                workspace.clone(),
                self.backend_url.clone(),
            )
            .map_err(|_| connection_failed.clone())?;
            let checked_at = Utc::now().to_rfc3339();
            let ping = runtime.ping_postgres().await;
            if self
                .catalog
                .outbound_runtime_signing_identity(&binding)
                .await
                .map_err(|_| unavailable)?
                .is_none()
            {
                return Ok(None);
            }
            let ping = ping.map_err(|_| connection_failed)?;
            let mut response = runtime_connection_test_response(
                workspace,
                &binding.runtime_id,
                checked_at,
                Ok(worker_runtime::http_server::RuntimeHttpPingResponse {
                    runtime_id: ping.runtime_id,
                    protocol_version: ping.protocol_version,
                }),
            );
            response.binding_id = binding.binding_id;
            Ok(Some(response))
        }

        pub(in super::super) async fn list(
            &self,
            workspace: &str,
            actor: &RequestActor,
        ) -> ApiResult<RuntimeEnrollmentListResponse> {
            Ok(RuntimeEnrollmentListResponse {
                items: self
                    .catalog
                    .list_runtime_enrollments(workspace, actor)
                    .await?,
            })
        }

        pub(in super::super) async fn decide(
            &self,
            workspace: &str,
            id: &str,
            request: RuntimeEnrollmentDecisionRequest,
            actor: &RequestActor,
        ) -> ApiResult<RuntimeEnrollment> {
            validate_enrollment_id(id)?;
            let saved = self
                .catalog
                .load_runtime_enrollment(workspace, id, EnrollmentReader::Owner(actor))
                .await?
                .ok_or_else(|| Error::InvalidRecordId(id.into()))?;
            let binding = if preparing_approval(request.decision, &saved) {
                // The current PG product admits only local Runtime origins. Do
                // not perform DNS/egress checks or a remote callback for others.
                if !crate::hosts::is_local_catalog_runtime_origin(&saved.intent.endpoint) {
                    return Err(Error::InvalidInput("The local catalog requires a loopback HTTP Runtime origin with a nonzero, non-default port".into()).into());
                }
                validate_enrollment_endpoint(&saved.intent).await?;
                Some(proposed_binding(&saved.intent))
            } else {
                None
            };
            // The PG product uses explicit startup attachment, not implicit hot
            // registration. The saved binding is not a live dispatch grant.
            Ok(self
                .catalog
                .decide_runtime_enrollment(
                    workspace,
                    id,
                    actor,
                    request.decision,
                    binding,
                    self.materials.as_ref(),
                )
                .await?)
        }
    }

    async fn authenticate_owner_request(
        State(routes): State<WorkspaceCatalogRoutes>,
        mut request: Request,
        next: middleware::Next,
    ) -> Response {
        if request
            .headers()
            .contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        {
            return repository_api_rejection(
                request.uri().path(),
                StatusCode::FORBIDDEN,
                "Runtime is not a Workspace enrollment owner",
            );
        }
        let actor =
            match catalog_actor_for_browser_mutation(&routes, request.headers(), request.method())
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
        request.extensions_mut().insert(actor);
        next.run(request).await
    }
}
