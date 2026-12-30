//! PostgreSQL persistence for Repository settings and imported unregistration receipts.
//! The caller owns the catalog transaction, its authorization, and commit.
use server_api::{RepositorySource, RepositorySourceKind};
#[cfg(unix)]
use server_api::{
    RepositoryUnregisterOutcome as UnregisterOutcome, UnregisterWorkspaceRepositoryRequest,
    UnregisterWorkspaceRepositoryResponse,
};
use tokio_postgres::{Row, Transaction};

use super::*;
use crate::repository_source::repository_source_fingerprint;

fn unavailable(_: tokio_postgres::Error) -> Error {
    // SQL errors can include row data, so do not expose their details.
    Error::DbExecutorUnavailable
}

/// The archive constraints bind the saved JSON identity to each receipt. Also
/// refuse a catalog with a retired identity present as a current registration.
/// A newer registration with the same key but a different ID is not a conflict.
#[cfg(unix)]
pub(crate) async fn validate_imported_repository_unregistration_receipts(
    tx: &Transaction<'_>,
) -> Result<()> {
    let reused = tx
        .query_one(
            "SELECT EXISTS (
                SELECT 1 FROM legacy_repository_unregistration_receipts r
                JOIN repositories p ON p.workspace_id = r.workspace_id
                                   AND p.repository_id = r.registration_id
             )",
            &[],
        )
        .await
        .map_err(unavailable)?
        .try_get::<_, bool>(0)
        .map_err(unavailable)?;
    if reused {
        return Err(Error::RegistryInconsistency(
            "PostgreSQL contains a current registration with an unregistered Repository identity"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(unix)]
impl crate::worker_source::PostgresCatalog {
    /// Resolve the existing unregistration contract from retained evidence only.
    pub(crate) async fn replay_repository_unregistration(
        &self,
        workspace: &str,
        key: &str,
        actor: &server_api::RequestActor,
        request: &UnregisterWorkspaceRepositoryRequest,
    ) -> Result<UnregisterWorkspaceRepositoryResponse> {
        // Reuse the locked current-owner check from Repository settings without
        // entering the SSH settings projection or touching provider state.
        self.repository_settings(workspace, actor, async |tx| {
            replay_repository_unregistration(tx, workspace, key, request).await
        })
        .await
        .map_err(|error| match error {
            Error::WorkspacePermissionDenied(_) => Error::WorkspacePermissionDenied(
                "ManageRepositories requires the current Workspace owner account".into(),
            ),
            other => other,
        })
    }
}

/// Replay only; the caller holds the current Workspace owner check in this
/// transaction. A miss or changed input never attempts new unregistration.
#[cfg(unix)]
async fn replay_repository_unregistration(
    tx: &Transaction<'_>,
    workspace: &str,
    key: &str,
    request: &UnregisterWorkspaceRepositoryRequest,
) -> Result<UnregisterWorkspaceRepositoryResponse> {
    server_api::validate_repository_key(key)
        .map_err(|error| Error::InvalidInput(error.to_string()))?;
    for (name, value) in [
        (
            "expected_registration_id",
            &request.expected_registration_id,
        ),
        ("operation_key", &request.operation_key),
    ] {
        if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
            return Err(Error::InvalidInput(format!(
                "{name} must contain 1..=128 non-control bytes"
            )));
        }
    }
    let saved = tx
        .query_opt(
            "SELECT repository_key, registration_id
             FROM legacy_repository_unregistration_receipts
             WHERE workspace_id = $1 AND operation_key = $2",
            &[&workspace, &request.operation_key],
        )
        .await
        .map_err(unavailable)?;
    let exact = if let Some(row) = saved {
        row.try_get::<_, &str>(0).map_err(unavailable)? == key
            && row.try_get::<_, &str>(1).map_err(unavailable)?
                == request.expected_registration_id.as_str()
    } else {
        false
    };
    Ok(UnregisterWorkspaceRepositoryResponse {
        workspace_id: workspace.into(),
        repository_key: key.into(),
        registration_id: request.expected_registration_id.clone(),
        operation_key: request.operation_key.clone(),
        outcome: if exact {
            UnregisterOutcome::Unregistered
        } else {
            UnregisterOutcome::Conflict
        },
        blockers: Vec::new(),
    })
}

pub(crate) async fn validate_repository_access_in_transaction(
    tx: &Transaction<'_>,
    workspace: &str,
    candidate: &EvaluatedConfigCandidate,
) -> Result<()> {
    project_access(tx, workspace, &candidate.evaluation)
        .await
        .map(|_| ())
}

/// Read and pin the public catalog references; never create a default key, open
/// a secret envelope, use a second connection, or probe the SSH endpoint here.
pub(crate) async fn project_access(
    tx: &Transaction<'_>,
    workspace: &str,
    evaluation: &config_source::EvaluationResult,
) -> Result<RepositoryAccessProjection> {
    let config = repository_access_source(evaluation)?;
    let mut bindings = Vec::with_capacity(config.repository_access.len());
    for (key, access) in config.repository_access {
        let access = access.ssh;
        access.validate_ids(&key)?;
        let source = tx
            .query_opt(
                "SELECT source_kind, source_uri, source_fingerprint FROM repositories
             WHERE workspace_id=$1 AND repository_key=$2 FOR SHARE",
                &[&workspace, &key],
            )
            .await
            .map_err(unavailable)?
            .map(|row| {
                let mut source = RepositorySource {
                    kind: RepositorySourceKind::parse(row.try_get::<_, &str>(0)?)
                        .unwrap_or(RepositorySourceKind::Invalid),
                    uri: row.try_get(1)?,
                };
                if repository_source_fingerprint(&source) != row.try_get::<_, &str>(2)? {
                    source.kind = RepositorySourceKind::Invalid;
                }
                Ok(source)
            })
            .transpose()
            .map_err(unavailable)?;
        let source = ssh_binding_source(&key, source)?;
        let status = tx
            .query_opt(
                "SELECT status FROM repository_ssh_credentials
             WHERE workspace_id=$1 AND credential_id=$2 FOR SHARE",
                &[&workspace, &access.credential],
            )
            .await
            .map_err(unavailable)?;
        access.validate_credential(
            status
                .as_ref()
                .map(|row| row.try_get(0))
                .transpose()
                .map_err(unavailable)?,
        )?;
        let trust = tx
            .query_opt(
                "SELECT hostname, port FROM repository_ssh_host_trusts
             WHERE workspace_id=$1 AND host_trust_id=$2 FOR SHARE",
                &[&workspace, &access.host_trust],
            )
            .await
            .map_err(unavailable)?;
        let trust = trust
            .as_ref()
            .map(|row| -> Result<(&str, u16)> {
                Ok((row.try_get(0).map_err(unavailable)?, port(row, 1)?))
            })
            .transpose()?;
        access.validate_host_trust(&key, &source, trust)?;
        bindings.push(access.into_binding(key));
    }
    Ok(RepositoryAccessProjection {
        workspace_id: workspace.to_owned(),
        projection_digest: evaluation.projection_digest.clone(),
        bindings,
    })
}

const CREDENTIAL_COLUMNS: &str = "workspace_id, credential_id, name, public_key_algorithm,
    public_key_fingerprint, current_operation_id, status, created_at, rotated_at";
const TRUST_COLUMNS: &str = "workspace_id, host_trust_id, hostname, port, key_algorithm,
    host_key, fingerprint, current_operation_id, created_at, updated_at";

fn port(row: &Row, index: usize) -> Result<u16> {
    let port = row.try_get::<_, i32>(index).map_err(unavailable)?;
    u16::try_from(port)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| {
            Error::RegistryInconsistency("Repository SSH host trust port is invalid".into())
        })
}

