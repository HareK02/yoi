//! Existing account Subject Body GET and first Start on the isolated PG catalog.
//! The only Runtime create comes from a freshly committed canonical reservation.

use super::*;
use crate::{
    hosts::{WorkerLookupOutcome, WorkspaceWorkerRuntime},
    worker_source::{PostgresCatalog, SubjectBodyStartAdmission},
};
use catalog_hosting_routes::WorkspaceCatalogRoutes;
use catalog_worker_create::VerifiedWorkerRuntime;
use server_api::{
    SubjectBodyDisposition, SubjectBodyMutationResponse, SubjectBodyObservation,
    SubjectBodyResponse, SubjectBodyStartRequest, launch_policy::WorkerCreationAuthorization,
};

pub(super) struct PostgresSubjectBody {
    store: Arc<PostgresCatalog>,
    native: Option<VerifiedWorkerRuntime>,
    prompt_cache: crate::prompt_settings::WorkspacePromptProjectionCache,
}

impl PostgresSubjectBody {
    pub(super) fn new(store: Arc<PostgresCatalog>, native: Option<VerifiedWorkerRuntime>) -> Self {
        Self {
            store,
            native,
            prompt_cache: Default::default(),
        }
    }

    pub(super) fn router(self, routes: WorkspaceCatalogRoutes) -> Router {
        let service = Arc::new(ServerApiContractService::PostgresSubjectBody(Arc::new(
            self,
        )));
        server_api::server_api_axum::subjektiv_subject_body_get(service.clone())
            .merge(server_api::server_api_axum::subjektiv_subject_body_start(
                service,
            ))
            .route_layer(middleware::from_fn_with_state(routes, account_context))
    }

    pub(super) fn retained_deletion_router(
        store: Arc<PostgresCatalog>,
        routes: WorkspaceCatalogRoutes,
    ) -> Router {
        let service = Arc::new(ServerApiContractService::PostgresSubjectBody(Arc::new(
            Self::new(store, None),
        )));
        server_api::server_api_axum::subjektiv_subject_delete(service)
            .route_layer(middleware::from_fn_with_state(routes, account_context))
    }

    pub(super) async fn replay_deletion(
        &self,
        context: server_api::ServerRequestContext,
        workspace: &str,
        subject: &str,
        operation: &str,
    ) -> ApiResult<server_api::SubjektivSubjectDeleteResponse> {
        let actor = subject_authorization::administration_actor(&context)?;
        Ok(self
            .store
            .replay_subject_deletion(workspace, actor, subject, operation)
            .await?)
    }

    pub(super) async fn get(
        &self,
        context: server_api::ServerRequestContext,
        workspace: String,
        subject: String,
    ) -> ApiResult<SubjectBodyResponse> {
        let actor = subject_authorization::administration_actor(&context)?;
        let account = &actor.account_id;
        let before = self
            .store
            .read_subject_body(&workspace, account, &subject)
            .await?;
        let observation = match before.lease.as_ref() {
            None => SubjectBodyObservation::Absent,
            Some(_) if before.failed_create => SubjectBodyObservation::FailedCreate,
            Some(lease) => {
                match self
                    .observe_worker(&workspace, account, lease, before.registered.as_ref())
                    .await
                {
                    Ok(worker) => SubjectBodyObservation::Available { worker },
                    Err(error) => SubjectBodyObservation::Unavailable {
                        diagnostics: vec![diagnostic(
                            "subject_body_observation_unavailable",
                            error.error.to_string(),
                        )],
                    },
                }
            }
        };
        let after = self
            .store
            .read_subject_body(&workspace, account, &subject)
            .await?;
        if before != after {
            return Err(Error::RepositoryConflict(
                "Subject body changed during observation; reload its current state".into(),
            )
            .into());
        }
        Ok(SubjectBodyResponse {
            can_start: after.can_start
                && self
                    .native
                    .as_ref()
                    .is_some_and(|native| native.binding.workspace_id == workspace),
            // The stop/release and observation-bound restore/recovery routes are not
            // mounted by this first-start slice.
            can_stop: false,
            current: after.lease.as_ref().map(subject_body::reference),
            workspace_id: workspace,
            subject_id: subject,
            observation,
        })
    }

