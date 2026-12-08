//! Terminal-grant cleanup follows current session and attachment state. Saved
//! Runtime requests fence uncertain dispatches; they are not the source of truth
//! for whether the resources still exist.
use super::*;
use crate::grant_cleanup_operation::{
    CleanupAdmission, CleanupRequest, CleanupResourceTarget, CleanupRuntimeTarget,
    LoadedCleanupOperation,
};
use crate::hosts::{RuntimeOperationResponse, RuntimeOperationStatus};
use workdir::management_failure::WorkdirManagementReason as Reason;

type Guard = Option<Arc<tokio::sync::OwnedMutexGuard<()>>>;

async fn db<T: Send + 'static>(
    api: &WorkspaceApi,
    guard: &Guard,
    reason: Reason,
    f: impl FnOnce(WorkspaceApi) -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    let stage = api.clone();
    let held = guard.clone();
    api.store
        .db_executor()
        .run(move || {
            let _held = held;
            f(stage)
        })
        .await
        .map_err(|error| external_grant_failure::attributed(error.error, reason))
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn append(primary: &mut Option<ApiError>, error: ApiError) {
    *primary = Some(match primary.take() {
        Some(primary) => external_grant_failure::combine(primary, error),
        None => error,
    });
}

fn unavailable(
    worker: &RuntimeWorkerRef,
    cause: Option<protocol::control_failure::RuntimeControlCause>,
) -> ApiError {
    Error::WorkdirAttachmentSyncFailed {
        runtime_id: worker.runtime_id.clone(),
        observation: Box::new(RuntimeOperationResponse {
            status: RuntimeOperationStatus::Unknown,
            cause,
            worker: None,
            diagnostics: Vec::new(),
        }),
    }
    .into()
}

async fn retain_failure(
    api: &WorkspaceApi,
    guard: &Guard,
    owner: &mut LoadedCleanupOperation,
    error: ApiError,
    deduplicate: bool,
) -> ApiError {
    let saved = owner.operation().failures();
    let failures =
        external_grant_failure::stored_error(&error, Reason::GrantAttachmentReleaseFailed)
            .into_iter()
            .filter(|failure| {
                !deduplicate
                    || !saved.contains(&protocol::background_failure::StoredFailure::from_storage(
                        failure.as_storage_str().to_owned(),
                    ))
            })
            .collect::<Vec<_>>();
    if failures.is_empty() {
        return error;
    }
    let expected = owner.clone();
    match db(
        api,
        guard,
        Reason::GrantCleanupPersistenceFailed,
        move |api| {
            Ok(api
                .store
                .append_external_workdir_cleanup_failures(&expected, &failures, &now())?)
        },
    )
    .await
    {
        Ok(updated) => {
            *owner = updated;
            error
        }
        Err(followup) => external_grant_failure::combine(error, followup),
    }
}

/// Select concrete provider sessions by Workdir identity, not the historical
/// alias (which may now belong to another grant). Failed closes remain registered.
pub(super) async fn close_workdir_sessions(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    workdir_id: &str,
) -> ApiResult<()> {
    let observed = api
        .workdir_sessions
        .lock()
        .expect("Workdir session registry lock poisoned")
        .observe_worker(worker)
        .into_iter()
        .filter(|item| {
            let source = match item {
                RegisteredWorkdirSession::Attachment { session, .. } => session,
                RegisteredWorkdirSession::Command { session, .. } => &session.source,
                RegisteredWorkdirSession::Retired { source, .. }
                | RegisteredWorkdirSession::Prepared { source, .. } => source,
            };
            source.workdir().id().as_str() == workdir_id
        })
        .collect::<Vec<_>>();
    close_observed_worker_workdir_sessions(&api.workdir_sessions, &observed)
        .await
        .map_err(|failure| Error::WorkdirSessionCloseFailed {
            runtime_id: worker.runtime_id.clone(),
            failure,
        })?;
    Ok(())
}

