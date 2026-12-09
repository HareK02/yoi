//! Opt-in製品E2E。共有WorkerE2eEnvironmentの隔離したServer/Runtime/yoiを使い、
//! CLI共有からWorkerのAttach/Read、明示的revokeによる登録退役までの接続を検証する。
//! HTTPドライバはfixtureの新規Runtime鍵で署名し、モデル入力・保存済み認可の代替は使わない。
//! 通常の製品binaryとe2e featureが必要。command/cgroup/systemd/OOMは不要。
//! 待機・HTTP・子プロセス回収は有限。元データの非削除はharness cleanup前に確認する。

use std::fs;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use rusqlite::{Connection, OpenFlags, params};
use serde::Deserialize;
use serde_json::{Value, json};
use workdir::http::{
    WorkdirSessionOperation as Op, WorkdirSessionOperationResponse,
    WorkdirSessionOperationResult as OpResult,
};
use workdir::{ReadRequest, WorkdirPath};
use worker_runtime::auth::{RuntimeIdentityMaterial, RuntimeRequestSourceSigner};
use yoi_e2e::{HarnessError, Result, WorkerE2eEnvironment};

fn failure(message: &str) -> HarnessError {
    HarnessError::Protocol(message.into())
}

fn field(value: &Value, pointer: &str) -> Result<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| failure("product response omitted a required identifier"))
}

fn decode(response: reqwest::blocking::Response) -> Result<Value> {
    if !response.status().is_success() {
        return Err(failure(&format!(
            "Worker product HTTP status {}",
            response.status()
        )));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(response, 65537), &mut bytes)?;
    if bytes.len() > 65536 {
        return Err(failure("product response exceeds budget"));
    }
    serde_json::from_slice(&bytes).map_err(HarnessError::from)
}

struct ExternalPeer<'a> {
    environment: &'a WorkerE2eEnvironment,
    signer: RuntimeRequestSourceSigner,
    worker: String,
    client: Client,
    audience: String,
}

impl ExternalPeer<'_> {
    fn request(&self, method: &str, suffix: &str, body: Option<&Value>) -> Result<Value> {
        let (base, workspace) = self.environment.backend_target()?;
        let path = format!("/api/w/{workspace}/workers/self/{suffix}");
        let bytes = body
            .map(serde_json::to_vec)
            .transpose()?
            .unwrap_or_default();
        let proof = self
            .signer
            .issue(
                &self.audience,
                workspace,
                Some(&self.worker),
                worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
                method,
                &path,
                &bytes,
                chrono::Utc::now().timestamp(),
                30,
            )
            .map_err(|_| failure("sign fixture Worker request"))?;
        decode(
            self.client
                .request(
                    reqwest::Method::from_bytes(method.as_bytes())
                        .map_err(|_| failure("method"))?,
                    format!("{base}{path}"),
                )
                .header(
                    worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
                    proof,
                )
                .header("content-type", "application/json")
                .body(bytes)
                .send()
                .map_err(|_| failure("Backend transport failed, do not resend"))?,
        )
    }
}

