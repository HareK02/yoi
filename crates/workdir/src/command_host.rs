//! Host-owned execution policy, shared across one provider's sessions.
//!
//! Host configuration is resolved by each process's configuration loader at provider
//! startup, not by this execution layer. Workspace/Profile/request settings cannot
//! choose host resource policy. Missing policy still requires verified isolation.
//!
//! Memory limits are independent of isolation: omitted `memory_max` leaves the
//! command scope unlimited, subject to existing ancestor limits. An explicit
//! limit bounds each command, not aggregate host usage. Host policy does not
//! serialize commands across sessions or reserve provider-wide execution slots.
//!
//! Ordinary child failure does not normally stop its parent. Sibling scopes and
//! OOM policies prevent unit-wide stop propagation; finite memory limits reduce
//! resource pressure. Neither makes the controller immune to a host-global OOM.

use manifest::host_config::{CommandHostConfig, CommandIsolation};
use std::sync::Arc;

/// Host policy, not an operation grant. Install the same Arc before sharing sessions.
/// The default requires verified protection; unsupported hosts fail closed.
#[derive(Debug)]
pub struct CommandHost {
    pub(crate) isolated: bool,
    pub(crate) memory_max: Option<u64>,
}

impl Default for CommandHost {
    fn default() -> Self {
        Self {
            isolated: true,
            memory_max: None,
        }
    }
}

impl CommandHost {
    pub fn systemd(memory_max: u64) -> Result<Arc<Self>, String> {
        Self::from_config(&CommandHostConfig {
            isolation: CommandIsolation::Systemd,
            memory_max: Some(memory_max),
        })
    }

    /// Deliberate host opt-out for unsupported hosts or portable process fixtures.
    /// Provides no memory or systemd stop boundary; never selected implicitly.
    pub fn unconfined() -> Arc<Self> {
        Arc::new(Self {
            isolated: false,
            memory_max: None,
        })
    }

    /// Construct shared host isolation and optional per-command memory limits.
    pub fn from_config(config: &CommandHostConfig) -> Result<Arc<Self>, String> {
        config.validate()?;
        match config.isolation {
            CommandIsolation::Unconfined => {
                tracing::warn!("Workdir commands are explicitly unconfined on this host");
                Ok(Self::unconfined())
            }
            CommandIsolation::Systemd => {
                if !cfg!(target_os = "linux") {
                    return Err(
                        "systemd command isolation requires Linux; no unconfined fallback".into(),
                    );
                }
                Ok(Arc::new(Self {
                    isolated: true,
                    memory_max: config.memory_max,
                }))
            }
        }
    }

    /// Check host prerequisites without starting a command or modifying policy.
    /// Per-command setup verifies them again before arbitrary code can execute.
    pub async fn validate_startup(&self) -> Result<(), String> {
        if !self.isolated {
            return Ok(());
        }
        crate::local::command_transport::validate_host()
            .await
            .map_err(|error| format!(
                "Workdir command isolation setup failed ({:?}); verify user manager OOMPolicy=continue, cgroup v2 memory controllers, and ancestor OOM group policy",
                error.kind()
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_policy_requires_isolation_without_an_environment_opt_in() {
        let host = CommandHost::default();
        assert!(host.isolated);
        assert_eq!(host.memory_max, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_host_config_preserves_optional_memory_limit() {
        #[derive(serde::Deserialize)]
        struct ProcessSettings {
            workdir: manifest::host_config::WorkdirHostConfig,
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("runtime.toml");
        for (text, memory_max) in [
            ("[workdir.command]\nmemory_max=33554432", Some(33554432)),
            ("[workdir.command]", None),
        ] {
            std::fs::write(&path, text).unwrap();
            let config: ProcessSettings = manifest::host_config::read_host_config(&path)
                .unwrap()
                .unwrap();
            let host = CommandHost::from_config(&config.workdir.command).unwrap();
            assert!(host.isolated);
            assert_eq!(host.memory_max, memory_max);
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn unsupported_platform_never_selects_unconfined_implicitly() {
        assert!(CommandHost::default().isolated);
        assert!(CommandHost::systemd(32 << 20).is_err());
        assert!(
            !CommandHost::from_config(&CommandHostConfig {
                isolation: CommandIsolation::Unconfined,
                ..Default::default()
            })
            .unwrap()
            .isolated
        );
    }
}
