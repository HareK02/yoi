//! Host-owned command settings, separate from Workspace and Worker authority.
//!
//! Runtime and client process configuration embed the same policy type. Each
//! process owns its file and initialization path; this module does not select a
//! Server configuration file or distribute policy to a different host.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::Read;
use std::path::Path;

pub const MIN_COMMAND_MEMORY_MAX: u64 = 16 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct WorkdirHostConfig {
    pub command: CommandHostConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CommandHostConfig {
    pub isolation: CommandIsolation,
    /// Optional per-command memory cap for systemd isolation. Absence does not
    /// impose a memory cap or derive one from the host's available budget.
    pub memory_max: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandIsolation {
    #[default]
    Systemd,
    Unconfined,
}

impl CommandHostConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.isolation == CommandIsolation::Unconfined {
            return if self.memory_max.is_none() {
                Ok(())
            } else {
                Err("unconfined workdir.command policy cannot contain memory_max".into())
            };
        }
        match self.memory_max {
            Some(memory) if memory < MIN_COMMAND_MEMORY_MAX => {
                Err("workdir.command.memory_max must be at least 16 MiB".into())
            }
            _ => Ok(()),
        }
    }
}

/// Read a process-owned configuration file without discovering policy from cwd.
/// Only NotFound is absence. The caller owns its schema, semantic validation and
/// required/default-file behavior. Parser errors never echo configuration values.
pub fn read_host_config<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(format!("cannot read process config `{}`", path.display())),
    };
    let mut text = String::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| format!("cannot read UTF-8 process config `{}`", path.display()))?;
    if text.len() as u64 > MAX_CONFIG_BYTES {
        return Err(format!(
            "process config `{}` exceeds 64 KiB",
            path.display()
        ));
    }
    toml::from_str(&text)
        .map(Some)
        .map_err(|_| format!("invalid process config `{}`", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct ProcessConfig {
        workdir: WorkdirHostConfig,
    }

    #[test]
    fn systemd_command_policy_accepts_unlimited_or_explicit_memory_caps() {
        for (fields, memory_max) in [
            ("", None),
            ("memory_max=16777216", Some(MIN_COMMAND_MEMORY_MAX)),
            ("memory_max=9223372036854775807", Some(i64::MAX as u64)),
        ] {
            let config: ProcessConfig =
                toml::from_str(&format!("[workdir.command]\n{fields}\n")).unwrap();
            let command = config.workdir.command;
            command.validate().unwrap();
            assert_eq!(command.isolation, CommandIsolation::Systemd);
            assert_eq!(command.memory_max, memory_max);
        }
    }

    #[test]
    fn command_policy_rejects_removed_parallel_field() {
        let error = toml::from_str::<ProcessConfig>("[workdir.command]\nparallel=1").unwrap_err();
        assert!(error.message().contains("unknown field `parallel`"));
    }

    #[test]
    fn invalid_command_policy_is_rejected_without_echoing_values() {
        for raw in [
            "secret='private-value'",
            "[workdir]\nsecret='private-value'",
            "[workdir.command]\nsecret='private-value'",
            "[workdir.command]\nisolation='private-value'",
            "[workdir.command]\nmemory_max='private-value'",
            "[workdir.command]\nmemory_max=0",
            "[workdir.command]\nmemory_max=16777215",
            "[workdir.command]\nisolation='unconfined'\nmemory_max=33554432",
        ] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("process.toml");
            std::fs::write(&path, raw).unwrap();
            let result = read_host_config::<ProcessConfig>(&path)
                .and_then(|config| config.unwrap().workdir.command.validate());
            assert!(!result.unwrap_err().contains("private-value"));
        }
    }

    #[test]
    fn process_config_reader_distinguishes_absence_from_invalid_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("process.toml");
        assert!(read_host_config::<ProcessConfig>(&path).unwrap().is_none());
        std::fs::write(&path, "[workdir.command]\nmemory_max=33554432").unwrap();
        let config = read_host_config::<ProcessConfig>(&path).unwrap().unwrap();
        config.workdir.command.validate().unwrap();
        assert_eq!(config.workdir.command.memory_max, Some(33554432));
        std::fs::write(&path, vec![b' '; MAX_CONFIG_BYTES as usize + 1]).unwrap();
        assert!(read_host_config::<ProcessConfig>(&path).is_err());
        std::fs::write(&path, [0xff]).unwrap();
        assert!(read_host_config::<ProcessConfig>(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(read_host_config::<ProcessConfig>(&path).is_err());
    }
}
