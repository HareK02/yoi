//! Storage adapters for the existing external provider WebSocket pump.
use super::*;
use server_api::ExternalWorkdirConnectionClosedReason as Closed;
use workdir::WorkdirSessionCapabilities;
use workdir::management_failure::WorkdirManagementReason as Reason;

type Activated = (
    Arc<ExternalProviderConnection>,
    tokio::sync::mpsc::Receiver<ExternalProviderCommand>,
);

#[derive(Clone)]
pub(super) enum ExternalSharingHost {
    Sqlite(WorkspaceApi),
    #[cfg(unix)]
    Postgres(Arc<PostgresExternalSharing>),
}

async fn activate_sqlite(
    api: &WorkspaceApi,
    initial_grant: &ExternalWorkdirGrantRecord,
    registration_generation: u64,
    registration_capabilities: WorkdirSessionCapabilities,
) -> Result<Option<Activated>> {
    let stage_api = api.clone();
    let stage_grant = initial_grant.clone();
    api.store
        .db_executor()
        .run(move || -> Result<_> {
            let api = stage_api;
            let initial_grant = stage_grant;
            let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
            let expires_at = match external_workdir_expires_at(&initial_grant) {
                Ok(value) => value,
                Err(error) => {
                    let _retained = external_grant_failure::save_connection(
                        &api,
                        &initial_grant,
                        registration_generation,
                        Closed::ActivationFailed,
                        Some(external_grant_failure::connection_error(
                            error,
                            Reason::GrantActivationFailed,
                        )),
                    );
                    return Ok(None);
                }
            };
            let activated = api.store.activate_external_workdir_grant(
                &initial_grant.workspace_id,
                &initial_grant.grant_id,
                &initial_grant.provider_instance_id,
                registration_generation,
                &now,
            );
            match activated {
                Ok(true) => {
                    let current = api
                        .store
                        .get_external_workdir_grant(
                            &initial_grant.workspace_id,
                            &initial_grant.grant_id,
                        )?
                        .ok_or_else(|| {
                            Error::Store("Activated External Workdir disappeared".into())
                        })?;
                    schedule_external_workdir_expiry(&api, &current)?;
                }
                Ok(false) => return Ok(None),
                Err(error) => {
                    let _retained = external_grant_failure::save_connection(
                        &api,
                        &initial_grant,
                        registration_generation,
                        Closed::ActivationFailed,
                        Some(external_grant_failure::connection_error(
                            error,
                            Reason::GrantActivationFailed,
                        )),
                    );
                    return Ok(None);
                }
            }
            if let Err(error) = api.store.record_external_workdir_audit(
                &initial_grant.workspace_id,
                "account",
                &initial_grant.created_by,
                "external_workdir_provider_connected",
                &initial_grant.grant_id,
                None,
                "online",
                &format!(
                    "workdir_id={} generation={}",
                    initial_grant.workdir_id, registration_generation
                ),
                &now,
            ) {
                let mut primary =
                    external_grant_failure::connection_error(error, Reason::GrantAuditFailed);
                if let Err(error) = api
                    .store
                    .update_external_workdir_grant_state(
                        &initial_grant.workspace_id,
                        &initial_grant.grant_id,
                        &initial_grant.provider_instance_id,
                        registration_generation,
                        "offline",
                        &now,
                    )
                    .and_then(|updated| {
                        if updated {
                            refresh_external_workdir_expiry(&api, &initial_grant.grant_id)?;
                        }
                        Ok(())
                    })
                {
                    primary = external_grant_failure::combine(
                        primary,
                        external_grant_failure::connection_error(
                            error,
                            Reason::GrantConnectionStateFailed,
                        ),
                    );
                }
                let _retained = external_grant_failure::save_connection(
                    &api,
                    &initial_grant,
                    registration_generation,
                    Closed::ActivationFailed,
                    Some(primary),
                );
                return Ok(None);
            }
            let (sender, commands) = tokio::sync::mpsc::channel(32);
            let connection = Arc::new(ExternalProviderConnection {
                grant_id: initial_grant.grant_id.clone(),
                workdir_id: initial_grant.workdir_id.clone(),
                provider_instance_id: initial_grant.provider_instance_id.clone(),
                generation: registration_generation,
                expires_at,
                capabilities: registration_capabilities,
                access_fenced: std::sync::atomic::AtomicBool::new(false),
                admission: Arc::new(tokio::sync::Semaphore::new(16)),
                shutdown_confirmed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                sender,
            });
            // Publish with the accepted activation stage, never in its cancellable waiter.
            if api
                .external_workdir_providers
                .lock()
                .expect("External Workdir provider registry poisoned")
                .connected(connection.clone())
                .is_some()
            {
                let _retained = external_grant_failure::save_connection(
                    &api,
                    &initial_grant,
                    registration_generation,
                    Closed::ActivationFailed,
                    Some(external_grant_failure::connection_error(
                        Error::WorkdirAttachmentConflict(
                            "External provider registry already has a connection".into(),
                        ),
                        Reason::AttachmentConflict,
                    )),
                );
                return Ok(None);
            }
            Ok(Some((connection, commands)))
        })
        .await
}

