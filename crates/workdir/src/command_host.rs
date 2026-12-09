//! Host-owned execution policy, shared across one provider's sessions.
//!
//! Runtime and External share load the same host-local `command-host.toml` from
//! the existing application config directory. Workspace/Profile/request settings
//! cannot choose host resource policy. The old command environment variables are
//! not inputs. No file means required systemd isolation, never unconfined fallback.
//!
//! An explicit budget reserves `memory_max * parallel` per provider. Otherwise a
//! single command uses at most a quarter of the smallest finite common cgroup
//! ancestor budget. This reserves headroom without guessing RAM or a universal
//! build size. Unknown/unbounded capacity fails closed. This is not host-global
//! admission: operators still own the sum across providers and other workloads.
//!
//! Ordinary child failure does not normally stop its parent. Sibling scopes and
//! OOM policies prevent unit-wide stop propagation; finite memory limits reduce
//! resource pressure. Neither makes the controller immune to a host-global OOM.

use serde::Deserialize;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(crate) const MIN_MEMORY_MAX: u64 = 16 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 16 * 1024;

/// Host policy, not an operation grant. Install the same Arc before sharing sessions.
/// The default requires verified protection; unsupported hosts fail closed.
#[derive(Debug)]
pub struct CommandHost {
    pub(crate) isolated: bool,
    pub(crate) memory_max: Option<u64>,
    permits: Arc<Semaphore>,
}

