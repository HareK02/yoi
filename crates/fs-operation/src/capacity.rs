use crate::FsPath;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Exact unsigned count. JSON uses decimal text rather than a lossy JS number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(transparent)]
pub struct CapacityCount(#[schemars(with = "String")] u64);

impl CapacityCount {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }
    pub const fn get(self) -> u64 {
        self.0
    }
}
impl From<u64> for CapacityCount {
    fn from(value: u64) -> Self {
        Self(value)
    }
}
impl Serialize for CapacityCount {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}
impl<'de> Deserialize<'de> for CapacityCount {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value.is_empty()
            || !value.bytes().all(|byte| byte.is_ascii_digit())
            || (value.len() > 1 && value.starts_with('0'))
        {
            return Err(serde::de::Error::custom(
                "capacity count must be canonical unsigned decimal text",
            ));
        }
        value.parse::<u64>().map(Self).map_err(|_| {
            serde::de::Error::custom("capacity count exceeds the unsigned 64-bit range")
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FilesystemCapacityRequest {
    pub path: FsPath,
}

/// Capacity of a shared filesystem, not Workdir usage or a per-Workspace quota.
/// Values for Workdirs on the same filesystem must not be summed. OS-reported
/// availability is not a write guarantee; quotas and concurrent use can still
/// prevent writes. Inode accounting is absent when the filesystem cannot report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FilesystemCapacityResult {
    pub path: FsPath,
    /// Epoch milliseconds restricted to JSON-safe integers; out-of-range clocks fail.
    #[schemars(range(max = 9_007_199_254_740_991_u64))]
    #[serde(
        serialize_with = "serialize_observed_at",
        deserialize_with = "deserialize_observed_at"
    )]
    pub observed_at_epoch_millis: u64,
    pub total_bytes: CapacityCount,
    pub free_bytes: CapacityCount,
    pub available_bytes: CapacityCount,
    pub inodes: Option<FilesystemInodes>,
}

const MAX_OBSERVED_AT_EPOCH_MILLIS: u64 = 9_007_199_254_740_991;

fn checked_observed_at(value: u128) -> std::io::Result<u64> {
    if value > u128::from(MAX_OBSERVED_AT_EPOCH_MILLIS) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "filesystem observation time exceeds the JSON-safe integer range",
        ));
    }
    Ok(value as u64)
}

fn serialize_observed_at<S: serde::Serializer>(
    value: &u64,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    checked_observed_at(u128::from(*value))
        .map_err(<S::Error as serde::ser::Error>::custom)?
        .serialize(serializer)
}

fn deserialize_observed_at<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u64, D::Error> {
    checked_observed_at(u128::from(u64::deserialize(deserializer)?))
        .map_err(<D::Error as serde::de::Error>::custom)
}

impl FilesystemCapacityResult {
    pub fn new(
        path: FsPath,
        observed_at_epoch_millis: u64,
        total_bytes: CapacityCount,
        free_bytes: CapacityCount,
        available_bytes: CapacityCount,
        inodes: Option<FilesystemInodes>,
    ) -> std::io::Result<Self> {
        let result = Self {
            path,
            observed_at_epoch_millis,
            total_bytes,
            free_bytes,
            available_bytes,
            inodes,
        };
        result.validate()?;
        Ok(result)
    }

    /// Also checked at the wire boundary because fields remain publicly constructible.
    pub fn validate(&self) -> std::io::Result<()> {
        checked_observed_at(u128::from(self.observed_at_epoch_millis)).map(|_| ())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FilesystemInodes {
    pub total: CapacityCount,
    pub free: CapacityCount,
}

fn convert_counts(
    path: FsPath,
    observed_at_epoch_millis: u64,
    fragment_bytes: u128,
    blocks: [u128; 3],
    inodes: Option<(u128, u128)>,
) -> std::io::Result<FilesystemCapacityResult> {
    let overflow = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "filesystem capacity exceeds the unsigned 64-bit range",
        )
    };
    let count = |value: u128| {
        u64::try_from(value)
            .map(CapacityCount::new)
            .map_err(|_| overflow())
    };
    let bytes = |blocks: u128| count(blocks.checked_mul(fragment_bytes).ok_or_else(overflow)?);
    FilesystemCapacityResult::new(
        path,
        observed_at_epoch_millis,
        bytes(blocks[0])?,
        bytes(blocks[1])?,
        bytes(blocks[2])?,
        inodes
            .map(|(total, free)| {
                Ok::<_, std::io::Error>(FilesystemInodes {
                    total: count(total)?,
                    free: count(free)?,
                })
            })
            .transpose()?,
    )
}

