//! Internal Worker/Backend wire contract. A receipt identifies the Host-finalized
//! submission, before any Backend-only enrichment. It says nothing about result
//! application, Job completion or notification delivery.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultIdentity {
    pub workspace_id: String,
    pub job_id: String,
    pub attempt_id: String,
    pub input_digest: String,
    pub submission_digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitResult {
    pub expected: ResultIdentity,
    pub dispatch_id: String,
    pub result: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResultReceipt {
    Accepted {
        identity: ResultIdentity,
    },
    // An old rejection of identical content cannot clear a newer dispatch.
    Correctable {
        identity: ResultIdentity,
        dispatch_id: String,
        rebuild_surface: bool,
    },
}