async fn close_sqlite(
    api: &WorkspaceApi,
    initial_grant: &ExternalWorkdirGrantRecord,
    connection: &Arc<ExternalProviderConnection>,
    terminal_status: &'static str,
    closed_reason: Closed,
    terminal_error: Option<Arc<Error>>,
) -> Result<(bool, Option<ApiError>)> {
    let stage_error = terminal_error.clone();
    let stage_api = api.clone();
    let stage_grant = initial_grant.clone();
    let stage_connection = connection.clone();
    api.store
        .db_executor()
        .run(move || -> Result<_> {
            let api = stage_api;
            let initial_grant = stage_grant;
            let connection = stage_connection;
            api.external_workdir_providers
                .lock()
                .expect("External Workdir provider registry poisoned")
                .disconnect(&connection.grant_id, connection.generation);
            let mut primary = stage_error.map(|error| {
                external_grant_failure::connection_error(
                    Error::ExternalWorkdirConnectionSource(error),
                    if closed_reason == Closed::InvalidFrame {
                        Reason::GrantConnectionProtocolFailed
                    } else {
                        Reason::GrantConnectionTransportFailed
                    },
                )
            });
            let state_updated = match api.store.update_external_workdir_grant_state(
                &initial_grant.workspace_id,
                &initial_grant.grant_id,
                &connection.provider_instance_id,
                connection.generation,
                terminal_status,
                &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
            ) {
                Ok(updated) => updated,
                Err(error) => {
                    let followup = external_grant_failure::connection_error(
                        error,
                        Reason::GrantConnectionStateFailed,
                    );
                    primary = Some(match primary {
                        Some(error) => external_grant_failure::combine(error, followup),
                        None => followup,
                    });
                    false
                }
            };
            if state_updated
                && terminal_status == "offline"
                && let Err(error) = refresh_external_workdir_expiry(&api, &initial_grant.grant_id)
            {
                let followup = external_grant_failure::connection_error(
                    error,
                    Reason::GrantConnectionStateFailed,
                );
                primary = Some(match primary {
                    Some(error) => external_grant_failure::combine(error, followup),
                    None => followup,
                });
            }
            if state_updated
                && let Err(error) = api.store.record_external_workdir_audit(
                    &initial_grant.workspace_id,
                    "account",
                    &initial_grant.created_by,
                    "external_workdir_provider_disconnected",
                    &initial_grant.grant_id,
                    None,
                    terminal_status,
                    &format!(
                        "workdir_id={} generation={}",
                        initial_grant.workdir_id, connection.generation
                    ),
                    &Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
                )
            {
                let followup =
                    external_grant_failure::connection_error(error, Reason::GrantAuditFailed);
                primary = Some(match primary {
                    Some(error) => external_grant_failure::combine(error, followup),
                    None => followup,
                });
            }
            let primary = external_grant_failure::save_connection(
                &api,
                &initial_grant,
                connection.generation,
                closed_reason,
                primary,
            );
            Ok((state_updated, primary))
        })
        .await
}

impl ExternalSharingHost {
    pub(super) fn providers(&self) -> &Mutex<ExternalProviderRegistry> {
        match self {
            Self::Sqlite(api) => &api.external_workdir_providers,
            #[cfg(unix)]
            Self::Postgres(api) => &api.providers,
        }
    }

