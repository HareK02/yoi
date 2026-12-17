//! Structured completion capability for Backend-owned Job Workers.
//!
//! The tool intentionally accepts only the result value. Workspace and Worker
//! identity come from the authenticated Workspace client, while Job, attempt,
//! and input digest are resolved from the Backend-owned binding.

use crate::feature::background::BackgroundTaskCancellation;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agen::tool::{Tool, ToolError, ToolExecutionContext, ToolMeta, ToolOutput};
use async_trait::async_trait;
use job::receipt::{ResultIdentity, ResultReceipt, SubmitResult};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use session_store::external_storage::FeatureExternalStorage;

use crate::feature::builtin::memory_surface_lifecycle::SubjektivSurfaceLifecycleFeature;
use crate::feature::{
    FeatureDescriptor, FeatureInstallContext, FeatureInstallError, FeatureModule, ToolContribution,
    ToolDeclaration, ToolDefinition,
};
use crate::worker::{WorkspaceClient, WorkspaceRequest, WorkspaceRequestMethod};

const TOOL_NAME: &str = "SubmitBackendJobResult";
const TOOL_DESCRIPTION: &str = "Submit the bounded structured result for this Backend-owned Job attempt. Workspace, Job, attempt, input digest, and source Worker identity are resolved and fenced by Backend authority; only a confirmed receipt establishes acceptance, not Job completion or notification delivery. Once sealed, calling with the identical result only checks saved acceptance and never resubmits. Change fields only after an explicit correctable rejection.";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SubmitResultInput {
    result: Value,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ConsolidationResult {
    subject_id: String,
    candidate_ids: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SubmitConsolidationResultInput {
    /// Closed candidate ids only. Host awaits and adds the actual surface outcome.
    result: ConsolidationResult,
}

pub const STORAGE_NAMESPACE: &str = "builtin.backend-job-result";

// A missing/corrupt registry on restore is not evidence that no dispatch occurred.
// Only fresh Worker allocation may publish the initial open state.
pub fn initialize_result_storage(storage: &FeatureExternalStorage) -> std::io::Result<()> {
    if storage.read_registry()?.is_none() {
        storage.publish_registry(&serde_json::to_vec(&Seal::Open)?)?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Seal {
    Open,
    Fixed {
        original_json: String,
        completed: Value,
        identity: ResultIdentity,
    },
}

#[derive(Clone)]
struct Submission {
    binding: crate::BackendJobExecutionBinding,
    storage: Option<FeatureExternalStorage>,
    reusable_surface: Arc<tokio::sync::Mutex<Option<Value>>>,
}

fn unknown() -> ToolError {
    ToolError::ExecutionFailed("Backend Job result acceptance unconfirmed; keep the exact result. An identical call only checks the saved receipt; do not change or resubmit.".into())
}

// A failed registry read or publish does not prove which seal is durable.
// In particular an error may precede or follow the atomic rename.
fn seal_unavailable() -> ToolError {
    ToolError::ExecutionFailed("Backend Job result seal unavailable; preserve the exact result and stop. Do not call again until the Host reconciles storage.".into())
}

fn encoded_result(value: &Value) -> Result<(String, String), ToolError> {
    job::result_digest(value, job::ABSOLUTE_MAX_RESULT_BYTES).map_err(|_| {
        ToolError::InvalidArgument("Backend Job result exceeds the submission limit".into())
    })
}

// Check the actual envelopes, including nesting limits. Without float_roundtrip
// a finite decimal can change its last digit on decode. Never publish a seal
// or send a result whose encoded identity cannot survive its next read.
fn stable_json<T: Serialize + serde::de::DeserializeOwned>(value: &T) -> Result<String, ToolError> {
    let unstable = || {
        ToolError::InvalidArgument(
            "Backend Job result cannot round-trip exactly; not sealed or submitted".into(),
        )
    };
    let json = serde_json::to_string(value).map_err(|_| unstable())?;
    let decoded: T = serde_json::from_str(&json).map_err(|_| unstable())?;
    if serde_json::to_string(&decoded).map_err(|_| unstable())? != json {
        return Err(unstable());
    }
    Ok(json)
}

impl Submission {
    fn read(&self) -> Result<Seal, ToolError> {
        let bytes = self
            .storage
            .as_ref()
            .ok_or_else(seal_unavailable)?
            .read_registry()
            .map_err(|_| seal_unavailable())?
            .ok_or_else(seal_unavailable)?;
        serde_json::from_slice(&bytes).map_err(|_| seal_unavailable())
    }

    fn publish(&self, seal: &Seal) -> Result<(), ToolError> {
        let json = stable_json(seal)?;
        self.storage
            .as_ref()
            .ok_or_else(seal_unavailable)?
            .publish_registry(json.as_bytes())
            .map_err(|_| seal_unavailable())
    }

    fn identity(&self, workspace_id: &str, result: &Value) -> Result<ResultIdentity, ToolError> {
        let binding = &self.binding;
        Ok(ResultIdentity {
            workspace_id: workspace_id.into(),
            job_id: binding.job_id.clone(),
            attempt_id: binding.attempt_id.clone(),
            input_digest: binding.input_digest.clone().ok_or_else(seal_unavailable)?,
            submission_digest: encoded_result(result)?.0,
        })
    }
}

fn receipt(response: &crate::worker::WorkspaceResponse) -> Result<ResultReceipt, ToolError> {
    if response.body.len() > 4096
        || !response
            .content_type
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("application/json"))
    {
        return Err(unknown());
    }
    // Decode directly first: converting through Value would discard duplicate
    // keys. Serde also accepts positional structs, so require the named JSON
    // shape emitted by the Backend (independent of whitespace and key order).
    let receipt: ResultReceipt = serde_json::from_str(&response.body).map_err(|_| unknown())?;
    let received: Value = serde_json::from_str(&response.body).map_err(|_| unknown())?;
    if serde_json::to_value(&receipt).map_err(|_| unknown())? != received {
        return Err(unknown());
    }
    Ok(receipt)
}

#[derive(Clone)]
struct ResultFinalizer {
    finalizer: Arc<dyn crate::job::JobResultFinalizer>,
    manifest: manifest::WorkerManifest,
    client: Box<dyn agen::llm_client::LlmClient>,
}

#[derive(Clone)]
struct SubmitResultTool {
    client: Arc<dyn WorkspaceClient>,
    surface: Option<SubjektivSurfaceLifecycleFeature>,
    finalizer: Option<ResultFinalizer>,
    submission: Submission,
    active: Arc<Mutex<HashMap<String, BackgroundTaskCancellation>>>,
}

struct ActiveResultGuard {
    id: String,
    active: Arc<Mutex<HashMap<String, BackgroundTaskCancellation>>>,
    cancellation: BackgroundTaskCancellation,
}
impl Drop for ActiveResultGuard {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.active
            .lock()
            .expect("Job result cancellation state poisoned")
            .remove(&self.id);
    }
}

fn cancelled_output() -> ToolError {
    ToolError::Cancelled(ToolOutput {
        summary: "Job result submission cancelled; saved domain operations are preserved".into(),
        content: None,
        attachments: Vec::new(),
    })
}

#[async_trait]
impl Tool for SubmitResultTool {
    async fn execute(
        &self,
        input_json: &str,
        context: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let input: SubmitResultInput = serde_json::from_str(input_json)
            .map_err(|_| ToolError::InvalidArgument("invalid Backend Job result".into()))?;
        let id = context.execution_id();
        let cancellation = self
            .active
            .lock()
            .expect("Job result cancellation state poisoned")
            .entry(id.clone())
            .or_default()
            .clone();
        let _active = ActiveResultGuard {
            id,
            active: self.active.clone(),
            cancellation: cancellation.clone(),
        };
        // All tool instances for this Worker share one writer, including across
        // finalization. The durable registry, not a cached response, controls dispatch.
        let mut reusable_surface = tokio::select! {
            guard = self.submission.reusable_surface.lock() => guard,
            _ = cancellation.cancelled() => return Err(cancelled_output()),
        };
        let workspace_id = self.client.workspace_id().ok_or_else(seal_unavailable)?;
        let path = format!("/api/w/{workspace_id}/workers/self/backend-job-result");
        let (request, expected, dispatch) = match self.submission.read()? {
            Seal::Fixed {
                original_json,
                completed,
                identity,
            } => {
                // Value equality collapses signed zero. Compare exactly the
                // encoding hashed by the Backend, without rerunning Host work.
                if original_json != encoded_result(&input.result)?.1 {
                    return Err(unknown());
                }
                if identity != self.submission.identity(workspace_id, &completed)?
                    || (self.surface.is_none()
                        && self.finalizer.is_none()
                        && identity != self.submission.identity(workspace_id, &input.result)?)
                {
                    return Err(seal_unavailable());
                }
                (WorkspaceRequest::get(path), identity, None)
            }
            Seal::Open => {
                let original_json = encoded_result(&input.result)?.1;
                let mut result = input.result;
                if let Some(surface) = &self.surface {
                    let checked =
                        serde_json::from_str::<SubmitConsolidationResultInput>(input_json)
                            .map_err(|_| {
                                ToolError::InvalidArgument(
                                    "invalid consolidation result (surface is Host-generated)"
                                        .into(),
                                )
                            })?
                            .result;
                    if checked.subject_id.trim().is_empty()
                        || checked.candidate_ids.iter().any(|id| id.trim().is_empty())
                    {
                        return Err(ToolError::InvalidArgument(
                            "subject_id and candidate ids must not be empty".into(),
                        ));
                    }
                    let object = result
                        .as_object_mut()
                        .expect("typed consolidation result is an object");
                    let outcome = surface
                        .complete_for_job(cancellation.clone(), reusable_surface.as_ref())
                        .await
                        .map_err(|error| {
                            if cancellation.is_cancelled() {
                                cancelled_output()
                            } else {
                                ToolError::ExecutionFailed(error.to_string())
                            }
                        })?;
                    *reusable_surface = Some(outcome.clone());
                    object.insert("surface".into(), outcome);
                }
                if let Some(finalizer) = &self.finalizer {
                    result = finalizer
                        .finalizer
                        .finalize(
                            result,
                            finalizer.manifest.clone(),
                            finalizer.client.clone_boxed(),
                            cancellation.clone(),
                        )
                        .await?;
                }
                let expected = self.submission.identity(workspace_id, &result)?;
                let dispatch_id = uuid::Uuid::now_v7().to_string();
                let body = stable_json(&SubmitResult {
                    expected: expected.clone(),
                    dispatch_id: dispatch_id.clone(),
                    result: result.clone(),
                })?;
                if cancellation.is_cancelled() {
                    return Err(cancelled_output());
                }
                self.submission.publish(&Seal::Fixed {
                    original_json,
                    completed: result,
                    identity: expected.clone(),
                })?;
                (
                    WorkspaceRequest::json(WorkspaceRequestMethod::Post, path, body),
                    expected,
                    Some(dispatch_id),
                )
            }
        };
        if cancellation.is_cancelled() {
            return Err(cancelled_output());
        }
        let response = self.client.execute(request).map_err(|_| unknown())?;
        match (response.status, receipt(&response)?) {
            (200, ResultReceipt::Accepted {identity}) if identity == expected => Ok(ToolOutput {
                summary: "Backend Job result accepted; Job completion and notification delivery are separate".into(),
                content: None, attachments: Vec::new(),
            }),
            (422, ResultReceipt::Correctable {identity, dispatch_id, rebuild_surface}) if identity == expected && dispatch.as_ref() == Some(&dispatch_id) => {
                self.submission.publish(&Seal::Open)?;
                if rebuild_surface || reusable_surface.as_ref().is_some_and(|surface| surface["availability"] != "ready") {
                    *reusable_surface = None;
                }
                Err(ToolError::ExecutionFailed("Backend Job result rejected before acceptance; correct the result fields or rebuild the surface".into()))
            }
            _ => Err(unknown()),
        }
    }

    async fn cancel_execution(&self, context: &ToolExecutionContext) -> Result<(), ToolError> {
        self.active
            .lock()
            .expect("Job result cancellation state poisoned")
            .entry(context.execution_id())
            .or_default()
            .cancel();
        Ok(())
    }
}

fn definition(
    submission: Submission,
    client: Arc<dyn WorkspaceClient>,
    surface: Option<SubjektivSurfaceLifecycleFeature>,
    finalizer: Option<ResultFinalizer>,
) -> ToolDefinition {
    let active = Arc::new(Mutex::new(HashMap::new()));
    let schema = if surface.is_some() {
        serde_json::to_value(schemars::schema_for!(SubmitConsolidationResultInput))
    } else {
        serde_json::to_value(schemars::schema_for!(SubmitResultInput))
    }
    .expect("Backend Job result schema must serialize");
    Arc::new(move || {
        (
            ToolMeta::new(TOOL_NAME)
                .description(TOOL_DESCRIPTION)
                .input_schema(schema.clone()),
            Arc::new(SubmitResultTool {
                client: client.clone(),
                surface: surface.clone(),
                finalizer: finalizer.clone(),
                submission: submission.clone(),
                active: active.clone(),
            }) as Arc<dyn Tool>,
        )
    })
}

#[derive(Clone)]
pub struct BackendJobResultFeature {
    submission: Submission,
    client: Arc<dyn WorkspaceClient>,
    surface: Option<SubjektivSurfaceLifecycleFeature>,
    finalizer: Option<ResultFinalizer>,
}

impl BackendJobResultFeature {
    pub(crate) fn new(
        client: Arc<dyn WorkspaceClient>,
        binding: crate::BackendJobExecutionBinding,
        storage: Option<FeatureExternalStorage>,
    ) -> Self {
        Self {
            submission: Submission {
                binding,
                storage,
                reusable_surface: Default::default(),
            },
            client,
            surface: None,
            finalizer: None,
        }
    }
}

impl BackendJobResultFeature {
    pub(crate) fn with_finalizer(
        mut self,
        finalizer: Arc<dyn crate::job::JobResultFinalizer>,
        manifest: manifest::WorkerManifest,
        client: Box<dyn agen::llm_client::LlmClient>,
    ) -> std::io::Result<Self> {
        finalizer
            .validate_profile(&manifest)
            .map_err(std::io::Error::other)?;
        self.finalizer = Some(ResultFinalizer {
            finalizer,
            manifest,
            client,
        });
        Ok(self)
    }
    pub(crate) fn with_surface(mut self, surface: SubjektivSurfaceLifecycleFeature) -> Self {
        self.surface = Some(surface);
        self
    }
}

impl FeatureModule for BackendJobResultFeature {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::builtin("backend-job-result", "Backend Job result")
            .with_description("Single-purpose structured result capability for Backend-owned Jobs.")
            .with_tool(ToolDeclaration::new(TOOL_NAME, TOOL_DESCRIPTION))
    }

    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        context.tools().register(ToolContribution::new(
            TOOL_NAME,
            definition(
                self.submission.clone(),
                self.client.clone(),
                self.surface.clone(),
                self.finalizer.clone(),
            ),
        ))
    }
}

