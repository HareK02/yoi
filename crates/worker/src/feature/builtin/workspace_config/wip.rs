//! Registers the native self-attach entrance and request-resolved configuration content subtree.
//!
//! Connection to the existing attachment ledger and configuration content share a root, but attach
//! is not a content mutation and creates no separate content validator. Only the production adapter
//! registers a subtree provider bound to current grants. There is no configuration-specific
//! compatibility Tool or `/tools` fallback. The parent module and content own Feature enablement,
//! connection targets, and configuration-body projection boundaries.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use sha2::{Digest, Sha256};
use wip_protocol::{
    Documentation, INTERFACE_FORMAT_V1, InterfaceDescriptor, Object, OperationDeclaration,
    ParameterDeclaration, ProtocolError, ProtocolErrorCode, ReturnDeclaration, TypeExpr, Value,
};

use super::{
    ATTACHMENT_ALIAS, CONTENT_ROOT, ConfigAttachError, WorkspaceConfigFeature, requested_access,
};
use crate::feature::builtin::backend_diagnostic::{Reason, Stage};
use crate::feature::builtin::manage_workdir::wip::encode_identity;
use crate::wip::{
    WipCallContext, WipMountError, WipMountRegistry, WipOperationError, WipOperationHandler,
    WipOperationOutput, WipProjection, WipProjectionKind, WipPublication, WipSubtreeProvider,
    contextual_reference, json_to_wip,
};

/// Mount the Feature's native attachment entrance and, for the production
/// adapter, the grant-bound config subtree. No static file inventory is created.
pub fn mount_workspace_config_wip(
    registry: &mut WipMountRegistry,
    feature: &WorkspaceConfigFeature,
) -> Result<(), WipMountError> {
    let provider: Arc<dyn WipSubtreeProvider> = match &feature.content_backend {
        Some(backend) => Arc::new(super::content::ConfigProvider {
            feature: feature.clone(),
            backend: backend.clone(),
            observation_nonce: uuid::Uuid::now_v7().to_string().into(),
        }),
        None => Arc::new(AttachHandler(feature.clone())),
    };
    mount(registry, feature, provider)
}

/// Attach-only clients publish no content, even if already connected.
pub fn mount_workspace_config_attach_wip(
    registry: &mut WipMountRegistry,
    feature: &WorkspaceConfigFeature,
) -> Result<(), WipMountError> {
    mount(registry, feature, Arc::new(AttachHandler(feature.clone())))
}

fn mount(
    registry: &mut WipMountRegistry,
    feature: &WorkspaceConfigFeature,
    provider: Arc<dyn WipSubtreeProvider>,
) -> Result<(), WipMountError> {
    if !feature.wip_mode || feature.client.workspace_id().is_none_or(str::is_empty) {
        return Ok(());
    }
    registry.allocate_namespace("workspace-config", "workspace-config")?;
    registry.mount(attach_projection(feature))?;
    registry.mount_subtree(crate::wip::WipSubtreeMount {
        root: CONTENT_ROOT.into(),
        provider,
    })
}

pub(super) fn attach_projection(feature: &WorkspaceConfigFeature) -> WipProjection {
    let interface = "yoi.workspace-config/attachment/v1";
    let descriptor = InterfaceDescriptor {
        format: INTERFACE_FORMAT_V1.into(),
        documentation: Documentation {
            summary: "Attach this Workspace's logical configuration".into(),
            details: "Uses the same Backend ledger operation as /workspace-config. Default access is the effective grant; explicit read_write is never downgraded. No host path, Workdir session or Bash capability is created.".into(),
        },
        types: Vec::new(),
        operations: vec![OperationDeclaration {
            name: "attach".into(),
            documentation: Documentation {
                summary: "Attach or resolve the existing workspace-config connection".into(),
                details: String::new(),
            },
            parameters: vec![ParameterDeclaration {
                name: "access".into(),
                required: false,
                documentation: Default::default(),
                r#type: TypeExpr::String,
            }],
            returns: ReturnDeclaration {
                documentation: Default::default(),
                r#type: TypeExpr::Json,
            },
        }],
    };
    let interface_validator = Some(Sha256::digest(format!("{descriptor:?}")).to_vec());
    WipProjection {
        route: CONTENT_ROOT.into(),
        capability: "workspace-config:attachment".into(),
        kind: WipProjectionKind::Native,
        object: Object {
            name: ATTACHMENT_ALIAS.into(),
            documentation: wip_protocol::Documentation {
                summary: "Logical Workspace configuration attachment entrance".into(),
                details: String::new(),
            },
            interfaces: vec![crate::wip::root_reference(interface)],
            r#ref: None,
            // Attaching does not modify config content. The content subtree will
            // supply its own Backend validators for file/directory Operations.
            validator: None,
        },
        interface: crate::wip::root_reference(interface),
        descriptor,
        interface_validator,
        handler: Arc::new(AttachHandler(feature.clone())),
    }
}

struct AttachHandler(WorkspaceConfigFeature);

#[derive(Clone, Copy)]
pub(super) enum ProjectionStage {
    Discovery,
    BeforeCall,
}

impl ProjectionStage {
    // A publication probe cannot grant disclosure of the target, resource or cause.
    fn inconclusive(self, reference: &str) -> ProtocolError {
        let stage = match self {
            Self::Discovery => "discovery",
            Self::BeforeCall => "pre-call projection; operation not dispatched",
        };
        ProtocolError {
            code: ProtocolErrorCode::Internal,
            message: format!("Cannot determine publication [{stage}; diagnostic={reference}]"),
        }
    }

