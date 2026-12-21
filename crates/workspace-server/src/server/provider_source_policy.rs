//! Compile the bound launch and current Profile ceilings in logical Workdir
//! coordinates. The provider owns path resolution, SharedScope and resource leases.
use super::*;
use workdir::http::ProviderWorkdirSourcePolicy;
use workdir::{WorkdirToolScopePermission, WorkdirToolScopeRule};

// A resolution anchor, never a host filesystem grant. Reusable Profile scope
// intents are workspace-relative; resolved host paths must not be rebased here.
const PROFILE_ROOT: &str = "/__yoi_profile_workdir_coordinates__";

fn logical_scope(
    manifest: manifest::WorkerManifest,
) -> Result<(Vec<WorkdirToolScopeRule>, Vec<WorkdirToolScopeRule>)> {
    let convert = |rules: Vec<manifest::ScopeRule>| -> Result<Vec<WorkdirToolScopeRule>> {
        rules
            .into_iter()
            .map(|rule| {
                let relative = rule.target.strip_prefix(PROFILE_ROOT).map_err(|_| {
                    Error::WorkspacePermissionDenied(
                        "Profile scope contains a host-coordinate path".into(),
                    )
                })?;
                let target = workdir::WorkdirPath::new(
                    relative
                        .to_str()
                        .ok_or_else(|| Error::Config("non-UTF8 Profile path".into()))?,
                )
                .map_err(|error| Error::Config(error.to_string()))?;
                Ok(WorkdirToolScopeRule {
                    target,
                    permission: match rule.permission {
                        manifest::Permission::Read => WorkdirToolScopePermission::Read,
                        manifest::Permission::Write => WorkdirToolScopePermission::Write,
                    },
                    recursive: rule.recursive,
                    symlink_policy: rule.symlink_policy,
                })
            })
            .collect()
    };
    Ok((
        convert(manifest.scope.allow)?,
        convert(manifest.scope.deny)?,
    ))
}

fn resolve(
    bundle: &worker_runtime::config_bundle::ConfigBundle,
    profile: &str,
) -> Result<(Vec<WorkdirToolScopeRule>, Vec<WorkdirToolScopeRule>)> {
    let archive = bundle.profile_source_archive.as_ref().ok_or_else(|| {
        Error::WorkspacePermissionDenied("bound Profile archive unavailable".into())
    })?;
    let manifest = archive
        .verify()
        .map_err(|e| Error::Config(e.to_string()))?
        .resolve_profile(profile, Path::new(PROFILE_ROOT), "provider-source-policy")
        .map_err(|e| Error::Config(e.to_string()))?;
    logical_scope(manifest)
}

pub(super) fn current(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    capabilities: workdir::WorkdirSessionCapabilities,
) -> ApiResult<ProviderWorkdirSourcePolicy> {
    // Launch archives are ceilings, never current execution authority. This
    // shared path serves core children and dedicated Feature-owned Workers.
    subject_authorization::validate_bound_worker(api, worker)?;
    let (launch_identity, profile, launch) = if let Some((grant, launch)) = api
        .config_store
        .bound_core_worker_profile(api.workspace_id(), worker)?
    {
        subject_authorization::revalidate_core_grant(api, &grant)?;
        // An unchanged core ceiling keeps its accepted prepared-source identity.
        (grant.grant_id, grant.profile, launch)
    } else {
        let bound = api
            .config_store
            .bound_feature_worker_profile(api.workspace_id(), worker)?
            .ok_or_else(|| {
                Error::WorkspacePermissionDenied(
                    "current bound launch/Profile unavailable for provider source".into(),
                )
            })?;
        let identity = serde_json::to_string(&(worker, &bound.allocation_key))
            .map_err(|error| Error::Store(error.to_string()))?;
        (format!("feature:{identity}"), bound.profile, bound.bundle)
    };
    let state = api.current_workspace_config()?;
    let profiles = crate::profile_settings::project_profiles_from_workspace_config(
        api.workspace_id(),
        &state,
    )?;
    let prompt = api
        .prompt_projection_cache
        .resolve(api.workspace_id(), &state)?;
    let current =
        crate::profile_settings::build_virtual_profile_config_bundle_with_prompt_projection(
            &profiles,
            &state,
            api.workspace_id(),
            &api.config.workspace_created_at,
            &profile,
            prompt.as_ref(),
        )?
        .ok_or_else(|| Error::WorkspacePermissionDenied("current Profile is unavailable".into()))?;
    compile(&launch_identity, &profile, &launch, &current, capabilities)
}

pub(super) fn compile(
    launch_identity: &str,
    profile: &str,
    launch: &worker_runtime::config_bundle::ConfigBundle,
    current: &worker_runtime::config_bundle::ConfigBundle,
    capabilities: workdir::WorkdirSessionCapabilities,
) -> ApiResult<ProviderWorkdirSourcePolicy> {
    let (launch_allow, mut deny) = resolve(launch, profile)?;
    let (current_allow, current_deny) = resolve(current, profile)?;
    // Reusable Profile scope intents grant one whole-workspace rule or nothing.
    // Refuse unknown shapes rather than widening a future richer contract.
    let root = |rules: &[WorkdirToolScopeRule]| -> ApiResult<Option<WorkdirToolScopeRule>> {
        match rules {
            [] => Ok(None),
            [rule] if rule.target.is_root() && rule.recursive => Ok(Some(rule.clone())),
            _ => Err(Error::WorkspacePermissionDenied(
                "unsupported Profile allow coordinates".into(),
            )
            .into()),
        }
    };
    let allow = match (root(&launch_allow)?, root(&current_allow)?) {
        (Some(mut launch), Some(current)) => {
            if current.permission == WorkdirToolScopePermission::Read {
                launch.permission = WorkdirToolScopePermission::Read;
            }
            if current.symlink_policy == manifest::SymlinkPolicy::Resolved {
                launch.symlink_policy = manifest::SymlinkPolicy::Resolved;
            }
            vec![launch]
        }
        _ => vec![],
    };
    deny.extend(current_deny);
    let capabilities = match allow.first().map(|rule| rule.permission) {
        None => workdir::WorkdirSessionCapabilities::EMPTY,
        Some(WorkdirToolScopePermission::Read) => {
            capabilities.intersection(workdir::WorkdirSessionCapabilities::READ_ONLY)
        }
        Some(WorkdirToolScopePermission::Write) => capabilities,
    };
    let identity = serde_json::to_vec(&(&launch_identity, &profile, &allow, &deny, capabilities))
        .map_err(|e| Error::Store(e.to_string()))?;
    let authority_id = Sha256::digest(identity)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(ProviderWorkdirSourcePolicy {
        authority_id,
        allow,
        deny,
        capabilities,
    })
}