#[cfg(test)]
pub(super) fn fixture(
    client: Arc<dyn WorkspaceClient>,
    root: &std::path::Path,
) -> BackendJobResultFeature {
    let storage = FeatureExternalStorage::open(root).unwrap();
    initialize_result_storage(&storage).unwrap();
    BackendJobResultFeature::new(
        client,
        crate::BackendJobExecutionBinding {
            job_id: "job".into(),
            attempt_id: "attempt".into(),
            input_digest: Some("input".into()),
            subjektiv_consolidation: false,
            subjektiv_journal: false,
        },
        Some(storage),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature::FeatureRegistryBuilder;
    use crate::hook::HookRegistryBuilder;
    use crate::worker::{WorkspaceClientError, WorkspaceResponse};
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct RecordingClient {
        requests: Mutex<Vec<WorkspaceRequest>>,
        fault: Mutex<Option<&'static str>>,
    }

    impl WorkspaceClient for RecordingClient {
        fn workspace_id(&self) -> Option<&str> {
            Some("workspace-test")
        }
        fn kind(&self) -> &str {
            "test"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request);
            let first: SubmitResult =
                serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
            let mut identity = first.expected;
            let fault = self.fault.lock().unwrap().take();
            let mut status = 200;
            let mut content_type = "application/json";
            match fault {
                Some("lost") => return Err(WorkspaceClientError::Request("private".into())),
                Some("attempt") => identity.attempt_id.push('x'),
                Some("job") => identity.job_id.push('x'),
                Some("workspace") => identity.workspace_id.push('x'),
                Some("input") => identity.input_digest.push('x'),
                Some("content") => identity.submission_digest.push('x'),
                Some("media") => content_type = "text/html",
                Some("html") => status = 409,
                Some("denied") => status = 403,
                Some("stale rejection" | "late rejection") => status = 422,
                _ => (),
            }
            let body = match fault {
                Some("array success" | "array rejection") => {
                    let positional = serde_json::json!([
                        identity.workspace_id,
                        identity.job_id,
                        identity.attempt_id,
                        identity.input_digest,
                        identity.submission_digest
                    ]);
                    if fault == Some("array rejection") {
                        status = 422;
                        serde_json::json!({"outcome":"correctable", "identity":positional,
                            "dispatch_id":first.dispatch_id, "rebuild_surface":false})
                        .to_string()
                    } else {
                        serde_json::json!({"outcome":"accepted", "identity":positional}).to_string()
                    }
                }
                Some("duplicate" | "extra") => {
                    let field = if fault == Some("duplicate") {
                        "job_id"
                    } else {
                        "other"
                    };
                    let object = serde_json::to_string(&identity).unwrap();
                    format!(
                        r#"{{"outcome":"accepted","identity":{{"{field}":"job",{}}}"#,
                        &object[1..]
                    )
                }
                Some("broken") => "{private".into(),
                Some("html" | "denied") => "<html>private</html>".into(),
                Some("stale rejection" | "late rejection") => {
                    serde_json::to_string(&ResultReceipt::Correctable {
                        identity,
                        dispatch_id: if fault == Some("late rejection") {
                            first.dispatch_id
                        } else {
                            "old".into()
                        },
                        rebuild_surface: false,
                    })
                    .unwrap()
                }
                _ => serde_json::to_string(&ResultReceipt::Accepted { identity }).unwrap(),
            };
            Ok(WorkspaceResponse {
                content_type: Some(content_type.into()),
                status,
                body,
            })
        }
    }

    fn tool_for(client: Arc<RecordingClient>, root: &std::path::Path) -> Arc<dyn Tool> {
        let feature = fixture(client.clone(), root);
        definition(feature.submission, client, None, None)().1
    }

    #[tokio::test]
    async fn decimal_must_round_trip_before_any_seal_or_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(RecordingClient::default());
        let input = r#"{"result":0.12345678901230018}"#;
        let result = serde_json::from_str::<SubmitResultInput>(input)
            .unwrap()
            .result;
        let (digest, encoded) = encoded_result(&result).unwrap();
        let decoded = serde_json::from_str(&encoded).unwrap();
        let tool = tool_for(client.clone(), dir.path());
        let first = tool.execute(input, ToolExecutionContext::direct()).await;
        drop(tool);
        let restored = tool_for(client.clone(), dir.path());
        if digest != encoded_result(&decoded).unwrap().0 {
            assert!(matches!(first, Err(ToolError::InvalidArgument(_))));
            assert!(client.requests.lock().unwrap().is_empty());
            restored
                .execute(r#"{"result":0.125}"#, ToolExecutionContext::direct())
                .await
                .unwrap();
            let calls = client.requests.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].method, WorkspaceRequestMethod::Post);
        } else {
            // A build that enables precise float parsing can keep the result.
            first.unwrap();
            restored
                .execute(input, ToolExecutionContext::direct())
                .await
                .unwrap();
            let calls = client.requests.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1].method, WorkspaceRequestMethod::Get);
        }
    }

    #[tokio::test]
    async fn reopened_seal_only_confirms_the_original_signed_zero_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(RecordingClient::default());
        *client.fault.lock().unwrap() = Some("lost");
        let original = r#"{"result":-0.0}"#;
        let tool = tool_for(client.clone(), dir.path());
        assert!(
            tool.execute(original, ToolExecutionContext::direct())
                .await
                .is_err()
        );
        drop(tool);
        let restored = tool_for(client.clone(), dir.path());
        assert!(
            restored
                .execute(r#"{"result":0.0}"#, ToolExecutionContext::direct())
                .await
                .is_err()
        );
        assert_eq!(client.requests.lock().unwrap().len(), 1);
        restored
            .execute(original, ToolExecutionContext::direct())
            .await
            .unwrap();
        let calls = client.requests.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].method, WorkspaceRequestMethod::Post);
        assert_eq!(calls[1].method, WorkspaceRequestMethod::Get);
    }

    #[tokio::test]
    async fn unavailable_registry_does_not_promise_a_read_only_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(RecordingClient::default());
        let feature = fixture(client.clone(), dir.path());
        feature
            .submission
            .storage
            .as_ref()
            .unwrap()
            .publish_registry(b"invalid")
            .unwrap();
        let err = definition(feature.submission, client.clone(), None, None)()
            .1
            .execute(r#"{"result":true}"#, ToolExecutionContext::direct())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Do not call again"));
        assert!(client.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn uncertain_receipt_survives_reopen_and_only_reads_under_current_authority() {
        let input = r#"{"result":{"valid":true}}"#;
        for fault in [
            "lost",
            "broken",
            "array success",
            "array rejection",
            "duplicate",
            "extra",
            "html",
            "media",
            "denied",
            "job",
            "workspace",
            "attempt",
            "input",
            "content",
            "stale rejection",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let client = Arc::new(RecordingClient::default());
            *client.fault.lock().unwrap() = Some(fault);
            let tool = tool_for(client.clone(), dir.path());
            let err = tool
                .execute(input, ToolExecutionContext::direct())
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("acceptance unconfirmed"),
                "{fault}"
            );
            assert!(!err.to_string().contains("private"));
            drop(tool);
            let restored = tool_for(client.clone(), dir.path());
            for next in ["late rejection", "denied", "content"] {
                *client.fault.lock().unwrap() = Some(next);
                assert!(
                    restored
                        .execute(input, ToolExecutionContext::direct())
                        .await
                        .is_err()
                );
                assert!(
                    restored
                        .execute(r#"{"result":false}"#, ToolExecutionContext::direct())
                        .await
                        .is_err()
                );
            }
            let output = restored
                .execute(input, ToolExecutionContext::direct())
                .await
                .unwrap();
            assert!(output.content.is_none());
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 5);
            assert_eq!(requests[0].method, WorkspaceRequestMethod::Post);
            assert!(
                requests[1..]
                    .iter()
                    .all(|r| r.method == WorkspaceRequestMethod::Get && r.body.is_none())
            );
        }
    }

    #[tokio::test]
    async fn feature_exposes_only_identity_free_structured_result_input() {
        let client = Arc::new(RecordingClient::default());
        let dir = tempfile::tempdir().unwrap();
        let mut pending = Vec::new();
        let mut hooks = HookRegistryBuilder::default();
        let report = FeatureRegistryBuilder::new()
            .with_module(fixture(client.clone(), dir.path()))
            .install_into_pending(&mut pending, &mut hooks);
        assert_eq!(report.installed_tool_names(), [TOOL_NAME]);
        let (meta, tool) = pending.remove(0)();
        assert_eq!(meta.input_schema["required"], serde_json::json!(["result"]));
        assert!(meta.input_schema["properties"].get("job_id").is_none());
        tool.execute(
            r#"{"result":{"valid":true}}"#,
            ToolExecutionContext::direct(),
        )
        .await
        .unwrap();
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, WorkspaceRequestMethod::Post);
        assert!(
            requests[0]
                .path
                .ends_with("/workers/self/backend-job-result")
        );
    }
    #[tokio::test]
    async fn cancellation_before_execution_never_submits_a_result() {
        let client = Arc::new(RecordingClient::default());
        let dir = tempfile::tempdir().unwrap();
        let tool = tool_for(client.clone(), dir.path());
        let context = ToolExecutionContext::new("result-call", "batch", 0);
        tool.cancel_execution(&context).await.unwrap();
        let outcome = tool.execute(r#"{"result":{"valid":true}}"#, context).await;
        assert!(matches!(outcome, Err(ToolError::Cancelled(_))));
        assert!(client.requests.lock().unwrap().is_empty());
    }
}