fn credential_row(
    row: &Row,
) -> std::result::Result<RepositorySshCredential, tokio_postgres::Error> {
    Ok(RepositorySshCredential {
        workspace_id: row.try_get(0)?,
        credential_id: row.try_get(1)?,
        name: row.try_get(2)?,
        public_key_algorithm: row.try_get(3)?,
        public_key_fingerprint: row.try_get(4)?,
        status: row.try_get(6)?,
        created_at: row.try_get(7)?,
        rotated_at: row.try_get(8)?,
        referenced_repositories: Vec::new(),
    })
}

fn trust_row(row: &Row) -> Result<RepositorySshHostTrust> {
    Ok(RepositorySshHostTrust {
        workspace_id: row.try_get(0).map_err(unavailable)?,
        host_trust_id: row.try_get(1).map_err(unavailable)?,
        hostname: row.try_get(2).map_err(unavailable)?,
        port: port(row, 3)?,
        key_algorithm: row.try_get(4).map_err(unavailable)?,
        host_key: row.try_get(5).map_err(unavailable)?,
        fingerprint: row.try_get(6).map_err(unavailable)?,
        created_at: row.try_get(8).map_err(unavailable)?,
        updated_at: row.try_get(9).map_err(unavailable)?,
        referenced_repositories: Vec::new(),
    })
}

