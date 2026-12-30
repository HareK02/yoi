//! Durable admission transfer for an in-place native Feature cutover. Both
//! managed authorities share the Host's physical root, but never its catalog.

use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

use feature_storage::HOST_CATALOG_TRANSFER_HEADER;
use serde::{Deserialize, Serialize};

use super::super::PgDatabaseIdentity;
use super::{CatalogEndpoint, HostFeaturePlacement, directory_identity};
use crate::{
    Error, Result, sqlite_import_files::sidecar, workspace_drive_host::reject_symlink_ancestors,
};

const MAX_RECORD: usize = 8192;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Destination {
    catalog: uuid::Uuid,
    socket_directory: String,
    port: u16,
    database: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIdentity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<Metadata> for FileIdentity {
    fn from(m: Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            size: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Handoff {
    placement: (String, String),
    destination: Destination,
    physical_database: PgDatabaseIdentity,
    original: [Option<FileIdentity>; 4],
    verified: bool,
}

fn reject(detail: &str) -> Error {
    Error::Config(format!(
        "native Feature storage Host catalog transfer: {detail}"
    ))
}

impl Destination {
    fn observe(endpoint: CatalogEndpoint<'_>) -> Result<Self> {
        endpoint.connection_config()?;
        Ok(Self {
            catalog: endpoint.catalog_id,
            socket_directory: directory_identity(endpoint.socket_dir)?,
            port: endpoint.port,
            database: endpoint.database.into(),
        })
    }
}

fn observe_file(path: &Path) -> Result<Option<FileIdentity>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && m.nlink() == 1 => Ok(Some(m.into())),
        Ok(_) => Err(reject("expected single-link regular SQLite files")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn observe_source(path: &Path) -> Result<[Option<FileIdentity>; 4]> {
    let original = observe_file(path)?.ok_or_else(|| reject("retained source is absent"))?;
    Ok([
        Some(original),
        observe_file(&sidecar(path, "-wal"))?,
        observe_file(&sidecar(path, "-shm"))?,
        observe_file(&sidecar(path, "-journal"))?,
    ])
}

impl Handoff {
    pub(super) fn prepare(
        host: &HostFeaturePlacement,
        endpoint: CatalogEndpoint<'_>,
        original: (u64, u64),
        physical_database: PgDatabaseIdentity,
    ) -> Result<Self> {
        let observed = observe_source(&host.legacy_catalog_path())?;
        if !observed[0]
            .as_ref()
            .is_some_and(|file| (file.device, file.inode) == original)
        {
            return Err(reject("retained source is not the captured inode"));
        }
        Ok(Self {
            placement: host.binding(),
            destination: Destination::observe(endpoint)?,
            physical_database,
            original: observed,
            verified: false,
        })
    }

    pub(super) fn read(host: &HostFeaturePlacement) -> Result<Option<Self>> {
        let path = host.storage.host_catalog_transfer_path();
        read_record(&path)
    }

    pub(super) fn physical_database(&self) -> PgDatabaseIdentity {
        self.physical_database
    }

    pub(super) fn allow_verification(&self, current: &Self) -> Result<()> {
        if self.placement != current.placement
            || self.destination != current.destination
            || self.original != current.original
        {
            return Err(reject(
                "saved transfer does not match the source, placement and PostgreSQL destination",
            ));
        }
        Ok(())
    }

    pub(super) fn require_ready(
        &self,
        host: &HostFeaturePlacement,
        endpoint: CatalogEndpoint<'_>,
    ) -> Result<()> {
        if !self.verified
            || self.destination != Destination::observe(endpoint)?
            || self.placement != host.binding()
        {
            return Err(reject(
                "no verified transfer for this PostgreSQL destination and placement",
            ));
        }
        self.check_source(host)
    }

    pub(super) fn check_source(&self, host: &HostFeaturePlacement) -> Result<()> {
        if self.original != observe_source(&host.legacy_catalog_path())? {
            return Err(reject("retained source or sidecar was replaced or changed"));
        }
        Ok(())
    }

    /// Called under the exclusive legacy lease, immediately before PG commit.
    /// A failure after publication leaves the old authority fenced, not restored.
    pub(super) fn reserve(&self, host: &HostFeaturePlacement) -> Result<()> {
        self.publish(host, false).map_err(|error| {
            reject(&format!(
                "reservation not confirmed; keep both Servers stopped and reconcile: {error}"
            ))
        })
    }

    /// Only the exact independently verified destination may unlock PG serving.
    /// Never remove the legacy fence, including on a lost COMMIT response.
    pub(super) fn finish(mut self, host: &HostFeaturePlacement) -> Result<()> {
        if Self::read(host)?.as_ref() != Some(&self) {
            return Err(reject(
                "saved reservation changed; keep both Servers stopped",
            ));
        }
        if !self.verified {
            self.verified = true;
            self.publish(host, true)?;
        }
        Ok(())
    }

    fn publish(&self, host: &HostFeaturePlacement, replace: bool) -> Result<()> {
        self.check_source(host)?;
        let path = host.storage.host_catalog_transfer_path();
        let dir = path.parent().expect("fixed transfer record path");
        reject_symlink_ancestors(dir)?;
        if !replace {
            match DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        reject_symlink_ancestors(dir)?;
        File::open(dir.parent().expect("Feature storage root"))?.sync_all()?;
        let mut data = HOST_CATALOG_TRANSFER_HEADER.as_bytes().to_vec();
        serde_json::to_writer(&mut data, self)
            .map_err(|_| reject("cannot encode transfer record"))?;
        if data.len() as u64 > MAX_RECORD as u64 {
            return Err(reject("transfer record is too large"));
        }
        let mut stage = tempfile::Builder::new()
            .prefix(".host-transfer-")
            .permissions(fs::Permissions::from_mode(0o600))
            .tempfile_in(dir)?;
        stage.write_all(&data)?;
        stage.as_file().sync_all()?;
        if replace {
            stage.persist(&path).map_err(|e| e.error)?;
        } else {
            stage.persist_noclobber(&path).map_err(|e| e.error)?;
        }
        File::open(dir)?.sync_all()?;
        Ok(())
    }
}

fn read_record(path: &Path) -> Result<Option<Handoff>> {
    reject_symlink_ancestors(path.parent().expect("fixed transfer record path"))?;
    let Some(observed) = observe_file(path)? else {
        return Ok(None);
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if FileIdentity::from(file.metadata()?) != observed || observed.size > MAX_RECORD as u64 {
        return Err(reject("invalid Host scope admission record"));
    }
    let mut data = String::new();
    file.take((MAX_RECORD + 1) as u64)
        .read_to_string(&mut data)?;
    if data.len() > MAX_RECORD || observe_file(path)?.as_ref() != Some(&observed) {
        return Err(reject("Host scope admission record changed"));
    }
    let json = data
        .strip_prefix(HOST_CATALOG_TRANSFER_HEADER)
        .ok_or_else(|| reject("existing Host scope admission record cannot be replaced"))?;
    serde_json::from_str(json)
        .map(Some)
        .map_err(|_| reject("invalid transfer record"))
}
