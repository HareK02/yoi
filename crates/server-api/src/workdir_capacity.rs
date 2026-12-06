//! On-demand provider observations, never Workdir usage or a write guarantee.
//!
//! Values describe the filesystem shared by the selected Workdir, not a Workspace
//! quota or reservation. Observations from Workdirs on the same filesystem must
//! not be summed. Quotas and concurrent writers may cause earlier write failure.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The Workspace route and opaque Workdir identity bind a root-directory observation.
/// No host path, mount identity, endpoint, credential or provider handle is disclosed.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectoryFilesystemCapacityResponse {
    pub workspace_id: String,
    pub working_directory_id: String,
    pub capacity: workdir::FilesystemCapacityResult,
}