#[test]
#[ignore = "requires normal product Server/Runtime/yoi binaries; opt-in real CLI lifecycle"]
fn external_cli_share_attach_read_revoke_retires_registration_without_deleting_source() -> Result<()>
{
    let mut environment = WorkerE2eEnvironment::new()?;
    environment.start()?;
    environment.install_backend_token(&environment.xdg_config_home)?;
    let (base, workspace) = environment.backend_target()?;
    let external_root = environment.root.join("external");
    fs::create_dir(&external_root)?;
    let source = external_root.join("source.txt");
    let marker = b"external lifecycle source must survive\n";
    fs::write(&source, marker)?;
    let workspace_name = format!("Worker E2E {}", environment.runtime_id);
    let mut share = environment.start_product_cli(
        "external-lifecycle-share",
        &[
            "--backend",
            base,
            "workdir",
            "share",
            external_root
                .to_str()
                .ok_or_else(|| failure("external root encoding"))?,
            "--workspace-name",
            &workspace_name,
            "--permission",
            "read",
            "--ttl",
            "120s",
            "--display-name",
            "lifecycle-external",
            "--non-interactive",
        ],
    )?;
    let registry_path = format!("/api/w/{workspace}/working-directories");
    let deadline = Instant::now() + Duration::from_secs(15);
    let (workdir_id, grant_id) = loop {
        share.assert_running()?;
        let registry = environment.request_backend_json("GET", &registry_path, None)?;
        if let Some(item) = registry["items"].as_array().and_then(|items| {
            items
                .iter()
                .find(|item| item["display_name"] == "lifecycle-external")
        }) {
            let grant_id = field(item, "/source/grant_id")?;
            let grant = environment.request_backend_json(
                "GET",
                &format!("/api/w/{workspace}/external-workdir-grants/{grant_id}"),
                None,
            )?;
            if grant["status"] == "online" {
                let id = field(&grant, "/working_directory_id")?;
                assert_eq!(grant["permissions"]["read"], true);
                assert_eq!(grant["permissions"]["write"], false);
                assert_eq!(grant["permissions"]["command"], false);
                break (id, grant_id);
            }
        }
        if Instant::now() >= deadline {
            return Err(failure("external CLI registration deadline"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let worker = environment.request_backend_json(
        "POST",
        &format!(
            "/api/w/{workspace}/runtimes/{}/workers",
            environment.runtime_id
        ),
        Some(&json!({
            "control_operation_id": uuid::Uuid::now_v7().to_string(),
            "intent": {"kind": "workspace_coding"},
            "requested_worker_name": "External lifecycle driver",
            "acceptance": {"kind": "run_accepted", "expected_segments": 0},
            "initial_submit": [],
            "profile": {"kind": "builtin", "value": "builtin:coder"}
        })),
    )?;
    let worker_id = field(&worker, "/worker/worker_id")?;
    #[derive(Deserialize)]
    struct Auth {
        identity: RuntimeIdentityMaterial,
    }
    let auth: Auth = toml::from_str(&fs::read_to_string(
        environment.runtime_data_dir.join("runtime/auth.toml"),
    )?)
    .map_err(|_| failure("decode owned Runtime identity"))?;
    let bundle: server_api::WorkspacePublicIdentityBundle = serde_json::from_slice(&fs::read(
        environment.root.join("workspace-public-identity.json"),
    )?)?;
    let peer = ExternalPeer {
        environment: &environment,
        signer: RuntimeRequestSourceSigner::from_identity(&auth.identity),
        worker: worker_id.clone(),
        audience: bundle.backend_url,
        client: Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| failure("build Backend driver"))?,
    };
    let attached = peer.request(
        "POST",
        "workdir-attachments",
        Some(&json!({"alias": "external", "working_directory_id": workdir_id})),
    )?;
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["working_directory_id"], workdir_id);
    let connection_id = field(&attached, "/connection_id")?;
    let operation = Op::Read(ReadRequest {
        path: WorkdirPath::new("source.txt").map_err(|_| failure("source path"))?,
        offset: 0,
        limit: 10,
        max_bytes: 1024,
    });
    let response = peer.request(
        "POST",
        "workdir-session/operations",
        Some(&json!({
            "target_workdir": "external", "expected_connection_id": connection_id,
            "operation": operation
        })),
    )?;
    let read: WorkdirSessionOperationResponse = serde_json::from_value(response)?;
    assert!(read.audit_failures.is_empty());
    let OpResult::Read(read) = read.result else {
        return Err(failure("wrong read result"));
    };
    assert_eq!(read.bytes, marker);
    environment.assert_connected()?;
    share.assert_running()?;

    // 明示的revokeはAttach中に行い、事前Detachでcleanup経路を迂回しない。
    let grant_path = format!("/api/w/{workspace}/external-workdir-grants/{grant_id}");
    let mut retired = environment.request_backend_json("DELETE", &grant_path, None)?;
    assert_eq!(retired["status"], "revoked");
    let deadline = Instant::now() + Duration::from_secs(20);
    while retired["cleanup_state"] != "completed" {
        if Instant::now() >= deadline {
            return Err(failure("external grant cleanup deadline"));
        }
        std::thread::sleep(Duration::from_millis(20));
        retired = environment.request_backend_json("GET", &grant_path, None)?;
    }
    assert_eq!(retired["status"], "revoked");
    assert_eq!(retired["working_directory_id"], workdir_id);
    share.shutdown()?;
    let attachments = peer.request("GET", "workdir-attachments", None)?;
    assert!(
        attachments["items"]
            .as_array()
            .ok_or_else(|| failure("attachment items"))?
            .iter()
            .all(|item| item["working_directory_id"] != workdir_id)
    );

    // DBは観測専用。製品APIだけでは隠蔽と物理的退役を区別できない。
    let db = Connection::open_with_flags(
        environment.server_data_dir.join("server.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|_| failure("open read-only fixture DB"))?;
    db.busy_timeout(Duration::from_secs(2))
        .map_err(|_| failure("fixture DB timeout"))?;
    for (sql, id) in [
        "SELECT count(*) FROM external_workdir_grants WHERE workspace_id=?1 AND grant_id=?2",
        "SELECT count(*) FROM workdir_registry WHERE workspace_id=?1 AND workdir_id=?2",
    ]
    .into_iter()
    .zip([grant_id.as_str(), workdir_id.as_str()])
    {
        let count: i64 = db
            .query_row(sql, params![workspace, id], |row| row.get(0))
            .map_err(|_| failure("read live registration count"))?;
        assert_eq!(
            count, 0,
            "completed cleanup must physically retire live registration"
        );
    }
    let (creator, document, response, history, retired_at): (String, String, String, String, String) = db.query_row(
        "SELECT created_by,cleanup_document,response_json,connection_history_json,retired_at
         FROM external_workdir_cleanup_receipts WHERE workspace_id=?1 AND grant_id=?2 AND workdir_id=?3",
        params![workspace, grant_id, workdir_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).map_err(|_| failure("read persisted cleanup receipt"))?;
    assert!(!creator.is_empty());
    let document: Value = serde_json::from_str(&document)?;
    assert_eq!(document["format"], "external_workdir_cleanup_v1");
    assert_eq!(document["release_confirmed"], true);
    assert_eq!(document["settled"], true);
    assert_eq!(document["request"]["workspace_id"], workspace);
    assert_eq!(document["request"]["grant_id"], grant_id);
    assert_eq!(document["request"]["working_directory_id"], workdir_id);
    assert!(serde_json::from_str::<Value>(&history)?.is_array());
    assert!(!retired_at.is_empty());
    let archived: Value = serde_json::from_str(&response)?;
    let mut stable_snapshot = archived.clone();
    stable_snapshot
        .as_object_mut()
        .ok_or_else(|| failure("receipt response object"))?
        .remove("connection_observations");
    let mut retained = archived["connection_observations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    // GET/revokeは元の利用者で再読する。終了後の接続診断の追記だけを許容する。
    for observed in [
        retired,
        environment.request_backend_json("GET", &grant_path, None)?,
        environment.request_backend_json("DELETE", &grant_path, None)?,
    ] {
        let mut stable = observed.clone();
        stable
            .as_object_mut()
            .ok_or_else(|| failure("terminal response object"))?
            .remove("connection_observations");
        assert_eq!(
            stable, stable_snapshot,
            "terminal receipt fields must remain stable"
        );
        let observations = observed["connection_observations"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for observation in &retained {
            assert!(
                observations.contains(observation),
                "supplemental connection history must retain prior observations"
            );
        }
        retained = observations;
    }
    let unchanged: String = db.query_row(
        "SELECT response_json FROM external_workdir_cleanup_receipts WHERE workspace_id=?1 AND grant_id=?2",
        params![workspace, grant_id], |row| row.get(0),
    ).map_err(|_| failure("reread immutable receipt snapshot"))?;
    assert_eq!(
        unchanged, response,
        "late diagnostics must not rewrite response_json"
    );
    let registry = environment.request_backend_json("GET", &registry_path, None)?;
    assert!(
        registry["items"]
            .as_array()
            .ok_or_else(|| failure("registry items"))?
            .iter()
            .all(|item| item["source"]["grant_id"] != grant_id)
    );
    environment.stop_worker(&worker_id)?;
    assert!(
        external_root.is_dir(),
        "revoke must not delete the shared directory"
    );
    assert_eq!(
        fs::read(&source)?,
        marker,
        "revoke must preserve source data before harness cleanup"
    );
    drop(db);
    drop(peer);
    let report = environment.cleanup()?;
    assert!(report.cleanup_success);
    assert!(!report.fixture_root_exists_after);
    Ok(())
}
