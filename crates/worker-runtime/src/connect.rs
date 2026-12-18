//! First contact is TOFU over an authenticated transport, not authenticated key exchange.
//! The operator must compare the Workspace fingerprint through a trusted independent channel.
//! Local trust, Runtime key possession, owner acceptance and a signed ping are separate facts.
//! Receipts retain exact intent before sending so a lost response never needs a new identity.

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use server_api::{
    RuntimeConnectionTestStatus, RuntimeEnrollment, RuntimeEnrollmentFollowUp,
    RuntimeEnrollmentIntent, RuntimeEnrollmentState, RuntimePublicIdentityBundle,
    SignedRuntimeEnrollmentRequest, WorkspacePublicIdentityBundle, runtime_enrollment_id,
    runtime_enrollment_signing_bytes,
};
use sha2::{Digest, Sha256};
use url::Url;

use super::*;

const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Debug)]
struct ConnectOptions {
    status: bool,
    server: Option<String>,
    workspace: Option<String>,
    endpoint: Option<String>,
    display_name: Option<String>,
    config: ProcessConfig,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollmentReceipt {
    server_url: String,
    workspace_bundle: WorkspacePublicIdentityBundle,
    intent: RuntimeEnrollmentIntent,
}

// Serialize local administrative read/modify/write operations, not Runtime service execution.
// The Runtime reads an atomic auth snapshot at startup; this lock never stops a running host.
pub(super) fn lock_auth_commands(args: &[String]) -> Result<std::fs::File, ProcessError> {
    let mut config = ProcessConfig::default()?;
    let mut rest = VecDeque::from(args.to_vec());
    while let Some(arg) = rest.pop_front() {
        if arg == "--fs-root"
            || arg == "--fs-runtime-dir"
            || arg.starts_with("--fs-root=")
            || arg.starts_with("--fs-runtime-dir=")
        {
            let (flag, inline) = split_flag_value(arg)?;
            let path = PathBuf::from(take_value(&flag, inline, &mut rest)?);
            if flag == "--fs-root" {
                config.fs_root = Some(path);
            } else {
                config.fs_runtime_dir = Some(path);
            }
        }
    }
    let directory = config.resolved_fs_paths().runtime_dir;
    std::fs::create_dir_all(&directory)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join("auth-command.lock"))?;
    if !fs4::fs_std::FileExt::try_lock_exclusive(&file)
        .map_err(|_| ProcessError::auth("Runtime auth command lock is unavailable"))?
    {
        return Err(ProcessError::auth(
            "another Runtime auth command is active; retry after it finishes",
        ));
    }
    Ok(file)
}

pub(super) fn run(args: VecDeque<String>) -> Result<(), ProcessError> {
    let options = parse_options(args)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(execute(
        options,
        &mut std::io::stdin().lock(),
        &mut std::io::stdout(),
    ))
}

fn parse_options(mut args: VecDeque<String>) -> Result<ConnectOptions, ProcessError> {
    let command = args.pop_front().unwrap_or_else(|| "request".to_string());
    let status = match command.as_str() {
        "request" => false,
        "status" => true,
        _ => {
            return Err(ProcessError::usage(
                "connect requires request or status".into(),
            ));
        }
    };
    let mut options = ConnectOptions {
        status,
        server: None,
        workspace: None,
        endpoint: None,
        display_name: None,
        config: ProcessConfig::default()?,
    };
    while let Some(arg) = args.pop_front() {
        let (flag, inline) = split_flag_value(arg)?;
        let value = take_value(&flag, inline, &mut args)?;
        match flag.as_str() {
            "--server-url" => options.server = Some(value),
            "--workspace-id" => options.workspace = Some(value),
            "--endpoint" if !status => options.endpoint = Some(value),
            "--display-name" if !status => options.display_name = Some(value),
            "--fs-root" => options.config.fs_root = Some(PathBuf::from(value)),
            "--fs-runtime-dir" => options.config.fs_runtime_dir = Some(PathBuf::from(value)),
            _ => {
                return Err(ProcessError::usage(format!(
                    "unknown connect argument `{flag}`"
                )));
            }
        }
    }
    Ok(options)
}