impl Default for CommandHost {
    fn default() -> Self {
        Self {
            isolated: true,
            memory_max: None,
            permits: Arc::new(Semaphore::new(1)),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HostConfig {
    isolation: Isolation,
    memory_max: Option<u64>,
    parallel: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Isolation {
    #[default]
    Systemd,
    Unconfined,
}

impl CommandHost {
    pub fn systemd(memory_max: u64, parallel: usize) -> Result<Arc<Self>, String> {
        if memory_max < MIN_MEMORY_MAX
            || parallel == 0
            || parallel > 64
            || memory_max.checked_mul(parallel as u64).is_none()
        {
            return Err("command budget requires memory_max >= 16 MiB, parallel 1..=64, and a representable total".into());
        }
        if !cfg!(target_os = "linux") {
            return Err("systemd command isolation requires Linux; no unconfined fallback".into());
        }
        Ok(Arc::new(Self {
            isolated: true,
            memory_max: Some(memory_max),
            permits: Arc::new(Semaphore::new(parallel)),
        }))
    }

    /// Deliberate host opt-out for unsupported hosts or portable process fixtures.
    /// Provides no memory or systemd stop boundary; never selected implicitly.
    pub fn unconfined() -> Arc<Self> {
        Arc::new(Self {
            isolated: false,
            memory_max: None,
            permits: Arc::new(Semaphore::new(64)),
        })
    }

    /// Resolve optional host policy once at provider startup. A missing file retains
    /// required isolation; errors are not absence. Never discover policy from cwd.
    ///
    /// `command-host.toml` accepts optional `memory_max` (bytes) and `parallel`.
    /// For example, `memory_max = 33554432` is a small fixture budget, not a build
    /// recommendation. Parallelism defaults to one and requires an explicit budget
    /// above one. Omitting the budget uses finite common cgroup limits, not RAM
    /// probes. If none exists, execution fails with SetupUnconfirmed/Unsupported;
    /// it is not a working isolated deployment until the host supplies a budget.
    /// `isolation = "unconfined"` is an explicit opt-out, with no budget fields.
    /// Old YOI_WORKDIR_COMMAND_ISOLATION, YOI_WORKDIR_COMMAND_MEMORY_MAX and
    /// YOI_WORKDIR_COMMAND_PARALLEL values have no effect and have no aliases.
    pub fn from_config_dir(config_dir: Option<&Path>) -> Result<Arc<Self>, String> {
        let Some(dir) = config_dir else {
            return Ok(Arc::new(Self::default()));
        };
        let file = match std::fs::File::open(dir.join("command-host.toml")) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Arc::new(Self::default()));
            }
            Err(_) => return Err("cannot read host command-host.toml".into()),
        };
        let mut text = String::new();
        file.take(MAX_CONFIG_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|_| "cannot read UTF-8 host command-host.toml")?;
        if text.len() as u64 > MAX_CONFIG_BYTES {
            return Err("host command-host.toml exceeds 16 KiB".into());
        }
        Self::from_toml(&text)
    }

    fn from_toml(text: &str) -> Result<Arc<Self>, String> {
        // Never echo configuration contents, including unknown keys/values.
        let config: HostConfig = toml::from_str(text).map_err(
            |_| "invalid host command-host.toml; expected isolation, memory_max and parallel",
        )?;
        match config.isolation {
            Isolation::Unconfined if config.memory_max.is_none() && config.parallel.is_none() => {
                tracing::warn!("Workdir commands are explicitly unconfined on this host");
                Ok(Self::unconfined())
            }
            Isolation::Unconfined => {
                Err("unconfined command policy cannot contain budget fields".into())
            }
            Isolation::Systemd => match (config.memory_max, config.parallel) {
                (Some(memory), parallel) => Self::systemd(memory, parallel.unwrap_or(1)),
                (None, None | Some(1)) => Ok(Arc::new(Self::default())),
                (None, Some(_)) => {
                    Err("parallel command execution requires an explicit finite memory_max".into())
                }
            },
        }
    }

    pub(crate) fn admit(&self) -> Result<OwnedSemaphorePermit, crate::WorkdirError> {
        self.permits.clone().try_acquire_owned().map_err(|_| crate::WorkdirError::Unavailable(
            "host command reservations exhausted (running or unconfirmed cleanup); inspect host units and provider diagnostics".into()
        ))
    }
}

/// Resolve from configured limits, never physical RAM or usage probes. The common
/// ancestor contains both the controller and sibling units. Unknown capacity does
/// not justify a finite allowance. Automatic policy admits only one command.
pub(crate) fn automatic_memory_max(limits: &[Option<u64>]) -> Result<u64, String> {
    let memory = limits.iter().filter_map(|limit| *limit).min()
        .ok_or("required Workdir isolation has no finite common cgroup memory budget; set a host memory_max in command-host.toml")? / 4;
    if memory < MIN_MEMORY_MAX {
        return Err(
            "common cgroup memory budget leaves less than 16 MiB per command after headroom".into(),
        );
    }
    Ok(memory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_policy_requires_isolation_without_an_environment_opt_in() {
        let root = tempfile::tempdir().unwrap();
        for host in [
            CommandHost::from_config_dir(None).unwrap(),
            CommandHost::from_config_dir(Some(root.path())).unwrap(),
            CommandHost::from_toml("").unwrap(),
        ] {
            assert!(host.isolated);
            assert_eq!(host.memory_max, None);
            let permit = host.admit().unwrap();
            assert!(host.admit().is_err());
            drop(permit);
            assert!(host.admit().is_ok());
        }
    }

    #[test]
    fn policy_rejects_invalid_or_ambiguous_inputs_without_echoing_values() {
        for text in [
            "isolation='other'",
            "memory_max=0",
            "memory_max=16777215",
            "memory_max='infinity'",
            "parallel=0",
            "parallel=2",
            "memory_max=16777216\nparallel=0",
            "memory_max=16777216\nparallel=65",
            "isolation='unconfined'\nmemory_max=16777216",
            "isolation='unconfined'\nparallel=1",
            "secret='private-value'",
        ] {
            let error = CommandHost::from_toml(text).unwrap_err();
            assert!(!error.contains("private-value"));
        }
        assert!(CommandHost::systemd(u64::MAX, 2).is_err());
    }

    #[test]
    fn host_file_is_strict_bounded_and_reloaded_for_a_new_provider() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("command-host.toml");
        std::fs::write(&path, "isolation='unconfined'").unwrap();
        let first = CommandHost::from_config_dir(Some(root.path())).unwrap();
        assert!(!first.isolated);
        std::fs::write(&path, "").unwrap();
        assert!(
            CommandHost::from_config_dir(Some(root.path()))
                .unwrap()
                .isolated
        );
        assert!(!first.isolated);
        std::fs::write(&path, vec![b' '; MAX_CONFIG_BYTES as usize + 1]).unwrap();
        assert!(CommandHost::from_config_dir(Some(root.path())).is_err());
        std::fs::write(&path, [0xff]).unwrap();
        assert!(CommandHost::from_config_dir(Some(root.path())).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(CommandHost::from_config_dir(Some(root.path())).is_err());
    }

    #[test]
    fn automatic_budget_uses_the_smallest_finite_common_limit_and_reserves_headroom() {
        assert_eq!(
            automatic_memory_max(&[None, Some(1024 << 20), Some(256 << 20)]).unwrap(),
            64 << 20
        );
        assert_eq!(automatic_memory_max(&[Some(64 << 20)]).unwrap(), 16 << 20);
        assert!(automatic_memory_max(&[None, None]).is_err());
        assert!(automatic_memory_max(&[]).is_err());
        assert!(automatic_memory_max(&[Some((64 << 20) - 1)]).is_err());
        assert!(automatic_memory_max(&[Some(0)]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn configured_parallel_budget_is_shared_and_reserves_a_whole_limit_per_slot() {
        let host = CommandHost::from_toml("memory_max=33554432\nparallel=2").unwrap();
        assert!(host.isolated);
        assert_eq!(host.memory_max, Some(33554432));
        let first = host.admit().unwrap();
        let second = host.admit().unwrap();
        assert!(host.admit().is_err());
        drop(first);
        assert!(host.admit().is_ok());
        drop(second);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn unsupported_platform_never_selects_unconfined_implicitly() {
        assert!(CommandHost::default().isolated);
        assert!(CommandHost::systemd(32 << 20, 1).is_err());
        assert!(
            !CommandHost::from_toml("isolation='unconfined'")
                .unwrap()
                .isolated
        );
    }
}