    async fn observe_worker(
        &self,
        workspace: &str,
        account: &str,
        lease: &crate::store::WorkerSingletonLease,
        registered: Option<&(WorkerRegistryRecord, String)>,
    ) -> ApiResult<server_api::WorkerSummary> {
        let (registry, key) = registered.ok_or_else(|| Error::Store("Current Subject body has no registered Worker observation yet; keep its reservation".into()))?;
        let native = self
            .native
            .as_ref()
            .filter(|native| {
                native.binding.workspace_id == workspace
                    && native.binding.runtime_id == lease.worker.runtime_id
            })
            .ok_or_else(|| {
                Error::Config(
                    "Current Subject body Runtime is not connected to this catalog".into(),
                )
            })?;
        let binding = &native.binding;
        self.store
            .check_subject_body_runtime(
                workspace,
                account,
                &binding.runtime_id,
                &binding.binding_id,
            )
            .await?;
        let runtime = native.runtime.clone();
        let worker_id = lease.worker.worker_id.clone();
        let observed = tokio::task::spawn_blocking(move || runtime.worker(&worker_id))
            .await
            .map_err(|_| Error::DbExecutorUnavailable)?;
        self.store
            .check_subject_body_runtime(
                workspace,
                account,
                &binding.runtime_id,
                &binding.binding_id,
            )
            .await?;
        match observed.outcome {
            WorkerLookupOutcome::Found { worker }
                if worker.worker == lease.worker
                    && worker.workspace.workspace_id.as_deref() == Some(workspace) =>
            {
                let mut summary = merge_worker_registry_summary(Some(&worker), registry);
                summary.singleton_key = Some(lease.key.clone());
                // This route has no verified Workdir projection or removal authority.
                Ok(workspace_worker_summary(summary, key.clone(), Vec::new()))
            }
            _ => Err(
                Error::Store("Runtime could not confirm the recorded Subject body".into()).into(),
            ),
        }
    }

    pub(super) async fn start(
        &self,
        context: server_api::ServerRequestContext,
        workspace: String,
        subject: String,
        request: SubjectBodyStartRequest,
    ) -> ApiResult<SubjectBodyMutationResponse> {
        subject_body::validate_request_id(&request.request_id)?;
        let actor = subject_authorization::administration_actor(&context)?;
        if actor.auth_method == ActorAuthMethod::BrowserSession {
            return Err(Error::WorkspacePermissionDenied(
                "cross-origin browser mutation denied".into(),
            )
            .into());
        }
        let native = self
            .native
            .as_ref()
            .filter(|native| native.binding.workspace_id == workspace)
            .ok_or_else(|| Error::Config("No Runtime is available to start this Subject".into()))?;
        if request.expected_current.is_none() && request.expected_observation_token.is_some() {
            return Err(Error::InvalidInput(
                "An absent body has no Runtime observation token".into(),
            )
            .into());
        }
        let account = &actor.account_id;
        let operation = subject_body::create_operation(account, &workspace, &subject, &request)?;
        let result = self
            .start_admitted(native, &workspace, account, &subject, &operation, &request)
            .await;
        let (disposition, diagnostics) = match result {
            Ok(outcome) => outcome,
            Err(error) if matches!(&error.error, Error::DbOperationOutcomeUnknown) => (
                SubjectBodyDisposition::Unknown,
                vec![diagnostic(
                    "subject_body_start_outcome_unknown",
                    "Catalog outcome is unknown; do not send a replacement Start".into(),
                )],
            ),
            Err(error) => return Err(error),
        };
        let body = self.get(context, workspace, subject).await.ok();
        Ok(SubjectBodyMutationResponse {
            request_id: request.request_id,
            disposition,
            diagnostics,
            body,
        })
    }