async fn read_credential_row(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
) -> Result<Option<Row>> {
    tx.query_opt(
        &format!(
            "SELECT {CREDENTIAL_COLUMNS} FROM repository_ssh_credentials
        WHERE workspace_id=$1 AND credential_id=$2 FOR SHARE"
        ),
        &[&workspace, &id],
    )
    .await
    .map_err(unavailable)
}

pub(crate) async fn read_credential(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
) -> Result<Option<RepositorySshCredential>> {
    read_credential_row(tx, workspace, id)
        .await?
        .as_ref()
        .map(credential_row)
        .transpose()
        .map_err(unavailable)
}

pub(crate) async fn read_host_trust(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
) -> Result<Option<RepositorySshHostTrust>> {
    tx.query_opt(
        &format!(
            "SELECT {TRUST_COLUMNS} FROM repository_ssh_host_trusts
        WHERE workspace_id=$1 AND host_trust_id=$2 FOR SHARE"
        ),
        &[&workspace, &id],
    )
    .await
    .map_err(unavailable)?
    .as_ref()
    .map(trust_row)
    .transpose()
}

pub(crate) async fn list_credentials(
    tx: &Transaction<'_>,
    workspace: &str,
    projection: &RepositoryAccessProjection,
) -> Result<Vec<RepositorySshCredential>> {
    let mut records: Vec<_> = tx
        .query(
            &format!(
                "SELECT {CREDENTIAL_COLUMNS} FROM repository_ssh_credentials
        WHERE workspace_id=$1 ORDER BY credential_id"
            ),
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .iter()
        .map(credential_row)
        .collect::<std::result::Result<_, _>>()
        .map_err(unavailable)?;
    for record in &mut records {
        record.referenced_repositories = credential_references(projection, &record.credential_id);
    }
    Ok(records)
}

pub(crate) async fn list_host_trusts(
    tx: &Transaction<'_>,
    workspace: &str,
    projection: &RepositoryAccessProjection,
) -> Result<Vec<RepositorySshHostTrust>> {
    let mut records: Vec<_> = tx
        .query(
            &format!(
                "SELECT {TRUST_COLUMNS} FROM repository_ssh_host_trusts
        WHERE workspace_id=$1 ORDER BY host_trust_id"
            ),
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .iter()
        .map(trust_row)
        .collect::<Result<_>>()?;
    for record in &mut records {
        record.referenced_repositories = host_trust_references(projection, &record.host_trust_id);
    }
    Ok(records)
}

/// Serialize only competing operation IDs or resource IDs (including creates
/// that do not yet have a row). Take operation before resource consistently.
async fn lock_setup(
    tx: &Transaction<'_>,
    workspace: &str,
    operation: &str,
    kind: &str,
    id: &str,
) -> Result<()> {
    let exists = tx
        .query_opt(
            "SELECT 1 FROM workspaces WHERE workspace_id=$1 FOR KEY SHARE",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?;
    if exists.is_none() {
        return Err(Error::WorkspaceIdMismatch);
    }
    for (namespace, value) in [("operation", operation), (kind, id)] {
        let key = format!(
            "yoi:repository-secret:{}:{workspace}:{namespace}:{value}",
            workspace.len()
        );
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&key],
        )
        .await
        .map_err(unavailable)?;
    }
    Ok(())
}

struct SetupOperation<'a> {
    workspace: &'a str,
    operation: &'a str,
    kind: &'static str,
    id: &'a str,
    fingerprint: &'a str,
}

