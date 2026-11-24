//! Management continuity connects existing directional grants; it never issues execution authority.
//! The provider is bound by trusted Host composition to the owning Feature's current
//! authorization boundary. Possession of this request or an opaque owner key grants nothing.

use crate::worker::WorkspaceClientError;
use serde::{Deserialize, Serialize};
use workdir::workspace::RuntimeWorkerRef;

pub const WORKER_MANAGEMENT_CONTINUITY_SERVICE_ID: &str = "worker.management-continuity";
pub const WORKER_MANAGEMENT_CONTINUITY_SERVICE_VERSION: &str = "1";

/// One existing direct-spawn relation, bound to an exact create allocation and owner lease.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerManagementConnection {
    pub allocation_key: String,
    pub owner_key: String,
    pub owner_generation: u64,
    pub controller: RuntimeWorkerRef,
    pub spawn_grant_id: String,
}

/// A successful connection preserves the original grant identities and revocation state.
/// Each later use must still authorize the current caller, operation and target.
pub trait WorkerManagementContinuityService: Send + Sync {
    fn connect_spawned(
        &self,
        connection: &WorkerManagementConnection,
    ) -> Result<(), WorkspaceClientError>;
}