    pub(super) async fn membership(&self, grant: &ExternalWorkdirGrantRecord) -> Result<()> {
        match self {
            Self::Sqlite(api) => external_provider_membership(api, grant).await,
            #[cfg(unix)]
            Self::Postgres(api) => api.require_membership(grant).await,
        }
    }

    pub(super) async fn authorize_frame(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        frame: &ExternalWorkdirServerFrame,
    ) -> Result<()> {
        self.membership(grant).await?;
        #[cfg(unix)]
        if let Self::Postgres(api) = self {
            // Terminal control frames may reach the exact old provider, but no
            // data operation or handshake may proceed after the durable fence.
            let generation = match &frame.message {
                ExternalWorkdirServerMessage::Registered { generation, .. }
                | ExternalWorkdirServerMessage::Heartbeat { generation, .. }
                | ExternalWorkdirServerMessage::Operation { generation, .. } => Some(*generation),
                _ => None,
            };
            if let Some(generation) = generation {
                let current = api
                    .store
                    .get_external_workdir_grant(&grant.workspace_id, &grant.grant_id)
                    .await?;
                if !current.is_some_and(|row| {
                    row.generation == generation
                        && row.status == "online"
                        && row.created_by == grant.created_by
                        && row.provider_instance_id == grant.provider_instance_id
                        && row.workdir_id == grant.workdir_id
                        && external_workdir_grant_is_expired(&row).is_ok_and(|expired| !expired)
                }) {
                    return Err(Error::WorkdirAttachmentConflict(
                        "External Workdir connection is no longer current".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) async fn observe_connection(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        generation: u64,
        reason: Closed,
        primary: ApiError,
    ) {
        match self {
            Self::Sqlite(api) => {
                external_grant_failure::observe_connection(api, grant, generation, reason, primary)
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(api) => {
                api.save_connection(grant, generation, reason, Some(primary))
                    .await;
            }
        }
    }

    pub(super) async fn activate(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        generation: u64,
        capabilities: WorkdirSessionCapabilities,
    ) -> Result<Option<Activated>> {
        match self {
            Self::Sqlite(api) => activate_sqlite(api, grant, generation, capabilities).await,
            #[cfg(unix)]
            Self::Postgres(api) => api.activate(grant, generation, capabilities).await,
        }
    }

    pub(super) async fn registration_failed(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        connection: &Arc<ExternalProviderConnection>,
        error: Arc<Error>,
    ) -> Result<()> {
        match self {
            Self::Sqlite(api) => {
                let stage = api.clone();
                let grant = grant.clone();
                let connection = connection.clone();
                api.store
                    .db_executor()
                    .run(move || {
                        let _ = external_grant_failure::registration_failed(
                            &stage,
                            &grant,
                            &connection,
                            error,
                        );
                        Ok(())
                    })
                    .await
            }
            #[cfg(unix)]
            Self::Postgres(api) => api
                .closed(
                    grant,
                    connection,
                    "offline",
                    Closed::RegistrationSendFailed,
                    Some(error),
                )
                .await
                .map(|_| ()),
        }
    }

    pub(super) async fn closed(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        connection: &Arc<ExternalProviderConnection>,
        status: &'static str,
        reason: Closed,
        primary: Option<Arc<Error>>,
    ) -> Result<(bool, Option<ApiError>)> {
        match self {
            Self::Sqlite(api) => {
                close_sqlite(api, grant, connection, status, reason, primary).await
            }
            #[cfg(unix)]
            Self::Postgres(api) => api.closed(grant, connection, status, reason, primary).await,
        }
    }

    pub(super) async fn cleanup(&self, grant: &ExternalWorkdirGrantRecord) -> ApiResult<()> {
        match self {
            Self::Sqlite(api) => cleanup_external_workdir_attachments(api, &grant.workdir_id).await,
            #[cfg(unix)]
            Self::Postgres(api) => api.cleanup(grant).await,
        }
    }
}

#[cfg(unix)]
mod pg;
#[cfg(unix)]
pub(super) use pg::PostgresExternalSharing;
