//! 実CLIのtrust確認・署名intent → 実Serverのowner判断 → 実Runtimeの署名pingを接続する。
//! WorkerE2eEnvironmentの隔離・監督・restartと既存の応答喪失relayを共有する。
//! 代替する境界はowner decisionの応答配送だけ。モデル・偽ping・認証の迂回は使わない。
//! featureなしの製品binary三種をYOI_E2E_{BIN,SERVER_BIN,RUNTIME_BIN}で明示すること。
//! 実行: cargo test --locked -p yoi-e2e --features e2e --test runtime_enrollment -- --test-threads=1 --nocapture
//! CLI submission応答喪失・commit途中のkill・TLS初回鍵交換の独立認証はこのsuiteの証明範囲外。

use std::{fs, path::PathBuf, process::Output, time::Duration};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use yoi_e2e::{WorkerE2eEnvironment, worker_binary_provider_info};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn success(output: Output) -> String {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "CLI {:?}: {text}", output.status);
    text
}

fn request(env: &WorkerE2eEnvironment, answer: &[u8]) -> Result<String> {
    let binary = worker_binary_provider_info()?.binary("yoi-runtime")?;
    let (server, workspace) = env.backend_target()?;
    let endpoint = env.runtime_url.as_deref().ok_or("Runtime not started")?;
    Ok(success(env.run_cli_with_input(
        &binary,
        &[
            "connect",
            "request",
            "--server-url",
            server,
            "--workspace-id",
            workspace,
            "--endpoint",
            endpoint,
            "--display-name",
            "Enrollment E2E",
            "--fs-root",
            env.runtime_data_dir.to_str().ok_or("non-UTF8 root")?,
        ],
        answer,
    )?))
}

fn status(env: &WorkerE2eEnvironment) -> Result<String> {
    let binary = worker_binary_provider_info()?.binary("yoi-runtime")?;
    Ok(success(env.run_cli(
        &binary,
        &[
            "connect",
            "status",
            "--workspace-id",
            env.workspace_id.as_deref().ok_or("Workspace not created")?,
            "--fs-root",
            env.runtime_data_dir.to_str().ok_or("non-UTF8 root")?,
        ],
    )?))
}

