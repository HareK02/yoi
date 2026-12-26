//! Backend Job Profile selection and explicit grant checks.
//!
//! Resolves the caller's registry Profile from the Workspace virtual config bundle and Prompt
//! projection, using public catalog recipes separately from browser launch filtering. Raw sources
//! and path selectors are rejected; instructions/features are not replaced with another default
//! recipe. Recipes requiring Workspace mutation, child/peer, Workdir, Flow, or MCP authority
//! absent from the Job are rejected. subjektiv also checks explicit consolidation grants and feature
//! requirements; Profile selection alone creates no domain authority.
use super::*;
use crate::backend_job::BackendJobRecord;

impl WorkspaceApi {
    pub(super) fn resolve_backend_job_profile(
        &self,
        request: &BackendJobRequest,
    ) -> Result<(ProfileSelector, worker_runtime::config_bundle::ConfigBundle)> {
        request.validate()?;
        let state = self.current_workspace_config()?;
        resolve_job_profile(
            request,
            self.workspace_id(),
            &self.config.workspace_created_at,
            &state,
            &self.prompt_projection_cache,
        )
    }
}

/// Both catalog backends resolve the same registry Profile and check the same
/// Job-only capability restrictions. Selection grants no execution authority.
pub(super) fn resolve_job_profile(
    request: &BackendJobRequest,
    workspace: &str,
    workspace_created_at: &str,
    state: &crate::config_source::WorkspaceConfigState,
    cache: &crate::prompt_settings::WorkspacePromptProjectionCache,
) -> Result<(ProfileSelector, worker_runtime::config_bundle::ConfigBundle)> {
    request.validate()?;
    let projection =
        crate::profile_settings::project_profiles_from_workspace_config(workspace, state)?;
    let requested_profile = if request.profile == "default" {
        projection
            .settings
            .default_profile
            .as_deref()
            .ok_or_else(|| {
                Error::InvalidInput("Workspace has no configured default Job Profile".into())
            })?
    } else {
        request.profile.as_str()
    };
    let selector =
        crate::profile_settings::selector_for_registered_profile(&projection, requested_profile)
            .ok_or_else(|| {
                Error::InvalidInput(format!(
                    "Backend Job Profile `{}` is not a published registry candidate",
                    request.profile
                ))
            })?;
    let profile_key = match &selector {
        ProfileSelector::Builtin(key) | ProfileSelector::Named(key) => key.as_str(),
    };
    let prompts = cache.resolve(workspace, state)?;
    let bundle =
        crate::profile_settings::build_virtual_profile_config_bundle_with_prompt_projection(
            &projection,
            state,
            workspace,
            workspace_created_at,
            profile_key,
            prompts.as_ref(),
        )?
        .ok_or_else(|| Error::Config("Backend Job Profile bundle is missing".into()))?;
    let manifest =
        crate::profile_settings::resolve_profile_manifest_from_config_bundle(&bundle, profile_key)?;
    validate_backend_job_profile_requirements(&manifest, request)?;
    Ok((selector, bundle))
}

/// Worker launch intent for the exact attempt, independent of the catalog
/// transport. No initial input or normal Worker execution grant is inherited.
pub(crate) fn spawn_request(
    workspace: &str,
    job: &BackendJobRecord,
    attempt: &BackendJobAttemptRecord,
    profile: ProfileSelector,
    config_bundle: worker_runtime::config_bundle::ConfigBundle,
) -> Result<WorkerSpawnRequest> {
    use crate::backend_job::allocation_key;
    let request = job.load_executable_request()?;
    Ok(WorkerSpawnRequest {
        requested_worker_name: Some(format!("job:{}", request.purpose)),
        singleton_key: None,
        intent: WorkerSpawnIntent::BackendJob {
            job_id: request.job_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            purpose: request.purpose.clone(),
            input_digest: request.input_digest()?,
            subjektiv_consolidation: request.grants.subjektiv_consolidation.is_some(),
            subjektiv_journal: request.grants.subjektiv_journal.is_some(),
        },
        acceptance: WorkerSpawnAcceptanceRequirement::RunAccepted {
            expected_segments: 0,
        },
        profile,
        initial_submit: Vec::new(),
        workdir_attachment_requests: Vec::new(),
        resolved_workdir_attachment_requests: Vec::new(),
        resolved_workdir_attachments: Vec::new(),
        resolved_config_bundle: Some(config_bundle),
        resolved_worker_observation_enabled: false,
        resolved_worker_observation_grants: Vec::new(),
        resolved_workspace_api: None,
        resolved_subjektiv_memory_settings: None,

        // Journal Jobs use their independent frozen Job Host grant, not the
        // main-Subject/Memory attachment or its resident/extraction policy.
        feature_connections: Default::default(),
        resolved_feature_initialization: match request.grants.subjektiv_consolidation.as_ref() {
            Some(grant) => subjektiv_worker_initialization::consolidation_connection(
                workspace,
                grant.subject_id.clone(),
            )?,
            None => Default::default(),
        },
        resolved_control_operation: Some(WorkerControlOperation {
            operation_id: allocation_key(&attempt.attempt_id),
            input_fingerprint: job.intent_fingerprint.clone(),
        }),
        resolved_execution_grant: None,
        authorization: None,
        resolved_core_execution_grant: None,
    })
}

fn validate_backend_job_profile_requirements(
    manifest: &manifest::WorkerManifest,
    request: &BackendJobRequest,
) -> Result<()> {
    let f = &manifest.feature;
    // These tools require domain/parent/Workdir authority which a bounded Job
    // deliberately does not inherit. Reject, rather than disabling features or
    // substituting a different recipe under the caller's selector.
    if f.worker.enabled
        || f.sub_worker.enabled
        || f.flow.enabled
        || f.workspace_worker_discovery.enabled
        || f.manage_workdir.enabled
        || f.workspace_config.enabled
        || f.ticket.enabled
        || f.merge_request.any()
        || f.orchestration.enabled
        || !manifest.mcp.stdio_servers.is_empty()
    {
        return Err(Error::WorkspacePermissionDenied("Backend Job Profile requires authority not granted to this Job (Workspace mutation, child/peer, Workdir, Flow or MCP)".into()));
    }
    let consolidation = request.grants.subjektiv_consolidation.is_some();
    if f.subjektiv.enabled() != consolidation
        || f.subjektiv.profile.consolidation_tools != consolidation
        || (consolidation && f.subjektiv.profile.extraction.enabled)
    {
        return Err(Error::WorkspacePermissionDenied("Backend Job Profile subjektiv requirements do not match the explicit consolidation grant".into()));
    }
    Ok(())
}
