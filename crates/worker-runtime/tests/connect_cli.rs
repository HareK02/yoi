#![cfg(all(feature = "ws-server", feature = "fs-store"))]

#[path = "support/connect_server.rs"]
mod connect_server;

use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::atomic::Ordering;
use std::time::Duration;

use connect_server::Server;
use server_api::{
    RuntimeConnectionTestStatus, RuntimeEnrollment, RuntimeEnrollmentFollowUp,
    RuntimeEnrollmentState,
};
use tokio::{io::AsyncWriteExt as _, process::Command};

async fn connect(server: &Server, storage: &Path, status: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_yoi-runtime"));
    command
        .env_clear()
        .current_dir(storage)
        .args(["connect", if status { "status" } else { "request" }])
        .args(["--workspace-id", "workspace-1", "--fs-runtime-dir"])
        .arg(storage)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if status {
        command.stdin(Stdio::null());
    } else {
        command.stdin(Stdio::piped()).args([
            "--server-url",
            &server.url,
            "--endpoint",
            "https://runtime.example.test:38800",
        ]);
    }
    let mut child = command.spawn().unwrap();
    if let Some(mut input) = child.stdin.take() {
        input.write_all(b"y\n").await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("isolated connect command timed out")
        .unwrap()
}

fn successful_output(output: Output) -> String {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    String::from_utf8(output.stdout).unwrap()
}

fn snapshot(storage: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(storage)
        .unwrap()
        .map(|e| e.unwrap())
        .filter_map(|e| {
            let name = e.file_name().into_string().unwrap();
            (name == "auth.toml" || name.starts_with("enrollment-"))
                .then(|| (name, std::fs::read(e.path()).unwrap()))
        })
        .collect()
}

async fn saved_enrollment_status(
    reply: impl Fn(RuntimeEnrollment) -> RuntimeEnrollment + Send + Sync + 'static,
) -> String {
    let server = Server::with_status_reply(reply).await;
    let temp = tempfile::tempdir().unwrap();
    assert!(
        successful_output(connect(&server, temp.path(), false).await)
            .contains("awaiting Workspace owner approval")
    );
    let before = snapshot(temp.path());
    assert_eq!(before.len(), 2);
    // Zero exit means the matching decision was processed, not necessarily connection success.
    let output = successful_output(connect(&server, temp.path(), true).await);
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].intent, requests[1].intent);
    assert!(before == snapshot(temp.path()));
    output
}

#[tokio::test]
async fn status_only_reports_a_compatible_ping_for_its_approved_binding() {
    // Only the observation changes; the saved application, decision and binding receipt agree.
    for (workspace, runtime, binding) in [
        (None, None, None),
        (Some("other-workspace"), None, None),
        (None, Some("other-runtime"), None),
        (None, None, Some("successor-binding")),
    ] {
        let matches = workspace.is_none() && runtime.is_none() && binding.is_none();
        let output = saved_enrollment_status(move |mut receipt| {
            receipt.state = RuntimeEnrollmentState::Approved;
            receipt.binding_id = Some("original-binding".into());
            receipt.binding_current = true;
            receipt.connection_test = Some(server_api::RuntimeConnectionTestResponse {
                workspace_id: workspace
                    .map(str::to_owned)
                    .unwrap_or_else(|| receipt.intent.workspace_id.clone()),
                runtime_id: runtime
                    .map(str::to_owned)
                    .unwrap_or_else(|| receipt.intent.public_bundle.identity_id.clone()),
                binding_id: binding.unwrap_or("original-binding").into(),
                checked_at: receipt.intent.requested_at.clone(),
                status: RuntimeConnectionTestStatus::Compatible,
                failure_kind: None,
                expected_protocol_version: 1,
                actual_protocol_version: Some(1),
                diagnostics: Vec::new(),
            });
            receipt
        })
        .await;
        assert!(output.contains("Request approved by Workspace owner."));
        assert_eq!(output.contains("compatible signed ping observed"), matches);
        assert_eq!(output.contains("Connection is NOT confirmed"), !matches);
        for foreign in [workspace, runtime, binding].into_iter().flatten() {
            assert!(!output.contains(foreign));
        }
    }
}

#[tokio::test]
async fn status_preserves_approval_when_follow_up_failed() {
    for (failure, message) in [
        (
            RuntimeEnrollmentFollowUp::BindingObservationUnavailable,
            "Current binding could not be confirmed.",
        ),
        (
            RuntimeEnrollmentFollowUp::LocalRegistrationFailed,
            "Local registration did not finish.",
        ),
        (
            RuntimeEnrollmentFollowUp::ConnectionObservationUnavailable,
            "Connection observation could not be completed.",
        ),
    ] {
        let output = saved_enrollment_status(move |mut receipt| {
            receipt.state = RuntimeEnrollmentState::Approved;
            receipt.binding_id = Some("original-binding".into());
            receipt.binding_current = true;
            receipt.follow_up = Some(failure);
            receipt
        })
        .await;
        assert!(output.contains("Request approved by Workspace owner."));
        assert!(output.contains(message));
        assert!(output.contains("Connection is NOT confirmed"));
        assert!(!output.contains("compatible signed ping observed"));
    }
}

#[tokio::test]
async fn interrupted_submission_exits_nonzero_and_status_observes_the_same_intent() {
    let server = Server::start().await;
    let temp = tempfile::tempdir().unwrap();
    server.lose_next_response.store(true, Ordering::SeqCst);
    let submit = connect(&server, temp.path(), false).await;
    assert_eq!(submit.status.code(), Some(1));
    assert!(
        String::from_utf8(submit.stderr)
            .unwrap()
            .contains("outcome unknown")
    );
    assert!(
        !String::from_utf8(submit.stdout)
            .unwrap()
            .contains("compatible signed ping observed")
    );
    let before = snapshot(temp.path());
    assert_eq!(before.len(), 2);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert!(
        successful_output(connect(&server, temp.path(), true).await)
            .contains("awaiting Workspace owner approval. NOT connected")
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].intent, requests[1].intent);
    assert!(before == snapshot(temp.path()));
}