fn prompt(
    input: &mut impl BufRead,
    output: &mut impl Write,
    label: &str,
) -> Result<String, ProcessError> {
    write!(output, "{label}")?;
    output.flush()?;
    let mut line = String::new();
    std::io::Read::take(&mut *input, 4097).read_line(&mut line)?;
    let value = line.trim();
    if line.len() > 4096 || value.is_empty() || value.chars().any(char::is_control) {
        return Err(ProcessError::usage(
            "a nonempty, bounded single-line answer is required".into(),
        ));
    }
    Ok(value.to_string())
}

fn server_url(value: &str) -> Result<Url, ProcessError> {
    let url = Url::parse(value).map_err(|_| ProcessError::usage("invalid Server URL".into()))?;
    let loopback = match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if (url.scheme() != "https" && !(url.scheme() == "http" && loopback))
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(ProcessError::usage("Server URL must be an HTTPS origin (HTTP allowed only for loopback), without credentials, path, query or fragment".into()));
    }
    Ok(url)
}

fn workspace_id(value: &str) -> Result<(), ProcessError> {
    if value.is_empty()
        || value.len() > 256
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ProcessError::usage("invalid Workspace ID".into()));
    }
    Ok(())
}

fn receipt_path(config: &ProcessConfig, workspace: &str) -> PathBuf {
    let digest = Sha256::digest(workspace.as_bytes());
    let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    config
        .resolved_fs_paths()
        .runtime_dir
        .join(format!("enrollment-{name}.json"))
}