impl SetupOperation<'_> {
    async fn replay(&self, tx: &Transaction<'_>, request: LegacySecretRequest<'_>) -> Result<bool> {
        let Some(row) = tx.query_opt(
            "SELECT request_fingerprint, resource_kind, resource_id FROM repository_secret_operations
             WHERE workspace_id=$1 AND operation_id=$2",
            &[&self.workspace, &self.operation],
        ).await.map_err(unavailable)? else { return Ok(false); };
        let fingerprint: &str = row.try_get(0).map_err(unavailable)?;
        if row.try_get::<_, &str>(1).map_err(unavailable)? == self.kind
            && row.try_get::<_, &str>(2).map_err(unavailable)? == self.id
        {
            if fingerprint == self.fingerprint {
                return Ok(true);
            }
            let evidence = tx
                .query_opt(
                    "SELECT request_fingerprint, mutation_kind, legacy_expected_counter::bigint,
                        expected_operation_id, expected_key_fingerprint
                 FROM repository_secret_legacy_receipts
                 WHERE workspace_id=$1 AND operation_id=$2 AND resource_id=$3",
                    &[&self.workspace, &self.operation, &self.id],
                )
                .await
                .map_err(unavailable)?
                .map(|r| {
                    Ok((
                        r.try_get(0)?,
                        r.try_get(1)?,
                        r.try_get(2)?,
                        r.try_get(3)?,
                        r.try_get(4)?,
                    ))
                })
                .transpose()
                .map_err(unavailable)?;
            if matches_legacy_secret_evidence(evidence, self.id, fingerprint, request) {
                return Ok(true);
            }
        }
        Err(Error::WorkspaceConfigConflict(
            "Repository secret operation id was reused with different input or lacks legacy replay evidence; recover committed status with operation_status, never reexecute".into(),
        ))
    }

    async fn record(&self, tx: &Transaction<'_>, event: &str, actor: &str, at: &str) -> Result<()> {
        tx.execute(
            "INSERT INTO repository_secret_operations (workspace_id, operation_id, request_fingerprint,
                resource_kind, resource_id, result_operation_id, created_at) VALUES ($1,$2,$3,$4,$5,$2,$6)",
            &[&self.workspace, &self.operation, &self.fingerprint, &self.kind, &self.id, &at],
        ).await.map_err(unavailable)?;
        let event_id = format!("repo-secret-audit-{}", uuid::Uuid::now_v7());
        tx.execute(
            "INSERT INTO repository_secret_audit_events (workspace_id, event_id, kind, resource_id,
                operation_id, actor_account_id, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7)",
            &[
                &self.workspace,
                &event_id,
                &event,
                &self.id,
                &self.operation,
                &actor,
                &at,
            ],
        )
        .await
        .map_err(unavailable)?;
        Ok(())
    }
}