/// Ask the owners of the remaining resources, not the saved operation receipt.
async fn observe_resources(
    api: &WorkspaceApi,
    guard: &Guard,
    owner: &LoadedCleanupOperation,
) -> ApiResult<LoadedCleanupOperation> {
    use protocol::control_failure::RuntimeControlCause;
    use runtime_api::WorkerWorkdirAttachmentsMatch as Match;
    let Some(target) = &owner.operation().request.target else {
        // A persisted never-attached owner needs no Runtime observation. The
        // Store rechecks that ownership and confirmed release under the CAS.
        let expected = owner.clone();
        return db(
            api,
            guard,
            Reason::GrantCleanupPersistenceFailed,
            move |api| {
                Ok(api
                    .store
                    .settle_external_workdir_cleanup_resources(&expected, &[], &now())?)
            },
        )
        .await;
    };
    close_workdir_sessions(
        api,
        &target.worker,
        &owner.operation().request.working_directory_id,
    )
    .await?;
    let worker = target.worker.clone();
    let attachments = db(api, guard, Reason::GrantCleanupQueryFailed, move |api| {
        restore_logical_workdir_attachments(&api, &worker)
    })
    .await?;
    let stage = api.clone();
    let worker = target.worker.clone();
    let desired = attachments.clone();
    let held = guard.clone();
    let observed = api
        .host_executors
        .host()?
        .run(move || {
            let _held = held;
            stage
                .runtime
                .observe_worker_workdir_attachments(&worker, desired)
                .map_err(RuntimeRegistryError::into_error)
                .map_err(ApiError::from)
        })
        .await?;
    let absent = (observed.result == Some(Match::Matching)
        && observed
            .current_generation
            .as_ref()
            .is_some_and(|g| !g.is_empty()))
        || observed.cause == Some(RuntimeControlCause::WorkerMissing);
    if absent {
        let expected = owner.clone();
        return db(
            api,
            guard,
            Reason::GrantCleanupPersistenceFailed,
            move |api| {
                Ok(api.store.settle_external_workdir_cleanup_resources(
                    &expected,
                    &attachments,
                    &now(),
                )?)
            },
        )
        .await;
    }
    if observed.result != Some(Match::Different) {
        return Err(unavailable(&target.worker, observed.cause));
    }
    let generation = observed
        .current_generation
        .filter(|g| !g.is_empty())
        .ok_or_else(|| unavailable(&target.worker, observed.cause))?;
    if !owner.operation().observation_only
        && !owner.operation().runtime_dispatched
        && (Some(&generation) != target.expected_generation.as_ref()
            || attachments != target.logical_workdir_attachments)
    {
        let expected = owner.clone();
        return db(
            api,
            guard,
            Reason::GrantCleanupPersistenceFailed,
            move |api| {
                Ok(api.store.refresh_external_workdir_cleanup_runtime_request(
                    &expected,
                    &generation,
                    &attachments,
                    &now(),
                )?)
            },
        )
        .await;
    }
    Ok(owner.clone())
}

pub(super) async fn execute(
    api: &WorkspaceApi,
    workdir_id: &str,
    locked: Option<(&RuntimeWorkerRef, &Arc<tokio::sync::OwnedMutexGuard<()>>)>,
    expected_target: Option<&WorkerWorkdirLinkRecord>,
    preceding: Option<ApiError>,
) -> ApiResult<()> {
    // The incoming fence/audit result outlives every fallible cleanup stage.
    // Persistence may fail, but cannot erase it from the live result.
    let result = execute_inner(api, workdir_id, locked, expected_target, preceding.as_ref()).await;
    match (result, preceding) {
        (Err(error), Some(preceding)) => Err(external_grant_failure::combine(error, preceding)),
        (Err(error), None) => Err(error),
        (Ok(()), Some(preceding)) => Err(preceding),
        (Ok(()), None) => Ok(()),
    }
}

async fn retire_completed(
    api: &WorkspaceApi,
    guard: &Option<Arc<tokio::sync::OwnedMutexGuard<()>>>,
    grant: &ExternalWorkdirGrantRecord,
    owner: &LoadedCleanupOperation,
) -> ApiResult<()> {
    let grant = grant.clone();
    let owner = owner.clone();
    db(
        api,
        guard,
        Reason::GrantCleanupPersistenceFailed,
        move |api| {
            let response = external_workdir_grant_response(&api, &grant)?;
            if !api
                .store
                .retire_external_workdir_registration(&owner, &response, &now())?
            {
                return Err(Error::WorkdirAttachmentConflict(
                    "External cleanup retirement awaits attachment reservation release".into(),
                )
                .into());
            }
            Ok(())
        },
    )
    .await
}