    async fn start_admitted(
        &self,
        native: &VerifiedWorkerRuntime,
        workspace: &str,
        account: &str,
        subject: &str,
        operation: &WorkerControlOperation,
        request: &SubjectBodyStartRequest,
    ) -> ApiResult<(SubjectBodyDisposition, Vec<server_api::Diagnostic>)> {
        let binding = &native.binding;
        let admission = self
            .store
            .read_subject_body_start(
                workspace,
                account,
                subject,
                &binding.runtime_id,
                &binding.binding_id,
                operation,
                request.expected_current.as_ref(),
            )
            .await?;
        let SubjectBodyStartAdmission::First { display_name: role } = admission else {
            return prior_outcome(admission, request);
        };
        let (display_name, profile, mut spawn) = self
            .prepare_spawn(
                workspace,
                account,
                subject,
                operation,
                &role,
                &native.base_url,
            )
            .await?;
        let reservation = self
            .store
            .reserve_subject_body(
                workspace,
                account,
                subject,
                &binding.runtime_id,
                &binding.binding_id,
                operation,
                &role,
                &profile,
                &spawn,
            )
            .await?;
        let SubjectBodyStartAdmission::Dispatch(reservation) = reservation else {
            return prior_outcome(reservation, request);
        };
        let lease = reservation.singleton.as_ref().ok_or_else(|| {
            Error::Store("Subject reservation is missing its exact singleton lease".into())
        })?;
        let expected = &lease.worker;
        spawn.resolved_subjektiv_memory_settings = reservation.subjektiv_memory_settings.clone();
        spawn.resolved_feature_initialization = reservation.feature_initialization.clone();
        let result = native
            .runtime
            .spawn_remote_worker(
                WorkerCreateBinding {
                    worker_id: reservation.worker_id,
                    create_fingerprint: reservation.create_fingerprint.clone(),
                    plugin_execution: None,
                },
                spawn,
            )
            .await;
        let mut diagnostics: Vec<server_api::Diagnostic> =
            result.diagnostics.into_iter().map(Into::into).collect();
        let worker = result.worker.filter(|worker| {
            result.state == InternalWorkerOperationState::Accepted
                && &worker.worker == expected
                && worker.workspace.workspace_id.as_deref() == Some(workspace)
        });
        let failure = if worker.is_some() {
            let at = now_registry_timestamp();
            let record = WorkerRegistryRecord {
                workspace_id: workspace.into(),
                worker: expected.clone(),
                display_name,
                profile: Some(profile),
                retention_state: "normal".into(),
                transcript_ref: Some(format!(
                    "runtime://{}/workers/{}/transcript",
                    expected.runtime_id, expected.worker_id
                )),
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: at.clone(),
                updated_at: at,
            };
            match self
                .store
                .complete_subject_body_start(
                    workspace,
                    account,
                    subject,
                    &binding.binding_id,
                    operation,
                    &reservation,
                    &record,
                )
                .await
            {
                Ok(()) => return Ok((SubjectBodyDisposition::Accepted, diagnostics)),
                Err(error) => {
                    diagnostics.push(diagnostic("subject_body_create_finalize_unconfirmed",
                        format!("Runtime accepted the reserved Worker, but catalog completion is unconfirmed: {error}")));
                    // Do not claim compensation or call generic Worker deletion. A
                    // signed Session callback may already own a Journal writer.
                    let mut failure = worker_startup::finalize_failure(
                        &ApiError::from(error),
                        WorkerSpawnFinalizeStage::CreateReservation,
                        runtime_api::startup::CompensationOutcome::Unknown,
                    );
                    let mut facts = failure.operation().clone();
                    facts.backend_compensation = None;
                    failure = failure.with_operation(facts);
                    failure
                }
            }
        } else {
            // The typed internal result is diagnostic; Runtime does not own the
            // Backend's cleanup or reservation terminalization evidence.
            let failure = match result.state {
                // An Accepted reply without the exact reserved Worker and
                // Workspace is an invalid response, not acceptance evidence.
                InternalWorkerOperationState::Accepted => worker_startup::unknown_result(),
                InternalWorkerOperationState::Rejected => result
                    .failure
                    .unwrap_or_else(worker_startup::local_rejection),
                _ => result
                    .failure
                    .unwrap_or_else(worker_startup::unknown_result),
            };
            let mut facts = failure.operation().clone();
            facts.backend_compensation = None;
            facts.finalize = None;
            failure.with_operation(facts)
        };
        let failure = worker_startup::persist_async(expected, failure, async |encoded| {
            self.store
                .save_subject_body_start_failure(workspace, operation, &reservation, encoded)
                .await
        })
        .await;
        diagnostics.push(diagnostic("subject_body_start_outcome_unknown",
            "The exact reservation remains occupied. Subject-aware compensation or recovery is not available here; do not resend or replace the launch.".into()));
        let error =
            worker_create_not_accepted_error(binding.runtime_id.clone(), Some(failure), Vec::new());
        diagnostics.push(diagnostic(
            "subject_body_create_unsettled",
            error.error.to_string(),
        ));
        Ok((SubjectBodyDisposition::Unknown, diagnostics))
    }

