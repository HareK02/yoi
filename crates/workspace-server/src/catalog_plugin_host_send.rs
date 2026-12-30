//! PostgreSQL owns admission and settlement. Only an acknowledged new receipt
//! can dispatch; the transport runs outside every catalog transaction.

use super::*;
use crate::{
    plugin_binding::PluginConnectionBinding, plugin_receipt::postgres::InvocationLedger,
    worker_source::PostgresCatalog,
};

pub(in crate::server) struct PostgresPluginHost {
    pub(super) catalog: Arc<PostgresCatalog>,
    control_plane_endpoints: Vec<String>,
    #[cfg(test)]
    pub(super) transport_override: Option<Arc<https::HttpsTransport>>,
}

impl PostgresPluginHost {
    pub(super) fn new(catalog: Arc<PostgresCatalog>, control_plane_endpoints: Vec<String>) -> Self {
        Self {
            catalog,
            control_plane_endpoints,
            #[cfg(test)]
            transport_override: None,
        }
    }

    async fn transport(&self) -> std::result::Result<Arc<https::HttpsTransport>, PluginHostError> {
        #[cfg(test)]
        if let Some(transport) = &self.transport_override {
            return Ok(transport.clone());
        }
        let bindings = self
            .catalog
            .plugin_runtime_endpoints()
            .await
            .map_err(policy::map_error)?;
        let denylist = control_plane_policy(
            self.control_plane_endpoints
                .iter()
                .chain(&bindings)
                .cloned()
                .collect(),
            resolve_control_plane,
        )
        .await?;
        Ok(Arc::new(https::HttpsTransport::new(denylist)))
    }

    pub(super) async fn send(
        &self,
        workspace: String,
        source: ServerRuntimeSource,
        invocation_id: String,
        service_lease: Option<PluginServiceLease>,
        slot: String,
        request: PluginHttpRequest,
    ) -> std::result::Result<PluginHostResponse, PluginHostError> {
        let operation = PluginHostOperation::Send { slot: slot.clone() };
        let key = request.effect_key.clone();
        let (admission, binding, prepared, fingerprint) = self
            .catalog
            .with_plugin_invocation_authority(
                workspace.clone(),
                source.clone(),
                invocation_id.clone(),
                service_lease.clone(),
                operation.clone(),
                false,
                move |tx, record, admitted| {
                    Box::pin(async move {
                        require_live_invocation(&record)?;
                        let (prepared, fingerprint) = prepare_send(&admitted, &slot, &request)?;
                        let admission = InvocationLedger::new(tx)
                            .await?
                            .effect_admit(&record, &request.effect_key, &fingerprint, now_ms)
                            .await?;
                        Ok((
                            admission,
                            admitted.binding.ok_or_else(denied)?,
                            prepared,
                            fingerprint,
                        ))
                    })
                },
            )
            .await
            .map_err(|error| match error {
                Error::DbOperationOutcomeUnknown => indeterminate(),
                error => policy::map_error(error),
            })?;

        // These rechecks use the proof's bound identity and binding generation,
        // not a second consumption of the per-request JTI.
        let check_send = || {
            self.check_invocation(
                &workspace,
                &source,
                &invocation_id,
                service_lease.as_ref(),
                operation.clone(),
                &binding,
                false,
            )
        };
        let result = match admission {
            receipt::EffectAdmission::Replay(result) => result,
            receipt::EffectAdmission::Dispatch => {
                check_send().await?;
                let data_root = self
                    .catalog
                    .plugin_secret_data_root()
                    .map_err(policy::map_error)?;
                let secret = load_send_secret(data_root, &workspace, &binding)?;
                let transport = self.transport().await?;
                let result =
                    send_with_authority(&transport, &binding, prepared, secret, check_send).await;
                let saved = result.clone();
                self.catalog
                    .with_plugin_invocation_authority(
                        workspace.clone(),
                        source.clone(),
                        invocation_id.clone(),
                        service_lease.clone(),
                        operation.clone(),
                        false,
                        move |tx, record, _| {
                            Box::pin(async move {
                                // A revoked/cancelled invocation need not retain a new
                                // payload. Its pending receipt still forbids redispatch.
                                require_live_invocation(&record)?;
                                InvocationLedger::new(tx)
                                    .await?
                                    .effect_complete(&record, &key, &fingerprint, &saved)
                                    .await
                            })
                        },
                    )
                    .await
                    .map_err(|error| match error {
                        Error::PluginHost(mut error) => {
                            error.effect = observation(&result);
                            error
                        }
                        error @ (Error::PluginCatalog(_) | Error::WorkspacePermissionDenied(_)) => {
                            let mut error = policy::map_error(error);
                            error.effect = observation(&result);
                            error
                        }
                        _ => indeterminate(),
                    })?;
                result
            }
        };
        // Publication applies to both replay and the just-settled transport
        // result, not merely to the invocation which originally produced it.
        self.check_invocation(
            &workspace,
            &source,
            &invocation_id,
            service_lease.as_ref(),
            operation,
            &binding,
            true,
        )
        .await
        .map_err(|mut error| {
            error.effect = observation(&result);
            error
        })?;
        result.map(|response| PluginHostResponse::Response { response })
    }

    async fn check_invocation(
        &self,
        workspace: &str,
        source: &ServerRuntimeSource,
        invocation_id: &str,
        service_lease: Option<&PluginServiceLease>,
        operation: PluginHostOperation,
        binding: &PluginConnectionBinding,
        require_publish: bool,
    ) -> std::result::Result<(), PluginHostError> {
        let binding = binding.clone();
        self.catalog
            .with_plugin_invocation_authority(
                workspace.into(),
                source.clone(),
                invocation_id.into(),
                service_lease.cloned(),
                operation,
                require_publish,
                move |_, record, admitted| {
                    Box::pin(async move {
                        require_live_invocation(&record)?;
                        if Some(binding) != admitted.binding {
                            return Err(denied().into());
                        }
                        Ok(())
                    })
                },
            )
            .await
            .map_err(policy::map_error)
    }
}

fn observation(
    result: &std::result::Result<PluginHttpResponse, PluginHostError>,
) -> PluginEffectObservation {
    match result {
        Ok(_) => PluginEffectObservation::ResponseObserved,
        Err(error) => error.effect,
    }
}

fn indeterminate() -> PluginHostError {
    PluginHostError {
        code: PluginHostErrorCode::Indeterminate,
        effect: PluginEffectObservation::Indeterminate,
        diagnostic_id: uuid::Uuid::now_v7().to_string(),
    }
}