async fn freeze_resource_target(
    api: &WorkspaceApi,
    guard: &Guard,
    grant: &ExternalWorkdirGrantRecord,
    target: Option<CleanupResourceTarget>,
) -> ApiResult<Option<CleanupRuntimeTarget>> {
    let Some(target) = target else {
        return Ok(None);
    };
    let worker = target.worker.clone();
    let workdir = grant.workdir_id.clone();
    let attachments = db(api, guard, Reason::GrantCleanupQueryFailed, move |api| {
        prepare_runtime_worker_workdir_attachments_excluding(&api, &worker, Some(&workdir))
    })
    .await?;
    let stage = api.clone();
    let worker = target.worker.clone();
    let desired = attachments.clone();
    let held = guard.clone();
    let observed = api
        .host_executors
        .host()?
        .run(move || {
            let _held = held;
            stage
                .runtime
                .observe_worker_workdir_attachments(&worker, desired)
                .map_err(RuntimeRegistryError::into_error)
                .map_err(ApiError::from)
        })
        .await?;
    let generation = observed.current_generation.filter(|g| !g.trim().is_empty());
    if generation.is_none()
        && observed.cause != Some(protocol::control_failure::RuntimeControlCause::WorkerMissing)
    {
        return Err(unavailable(&target.worker, observed.cause));
    }
    Ok(Some(CleanupRuntimeTarget {
        worker: target.worker,
        connection_id: target.connection_id,
        alias: target.alias,
        expected_generation: generation,
        logical_workdir_attachments: attachments,
    }))
}

async fn begin_legacy_observation(
    api: &WorkspaceApi,
    guard: &Guard,
    grant: &ExternalWorkdirGrantRecord,
    locked: Option<(&RuntimeWorkerRef, &Arc<tokio::sync::OwnedMutexGuard<()>>)>,
) -> ApiResult<LoadedCleanupOperation> {
    let workspace = grant.workspace_id.clone();
    let id = grant.grant_id.clone();
    let legacy = db(api, guard, Reason::GrantCleanupQueryFailed, move |api| {
        api.store
            .external_workdir_legacy_completed(&workspace, &id)?
            .ok_or_else(|| {
                Error::WorkdirAttachmentConflict("Legacy cleanup completion changed".into()).into()
            })
    })
    .await?;
    if !legacy.resource_snapshot_known() {
        return Err(Error::RegistryInconsistency(
            "Legacy completed External Workdir cleanup requires a recoverable resource owner; absence of old links is not release proof".into()).into());
    }
    if let Some(target) = legacy.resource_target() {
        if locked.is_none_or(|(worker, _)| worker != &target.worker) {
            return Err(Error::WorkdirAttachmentConflict(
                "Legacy cleanup resource owner changed".into(),
            )
            .into());
        }
    }
    let target =
        freeze_resource_target(api, guard, grant, legacy.resource_target().cloned()).await?;
    let request = CleanupRequest {
        operation_id: Uuid::now_v7().to_string(),
        workspace_id: grant.workspace_id.clone(),
        grant_id: grant.grant_id.clone(),
        provider_instance_id: grant.provider_instance_id.clone(),
        grant_generation: grant.generation,
        working_directory_id: grant.workdir_id.clone(),
        target,
    };
    db(
        api,
        guard,
        Reason::GrantCleanupPersistenceFailed,
        move |api| {
            Ok(api
                .store
                .begin_external_workdir_legacy_observation(&legacy, &request, &now())?)
        },
    )
    .await
}