    async fn prepare_spawn(
        &self,
        workspace: &str,
        account: &str,
        subject: &str,
        operation: &WorkerControlOperation,
        display_name: &str,
        base_url: &str,
    ) -> ApiResult<(String, String, WorkerSpawnRequest)> {
        let (created_at, config) = self
            .store
            .read_account_worker_launch_config(workspace, account)
            .await?;
        let workspace = workspace.to_owned();
        let subject = subject.to_owned();
        let operation = operation.clone();
        let display_name = display_name.to_owned();
        let base_url = base_url.to_owned();
        let cache = self.prompt_cache.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            crate::config_source::validate_current_evaluation(
                &config,
                builtin_workspace_config_schema_registry().compose()?,
            )?;
            let (profile, selector, bundle) = core_worker_creation::project_new_creation_profile(
                &workspace,
                &created_at,
                &config,
                &cache,
                Some(server_api::authorization::SUBJECT_CONVERSATION_PROFILE.into()),
                false,
            )?;
            let key = crate::subjektiv::subject_worker_singleton_key(&subject)
                .map_err(|error| Error::InvalidInput(error.to_string()))?;
            let requested = subjektiv_worker_initialization::subject_connection(subject.clone())?;
            let resolved = subjektiv_worker_initialization::resolved_connection(
                &workspace,
                Some(subject),
                subjektiv_api::worker_initialization::WorkerConnectionKind::SubjectBody,
            )?;
            let (name, mut spawn) = prepare_browser_worker_spawn(
                display_name,
                Some(key),
                selector,
                vec![],
                vec![],
                requested,
                WorkerCreationAuthorization::Assignment { assignment: None },
                Some(operation),
                Some(bundle),
                None,
                resolved,
            )?;
            spawn.resolved_workspace_api = Some(WorkspaceApiRef {
                workspace_id: workspace,
                base_url,
            });
            Ok((name, profile, spawn))
        })
        .await
        .map_err(|_| Error::DbExecutorUnavailable)?
    }
}

fn prior_outcome(
    admission: SubjectBodyStartAdmission,
    request: &SubjectBodyStartRequest,
) -> ApiResult<(SubjectBodyDisposition, Vec<server_api::Diagnostic>)> {
    Ok(match admission {
        SubjectBodyStartAdmission::Completed => (SubjectBodyDisposition::Accepted, Vec::new()),
        SubjectBodyStartAdmission::Removed => (
            SubjectBodyDisposition::Rejected,
            vec![diagnostic(
                "subject_body_create_failed",
                "The original allocation was removed; Start was not resent.".into(),
            )],
        ),
        SubjectBodyStartAdmission::Unresolved => (
            SubjectBodyDisposition::Unknown,
            vec![diagnostic(
                "subject_body_start_outcome_unknown",
                "The exact Start has no confirmed current completion; do not resend or replace it."
                    .into(),
            )],
        ),
        SubjectBodyStartAdmission::Existing => {
            if request.expected_observation_token.is_none() {
                return Err(Error::InvalidInput(
                    "Starting an existing body requires its observed Runtime token".into(),
                )
                .into());
            }
            return Err(Error::RepositoryConflict("Starting an existing body requires the observation-bound Restore route, which is not available on this catalog".into()).into());
        }
        SubjectBodyStartAdmission::First { .. } | SubjectBodyStartAdmission::Dispatch(_) => {
            return Err(
                Error::Store("Invalid Subject Body Start admission transition".into()).into(),
            );
        }
    })
}

fn diagnostic(code: &str, message: String) -> server_api::Diagnostic {
    server_api::Diagnostic {
        code: code.into(),
        severity: server_api::DiagnosticSeverity::Warning,
        message: sanitize_backend_error(&message),
    }
}

async fn account_context(
    State(routes): State<WorkspaceCatalogRoutes>,
    mut request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let path = request.uri().path();
    if headers.contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        || headers.contains_key("x-yoi-runtime-id")
        || headers.contains_key("x-yoi-worker-id")
    {
        return repository_api_rejection(
            path,
            StatusCode::FORBIDDEN,
            "Subject administration routes require an authenticated account",
        );
    }
    let actor = match routes.actor(headers).await {
        Ok(Some(actor)) => actor,
        Ok(None) => {
            return repository_api_rejection(
                path,
                StatusCode::UNAUTHORIZED,
                "authentication required",
            );
        }
        Err(error) => return server_error_response(error),
    };
    if actor.auth_method == ActorAuthMethod::BrowserSession && !request.method().is_safe() {
        return repository_api_rejection(
            path,
            StatusCode::FORBIDDEN,
            "cross-origin browser mutation denied",
        );
    }
    let context = server_request_context(Some(actor), None, None, request_origin(headers), headers);
    request.extensions_mut().insert(context);
    next.run(request).await
}
