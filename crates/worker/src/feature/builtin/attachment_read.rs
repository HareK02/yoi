//! Direct consumers obtain the attachments Feature's typed service. Installation
//! is dependency resolution only; the provider rechecks the live input and authority.

pub(crate) mod permission_declaration;
pub(crate) mod wip;
use crate::feature::{
    FeatureDescriptor, FeatureInstallContext, FeatureInstallError, FeatureModule,
    ServiceDeclaration, ServiceId, ServiceRequirement, ServiceVersionReq, ToolContribution,
    ToolDeclaration,
};
use std::sync::Arc;
use tools::attachment::{
    AttachmentContent, AttachmentReadError, AttachmentReadService, AttachmentReader,
};

pub const SERVICE_ID: &str = "session-attachment-read";
pub const SERVICE_VERSION: &str = "1";
pub fn declaration() -> ServiceDeclaration {
    ServiceDeclaration::new(
        ServiceId::builtin(SERVICE_ID),
        SERVICE_VERSION,
        "Read Session-owned originals under current input binding and authority",
    )
}

pub(crate) struct BoundAttachmentReader {
    pub read: Arc<dyn Fn(&str) -> Result<AttachmentContent, AttachmentReadError> + Send + Sync>,
}
impl AttachmentReadService for BoundAttachmentReader {
    fn read(&self, artifact_id: &str) -> Result<AttachmentContent, AttachmentReadError> {
        (self.read)(artifact_id)
    }
}

pub(crate) struct AttachmentReadConsumers<St: session_store::Store + Clone> {
    pub store: St,
    pub session_id: session_store::SessionId,
    pub router: Arc<workdir::WorkdirSessionRouter>,
    pub tracker: tools::Tracker,
    pub bash_output: Option<tools::bash_output::BashOutputView>,
    pub image: bool,
    pub workdir_read: bool,
    pub wip: bool,
}
impl<St: session_store::Store + Clone + Send + Sync + 'static> FeatureModule
    for AttachmentReadConsumers<St>
{
    fn descriptor(&self) -> FeatureDescriptor {
        let mut descriptor = FeatureDescriptor::builtin("input-file-read", "Input file reading")
            .with_service_requirement(
                ServiceRequirement::required(
                    ServiceId::builtin(SERVICE_ID),
                    "Direct file readers use the Session original service",
                )
                .with_version(ServiceVersionReq::exact(SERVICE_VERSION)),
            );
        for name in ["Read", "ReadInputArtifact", "SearchInputArtifact"] {
            descriptor =
                descriptor.with_tool(ToolDeclaration::new(name, "Bounded input file reading"));
        }
        if self.wip {
            descriptor = descriptor.with_wip_mount("input-attachments");
        }
        if self.image {
            descriptor =
                descriptor.with_tool(ToolDeclaration::new("ViewImage", "Present image bytes"));
        }
        descriptor
    }
    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        let service: AttachmentReader = context
            .services()
            .require::<dyn AttachmentReadService>(&ServiceId::builtin(SERVICE_ID))?;
        if self.wip {
            context.wip().register("input-attachments", |registry| {
                wip::mount(registry, service.clone())
            })?;
        }
        context.tools().register(ToolContribution::new(
            "Read",
            tools::routed_read_tool_with_attachments(
                if self.workdir_read {
                    self.router.clone()
                } else {
                    Arc::new(workdir::WorkdirSessionRouter::new())
                },
                self.tracker.clone(),
                self.bash_output.clone(),
                service.clone(),
            ),
        ))?;
        context.tools().register(ToolContribution::new(
            "ReadInputArtifact",
            crate::paste_artifact_tool::read_input_artifact_tool_with_attachments(
                self.store.clone(),
                self.session_id,
                service.clone(),
            ),
        ))?;
        context.tools().register(ToolContribution::new(
            "SearchInputArtifact",
            crate::paste_artifact_tool::search_input_artifact_tool_with_attachments(
                self.store.clone(),
                self.session_id,
                service.clone(),
            ),
        ))?;
        if self.image {
            context.tools().register(ToolContribution::new(
                "ViewImage",
                tools::view_image::routed_view_image_tool_with_attachments(
                    self.router.clone(),
                    service,
                ),
            ))?;
        }
        Ok(())
    }
}

/// Same typed-input checkpoint semantics as Session replay, without cloning model
/// history or durable image bodies just to resolve an original reference.
pub(crate) fn referenced_file<'a>(
    entries: &'a [session_store::LogEntry],
    id: &str,
) -> Option<&'a protocol::UploadedFileRef> {
    fn find<'a>(
        mut segments: impl Iterator<Item = &'a protocol::Segment>,
        id: &str,
    ) -> Option<&'a protocol::UploadedFileRef> {
        segments.find_map(|s| match s {
            protocol::Segment::UploadedFile { file } if file.artifact_id == id => Some(file),
            _ => None,
        })
    }
    for entry in entries.iter().rev() {
        match entry {
            session_store::LogEntry::AnnotatedUserInput { segments, .. } => {
                if let Some(file) = find(segments.iter(), id) {
                    return Some(file);
                }
            }
            session_store::LogEntry::InputSegmentsCheckpoint { user_segments, .. } => {
                return find(user_segments.iter().flatten(), id);
            }
            _ => {}
        }
    }
    None
}