pub(crate) async fn create_credential(
    tx: &Transaction<'_>,
    protection: &RepositorySecretProtection,
    workspace: &str,
    request: CreateRepositorySshCredentialRequest,
    actor: &str,
) -> Result<RepositorySshCredential> {
    let operation = validate_identifier("operation_id", &request.operation_id)?;
    let id = validate_identifier("credential_id", &request.credential_id)?;
    let name = normalize_name(&request.name)?;
    let parsed = parse_private_key(&request.private_key, request.passphrase.as_deref())?;
    let fingerprint = credential_fingerprint(
        "create",
        &id,
        &name,
        "",
        &request.private_key,
        request.passphrase.as_deref(),
    );
    let receipt = SetupOperation {
        workspace,
        operation: &operation,
        kind: "credential",
        id: &id,
        fingerprint: &fingerprint,
    };
    lock_setup(tx, workspace, &operation, receipt.kind, &id).await?;
    let legacy = LegacySecretRequest::Credential {
        mutation_kind: "credential_created",
        name: &name,
        expected_key: None,
        private_key: &request.private_key,
        passphrase: request.passphrase.as_deref(),
    };
    if receipt.replay(tx, legacy).await? {
        return read_credential(tx, workspace, &id).await?.ok_or_else(|| Error::RegistryInconsistency(
            "Repository secret operation is committed but its credential was removed; recover operation_status, never reexecute".into(),
        ));
    }
    if read_credential(tx, workspace, &id).await?.is_some() {
        return Err(access_failure(
            AccessOperation::CreateCredential,
            AccessReason::CredentialAlreadyExists,
            Error::WorkspaceConfigConflict(format!(
                "Repository SSH credential `{id}` already exists"
            )),
        ));
    }
    // The PG driver receives only already-sealed envelopes, never input material.
    let private = protection.seal(
        workspace,
        &id,
        &operation,
        "private_key",
        request.private_key.as_bytes(),
    )?;
    let passphrase = request
        .passphrase
        .as_ref()
        .map(|value| protection.seal(workspace, &id, &operation, "passphrase", value.as_bytes()))
        .transpose()?;
    let at = now();
    let row = tx.query_one(&format!("INSERT INTO repository_ssh_credentials (
        workspace_id, credential_id, name, public_key_algorithm, public_key_fingerprint, current_operation_id,
        status, created_at, rotated_at) VALUES ($1,$2,$3,$4,$5,$6,'active',$7,NULL) RETURNING {CREDENTIAL_COLUMNS}"),
        &[&workspace, &id, &name, &parsed.algorithm, &parsed.fingerprint, &operation, &at],
    ).await.map_err(unavailable)?;
    tx.execute(
        "INSERT INTO repository_ssh_credential_keys (workspace_id, credential_id, operation_id,
            public_key_algorithm, public_key_fingerprint, created_at) VALUES ($1,$2,$3,$4,$5,$6)",
        &[
            &workspace,
            &id,
            &operation,
            &parsed.algorithm,
            &parsed.fingerprint,
            &at,
        ],
    )
    .await
    .map_err(unavailable)?;
    for (purpose, secret) in [
        ("private_key", Some(&private)),
        ("passphrase", passphrase.as_ref()),
    ] {
        if let Some(secret) = secret {
            tx.execute("INSERT INTO server_secret_objects (workspace_id, secret_id, operation_id, purpose,
                encryption_algorithm, nonce, ciphertext, created_at) VALUES ($1,$2,$3,$4,'aes-256-gcm-v1',$5,$6,$7)",
                &[&workspace, &id, &operation, &purpose, &secret.nonce.as_slice(), &secret.ciphertext, &at],
            ).await.map_err(unavailable)?;
        }
    }
    receipt.record(tx, "credential_created", actor, &at).await?;
    credential_row(&row).map_err(unavailable)
}

pub(crate) async fn generate_credential(
    tx: &Transaction<'_>,
    protection: &RepositorySecretProtection,
    workspace: &str,
    request: GenerateRepositorySshCredentialRequest,
    actor: &str,
) -> Result<RepositorySshCredential> {
    let operation_id = validate_identifier("operation_id", &request.operation_id)?;
    let credential_id = validate_identifier("credential_id", &request.credential_id)?;
    let name = normalize_name(&request.name)?;
    let private_key = protection.generated_ed25519_private_key(
        workspace,
        &operation_id,
        &credential_id,
        &format!("create\0{name}"),
    )?;
    create_credential(
        tx,
        protection,
        workspace,
        CreateRepositorySshCredentialRequest {
            operation_id,
            credential_id,
            name,
            private_key,
            passphrase: None,
        },
        actor,
    )
    .await
}

pub(crate) async fn ensure_workspace_default_credential(
    tx: &Transaction<'_>,
    protection: &RepositorySecretProtection,
    workspace: &str,
) -> Result<RepositorySshCredential> {
    let id = WORKSPACE_DEFAULT_REPOSITORY_SSH_CREDENTIAL_ID;
    let operation = WORKSPACE_DEFAULT_REPOSITORY_SSH_OPERATION_ID;
    lock_setup(tx, workspace, operation, "credential", id).await?;
    if let Some(record) = read_credential(tx, workspace, id).await? {
        return Ok(record);
    }
    generate_credential(
        tx,
        protection,
        workspace,
        GenerateRepositorySshCredentialRequest {
            operation_id: operation.into(),
            credential_id: id.into(),
            name: WORKSPACE_DEFAULT_REPOSITORY_SSH_NAME.into(),
        },
        "workspace-system",
    )
    .await
}

