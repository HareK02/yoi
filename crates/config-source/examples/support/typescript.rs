use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use config_source::*;
use ts_rs::TS;

pub type Files = BTreeMap<String, Vec<u8>>;
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn destination() -> PathBuf {
    root().join("web/workspace/src/lib/workspace/config-source/generated/types")
}

// This is the single export-root definition shared by generate, check and tests.
// Dependencies (including ConfigProjectionValidator) are exported by ts-rs.
pub fn export(output: &Path) -> Result<()> {
    let config = ts_rs::Config::default().with_out_dir(output);
    macro_rules! export {
        ($($type:ty),+ $(,)?) => { $(<$type>::export_all(&config)?;)+ };
    }
    export!(
        VirtualPath,
        ConfigContentType,
        ConfigEntry,
        ConfigTreeSnapshot,
        ConfigTreeChange,
        ConfigSchemaContribution,
        WorkspaceConfigSchemaBundle,
        ToolchainContract,
        ConfigSpan,
        ConfigDiagnosticLabel,
        ConfigDiagnostic,
        EvaluatedProjection,
        EvaluationResult,
    );
    Ok(())
}

// Use the Web formatter's actual parser and configuration, not whitespace stripping:
// punctuation and whitespace inside string literal types must remain significant.
pub fn format(output: &Path) -> Result<()> {
    let result = Command::new("deno")
        .args(["fmt", "--config"])
        .arg(root().join("web/workspace/deno.json"))
        .arg(output)
        .output()
        .map_err(|error| format!("Deno is required to format config-source TypeScript: {error}"))?;
    if !result.status.success() {
        return Err(format!(
            "Deno formatting failed ({}): {}{}",
            result.status,
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr),
        )
        .into());
    }
    Ok(())
}

pub fn read(directory: &Path) -> Result<Files> {
    let mut files = Files::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF-8 export name")?;
        if !entry.file_type()?.is_file() || !name.ends_with(".ts") {
            return Err(format!("unexpected export entry: {}", entry.path().display()).into());
        }
        files.insert(name, fs::read(entry.path())?);
    }
    Ok(files)
}

pub fn generated() -> Result<Files> {
    let output = tempfile::tempdir()?;
    export(output.path())?;
    format(output.path())?;
    read(output.path())
}

pub fn check(expected: &Files, directory: &Path) -> Result<()> {
    let actual = read(directory)?;
    let missing: Vec<_> = expected
        .keys()
        .filter(|key| !actual.contains_key(*key))
        .collect();
    let extra: Vec<_> = actual
        .keys()
        .filter(|key| !expected.contains_key(*key))
        .collect();
    let stale: Vec<_> = expected
        .iter()
        .filter(|(key, value)| actual.get(*key).is_some_and(|actual| actual != *value))
        .map(|(key, _)| key)
        .collect();
    if !missing.is_empty() || !extra.is_empty() || !stale.is_empty() {
        return Err(format!(
            "config-source TypeScript mismatch: missing={missing:?}, extra={extra:?}, stale={stale:?}; run deno task generate:config-source in web/workspace"
        ).into());
    }
    Ok(())
}

// Only the explicit generator calls this. The destination directory is exclusively
// owned by these export roots; obsolete .ts files are removed, not ignored by check.
pub fn write(expected: &Files, directory: &Path) -> Result<()> {
    fs::create_dir_all(directory)?;
    let previous = read(directory)?;
    for (name, bytes) in expected {
        if previous.get(name) != Some(bytes) {
            fs::write(directory.join(name), bytes)?;
        }
    }
    for name in previous.keys().filter(|name| !expected.contains_key(*name)) {
        fs::remove_file(directory.join(name))?;
    }
    Ok(())
}
