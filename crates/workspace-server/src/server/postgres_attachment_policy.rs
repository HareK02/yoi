//! Project a provider source ceiling from current PostgreSQL authority inputs.

use super::{ApiResult, builtin_workspace_config_schema_registry, provider_source_policy};
use crate::{
    Error,
    config_source::{WorkspaceConfigState, validate_current_evaluation},
    profile_settings::{
        build_virtual_profile_config_bundle_with_prompt_projection,
        project_profiles_from_workspace_config,
    },
    prompt_settings::WorkspacePromptProjectionCache,
};
use server_api::authorization::CoreWorkerExecutionGrant;
use workdir::{WorkdirSessionCapabilities, http::ProviderWorkdirSourcePolicy};
use worker_runtime::config_bundle::ConfigBundle;

/// The caller must obtain the current PG account grant and its exact bound
/// launch under the existing authority fence, and pass that transaction's
/// Workspace config and creation time. `capabilities` is the existing source
/// ceiling, not a grant. This projection does not replace operation, link, or
/// resource authorization.
pub(super) fn current(
    grant: &CoreWorkerExecutionGrant,
    launch: &ConfigBundle,
    state: &WorkspaceConfigState,
    workspace_created_at: &str,
    prompt_cache: &WorkspacePromptProjectionCache,
    capabilities: WorkdirSessionCapabilities,
) -> ApiResult<ProviderWorkdirSourcePolicy> {
    let workspace = grant.workspace_id.as_str();
    if launch.metadata.workspace_id != workspace
        || launch.metadata.digest != grant.profile_digest
        || launch.computed_digest() != grant.profile_digest
    {
        return Err(Error::Store("bound provider Profile does not match launch".into()).into());
    }

    validate_current_evaluation(state, builtin_workspace_config_schema_registry().compose()?)?;
    let profiles = project_profiles_from_workspace_config(workspace, state)?;
    let prompt = prompt_cache.resolve(workspace, state)?;
    let current = build_virtual_profile_config_bundle_with_prompt_projection(
        &profiles,
        state,
        workspace,
        workspace_created_at,
        &grant.profile,
        prompt.as_ref(),
    )?
    .ok_or_else(|| Error::WorkspacePermissionDenied("current Profile is unavailable".into()))?;

    // Match the existing core launch identity used for prepared sources.
    provider_source_policy::compile(
        &grant.grant_id,
        &grant.profile,
        launch,
        &current,
        capabilities,
    )
}
