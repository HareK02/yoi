//! Dependency composition is local to explicit import. Session-only readers and
//! ordinary Workdir operations do not depend on this consumer. Installation grants
//! no read/write authority: the bound service and routed write check both at use.

use super::attachment_read::{SERVICE_ID, SERVICE_VERSION};
use crate::feature::{
    FeatureDescriptor, FeatureInstallContext, FeatureInstallError, FeatureModule, ServiceId,
    ServiceRequirement, ServiceVersionReq, ToolContribution, ToolDeclaration,
};
use std::sync::Arc;

pub(crate) struct AttachmentImportFeature {
    pub router: Arc<workdir::WorkdirSessionRouter>,
}
impl FeatureModule for AttachmentImportFeature {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::builtin("workdir-attachment-import", "Explicit attachment import")
            .with_service_requirement(
                ServiceRequirement::required(
                    ServiceId::builtin(SERVICE_ID),
                    "Copy selected Session originals into authorized Workdir files",
                )
                .with_version(ServiceVersionReq::exact(SERVICE_VERSION)),
            )
            .with_tool(ToolDeclaration::new(
                "ImportAttachment",
                "Explicit binary-safe Session original copy",
            ))
    }
    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        let reader = context
            .services()
            .require::<dyn tools::attachment::AttachmentReadService>(&ServiceId::builtin(
                SERVICE_ID,
            ))?;
        context.tools().register(ToolContribution::new(
            "ImportAttachment",
            tools::import_attachment_tool(self.router.clone(), reader),
        ))
    }
}
