//! Call-local diagnostic identity, never authority, deduplication or an execution ledger.
//!
//! A registered Tool creates a fresh reference independently of model arguments.
//! Transports carry it with the request, under the existing identity/connection fences.
//! Task-local scoping prevents concurrent calls from borrowing another call's reference;
//! spawned work must propagate it explicitly. Only canonical UUIDs cross disclosure.

use std::future::Future;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperationRef(Uuid);

impl JsonSchema for OperationRef {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "WorkdirOperationRef".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 36,
            "maxLength": 36,
            "pattern": "^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
        })
    }
}

impl OperationRef {
    pub fn fresh() -> Self {
        Self(Uuid::now_v7())
    }
}

impl std::fmt::Display for OperationRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for OperationRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for OperationRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        let id = Uuid::parse_str(&value).map_err(serde::de::Error::custom)?;
        if id.get_version_num() != 7
            || id.get_variant() != uuid::Variant::RFC4122
            || value != id.to_string()
        {
            return Err(serde::de::Error::custom(
                "expected a canonical diagnostic UUIDv7",
            ));
        }
        Ok(Self(id))
    }
}

tokio::task_local! {
    static REFERENCE: OperationRef;
    static TOOL_REFERENCE: OperationRef;
}

pub fn correlation() -> Option<OperationRef> {
    TOOL_REFERENCE.try_with(|reference| *reference).ok()
}

pub async fn tool_scope<T>(reference: OperationRef, future: impl Future<Output = T>) -> T {
    TOOL_REFERENCE.scope(reference, future).await
}

pub(crate) async fn operation<T>(
    name: crate::failure::WorkdirFailureOperation,
    generation: u64,
    future: impl Future<Output = Result<T, crate::WorkdirError>>,
) -> Result<T, crate::WorkdirError> {
    // Coordinate/authority adapters can contain another routed handle. They
    // forward the current operation, rather than manufacture a second identity.
    if current().is_some() {
        return future.await;
    }
    let reference = OperationRef::fresh();
    scope(reference, async {
        let result = future.await.map_err(|error| {
            if error.operation_ref().is_none() {
                error.with_operation_ref(reference)
            } else {
                error
            }
        });
        if let Err(error) = &result {
            let diagnostic = crate::http::WorkdirTransportError::from_workdir_error(error);
            tracing::warn!(event = "workdir_operation_failed", operation = name.as_str(),
                operation_ref = %reference, correlation = ?correlation(), generation,
                classification = diagnostic.code.as_str(),
                reason = diagnostic.failure_reason.map(crate::WorkdirFailureReason::as_str),
                stage = diagnostic.failure_reason.map(|reason| reason.stage().as_str()),
                "Workdir operation failed; no dispatch outcome is inferred");
        } else {
            tracing::debug!(event = "workdir_operation_completed", operation = name.as_str(),
                operation_ref = %reference, correlation = ?correlation(), generation,
                "Workdir provider result received; Tool/Session persistence is separate");
        }
        result
    })
    .await
}

// Capture before spawning: task-locals are otherwise absent in the retained task.
// Missing values remain missing; this never creates operation identity or authority.
pub(crate) fn inherit<T>(future: impl Future<Output = T>) -> impl Future<Output = T> {
    let operation = current();
    let tool = correlation();
    async move {
        let operation = async move {
            match operation {
                Some(reference) => scope(reference, future).await,
                None => future.await,
            }
        };
        match tool {
            Some(reference) => tool_scope(reference, operation).await,
            None => operation.await,
        }
    }
}

pub fn current() -> Option<OperationRef> {
    REFERENCE.try_with(|reference| *reference).ok()
}

pub async fn scope<T>(reference: OperationRef, future: impl Future<Output = T>) -> T {
    REFERENCE.scope(reference, future).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_reference_codec_accepts_only_canonical_uuid_v7() {
        let reference = OperationRef::fresh();
        let wire = serde_json::to_string(&reference).unwrap();
        assert_eq!(
            serde_json::from_str::<OperationRef>(&wire).unwrap(),
            reference
        );
        for value in [
            "/private/token=secret",
            "0197a949-4b6b-4f2a-9d9a-1f87e3a4c5b6",
            "0197A949-4B6B-7F2A-9D9A-1F87E3A4C5B6",
            "0197a949-4b6b-7f2a-0d9a-1f87e3a4c5b6",
        ] {
            assert!(serde_json::from_value::<OperationRef>(serde_json::json!(value)).is_err());
        }
    }

    #[tokio::test]
    async fn concurrent_tools_and_sequential_suboperations_do_not_reuse_operation_identity() {
        async fn call() -> (OperationRef, OperationRef, OperationRef) {
            let root = OperationRef::fresh();
            tool_scope(root, async {
                let first = operation(crate::failure::WorkdirFailureOperation::Read, 7, async {
                    tokio::task::yield_now().await;
                    assert_eq!(correlation(), Some(root));
                    let outer = current().unwrap();
                    let nested =
                        operation(crate::failure::WorkdirFailureOperation::Read, 7, async {
                            Ok(current().unwrap())
                        })
                        .await?;
                    assert_eq!(nested, outer);
                    Ok(outer)
                })
                .await
                .unwrap();
                let error =
                    operation::<()>(crate::failure::WorkdirFailureOperation::Grep, 7, async {
                        Err(crate::WorkdirError::Unavailable(
                            "provider_busy is only prose".into(),
                        ))
                    })
                    .await
                    .unwrap_err();
                assert_eq!(
                    error.failure_reason(),
                    Some(crate::WorkdirFailureReason::ProviderUnavailable)
                );
                (root, first, error.operation_ref().unwrap())
            })
            .await
        }
        let (a, b) = tokio::join!(call(), call());
        let all = [a.0, a.1, a.2, b.0, b.1, b.2];
        for (index, reference) in all.iter().enumerate() {
            assert!(!all[..index].contains(reference));
        }
        assert!(current().is_none());
        assert!(correlation().is_none());
    }
}