fn receipt_path(env: &WorkerE2eEnvironment) -> Result<PathBuf> {
    let workspace = env.workspace_id.as_deref().ok_or("Workspace not created")?;
    let name: String = Sha256::digest(workspace.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(env
        .runtime_data_dir
        .join("runtime")
        .join(format!("enrollment-{name}.json")))
}

fn pending(env: &WorkerE2eEnvironment) -> Result<Value> {
    let workspace = env.workspace_id.as_deref().ok_or("Workspace not created")?;
    Ok(env.request_backend_json(
        "GET",
        &format!("/api/w/{workspace}/runtime-enrollments"),
        None,
    )?)
}

fn assert_not_registered(env: &WorkerE2eEnvironment) -> Result {
    let workspace = env.workspace_id.as_deref().ok_or("Workspace not created")?;
    let runtimes =
        env.request_backend_json("GET", &format!("/api/w/{workspace}/runtimes"), None)?;
    assert!(
        !runtimes["items"]
            .as_array()
            .ok_or("Runtime items missing")?
            .iter()
            .any(|runtime| runtime["runtime_id"] == env.runtime_id)
    );
    Ok(())
}

fn decision_path(env: &WorkerE2eEnvironment, enrollment: &Value) -> Result<String> {
    Ok(format!(
        "/api/w/{}/runtime-enrollments/{}/decision",
        env.workspace_id.as_deref().ok_or("Workspace not created")?,
        enrollment["enrollment_id"]
            .as_str()
            .ok_or("enrollment_id missing")?
    ))
}

fn assert_same_intent(enrollment: &Value, receipt: &Value) {
    assert_eq!(enrollment["intent"], receipt["intent"]);
    let intent =
        serde_json::from_value::<server_api::RuntimeEnrollmentIntent>(receipt["intent"].clone())
            .expect("production CLI receipt intent");
    assert_eq!(
        enrollment["enrollment_id"],
        server_api::runtime_enrollment_id(&intent)
    );
}

#[test]
fn owner_approval_loss_restart_and_revocation_keep_exact_intent_and_current_ping() -> Result {
    let mut env = WorkerE2eEnvironment::new()?;
    eprintln!("enrollment artifacts: {}", env.artifacts_dir.display());
    env.start_backend()?;
    env.start_runtime_for_enrollment()?;
    assert!(
        pending(&env)?["items"]
            .as_array()
            .ok_or("items missing")?
            .is_empty()
    );
    let output = request(&env, b"y\n")?;
    assert!(output.contains("awaiting Workspace owner approval. NOT connected"));
    let saved_bytes = fs::read(receipt_path(&env)?)?;
    let receipt: Value = serde_json::from_slice(&saved_bytes)?;
    let list = pending(&env)?;
    let items = list["items"].as_array().ok_or("items missing")?;
    assert_eq!(items.len(), 1);
    let enrollment = &items[0];
    assert_same_intent(enrollment, &receipt);
    assert_eq!(
        enrollment["intent"]["public_bundle"]["identity_id"],
        env.runtime_id
    );
    assert_eq!(
        enrollment["intent"]["endpoint"],
        env.runtime_url.as_deref().unwrap()
    );
    assert_eq!(enrollment["state"], "pending");
    assert_eq!(enrollment["binding_current"], false);
    assert_not_registered(&env)?;
    let path = decision_path(&env, enrollment)?;

    // Host setup creates an authenticated account after Workspace creation;
    // hosting administration does not confer this Workspace's owner authority.
    let outsider = env.setup_hosting_admin("enrollment-outsider", true)?;
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()?;
    let denied = client
        .post(format!("{}{}", env.server_url.as_deref().unwrap(), path))
        .bearer_auth(
            outsider["access_token"]
                .as_str()
                .ok_or("outsider token missing")?,
        )
        .json(&json!({"decision":"approve"}))
        .send()?;
    assert_eq!(denied.status().as_u16(), 403);
    assert_eq!(pending(&env)?["items"], list["items"]);

    // owner decisionはcommitされたが呼出元への応答は0byte。保存receiptと観測を区別する。
    let approved = env.lose_backend_response(&path, &json!({"decision":"approve"}))?;
    assert_same_intent(&approved, &receipt);
    assert_eq!(approved["state"], "approved");
    assert_eq!(approved["binding_current"], true);
    assert!(
        approved["connection_test"].is_null(),
        "approval is not a ping"
    );
    let binding = approved["binding_id"]
        .as_str()
        .ok_or("binding missing")?
        .to_owned();

    // CLIは起動済みRuntimeのtrust snapshotを変更しない。現在の署名要求は失敗する。
    let not_yet_trusted = status(&env)?;
    assert!(
        not_yet_trusted.contains("Connection test: FAILED"),
        "{not_yet_trusted}"
    );
    env.restart_runtime_for_enrollment()?;
    let connected = status(&env)?;
    assert!(
        connected.contains("compatible signed ping observed"),
        "{connected}"
    );
    env.assert_connected_and_empty()?;

    env.restart_backend()?;
    let replay = env.request_backend_json("POST", &path, Some(&json!({"decision":"approve"})))?;
    assert_same_intent(&replay, &receipt);
    assert_eq!(replay["binding_id"], binding);
    assert!(status(&env)?.contains("compatible signed ping observed"));
    assert!(request(&env, b"y\n")?.contains("Request approved by Workspace owner"));
    assert_eq!(fs::read(receipt_path(&env)?)?, saved_bytes);
    assert!(pending(&env)?["items"].as_array().unwrap().is_empty());

    env.request_backend_json(
        "DELETE",
        &format!(
            "/api/w/{}/runtimes/{}/trust-key",
            env.workspace_id.as_deref().unwrap(),
            env.runtime_id
        ),
        Some(&json!({"expected_binding_id":binding})),
    )?;
    env.restart_backend()?;
    let revoked = env.request_backend_json("POST", &path, Some(&json!({"decision":"approve"})))?;
    assert_same_intent(&revoked, &receipt);
    assert_eq!(
        revoked["state"], "approved",
        "historical approval is retained"
    );
    assert_eq!(
        revoked["binding_current"], false,
        "replay must not revive trust"
    );
    assert!(status(&env)?.contains("no longer current/active. NOT connected"));
    assert!(request(&env, b"y\n")?.contains("no longer current/active. NOT connected"));
    assert_eq!(fs::read(receipt_path(&env)?)?, saved_bytes);
    let report = env.cleanup()?;
    assert!(report.cleanup_success && report.root_cleanup_success);
    Ok(())
}

#[test]
fn declined_trust_and_owner_rejection_do_not_connect_or_replace_identity() -> Result {
    let mut env = WorkerE2eEnvironment::new()?;
    eprintln!(
        "enrollment rejection artifacts: {}",
        env.artifacts_dir.display()
    );
    env.start_backend()?;
    env.start_runtime_for_enrollment()?;
    let binary = worker_binary_provider_info()?.binary("yoi-runtime")?;
    let root = env.runtime_data_dir.to_str().ok_or("non-UTF8 root")?;
    let identity_before =
        success(env.run_cli(&binary, &["identity", "show", "--json", "--fs-root", root])?);
    assert!(request(&env, b"n\n")?.contains("Trust declined"));
    assert!(!receipt_path(&env)?.exists());
    assert!(pending(&env)?["items"].as_array().unwrap().is_empty());
    let trusts = success(env.run_cli(&binary, &["trust-workspace", "list", "--fs-root", root])?);
    assert!(!trusts.contains(env.workspace_id.as_deref().unwrap()));

    assert!(request(&env, b"y\n")?.contains("awaiting Workspace owner approval"));
    let saved = fs::read(receipt_path(&env)?)?;
    let receipt: Value = serde_json::from_slice(&saved)?;
    let list = pending(&env)?;
    let enrollment = &list["items"][0];
    assert_same_intent(enrollment, &receipt);
    assert_not_registered(&env)?;
    let path = decision_path(&env, enrollment)?;
    let rejected = env.request_backend_json("POST", &path, Some(&json!({"decision":"reject"})))?;
    assert_eq!(rejected["state"], "rejected");
    assert_eq!(rejected["binding_current"], false);
    assert!(rejected["binding_id"].is_null());
    env.restart_runtime_for_enrollment()?;
    env.restart_backend()?;
    assert!(status(&env)?.contains("Request rejected by Workspace owner. NOT connected"));
    assert!(request(&env, b"y\n")?.contains("Identical retries retain this rejection"));
    assert_not_registered(&env)?;
    assert_eq!(fs::read(receipt_path(&env)?)?, saved);
    let root = env.runtime_data_dir.to_str().ok_or("non-UTF8 root")?;
    assert_eq!(
        success(env.run_cli(&binary, &["identity", "show", "--json", "--fs-root", root])?),
        identity_before
    );

    success(env.run_cli(
        &binary,
        &[
            "trust-workspace",
            "revoke",
            "--workspace-id",
            env.workspace_id.as_deref().unwrap(),
            "--fs-root",
            root,
        ],
    )?);
    let refused = env.run_cli(
        &binary,
        &[
            "connect",
            "status",
            "--workspace-id",
            env.workspace_id.as_deref().unwrap(),
            "--fs-root",
            root,
        ],
    )?;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("no status request sent"));
    assert_eq!(fs::read(receipt_path(&env)?)?, saved);
    let report = env.cleanup()?;
    assert!(report.cleanup_success && report.root_cleanup_success);
    Ok(())
}