fn read_receipt(path: &Path) -> Result<EnrollmentReceipt, ProcessError> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|_| ProcessError::auth("no saved enrollment; run connect request first"))?
        .take(MAX_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(ProcessError::auth("saved enrollment is too large"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| ProcessError::auth("saved enrollment is invalid; it was not sent"))
}

fn sign(
    intent: RuntimeEnrollmentIntent,
    identity: &RuntimeIdentityMaterial,
    now: i64,
) -> Result<SignedRuntimeEnrollmentRequest, ProcessError> {
    let bytes = runtime_enrollment_signing_bytes(&intent, now, now + 300);
    let signature = identity
        .signing_key()
        .map_err(|_| ProcessError::auth("Runtime signing key is invalid"))?
        .sign(&bytes);
    Ok(SignedRuntimeEnrollmentRequest {
        intent,
        issued_at_unix: now,
        expires_at_unix: now + 300,
        signature: URL_SAFE_NO_PAD.encode(signature.as_ref()),
    })
}

async fn decode_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, ProcessError> {
    if !response.status().is_success() {
        return Err(ProcessError::auth(format!(
            "Server returned HTTP {}; no connection success is inferred",
            response.status().as_u16()
        )));
    }
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ProcessError::auth("Server response was interrupted; outcome unknown"))?
    {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(ProcessError::auth(
                "Server response is too large; outcome unknown",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| ProcessError::auth("invalid Server response; outcome unknown"))
}

async fn execute(
    mut options: ConnectOptions,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<(), ProcessError> {
    let workspace = match options.workspace.take() {
        Some(value) => value,
        None => prompt(input, output, "Workspace ID: ")?,
    };
    workspace_id(&workspace)?;
    let path = receipt_path(&options.config, &workspace);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| ProcessError::auth("HTTP client initialization failed"))?;
    let auth_path = runtime_auth_path(&options.config);
    let mut auth = read_runtime_auth_file(&auth_path)?;
    let receipt = if options.status {
        let receipt = read_receipt(&path)?;
        let server = server_url(options.server.as_deref().unwrap_or(&receipt.server_url))?;
        if server.as_str() != receipt.server_url || receipt.intent.workspace_id != workspace {
            return Err(ProcessError::auth(
                "saved enrollment does not match Server/Workspace; it was not sent",
            ));
        }
        let trust = auth
            .workspace_issuers
            .iter()
            .find(|record| record.workspace_id == workspace)
            .ok_or_else(|| {
                ProcessError::auth("Workspace is not trusted; no status request sent")
            })?;
        if trust.state != WorkspaceIssuerTrustState::Active
            || trust.key_id != receipt.intent.workspace_key_id
            || trust.public_bundle() != receipt.workspace_bundle
            || server_url(&trust.backend_url)? != server
        {
            return Err(ProcessError::auth(
                "Workspace trust was revoked or changed; no status request sent",
            ));
        }
        receipt
    } else {
        let value = match options.server.take() {
            Some(value) => value,
            None => prompt(input, output, "Server URL (HTTPS origin): ")?,
        };
        let server = server_url(&value)?;
        let mut url = server.clone();
        url.set_path(&format!("/api/w/{workspace}/runtime-enrollment/identity"));
        let bundle: WorkspacePublicIdentityBundle =
            decode_response(client.get(url).send().await.map_err(|_| {
                ProcessError::auth(
                    "Workspace identity could not be fetched; no trust or enrollment was saved",
                )
            })?)
            .await?;
        if bundle.workspace_id != workspace || server_url(&bundle.backend_url)? != server {
            return Err(ProcessError::auth(
                "Workspace identity does not match the selected Server/Workspace",
            ));
        }
        // Validate before displaying untrusted remote fields, without writing the candidate trust.
        let mut candidates = auth.workspace_issuers.clone();
        let (_, trust) =
            add_workspace_issuer_trust(&mut candidates, bundle.clone(), unix_now_i64()?)
                .map_err(workspace_trust_process_error)?;
        writeln!(
            output,
            "Server transport origin: {}",
            server.origin().ascii_serialization()
        )?;
        writeln!(output, "This is NOT a Server-global control identity.")?;
        writeln!(
            output,
            "Workspace: {:?}\nWorkspace key: {:?}\nFingerprint: {:?}",
            workspace, trust.key_id, trust.public_key_fingerprint
        )?;
        writeln!(
            output,
            "First contact is trust-on-first-use (TOFU). HTTPS authenticates the Server origin, not independent ownership of this Workspace key. Compare the fingerprint with Workspace settings through a separate trusted channel before trusting it."
        )?;
        let endpoint = match options.endpoint.take() {
            Some(value) => value,
            None => prompt(
                input,
                output,
                "Runtime endpoint reachable from Server (no tunnel is created): ",
            )?,
        };
        let endpoint_url = Url::parse(&endpoint)
            .map_err(|_| ProcessError::usage("invalid Runtime endpoint".into()))?;
        if !matches!(endpoint_url.scheme(), "http" | "https")
            || endpoint_url.host().is_none()
            || !endpoint_url.username().is_empty()
            || endpoint_url.password().is_some()
            || endpoint_url.query().is_some()
            || endpoint_url.fragment().is_some()
            || endpoint_url.path() != "/"
        {
            return Err(ProcessError::usage("Runtime endpoint must be an HTTP(S) origin without credentials, path, query or fragment".into()));
        }
        writeln!(
            output,
            "Requested Runtime endpoint: {:?}",
            endpoint_url.as_str()
        )?;
        let answer = prompt(
            input,
            output,
            "Trust this Workspace identity and submit the Runtime connection request? [y/n] ",
        )?;
        if !answer.eq_ignore_ascii_case("y") {
            writeln!(
                output,
                "Trust declined. No trust, identity or connection request was created."
            )?;
            return Ok(());
        }
        if auth.identity.is_none() {
            auth.identity = Some(
                RuntimeIdentityMaterial::generate(format!("runtime-{}", uuid::Uuid::now_v7()))
                    .map_err(|_| ProcessError::auth("Runtime identity initialization failed"))?,
            );
        }
        auth.workspace_issuers = candidates;
        write_runtime_auth_file(&auth_path, &auth)?;
        let identity = auth.identity.as_ref().expect("identity initialized above");
        let mut receipt = EnrollmentReceipt {
            server_url: server.to_string(),
            workspace_bundle: bundle,
            intent: RuntimeEnrollmentIntent {
                requested_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                workspace_id: workspace.clone(),
                workspace_key_id: trust.key_id,
                public_bundle: RuntimePublicIdentityBundle {
                    identity_id: identity.identity_id.clone(),
                    public_key: identity.public_key.clone(),
                },
                endpoint: endpoint_url.to_string().trim_end_matches('/').to_string(),
                display_name: options.display_name,
            },
        };
        if path.exists() {
            let saved = read_receipt(&path)?;
            let candidate_time = receipt.intent.requested_at.clone();
            receipt.intent.requested_at = saved.intent.requested_at.clone();
            if saved.server_url != receipt.server_url
                || saved.workspace_bundle != receipt.workspace_bundle
                || saved.intent != receipt.intent
            {
                return Err(ProcessError::auth(
                    "Saved enrollment differs; use its status and resolve the prior request before replacing it",
                ));
            }
            let requested = chrono::DateTime::parse_from_rfc3339(&saved.intent.requested_at)
                .map_err(|_| ProcessError::auth("Invalid saved enrollment timestamp"))?;
            if requested
                .timestamp()
                .saturating_add(server_api::RUNTIME_ENROLLMENT_LIFETIME_SECONDS)
                <= unix_now_i64()?
            {
                let answer = prompt(
                    input,
                    output,
                    "Previous intent expired; its historical outcome may be unknown. Explicitly create a new request with this same Runtime identity? [y/n] ",
                )?;
                if !answer.eq_ignore_ascii_case("y") {
                    return Ok(());
                }
                receipt.intent.requested_at = candidate_time;
            }
        }
        let bytes = serde_json::to_vec(&receipt)
            .map_err(|_| ProcessError::auth("enrollment receipt serialization failed"))?;
        write_secret_file(&path, &bytes)?;
        writeln!(
            output,
            "Workspace trust saved; Runtime identity reused on retries. A Runtime service already running uses its startup trust snapshot; no service was restarted."
        )?;
        receipt
    };
    let identity = auth
        .identity
        .as_ref()
        .ok_or_else(|| ProcessError::auth("Runtime identity is missing; no request sent"))?;
    if identity.identity_id != receipt.intent.public_bundle.identity_id
        || identity.public_key != receipt.intent.public_bundle.public_key
    {
        return Err(ProcessError::auth(
            "Runtime identity changed since this enrollment; no request sent",
        ));
    }
    let id = runtime_enrollment_id(&receipt.intent);
    writeln!(output, "Enrollment: {id}")?;
    let mut url = server_url(&receipt.server_url)?;
    let suffix = if options.status { "/status" } else { "" };
    url.set_path(&format!("/api/w/{workspace}/runtime-enrollment{suffix}"));
    let signed = sign(receipt.intent.clone(), identity, unix_now_i64()?)?;
    let response = client.post(url).json(&signed).send().await.map_err(|_| ProcessError::auth(
        "Enrollment transport failed; outcome unknown. Use connect status --workspace-id with the same storage; do not rotate identity or infer rejection/success"))?;
    let enrollment: RuntimeEnrollment = decode_response(response).await?;
    if enrollment.enrollment_id != id || enrollment.intent != receipt.intent {
        return Err(ProcessError::auth(
            "Server returned a different enrollment; no connection success is inferred",
        ));
    }
    describe(&enrollment, output)?;
    writeln!(
        output,
        "Check again: yoi-runtime connect status --workspace-id {:?} (use the same --fs-root/--fs-runtime-dir).",
        workspace
    )?;
    Ok(())
}

fn describe(enrollment: &RuntimeEnrollment, output: &mut impl Write) -> Result<(), ProcessError> {
    match enrollment.state {
        RuntimeEnrollmentState::Expired => writeln!(
            output,
            "Enrollment expired. NOT connected. Historical approval is not inferred; explicitly request again or inspect the current binding."
        )?,
        RuntimeEnrollmentState::Pending => writeln!(
            output,
            "Request saved: awaiting Workspace owner approval. NOT connected."
        )?,
        RuntimeEnrollmentState::Rejected => writeln!(
            output,
            "Request rejected by Workspace owner. NOT connected. Identical retries retain this rejection."
        )?,
        RuntimeEnrollmentState::Approved => {
            writeln!(output, "Request approved by Workspace owner.")?;
            if let Some(follow_up) = enrollment.follow_up {
                let unavailable = match follow_up {
                    RuntimeEnrollmentFollowUp::BindingObservationUnavailable => {
                        "Current binding could not be confirmed."
                    }
                    RuntimeEnrollmentFollowUp::ConnectionObservationUnavailable => {
                        "Connection observation could not be completed."
                    }
                    RuntimeEnrollmentFollowUp::LocalRegistrationFailed => {
                        "Local registration did not finish."
                    }
                };
                writeln!(output, "{unavailable} Connection is NOT confirmed.")?;
            } else if !enrollment.binding_current {
                writeln!(
                    output,
                    "Approved binding is no longer current/active. NOT connected; use Workspace settings to resolve replacement or revocation explicitly."
                )?;
            } else if enrollment.connection_test.as_ref().is_some_and(|test| {
                test.workspace_id != enrollment.intent.workspace_id
                    || test.runtime_id != enrollment.intent.public_bundle.identity_id
                    || enrollment.binding_id.as_deref() != Some(test.binding_id.as_str())
            }) {
                // A valid receipt does not make an observation of another target valid.
                writeln!(
                    output,
                    "Connection observation does not match the approved binding. Connection is NOT confirmed."
                )?;
            } else {
                match enrollment
                    .connection_test
                    .as_ref()
                    .map(|test| test.status.clone())
                {
                    Some(RuntimeConnectionTestStatus::Compatible) => writeln!(
                        output,
                        "Connection test: compatible signed ping observed. This observation does not bypass current request authentication or revocation."
                    )?,
                    Some(RuntimeConnectionTestStatus::Failed) => writeln!(
                        output,
                        "Connection test: FAILED. Approval does not establish reachability or a successful connection."
                    )?,
                    None => writeln!(
                        output,
                        "Connection test: not run. Use connect status; approval alone is NOT connection success."
                    )?,
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::Uri,
        response::IntoResponse,
        routing::{get, post},
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    // The CLI HTTP transport and local auth/receipt persistence are real. Only the remote
    // Workspace is replaced here; its router/SQL/authority connection is tested by the Server.
    struct Server {
        url: String,
        requests: Arc<Mutex<Vec<SignedRuntimeEnrollmentRequest>>>,
        bundle: Arc<Mutex<WorkspacePublicIdentityBundle>>,
        lose_next_response: Arc<AtomicBool>,
        task: tokio::task::JoinHandle<()>,
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }
    impl Server {
        async fn start() -> Self {
            Self::with_status_reply(|receipt| receipt).await
        }

        async fn with_status_reply(
            reply: impl Fn(RuntimeEnrollment) -> RuntimeEnrollment + Send + Sync + 'static,
        ) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let key = RuntimeIdentityMaterial::generate("workspace-key").unwrap();
            let bytes = worker_runtime::auth::decode_public_key(&key.public_key).unwrap();
            let fingerprint: String = Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let bundle = Arc::new(Mutex::new(WorkspacePublicIdentityBundle {
                workspace_id: "workspace-1".into(),
                backend_url: url.clone(),
                key_id: "workspace-key".into(),
                algorithm: "ed25519".into(),
                public_key: key.public_key,
                public_key_fingerprint: format!("sha256:{fingerprint}"),
            }));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let state = requests.clone();
            let b = bundle.clone();
            let lose_next_response = Arc::new(AtomicBool::new(false));
            let loss = lose_next_response.clone();
            let reply = Arc::new(reply);
            let handler = move |uri: Uri, Json(proof): Json<SignedRuntimeEnrollmentRequest>| {
                let state = state.clone();
                let loss = loss.clone();
                let reply = reply.clone();
                async move {
                    let bytes = worker_runtime::auth::decode_public_key(
                        &proof.intent.public_bundle.public_key,
                    )
                    .unwrap();
                    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, bytes)
                        .verify(
                            &runtime_enrollment_signing_bytes(
                                &proof.intent,
                                proof.issued_at_unix,
                                proof.expires_at_unix,
                            ),
                            &URL_SAFE_NO_PAD.decode(&proof.signature).unwrap(),
                        )
                        .unwrap();
                    state.lock().unwrap().push(proof.clone());
                    if loss.swap(false, Ordering::SeqCst) {
                        // The signed intent reached the peer, but its response body
                        // cannot be delivered. Only this transport boundary is fake.
                        let stream = futures::stream::once(async {
                            Err::<String, _>(std::io::Error::other("response lost"))
                        });
                        return axum::response::Response::new(axum::body::Body::from_stream(
                            stream,
                        ));
                    }
                    let receipt = RuntimeEnrollment {
                        enrollment_id: runtime_enrollment_id(&proof.intent),
                        intent: proof.intent,
                        state: RuntimeEnrollmentState::Pending,
                        binding_id: None,
                        binding_current: false,
                        connection_test: None,
                        follow_up: None,
                    };
                    let receipt = if uri.path().ends_with("/status") {
                        reply(receipt)
                    } else {
                        receipt
                    };
                    Json(receipt).into_response()
                }
            };
            let router = Router::new()
                .route(
                    "/api/w/workspace-1/runtime-enrollment/identity",
                    get(move || {
                        let b = b.clone();
                        async move { Json(b.lock().unwrap().clone()) }
                    }),
                )
                .route(
                    "/api/w/workspace-1/runtime-enrollment",
                    post(handler.clone()),
                )
                .route(
                    "/api/w/workspace-1/runtime-enrollment/status",
                    post(handler),
                );
            let task = tokio::spawn(async move {
                axum::serve(listener, router).await.unwrap();
            });
            Self {
                url,
                requests,
                bundle,
                lose_next_response,
                task,
            }
        }
        fn options(&self, temp: &tempfile::TempDir, status: bool) -> ConnectOptions {
            ConnectOptions {
                status,
                server: Some(self.url.clone()),
                workspace: Some("workspace-1".into()),
                endpoint: if status {
                    None
                } else {
                    Some("https://runtime.example.test:38800".into())
                },
                display_name: None,
                config: ProcessConfig {
                    fs_root: Some(temp.path().to_path_buf()),
                    ..ProcessConfig::default().unwrap()
                },
            }
        }
    }

    async fn saved_enrollment_status(
        reply: impl Fn(RuntimeEnrollment) -> RuntimeEnrollment + Send + Sync + 'static,
    ) -> String {
        let server = Server::with_status_reply(reply).await;
        let temp = tempfile::tempdir().unwrap();
        let options = server.options(&temp, false);
        let path = receipt_path(&options.config, "workspace-1");
        let auth = runtime_auth_path(&options.config);
        execute(options, &mut &b"y\n"[..], &mut Vec::new())
            .await
            .unwrap();
        let saved_receipt = std::fs::read(&path).unwrap();
        let saved_auth = std::fs::read(&auth).unwrap();
        let mut output = Vec::new();
        // Ok means the matching receipt was processed, not that a ping succeeded.
        execute(server.options(&temp, true), &mut &b""[..], &mut output)
            .await
            .unwrap();
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].intent, requests[1].intent);
        assert_eq!(std::fs::read(path).unwrap(), saved_receipt);
        assert_eq!(std::fs::read(auth).unwrap(), saved_auth);
        String::from_utf8(output).unwrap()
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
    async fn declining_trust_writes_no_identity_or_request() {
        let server = Server::start().await;
        let temp = tempfile::tempdir().unwrap();
        let options = server.options(&temp, false);
        let path = runtime_auth_path(&options.config);
        let receipt = receipt_path(&options.config, "workspace-1");
        let mut output = Vec::new();
        execute(options, &mut &b"n\n"[..], &mut output)
            .await
            .unwrap();
        assert!(!path.exists());
        assert!(!receipt.exists());
        assert!(server.requests.lock().unwrap().is_empty());
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("TOFU"));
        assert!(output.contains("No trust, identity or connection request"));
    }

    #[tokio::test]
    async fn repeated_request_and_status_preserve_exact_identity_and_intent_across_reload() {
        let server = Server::start().await;
        let temp = tempfile::tempdir().unwrap();
        let mut output = Vec::new();
        execute(server.options(&temp, false), &mut &b"y\n"[..], &mut output)
            .await
            .unwrap();
        let options = server.options(&temp, false);
        let first = std::fs::read(runtime_auth_path(&options.config)).unwrap();
        execute(options, &mut &b"y\n"[..], &mut output)
            .await
            .unwrap();
        execute(server.options(&temp, true), &mut &b""[..], &mut output)
            .await
            .unwrap();
        assert_eq!(
            first,
            std::fs::read(runtime_auth_path(&server.options(&temp, true).config)).unwrap()
        );
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|r| r.intent == requests[0].intent));
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("awaiting Workspace owner approval. NOT connected")
        );
    }

    #[tokio::test]
    async fn lost_submit_response_reconciles_with_exact_saved_intent_after_reload() {
        let server = Server::start().await;
        let temp = tempfile::tempdir().unwrap();
        server.lose_next_response.store(true, Ordering::SeqCst);
        let options = server.options(&temp, false);
        let auth_path = runtime_auth_path(&options.config);
        let receipt_path = receipt_path(&options.config, "workspace-1");
        let mut output = Vec::new();
        let error = execute(options, &mut &b"y\n"[..], &mut output)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("outcome unknown"), "{error}");
        let receipt = std::fs::read(&receipt_path).unwrap();
        let auth = std::fs::read(&auth_path).unwrap();
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        assert!(
            !String::from_utf8(output)
                .unwrap()
                .contains("compatible signed ping")
        );

        // A fresh execution reloads both local files; it does not mint a new
        // identity or intent merely because the submission response was lost.
        let mut output = Vec::new();
        execute(server.options(&temp, true), &mut &b""[..], &mut output)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&receipt_path).unwrap(), receipt);
        assert_eq!(std::fs::read(&auth_path).unwrap(), auth);
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].intent, requests[1].intent);
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("awaiting Workspace owner approval. NOT connected")
        );
    }

    #[tokio::test]
    async fn changed_workspace_key_or_local_revocation_never_silently_retrusts() {
        let server = Server::start().await;
        let temp = tempfile::tempdir().unwrap();
        execute(
            server.options(&temp, false),
            &mut &b"y\n"[..],
            &mut Vec::new(),
        )
        .await
        .unwrap();
        let options = server.options(&temp, false);
        let path = runtime_auth_path(&options.config);
        let saved = std::fs::read(&path).unwrap();
        server.bundle.lock().unwrap().key_id = "changed-key".into();
        assert!(
            execute(options, &mut &b"y\n"[..], &mut Vec::new())
                .await
                .is_err()
        );
        assert_eq!(saved, std::fs::read(&path).unwrap());
        let mut auth = read_runtime_auth_file(&path).unwrap();
        auth.workspace_issuers[0].state = WorkspaceIssuerTrustState::Revoked;
        write_runtime_auth_file(&path, &auth).unwrap();
        assert!(
            execute(server.options(&temp, true), &mut &b""[..], &mut Vec::new())
                .await
                .is_err()
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn first_contact_rejects_insecure_remote_urls_and_ambiguous_origins() {
        for value in [
            "http://example.test",
            "https://user:secret@example.test",
            "https://example.test/path",
            "https://example.test/?token=secret",
            "https://example.test/#key",
        ] {
            assert!(server_url(value).is_err(), "{value}");
        }
        for value in [
            "https://example.test",
            "http://127.0.0.1:8000",
            "http://[::1]:8000",
        ] {
            assert!(server_url(value).is_ok(), "{value}");
        }
        for value in ["../workspace", "workspace?query", "workspace\n", ""] {
            assert!(workspace_id(value).is_err());
        }
    }

    #[test]
    fn approved_but_revoked_binding_is_not_reported_as_connection_success() {
        let enrollment = RuntimeEnrollment {
            enrollment_id: "id".into(),
            intent: RuntimeEnrollmentIntent {
                requested_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                workspace_id: "workspace-1".into(),
                workspace_key_id: "key".into(),
                public_bundle: RuntimePublicIdentityBundle {
                    identity_id: "runtime".into(),
                    public_key: "key".into(),
                },
                endpoint: "https://runtime.example.test".into(),
                display_name: None,
            },
            state: RuntimeEnrollmentState::Approved,
            binding_id: Some("old-binding".into()),
            binding_current: false,
            connection_test: None,
            follow_up: None,
        };
        let mut output = Vec::new();
        describe(&enrollment, &mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("no longer current/active. NOT connected"));
        assert!(!output.contains("compatible signed ping observed"));
    }

    #[test]
    fn administrative_commands_share_a_nonblocking_storage_lock() {
        let temp = tempfile::tempdir().unwrap();
        let args = vec![
            "connect".into(),
            "request".into(),
            "--fs-root".into(),
            temp.path().to_string_lossy().into_owned(),
        ];
        let guard = lock_auth_commands(&args).unwrap();
        assert!(lock_auth_commands(&args).is_err());
        drop(guard);
        assert!(lock_auth_commands(&args).is_ok());
    }
}