pub(crate) async fn credential_public_key(
    tx: &Transaction<'_>,
    protection: &RepositorySecretProtection,
    workspace: &str,
    id: &str,
) -> Result<Option<RepositorySshPublicKey>> {
    let id = validate_identifier("credential_id", id)?;
    let Some(row) = read_credential_row(tx, workspace, &id).await? else {
        return Ok(None);
    };
    let record = credential_row(&row).map_err(unavailable)?;
    let operation: &str = row.try_get(5).map_err(unavailable)?;
    let mut private = None;
    let mut passphrase = None;
    for row in tx
        .query(
            "SELECT purpose, encryption_algorithm, nonce, ciphertext FROM server_secret_objects
        WHERE workspace_id=$1 AND secret_id=$2 AND operation_id=$3",
            &[&workspace, &id, &operation],
        )
        .await
        .map_err(unavailable)?
    {
        let secret = decode_secret_envelope(
            row.try_get(1).map_err(unavailable)?,
            row.try_get(2).map_err(unavailable)?,
            row.try_get(3).map_err(unavailable)?,
        )?;
        match row.try_get::<_, &str>(0).map_err(unavailable)? {
            "private_key" => private = Some(secret),
            "passphrase" => passphrase = Some(secret),
            _ => {
                return Err(Error::RegistryInconsistency(
                    "Repository secret envelope has invalid purpose".into(),
                ));
            }
        }
    }
    let private =
        private.ok_or_else(|| Error::Store("credential private key is missing".into()))?;
    protection
        .public_key(workspace, record, operation, private, passphrase)
        .map(Some)
}

pub(crate) async fn put_host_trust(
    tx: &Transaction<'_>,
    workspace: &str,
    request: PutRepositorySshHostTrustRequest,
    actor: &str,
) -> Result<RepositorySshHostTrust> {
    let operation = validate_identifier("operation_id", &request.operation_id)?;
    let id = validate_identifier("host_trust_id", &request.host_trust_id)?;
    let expected = request.expected_fingerprint.as_deref();
    if let Some(expected) = expected {
        validate_key_fingerprint(expected)?;
    }
    let hostname = normalize_hostname(&request.hostname)?;
    if request.port == 0 {
        return Err(Error::InvalidInput(
            "SSH host trust port must be non-zero".into(),
        ));
    }
    let parsed = parse_host_key(&request.host_key)?;
    let fingerprint = host_operation_fingerprint(&request, &hostname, &parsed.fingerprint);
    let receipt = SetupOperation {
        workspace,
        operation: &operation,
        kind: "host_trust",
        id: &id,
        fingerprint: &fingerprint,
    };
    lock_setup(tx, workspace, &operation, receipt.kind, &id).await?;
    let legacy = LegacySecretRequest::Host {
        hostname: &hostname,
        port: request.port,
        key_fingerprint: &parsed.fingerprint,
        expected_key: expected,
    };
    let replay = receipt.replay(tx, legacy).await?;
    let conflict = || {
        access_failure(
            AccessOperation::PutHostTrust,
            AccessReason::HostTrustObservationChanged,
            Error::WorkspaceConfigConflict(format!(
                "host trust `{id}` create/update operation precondition failed"
            )),
        )
    };
    if replay {
        return read_host_trust(tx, workspace, &id).await?.ok_or_else(|| Error::RegistryInconsistency(
            "Repository host trust operation is committed but its resource was removed; recover operation_status, never reexecute".into(),
        ));
    }
    let at = now();
    let port = i32::from(request.port);
    let (row, event) = if let Some(expected) = expected {
        let row = tx.query_opt(&format!("UPDATE repository_ssh_host_trusts SET hostname=$3, port=$4,
                key_algorithm=$5, host_key=$6, fingerprint=$7, current_operation_id=$8, updated_at=$9
                WHERE workspace_id=$1 AND host_trust_id=$2 AND fingerprint=$10 RETURNING {TRUST_COLUMNS}"),
            &[&workspace, &id, &hostname, &port, &parsed.algorithm, &parsed.canonical_key, &parsed.fingerprint, &operation, &at, &expected],
        ).await.map_err(unavailable)?;
        (row, "host_trust_rotated")
    } else {
        let row = tx.query_opt(&format!("INSERT INTO repository_ssh_host_trusts (workspace_id, host_trust_id,
                hostname, port, key_algorithm, host_key, fingerprint, current_operation_id, created_at, updated_at)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$9) ON CONFLICT (workspace_id, host_trust_id) DO NOTHING
                RETURNING {TRUST_COLUMNS}"),
            &[&workspace, &id, &hostname, &port, &parsed.algorithm, &parsed.canonical_key, &parsed.fingerprint, &operation, &at],
        ).await.map_err(unavailable)?;
        (row, "host_trust_created")
    };
    let row = row.ok_or_else(conflict)?;
    tx.execute("INSERT INTO repository_ssh_host_trust_keys (workspace_id, host_trust_id, operation_id, hostname,
        port, key_algorithm, host_key, fingerprint, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        &[&workspace, &id, &operation, &hostname, &port, &parsed.algorithm, &parsed.canonical_key, &parsed.fingerprint, &at],
    ).await.map_err(unavailable)?;
    receipt.record(tx, event, actor, &at).await?;
    trust_row(&row)
}