    pub(super) fn visible<T>(
        self,
        result: Result<T, super::failure::ConfigFailure>,
    ) -> Result<Option<T>, ProtocolError> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if matches!(error.source_error(), WipOperationError::Protocol(e) if e.code == ProtocolErrorCode::PermissionDenied) => {
                Ok(None)
            }
            Err(error) => Err(self.unavailable(error.correlation())),
        }
    }

    fn unavailable(self, reference: Option<&str>) -> ProtocolError {
        if let Some(reference) = reference {
            return self.inconclusive(reference);
        }
        let diagnostic = super::backend::diagnostic("projection", false);
        diagnostic.record(Stage::Request, Reason::TransportUnavailable, None);
        self.inconclusive(diagnostic.correlation())
    }
}

pub(super) fn entrance(feature: &WorkspaceConfigFeature) -> WipProjection {
    let mut projection = attach_projection(feature);
    projection.interface = contextual_reference(&projection.interface.name, CONTENT_ROOT);
    projection.object.interfaces = vec![projection.interface.clone()];
    projection
}

impl AttachHandler {
    fn publish(
        &self,
        path: &str,
        stage: ProjectionStage,
    ) -> Result<Option<WipPublication>, ProtocolError> {
        if path != CONTENT_ROOT {
            return Ok(None);
        }
        match self.0.validate_access(None) {
            Ok(()) => WipPublication::self_scoped(entrance(&self.0)).map(Some),
            Err(ConfigAttachError::Denied) => Ok(None),
            Err(ConfigAttachError::Backend(source)) => stage.visible(Err(*source)),
            Err(_) => Err(stage.unavailable(None)),
        }
    }
}

#[async_trait]
impl WipSubtreeProvider for AttachHandler {
    fn provides_content(&self) -> bool {
        false
    }
    fn live_root_visibility(&self) -> bool {
        true
    }
    async fn publication(&self, path: &str) -> Result<Option<WipPublication>, ProtocolError> {
        self.publish(path, ProjectionStage::Discovery)
    }
    async fn publication_for_call(
        &self,
        target: &wip_protocol::Target,
    ) -> Result<Option<WipPublication>, ProtocolError> {
        self.publish(&target.path, ProjectionStage::BeforeCall)
    }
    async fn children(&self, _: &str) -> Result<Vec<String>, ProtocolError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl WipOperationHandler for AttachHandler {
    // The registration reserves ownership only. Neither it nor a captured
    // handler can publish an entrance independently of live authorization.
    fn is_visible(&self) -> bool {
        false
    }

    async fn call(
        &self,
        operation: &str,
        arguments: &BTreeMap<String, Value>,
        context: WipCallContext,
    ) -> Result<WipOperationOutput, WipOperationError> {
        if operation != "attach" {
            return Err(failure(
                ProtocolErrorCode::OperationNotFound,
                "Unknown config attachment operation",
            ));
        }
        if arguments.keys().any(|key| key != "access") {
            return Err(map_error(ConfigAttachError::InvalidRequest));
        }
        let access = match arguments.get("access") {
            None => requested_access(None),
            Some(Value::String(value)) => requested_access(Some(value)),
            _ => Err(ConfigAttachError::InvalidRequest),
        }
        .map_err(map_error)?;
        // Host execution identity, never a model-supplied source or grant.
        let key = format!("wip:{}", context.execution.execution_id());
        let result = self.0.attach(&key, access).await.map_err(map_error)?;
        let value = json_to_wip(&json!({
            "alias": ATTACHMENT_ALIAS,
            "purpose": "Workspace configuration",
            "access": result.access.as_str(),
            "connection_id": result.connection_id,
            "attachment_path": format!("/workdir-attachments/{}", encode_identity(&result.connection_id)),
            "content_path": CONTENT_ROOT,
            "already_attached": result.already_attached,
        })).map_err(|_| {
            unknown_attach(Reason::Decode)
        })?;
        Ok(WipOperationOutput::native(value))
    }
}

fn failure(code: ProtocolErrorCode, message: &str) -> WipOperationError {
    WipOperationError::Protocol(ProtocolError {
        code,
        message: message.into(),
    })
}

fn unknown_attach(reason: Reason) -> WipOperationError {
    let diagnostic = super::backend::diagnostic("attach_output", true);
    diagnostic.record(Stage::Attach, reason, None);
    WipOperationError::OutcomeUnknown(format!(
        "Attachment outcome unknown; inspect the same alias, do not resend automatically [attach; diagnostic={}]",
        diagnostic.correlation()
    ))
}

fn map_error(error: ConfigAttachError) -> WipOperationError {
    match error {
        ConfigAttachError::Backend(source) => source.into_attach_invocation_error(),
        ConfigAttachError::InvalidRequest => {
            failure(ProtocolErrorCode::InvalidArguments, &error.message())
        }
        ConfigAttachError::Denied => failure(ProtocolErrorCode::PermissionDenied, &error.message()),
        ConfigAttachError::Unavailable => {
            let diagnostic = super::backend::diagnostic("attach_admission", false);
            diagnostic.record(Stage::Request, Reason::TransportUnavailable, None);
            failure(
                ProtocolErrorCode::ResourceLimitExceeded,
                &format!(
                    "{} [validation; attach not dispatched; diagnostic={}]",
                    error.message(),
                    diagnostic.correlation()
                ),
            )
        }
        ConfigAttachError::OutcomeUnknown => unknown_attach(Reason::AttachConversion),
    }
}