pub(crate) fn observe(
    file: &std::fs::File,
    path: FsPath,
) -> std::io::Result<FilesystemCapacityResult> {
    if !file.metadata()?.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "filesystem capacity requires an existing directory",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: file is a live pinned descriptor and stat points to writable
        // storage of the size required by fstatvfs. Read it only on success.
        if unsafe { libc::fstatvfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: successful fstatvfs initialized stat.
        let stat = unsafe { stat.assume_init() };
        let observed_at_epoch_millis = checked_observed_at(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| std::io::Error::other("filesystem observation clock precedes epoch"))?
                .as_millis(),
        )?;
        from_statvfs(path, observed_at_epoch_millis, &stat)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "filesystem capacity is unsupported on this platform",
        ))
    }
}

#[cfg(target_os = "linux")]
fn from_statvfs(
    path: FsPath,
    observed_at_epoch_millis: u64,
    stat: &libc::statvfs,
) -> std::io::Result<FilesystemCapacityResult> {
    // Filesystems without inode accounting report zero or all-ones counts.
    // Do not fabricate an inode budget for such filesystems.
    let inodes = if (stat.f_files == 0 && stat.f_ffree == 0)
        || (stat.f_files == libc::fsfilcnt_t::MAX && stat.f_ffree == libc::fsfilcnt_t::MAX)
    {
        None
    } else {
        Some((stat.f_files as u128, stat.f_ffree as u128))
    };
    convert_counts(
        path,
        observed_at_epoch_millis,
        stat.f_frsize as u128,
        [
            stat.f_blocks as u128,
            stat.f_bfree as u128,
            stat.f_bavail as u128,
        ],
        inodes,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capacity_counts_use_checked_decimal_strings_and_string_schema() {
        for value in [0, 9_007_199_254_740_993, u64::MAX] {
            let count = CapacityCount::new(value);
            let wire = serde_json::to_value(count).unwrap();
            assert_eq!(wire, serde_json::json!(value.to_string()));
            assert_eq!(
                serde_json::from_value::<CapacityCount>(wire).unwrap(),
                count
            );
        }
        for invalid in [
            serde_json::json!(1),
            serde_json::json!("-1"),
            serde_json::json!("00"),
            serde_json::json!("01"),
            serde_json::json!("012345"),
            serde_json::json!("+1"),
            serde_json::json!("1.0"),
            serde_json::json!(""),
            serde_json::json!("18446744073709551616"),
        ] {
            assert!(serde_json::from_value::<CapacityCount>(invalid).is_err());
        }
        let schema = serde_json::to_value(schemars::schema_for!(CapacityCount)).unwrap();
        assert_eq!(schema["type"], "string");
    }
    #[test]
    fn capacity_observation_time_matches_json_safe_schema_at_all_boundaries() {
        let schema = serde_json::to_value(schemars::schema_for!(FilesystemCapacityResult)).unwrap();
        assert_eq!(
            schema["properties"]["observed_at_epoch_millis"]["maximum"].as_f64(),
            Some(MAX_OBSERVED_AT_EPOCH_MILLIS as f64)
        );
        for timestamp in [0, MAX_OBSERVED_AT_EPOCH_MILLIS] {
            let result = convert_counts(FsPath::root(), timestamp, 4096, [1, 0, 0], None).unwrap();
            let wire = serde_json::to_value(&result).unwrap();
            assert_eq!(wire["observed_at_epoch_millis"], timestamp);
            assert_eq!(
                serde_json::from_value::<FilesystemCapacityResult>(wire).unwrap(),
                result
            );
            assert_eq!(
                checked_observed_at(u128::from(timestamp)).unwrap(),
                timestamp
            );
        }
        let mut wire = serde_json::json!({"path":"", "observed_at_epoch_millis":0, "total_bytes":"0", "free_bytes":"0", "available_bytes":"0", "inodes":null});
        for timestamp in [MAX_OBSERVED_AT_EPOCH_MILLIS + 1, u64::MAX] {
            assert!(
                FilesystemCapacityResult::new(
                    FsPath::root(),
                    timestamp,
                    0.into(),
                    0.into(),
                    0.into(),
                    None
                )
                .is_err()
            );
            assert!(convert_counts(FsPath::root(), timestamp, 4096, [1, 0, 0], None).is_err());
            assert!(checked_observed_at(u128::from(timestamp)).is_err());
            wire["observed_at_epoch_millis"] = serde_json::json!(timestamp);
            assert!(serde_json::from_value::<FilesystemCapacityResult>(wire.clone()).is_err());
            let mut mutated = convert_counts(FsPath::root(), 0, 1, [0, 0, 0], None).unwrap();
            mutated.observed_at_epoch_millis = timestamp;
            assert!(mutated.validate().is_err());
            assert!(serde_json::to_value(mutated).is_err());
        }
        assert!(checked_observed_at(u128::MAX).is_err());
    }

    #[test]
    fn conversion_preserves_zero_reserved_space_and_optional_inodes() {
        let result = convert_counts(FsPath::root(), 42, 4096, [100, 12, 0], None).unwrap();
        assert_eq!(result.total_bytes.get(), 409600);
        assert_eq!(result.free_bytes.get(), 49152);
        assert_eq!(result.available_bytes.get(), 0);
        assert_eq!(result.inodes, None);
        let result = convert_counts(FsPath::root(), 42, 4096, [0, 0, 0], Some((10, 0))).unwrap();
        assert_eq!(result.total_bytes.get(), 0);
        assert_eq!(result.inodes.unwrap().free.get(), 0);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn statvfs_conversion_distinguishes_inode_exhaustion_from_unavailable_accounting() {
        // SAFETY: Linux statvfs contains only integer fields; zero is valid for all.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        stat.f_frsize = 4096;
        stat.f_blocks = 10;
        stat.f_bfree = 2;
        let unavailable = from_statvfs(FsPath::root(), 42, &stat).unwrap();
        assert_eq!(unavailable.available_bytes.get(), 0);
        assert_eq!(unavailable.free_bytes.get(), 8192);
        assert_eq!(unavailable.inodes, None);
        stat.f_files = 100;
        let exhausted = from_statvfs(FsPath::root(), 42, &stat).unwrap();
        assert_eq!(
            exhausted.inodes,
            Some(FilesystemInodes {
                total: 100.into(),
                free: 0.into()
            })
        );
        stat.f_files = libc::fsfilcnt_t::MAX;
        stat.f_ffree = libc::fsfilcnt_t::MAX;
        assert_eq!(
            from_statvfs(FsPath::root(), 42, &stat).unwrap().inodes,
            None
        );
        stat.f_blocks = libc::fsblkcnt_t::MAX;
        assert_eq!(
            from_statvfs(FsPath::root(), 42, &stat).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
    #[test]
    fn conversion_rejects_byte_and_inode_overflow_without_saturation() {
        for (unit, blocks, inodes) in [
            (4096, [u64::MAX as u128, 0, 0], None),
            (u128::MAX, [2, 0, 0], None),
            (1, [0, 0, 0], Some((u64::MAX as u128 + 1, 0))),
        ] {
            assert_eq!(
                convert_counts(FsPath::root(), 42, unit, blocks, inodes)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );
        }
    }
}
