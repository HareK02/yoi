//! 再起動診断は非公開fixture artifactであり、Runtimeの権限正本ではない。
//! 稼働中metadataの採取を整合DB snapshotとは呼ばない。DB bytesは所有する
//! 製品processのreapと不在確認後に限り複写する。
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::json;
use sha2::{Digest, Sha256};

use super::{Result, now_ms};
use yoi_e2e::WorkerE2eEnvironment;

pub fn capture(e: &WorkerE2eEnvironment, label: &str, databases_stopped: bool) -> Result {
    let out = e.artifacts_dir.join("private-forensics").join(label);
    fs::create_dir_all(&out)?;
    fs::set_permissions(
        e.artifacts_dir.join("private-forensics"),
        fs::Permissions::from_mode(0o700),
    )?;
    fs::set_permissions(&out, fs::Permissions::from_mode(0o700))?;
    let mut files = Vec::new();
    let mut bytes = 0;
    copy_selected(
        &e.server_data_dir,
        &e.server_data_dir,
        &out,
        databases_stopped,
        &mut files,
        &mut bytes,
        0,
    )?;
    if e.runtime_data_dir.is_dir() {
        let remote = out.join("remote-runtime");
        fs::create_dir_all(&remote)?;
        let first = files.len();
        copy_selected(
            &e.runtime_data_dir,
            &e.runtime_data_dir,
            &remote,
            databases_stopped,
            &mut files,
            &mut bytes,
            0,
        )?;
        for file in &mut files[first..] {
            file["name"] = json!(format!("remote-runtime/{}", file["name"].as_str().unwrap()));
        }
    }
    assert!(
        files.iter().any(|f| f["name"]
            .as_str()
            .is_some_and(|n| n.ends_with("worker.json"))),
        "expected actual Worker manifests before root cleanup"
    );
    let report = json!({"ts_ms":now_ms(),"label":label,"database_processes_stopped":databases_stopped,"files":files,"bytes":bytes});
    fs::write(out.join("index.json"), serde_json::to_vec_pretty(&report)?)?;
    fs::set_permissions(out.join("index.json"), fs::Permissions::from_mode(0o600))?;
    eprintln!(
        "FORENSICS_CAPTURE ts_ms={} label={label} files={} bytes={bytes} databases_stopped={databases_stopped}",
        now_ms(),
        files.len()
    );
    Ok(())
}

fn copy_selected(
    root: &Path,
    path: &Path,
    out: &Path,
    databases: bool,
    files: &mut Vec<serde_json::Value>,
    bytes: &mut u64,
    depth: u8,
) -> Result {
    if depth > 12 {
        return Err("forensic directory depth exceeded".into());
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            if entry.file_name() != "session" && entry.file_name() != "sessions" {
                copy_selected(root, &entry.path(), out, databases, files, bytes, depth + 1)?;
            }
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let selected = matches!(
            name.as_ref(),
            "runtime.json" | "worker.json" | "metadata.json" | "manifest.json"
        ) || (databases
            && [
                ".db",
                ".db-wal",
                ".db-shm",
                ".sqlite",
                ".sqlite-wal",
                ".sqlite-shm",
            ]
            .iter()
            .any(|s| name.ends_with(s)));
        if !selected {
            continue;
        }
        let len = entry.metadata()?.len();
        if len > 32 * 1024 * 1024 || *bytes + len > 64 * 1024 * 1024 {
            return Err("forensic byte budget exceeded".into());
        }
        let data = fs::read(entry.path())?;
        let relative = entry.path().strip_prefix(root)?.to_owned();
        let dest = out.join(&relative);
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::write(&dest, &data)?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))?;
        *bytes += data.len() as u64;
        files.push(json!({"name":relative,"bytes":data.len(),"sha256":Sha256::digest(&data).iter().map(|byte| format!("{byte:02x}")).collect::<String>()}));
    }
    Ok(())
}

pub fn absent(pid: u32) -> bool {
    // Signal zero observes only; never stop a PID on the basis of saved identity.
    unsafe {
        libc::kill(pid as i32, 0) == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

pub fn wait_for_debug_stage(e: &WorkerE2eEnvironment, target: &str, stage: &str) -> Result {
    use std::io::Read;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let mut text = String::new();
        fs::File::open(e.artifacts_dir.join("server.stdout.log"))?
            .take(8 * 1024 * 1024 + 1)
            .read_to_string(&mut text)?;
        if text.len() > 8 * 1024 * 1024 {
            return Err("Server diagnostic log exceeded fixture budget".into());
        }
        if text
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|event| {
                event["target"] == target && event["stage"] == stage && event["level"] == "DEBUG"
            })
        {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err("explicit child Server DEBUG stage was not observed".into());
        }
        // Poll an observable child log predicate; elapsed time never proves readiness.
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

pub fn confirm_bound_logging(e: &WorkerE2eEnvironment) -> Result {
    let authorization = e.worker_protocol_request("unused")?;
    let (base, workspace) = e.backend_target()?;
    // The owner is not a Runtime source. This read-only authorization query must
    // be denied while still producing a harmless positive diagnostic event.
    let response = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()?
        .post(format!(
            "{base}/api/w/{workspace}/authorization/bound-check"
        ))
        .headers(authorization.headers().clone())
        .json(&json!({"operation":"session.record","target":{"kind":"subject"}}))
        .send()?;
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
    wait_for_debug_stage(e, "yoi::bound_authorization", "domain_finished")
}
