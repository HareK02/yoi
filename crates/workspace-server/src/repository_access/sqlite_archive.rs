//! Guard offline admission without mutating the source or provisioning keys.

use super::{
    RepositorySecretProtection, master_key_from_bytes, master_key_path, parse_host_key,
    read_credential_row, read_sealed_secret,
};
use crate::{Error, Result, ServerConfig, workspace_drive_host::reject_symlink_ancestors};
use rusqlite::Connection;
use std::{path::Path, sync::Arc};

pub(crate) fn validate(conn: &Connection, data_root: Option<&Path>) -> Result<()> {
    // Current pointers are not foreign keys in either schema. A missing or
    // mismatched version/receipt cannot be repaired from the current view.
    for (sql, reason) in [
        (
            // Audit survives resource deletion. Missing receipts must not turn
            // an already accepted operation ID into a fresh admission.
            "SELECT EXISTS(SELECT 1 FROM main.repository_secret_audit_events a
               WHERE NOT EXISTS (SELECT 1 FROM main.repository_secret_operations o
                   WHERE (o.workspace_id,o.operation_id,o.resource_id)=(a.workspace_id,a.operation_id,a.resource_id)
                     AND o.resource_kind = CASE a.kind
                         WHEN 'credential_created' THEN 'credential'
                         WHEN 'credential_rotated' THEN 'credential'
                         WHEN 'credential_deleted' THEN 'credential'
                         WHEN 'host_trust_created' THEN 'host_trust'
                         WHEN 'host_trust_rotated' THEN 'host_trust'
                         WHEN 'host_trust_deleted' THEN 'host_trust'
                     END))",
            "SQLite Repository SSH audit lacks a matching operation receipt",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.repository_ssh_credentials c
               WHERE NOT EXISTS (SELECT 1 FROM main.repository_ssh_credential_keys k
                   WHERE (k.workspace_id,k.credential_id,k.operation_id,k.public_key_algorithm,k.public_key_fingerprint)
                       =(c.workspace_id,c.credential_id,c.current_operation_id,c.public_key_algorithm,c.public_key_fingerprint))
                  OR NOT EXISTS (SELECT 1 FROM main.repository_secret_operations o
                   WHERE (o.workspace_id,o.operation_id,o.resource_kind,o.resource_id)
                       =(c.workspace_id,c.current_operation_id,'credential',c.credential_id)
                     AND o.result_operation_id=c.current_operation_id))",
            "SQLite Repository SSH credential lacks a matching current version or operation",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.repository_ssh_host_trusts h
               WHERE NOT EXISTS (SELECT 1 FROM main.repository_ssh_host_trust_keys k
                   WHERE (k.workspace_id,k.host_trust_id,k.operation_id,k.hostname,k.port,k.key_algorithm,k.host_key,k.fingerprint)
                       =(h.workspace_id,h.host_trust_id,h.current_operation_id,h.hostname,h.port,h.key_algorithm,h.host_key,h.fingerprint))
                  OR NOT EXISTS (SELECT 1 FROM main.repository_secret_operations o
                   WHERE (o.workspace_id,o.operation_id,o.resource_kind,o.resource_id)
                       =(h.workspace_id,h.current_operation_id,'host_trust',h.host_trust_id)
                     AND o.result_operation_id=h.current_operation_id))",
            "SQLite Repository SSH host trust lacks a matching current version or operation",
        ),
    ] {
        if conn.query_row(sql, [], |row| row.get::<_, bool>(0))? {
            return Err(Error::Config(reason.into()));
        }
    }

    let mut hosts = conn.prepare(
        "SELECT key_algorithm,host_key,fingerprint FROM main.repository_ssh_host_trusts",
    )?;
    let mut hosts = hosts.query([])?;
    while let Some(row) = hosts.next()? {
        let (algorithm, key, fingerprint): (String, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?);
        let invalid = || Error::Config("SQLite Repository SSH host key identity mismatch".into());
        let parsed = parse_host_key(&key).map_err(|_| invalid())?;
        if parsed.algorithm != algorithm || parsed.fingerprint != fingerprint {
            return Err(invalid());
        }
    }

    // The old operation can pin a non-current version after rotation. Check
    // that exact sealed object (and its passphrase, if any) against that
    // version's identity, not the current credential pointer.
    let mut credentials = conn.prepare(
        "WITH versions AS (
             SELECT workspace_id, credential_id, current_operation_id AS operation_id
             FROM main.repository_ssh_credentials
             UNION
             SELECT workspace_id, credential_id, credential_operation_id
             FROM main.workdir_create_credential_retentions
         ) SELECT c.workspace_id,c.credential_id,c.name,k.public_key_algorithm,k.public_key_fingerprint,
                  k.operation_id,c.status,c.created_at,c.rotated_at
           FROM versions v JOIN main.repository_ssh_credentials c USING (workspace_id, credential_id)
           JOIN main.repository_ssh_credential_keys k USING (workspace_id, credential_id, operation_id)",
    )?;
    let mut credentials = credentials.query([])?;
    let Some(mut row) = credentials.next()? else {
        return Ok(());
    };
    let unavailable = || {
        Error::Config(
            "SQLite Repository SSH credentials require the original Host secret master key".into(),
        )
    };
    let database_path =
        ServerConfig::server_database_path_for_data_dir(data_root.ok_or_else(unavailable)?);
    let path = master_key_path(&database_path).map_err(|_| unavailable())?;
    reject_symlink_ancestors(path.parent().ok_or_else(unavailable)?).map_err(|_| unavailable())?;
    if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| {
        metadata.is_file() && metadata.len() == super::MASTER_KEY_BYTES as u64
    }) {
        return Err(unavailable());
    }
    let bytes = zeroize::Zeroizing::new(std::fs::read(&path).map_err(|_| unavailable())?);
    let protection = RepositorySecretProtection {
        master_key: Arc::new(master_key_from_bytes(&bytes).map_err(|_| unavailable())?),
    };
    loop {
        let credential = read_credential_row(row)?;
        let operation: String = row.get(5)?;
        let workspace = credential.workspace_id.clone();
        let invalid = || {
            Error::Config("SQLite Repository SSH current or retained key version could not be verified with the original Host key".into())
        };
        let read = |purpose| {
            read_sealed_secret(
                conn,
                &workspace,
                &credential.credential_id,
                &operation,
                purpose,
            )
            .map_err(|_| invalid())
        };
        let private = read("private_key")?.ok_or_else(invalid)?;
        let passphrase = read("passphrase")?;
        let algorithm = credential.public_key_algorithm.clone();
        let parsed = protection
            .public_key(&workspace, credential, &operation, private, passphrase)
            .map_err(|_| invalid())?;
        if parsed.public_key_algorithm != algorithm {
            return Err(invalid());
        }
        let Some(next) = credentials.next()? else {
            return Ok(());
        };
        row = next;
    }
}