async fn execute_inner(
    api: &WorkspaceApi,
    workdir_id: &str,
    locked: Option<(&RuntimeWorkerRef, &Arc<tokio::sync::OwnedMutexGuard<()>>)>,
    expected_target: Option<&WorkerWorkdirLinkRecord>,
    preceding: Option<&ApiError>,
) -> ApiResult<()> {
    let guard = locked.map(|(_, guard)| guard.clone());
    let expected_target = expected_target.cloned();
    let workdir = workdir_id.to_string();
    let loaded = db(api, &guard, Reason::GrantCleanupQueryFailed, move |api| {
        let Some(workdir) = api
            .store
            .get_workdir_registry(&api.config.workspace_id, &workdir)?
        else {
            if api
                .store
                .is_retired_external_workdir(&api.config.workspace_id, &workdir)?
            {
                return Ok(None);
            }
            return Err(Error::RegistryInconsistency("External Workdir disappeared".into()).into());
        };
        let grant_id = workdir
            .source
            .external_grant_id()
            .ok_or_else(|| Error::RegistryInconsistency("Workdir has no External grant".into()))?;
        let grant = api
            .store
            .get_external_workdir_grant(&api.config.workspace_id, grant_id)?
            .ok_or_else(|| Error::RegistryInconsistency("External grant disappeared".into()))?;
        if !matches!(grant.status.as_str(), "revoked" | "expired") {
            return Err(Error::WorkdirAttachmentConflict(
                "External cleanup authority is not terminal".into(),
            )
            .into());
        }
        let target = api
            .store
            .latest_workdir_worker_link(&grant.workspace_id, &grant.workdir_id)?;
        let identity = |link: &WorkerWorkdirLinkRecord| {
            (
                link.worker.clone(),
                link.connection_id.clone(),
                link.alias.clone(),
            )
        };
        if target.as_ref().map(identity) != expected_target.as_ref().map(identity) {
            return Err(Error::WorkdirAttachmentConflict(
                "External cleanup connection changed".into(),
            )
            .into());
        }
        let (state, _) = api
            .store
            .external_workdir_cleanup_observation(&grant.workspace_id, grant_id)?;
        let owner = api
            .store
            .external_workdir_cleanup_operation(&grant.workspace_id, grant_id)?;
        let intent = api
            .store
            .external_workdir_cleanup_intent(&grant.workspace_id, grant_id)?;
        Ok(Some((grant, target, state, owner, intent)))
    })
    .await?;
    let Some((grant, target, state, mut owner, intent)) = loaded else {
        return Ok(());
    };
    if state == "completed" {
        if let Some(owner) = &owner {
            return retire_completed(api, &guard, &grant, owner).await;
        }
        owner = Some(begin_legacy_observation(api, &guard, &grant, locked).await?);
    }
    if owner.is_none() && intent.is_none() {
        // A legacy row cannot acquire never-dispatched authority on inspection
        // or restart, even when the present attachment set happens to match.
        return Ok(());
    }
    let preceding_failures = preceding
        .map(|error| external_grant_failure::stored_error(error, Reason::GrantAuditFailed))
        .unwrap_or_default();
    let mut owner = if let Some(mut owner) = owner {
        if !preceding_failures.is_empty() {
            let expected = owner.clone();
            owner = db(
                api,
                &guard,
                Reason::GrantCleanupPersistenceFailed,
                move |api| {
                    Ok(api.store.append_external_workdir_cleanup_failures(
                        &expected,
                        &preceding_failures,
                        &now(),
                    )?)
                },
            )
            .await?;
        }
        owner
    } else {
        let mut intent = intent.ok_or_else(|| {
            Error::RegistryInconsistency("External cleanup intent disappeared".into())
        })?;
        if !preceding_failures.is_empty() {
            let expected = intent.clone();
            intent = db(
                api,
                &guard,
                Reason::GrantCleanupPersistenceFailed,
                move |api| {
                    Ok(api.store.append_external_workdir_cleanup_intent_failures(
                        &expected,
                        &preceding_failures,
                        &now(),
                    )?)
                },
            )
            .await?;
        }
        let resource_target = intent.resource_target().cloned().or_else(|| {
            target.as_ref().map(|link| CleanupResourceTarget {
                worker: link.worker.clone(),
                connection_id: link.connection_id.clone(),
                alias: link.alias.clone(),
            })
        });
        let frozen_target = if resource_target.is_none() && !intent.resource_snapshot_known() {
            Err(
                Error::RegistryInconsistency("External cleanup resource owner is unknown".into())
                    .into(),
            )
        } else {
            freeze_resource_target(api, &guard, &grant, resource_target).await
        };
        let frozen_target = match frozen_target {
            Ok(target) => target,
            Err(error) => {
                let failures =
                    external_grant_failure::stored_error(&error, Reason::GrantCleanupQueryFailed);
                let retained = db(
                    api,
                    &guard,
                    Reason::GrantCleanupPersistenceFailed,
                    move |api| {
                        Ok(api.store.append_external_workdir_cleanup_intent_failures(
                            &intent,
                            &failures,
                            &now(),
                        )?)
                    },
                )
                .await;
                return Err(match retained {
                    Ok(_) => error,
                    Err(followup) => external_grant_failure::combine(error, followup),
                });
            }
        };
        let request = CleanupRequest {
            operation_id: Uuid::now_v7().to_string(),
            workspace_id: grant.workspace_id.clone(),
            grant_id: grant.grant_id.clone(),
            provider_instance_id: grant.provider_instance_id.clone(),
            grant_generation: grant.generation,
            working_directory_id: grant.workdir_id.clone(),
            target: frozen_target,
        };
        match db(
            api,
            &guard,
            Reason::GrantCleanupPersistenceFailed,
            move |api| {
                Ok(api
                    .store
                    .begin_external_workdir_cleanup_operation(&request, &[], &now())?)
            },
        )
        .await?
        {
            CleanupAdmission::Admitted(owner) | CleanupAdmission::Existing(owner) => owner,
        }
    };
    if let Some(target) = &owner.operation().request.target {
        if locked.is_none_or(|(worker, _)| worker != &target.worker) {
            return Err(Error::WorkdirAttachmentConflict(
                "External cleanup resource owner changed".into(),
            )
            .into());
        }
    }
    if owner.operation().settled {
        return Ok(());
    }
    let mut primary = None;
    let result: ApiResult<()> = async {
        if !owner.operation().release_confirmed {
            let expected = owner.clone();
            db(
                api,
                &guard,
                Reason::GrantAttachmentReleaseFailed,
                move |api| {
                    Ok(api
                        .store
                        .validate_external_workdir_cleanup_release(&expected)?)
                },
            )
            .await?;
            if let Some(target) = &owner.operation().request.target {
                close_workdir_sessions(api, &target.worker, workdir_id).await?;
            }
            let expected = owner.clone();
            owner = db(
                api,
                &guard,
                Reason::GrantCleanupPersistenceFailed,
                move |api| {
                    Ok(api
                        .store
                        .confirm_external_workdir_cleanup_release(&expected, &now())?)
                },
            )
            .await?;
            #[cfg(test)]
            if owner.operation().request.target.is_some()
                && take_external_workdir_cleanup_failure(workdir_id)
            {
                return Err(Error::RuntimeOperationFailed {
                    runtime_id: "workspace-backend".into(),
                    code: "injected_external_workdir_cleanup_failure".into(),
                    message: "injected External Workdir attachment cleanup failure".into(),
                }
                .into());
            }
        }
        owner = observe_resources(api, &guard, &owner).await?;
        if owner.operation().settled {
            // Current resources are absent. Do not manufacture a receipt or
            // send a historical attachment snapshot over newer connections.
        } else if owner.operation().observation_only {
            return Err(Error::WorkdirAttachmentConflict("Legacy completed cleanup resources are still present; only current-state observation may be retried".into()).into());
        } else if let Some(target) = owner.operation().request.target.clone() {
            let request = owner.operation().request.runtime_request().ok_or_else(|| {
                Error::RegistryInconsistency("External cleanup request missing".into())
            })?;
            if !owner.operation().runtime_dispatched {
                let expected = owner.clone();
                owner = db(
                    api,
                    &guard,
                    Reason::GrantCleanupPersistenceFailed,
                    move |api| {
                        Ok(api
                            .store
                            .mark_external_workdir_cleanup_runtime_dispatched(&expected, &now())?)
                    },
                )
                .await?;
                #[cfg(test)]
                record_external_workdir_cleanup_reconciliation(workdir_id);
                let stage = api.clone();
                let worker = target.worker.clone();
                let body = request.clone();
                let held = guard.clone();
                let dispatched = api
                    .host_executors
                    .host()?
                    .run(move || {
                        let _held = held;
                        stage
                            .runtime
                            .apply_worker_workdir_attachments_operation(&worker, body)
                            .map_err(RuntimeRegistryError::into_error)
                            .map_err(ApiError::from)
                    })
                    .await;
                let response = match dispatched {
                    Ok(response) => response.response,
                    Err(error) => {
                        append(&mut primary, error);
                        RuntimeOperationResponse {
                            status: RuntimeOperationStatus::Unknown,
                            cause: None,
                            worker: None,
                            diagnostics: Vec::new(),
                        }
                    }
                };
                let status = response.status;
                let failures = if status != RuntimeOperationStatus::Accepted {
                    let error = ApiError::from(Error::WorkdirAttachmentSyncFailed {
                        runtime_id: target.worker.runtime_id.clone(),
                        observation: Box::new(response),
                    });
                    let failures = external_grant_failure::stored_error(
                        &error,
                        Reason::GrantAttachmentReleaseFailed,
                    );
                    append(&mut primary, error);
                    failures
                } else {
                    Vec::new()
                };
                let expected = owner.clone();
                owner = db(
                    api,
                    &guard,
                    Reason::GrantCleanupPersistenceFailed,
                    move |api| {
                        Ok(api
                            .store
                            .record_external_workdir_cleanup_runtime_observation(
                                &expected,
                                status,
                                &failures,
                                &now(),
                            )?)
                    },
                )
                .await?;
            }
            // A committed checkpoint, including a lost immediate result, permits
            // only this exact-operation query. Absent/conflict never authorize resend.
            let stage = api.clone();
            let worker = target.worker.clone();
            let held = guard.clone();
            let observed = api
                .host_executors
                .host()?
                .run(move || {
                    let _held = held;
                    stage
                        .runtime
                        .observe_worker_workdir_attachments_operation(&worker, request)
                        .map_err(RuntimeRegistryError::into_error)
                        .map_err(ApiError::from)
                })
                .await?;
            let proof = observed
                .observation
                .ok_or_else(|| unavailable(&target.worker, observed.cause))?;
            let expected = owner.clone();
            owner = db(
                api,
                &guard,
                Reason::GrantCleanupPersistenceFailed,
                move |api| {
                    api.store
                        .settle_external_workdir_cleanup_operation(&expected, Some(&proof), &now())
                        .map_err(|error| {
                            if matches!(error, Error::WorkdirAttachmentConflict(_)) {
                                external_grant_failure::attributed(
                                    error,
                                    Reason::GrantCleanupOutcomeUnknown,
                                )
                            } else {
                                ApiError::from(error)
                            }
                        })
                },
            )
            .await?;
            if let Err(error) = api.worker_projection.refresh_async(&target.worker).await {
                append(&mut primary, error.into());
            }
        } else {
            let expected = owner.clone();
            owner = db(
                api,
                &guard,
                Reason::GrantCleanupPersistenceFailed,
                move |api| {
                    Ok(api.store.settle_external_workdir_cleanup_operation(
                        &expected,
                        None,
                        &now(),
                    )?)
                },
            )
            .await?;
        }
        let grant_id = grant.grant_id.clone();
        let grant = grant.clone();
        if let Err(error) = db(api, &guard, Reason::GrantAuditFailed, move |api| {
            Ok(api.store.record_external_workdir_audit(
                &grant.workspace_id,
                "system",
                "workspace-backend",
                "external_workdir_cleanup_completed",
                &grant_id,
                None,
                "completed",
                "External Workdir cleanup confirmed",
                &now(),
            )?)
        })
        .await
        {
            append(&mut primary, error);
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        append(
            &mut primary,
            external_grant_failure::attributed(error.error, Reason::GrantAttachmentReleaseFailed),
        );
    }
    match primary {
        Some(error) => {
            let mut error = retain_failure(api, &guard, &mut owner, error, true).await;
            let request = owner.operation().request.clone();
            if let Err(audit) = db(api, &guard, Reason::GrantAuditFailed, move |api| {
                Ok(api.store.record_external_workdir_audit(
                    &request.workspace_id,
                    "system",
                    "workspace-backend",
                    "external_workdir_cleanup_attention_required",
                    &request.grant_id,
                    Some(&request.operation_id),
                    "attention_required",
                    "External Workdir cleanup needs inspection",
                    &now(),
                )?)
            })
            .await
            {
                let audit = retain_failure(api, &guard, &mut owner, audit, false).await;
                error = external_grant_failure::combine(error, audit);
            }
            Err(error)
        }
        None => retire_completed(api, &guard, &grant, &owner).await,
    }
}