/// Settings projections use the same evaluated source and digest checks as the
/// SQLite settings path, but do not provision a key as an implicit side effect.
pub(crate) async fn project_state(
    tx: &Transaction<'_>,
    workspace: &str,
    state: &WorkspaceConfigState,
) -> Result<RepositoryAccessProjection> {
    if !state
        .contract
        .schema_bundle
        .contributions
        .iter()
        .any(|entry| entry.provider_id == "builtin:repository-access")
    {
        return Ok(RepositoryAccessProjection {
            workspace_id: workspace.to_owned(),
            projection_digest: state.projection_digest.clone(),
            bindings: Vec::new(),
        });
    }
    let evaluation = evaluate_workspace_config_state(state, state.contract.schema_bundle.clone())?;
    if evaluation.projection_digest != state.projection_digest {
        return Err(Error::RegistryInconsistency(format!(
            "Repository access projection digest mismatch for Workspace {workspace}"
        )));
    }
    project_access(tx, workspace, &evaluation).await
}

pub(crate) async fn operation_status(
    tx: &Transaction<'_>,
    workspace: &str,
    operation: &str,
) -> Result<Option<RepositorySecretOperationStatus>> {
    let operation_id = validate_identifier("operation_id", operation)?;
    let row = tx.query_opt(
        "SELECT o.resource_kind, o.resource_id, o.result_operation_id, o.created_at,
                l.operation_id, l.mutation_kind, l.legacy_expected_counter::bigint,
                l.expected_operation_id, l.expected_key_fingerprint,
                (SELECT min(kind) FROM repository_secret_audit_events a
                 WHERE a.workspace_id=o.workspace_id AND a.operation_id=o.operation_id HAVING count(*)=1)
         FROM repository_secret_operations o LEFT JOIN repository_secret_legacy_receipts l
           ON l.workspace_id=o.workspace_id AND l.operation_id=o.operation_id
         WHERE o.workspace_id=$1 AND o.operation_id=$2",
        &[&workspace, &operation_id],
    ).await.map_err(unavailable)?;
    row.map(|row| {
        let (mutation_kind, legacy_precondition_proven) = if row
            .try_get::<_, Option<&str>>(4)
            .map_err(unavailable)?
            .is_some()
        {
            let kind: Option<String> = row.try_get(5).map_err(unavailable)?;
            let counter: Option<i64> = row.try_get(6).map_err(unavailable)?;
            let prior: Option<&str> = row.try_get(7).map_err(unavailable)?;
            let key: Option<&str> = row.try_get(8).map_err(unavailable)?;
            let proven = match kind.as_deref() {
                Some("credential_created" | "host_trust_created") => counter == Some(0),
                Some(
                    "credential_rotated" | "host_trust_rotated" | "credential_deleted"
                    | "host_trust_deleted",
                ) => {
                    counter.is_some_and(|c| c > 0)
                        && prior.is_some_and(|p| !p.is_empty())
                        && key.is_some_and(|k| !k.is_empty())
                }
                _ => false,
            };
            (kind, Some(proven))
        } else {
            (row.try_get(9).map_err(unavailable)?, None)
        };
        Ok(RepositorySecretOperationStatus {
            operation_id,
            state: "committed".into(),
            resource_kind: row.try_get(0).map_err(unavailable)?,
            resource_id: row.try_get(1).map_err(unavailable)?,
            result_operation_id: row.try_get(2).map_err(unavailable)?,
            created_at: row.try_get(3).map_err(unavailable)?,
            mutation_kind,
            legacy_precondition_proven,
        })
    })
    .transpose()
}

#[cfg(test)]
#[path = "postgres_tests.rs"]
pub(crate) mod tests;
