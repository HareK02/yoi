//! The old Host saves the exact source context and actor as one replay identity.

use serde_json::{Value, json};

pub(crate) enum RelatedWorkerAddSource<'a> {
    User {
        account_id: &'a str,
        user_id: &'a str,
    },
    Worker {
        runtime_id: &'a str,
        worker_id: &'a str,
    },
}

impl RelatedWorkerAddSource<'_> {
    pub(crate) fn saved(self) -> serde_json::Result<(Value, String)> {
        match self {
            Self::User {
                account_id,
                user_id,
            } => Ok((
                json!({"kind":"user","account_id":account_id,"user_id":user_id}),
                format!(
                    "workspace-user:{}",
                    serde_json::to_string(&(account_id, user_id))?
                ),
            )),
            Self::Worker {
                runtime_id,
                worker_id,
            } => Ok((
                json!({"kind":"worker","runtime_id":runtime_id,"worker_id":worker_id}),
                format!("worker:{runtime_id}/{worker_id}"),
            )),
        }
    }
}
