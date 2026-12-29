//! Direct authority checks for synthetic SQLite/PG catalog import and JTI cutoff
//! decisions, without starting the HTTP Server or Runtime.

use super::{endpoint, pg_fixture::PgFixture};
use crate::{
    ControlPlaneStore, SqliteWorkspaceStore, WorkspaceRecord,
    server::ServerConfig,
    store::{
        WorkspaceBootstrapRecord, WorkspaceRuntimeAuthenticationMode, WorkspaceRuntimeBinding,
    },
    worker_source::runtime_request::{
        OpenCatalog, PostgresCatalog, RuntimeProofStorage,
        verify_runtime_request_source_proof_with_clock,
        verify_runtime_request_source_proof_with_store,
    },
    workspace_signing_identity::{
        InMemoryWorkspaceSigningMaterialStore, WorkspaceSigningIdentityService,
    },
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, backup::Backup};
use std::{path::Path, sync::Arc, time::Duration};
use tokio_postgres::{Client, NoTls};
use worker_runtime::auth::{
    BACKEND_RESOURCE_FETCH_PERMISSION, RuntimeIdentityMaterial, RuntimeRequestSourceClaims,
    RuntimeRequestSourceSigner, decode_runtime_request_source_claims, request_body_digest,
};

const WORKSPACE: &str = "jti-cutover-workspace";
const RUNTIME: &str = "jti-cutover-runtime";
const AUDIENCE: &str = "http://127.0.0.1:18888";
const PATH: &str = "/api/w/jti-cutover-workspace/runtime-config?profile=builtin%3Acoder";
const METHOD: &str = "GET";
const PERMISSION: &str = BACKEND_RESOURCE_FETCH_PERMISSION;
const SOURCE_JTI: &str = "SELECT expires_at, consumed_at FROM worker_mutation_source_proof_jtis
    WHERE workspace_id = ?1 AND runtime_id = ?2 AND jti = ?3";
const TARGET_JTI: &str =
    "SELECT expires_at, consumed_at FROM yoi_catalog.worker_mutation_source_proof_jtis
    WHERE workspace_id = $1 AND runtime_id = $2 AND jti = $3";

type Receipt = (i64, String);

fn issue(identity: &RuntimeIdentityMaterial) -> (String, RuntimeRequestSourceClaims) {
    issue_at(identity, now())
}

fn issue_at(
    identity: &RuntimeIdentityMaterial,
    issued_at: i64,
) -> (String, RuntimeRequestSourceClaims) {
    let proof = RuntimeRequestSourceSigner::from_identity(identity)
        .issue(
            AUDIENCE, WORKSPACE, None, PERMISSION, METHOD, PATH, b"", issued_at, 120,
        )
        .unwrap();
    let claims = decode_runtime_request_source_claims(&proof).unwrap();
    (proof, claims)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn read_archive(path: &Path) -> Connection {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.execute_batch("PRAGMA query_only=ON; BEGIN").unwrap();
    db
}

async fn pg_receipt(db: &Client, jti: &str) -> Receipt {
    let row = db
        .query_one(TARGET_JTI, &[&WORKSPACE, &RUNTIME, &jti])
        .await
        .unwrap();
    (row.get(0), row.get(1))
}

fn bootstrap_sqlite(
    sqlite: &Arc<SqliteWorkspaceStore>,
    at: &str,
) -> (
    server_api::RequestActor,
    WorkspaceRecord,
    Arc<InMemoryWorkspaceSigningMaterialStore>,
) {
    let owner = sqlite
        .setup_hosting_admin("jti-cutover-owner", true)
        .unwrap()
        .user;
    let actor = server_api::RequestActor {
        account_id: owner.account_id.clone(),
        user_id: owner.user_id,
        handle: owner.handle,
        display_name: owner.display_name,
        auth_method: server_api::ActorAuthMethod::ApiToken,
    };
    let workspace = WorkspaceRecord {
        workspace_id: WORKSPACE.into(),
        display_name: "JTI cutover fixture".into(),
        owner_account_id: owner.account_id,
        state: "active".into(),
        created_at: at.into(),
        updated_at: at.into(),
    };
    let bootstrap = WorkspaceBootstrapRecord {
        operation_key: "jti-cutover-create".into(),
        request_fingerprint: "jti-cutover-bootstrap".into(),
        workspace: workspace.clone(),
        repository: None,
    };
    let materials = Arc::new(InMemoryWorkspaceSigningMaterialStore::default());
    let signing = WorkspaceSigningIdentityService::new(sqlite.clone(), materials.clone());
    let (activation, op) = signing
        .prepare_workspace_creation(
            &bootstrap.operation_key,
            &bootstrap.request_fingerprint,
            WORKSPACE,
            &actor.account_id,
        )
        .unwrap();
    sqlite
        .create_workspace_bootstrap(&bootstrap, &activation, &op)
        .unwrap();
    (actor, workspace, materials)
}

fn runtime_binding(identity: &RuntimeIdentityMaterial, at: &str) -> WorkspaceRuntimeBinding {
    WorkspaceRuntimeBinding {
        workspace_id: WORKSPACE.into(),
        runtime_id: RUNTIME.into(),
        display_name: "Synthetic Runtime".into(),
        base_url: "http://127.0.0.1:18889".into(),
        public_key: identity.public_key.clone(),
        public_key_fingerprint: String::new(),
        binding_id: String::new(),
        authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
        created_at: at.into(),
        updated_at: at.into(),
        revoked_at: None,
    }
}

#[tokio::test]
async fn signed_runtime_jti_cutoff_denials_do_not_require_a_receipt() {
    const ISSUED_AT: i64 = 1_700_000_000;
    let timestamp = |seconds| {
        chrono::DateTime::from_timestamp(seconds, 0)
            .unwrap()
            .to_rfc3339()
    };
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("cutoff.db");
    let sqlite = Arc::new(SqliteWorkspaceStore::open(&path).unwrap());
    let (actor, workspace, _) = bootstrap_sqlite(&sqlite, &timestamp(ISSUED_AT));
    let legacy = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
    let (_, binding) = sqlite
        .put_workspace_runtime_binding_key(
            runtime_binding(&legacy, &timestamp(ISSUED_AT)),
            None,
            &actor.account_id,
        )
        .unwrap();
    let config = ServerConfig {
        backend_base_url: Some(AUDIENCE.into()),
        database_path: path.clone(),
        data_root: scratch.path().into(),
        embedded_runtime_store_root: scratch.path().join("embedded"),
        ..ServerConfig::local_dev(scratch.path(), workspace)
    };
    let digest = request_body_digest(b"");
    let verify_at = async |proof: &str, at: i64| {
        verify_runtime_request_source_proof_with_clock(
            sqlite.clone(),
            &config,
            proof,
            WORKSPACE,
            PERMISSION,
            METHOD,
            PATH,
            &digest,
            &|| at,
        )
        .await
    };
    let receipt = |claims: &RuntimeRequestSourceClaims| -> Option<Receipt> {
        read_archive(&path)
            .query_row(
                SOURCE_JTI,
                [&WORKSPACE, &RUNTIME, claims.jti.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .unwrap()
    };

    let (proof, claims) = issue_at(&legacy, ISSUED_AT);
    let first = verify_at(&proof, ISSUED_AT).await.unwrap();
    assert_eq!(first.authentication_binding_id, binding.binding_id);
    let original_receipt = (claims.exp, timestamp(ISSUED_AT));
    assert_eq!(receipt(&claims), Some(original_receipt.clone()));
    // Verifier samples at exp and then one second earlier (skew/backstep).
    // In either order the still-effective replay row denies the request.
    for observed_now in [claims.exp, claims.exp - 1] {
        let denial = verify_at(&proof, observed_now).await.unwrap_err();
        assert_eq!(
            (denial.reason, denial.verification),
            ("replay", "request_verified")
        );
        assert_eq!(receipt(&claims), Some(original_receipt.clone()));
    }

    // A different, freshly signed request drives ordinary expiry cleanup. Trust
    // is unchanged, but the old receipt no longer exists at the first safe second.
    let cutoff = claims.exp + 1;
    let (retired_proof, retired_claims) = issue_at(&legacy, cutoff);
    assert_ne!(retired_claims.jti, claims.jti);
    let control = verify_at(&retired_proof, cutoff).await.unwrap();
    assert_eq!(control.authentication_binding_id, binding.binding_id);
    assert_eq!(
        receipt(&retired_claims),
        Some((retired_claims.exp, timestamp(cutoff)))
    );
    assert_eq!(receipt(&claims), None);
    let expired = verify_at(&proof, cutoff).await.unwrap_err();
    assert_eq!(
        (expired.reason, expired.verification),
        ("expired", "signature_verified")
    );
    assert_eq!(
        (expired.exp, expired.now, expired.time_delta_seconds),
        (Some(claims.exp), Some(cutoff), Some(1))
    );
    assert_eq!(receipt(&claims), None);

    // Exercise the supported retirement of a revoked binding in this throwaway
    // store. Keep the second proof inside its validity window so expiry cannot
    // explain either denial. Never restore the retired key.
    let revoked_at = cutoff + 1;
    let replaced_at = revoked_at + 1;
    assert!(retired_claims.iat <= revoked_at && replaced_at < retired_claims.exp);
    let (_, revoked) = sqlite
        .revoke_workspace_runtime_binding_key(
            WORKSPACE,
            RUNTIME,
            &binding.binding_id,
            &actor.account_id,
            &timestamp(revoked_at),
        )
        .unwrap();
    assert!(revoked.revoked_at.is_some());
    let denied = verify_at(&retired_proof, revoked_at).await.unwrap_err();
    assert_eq!(denied.reason, "runtime_trust_missing_or_revoked");
    assert_eq!(
        receipt(&retired_claims),
        Some((retired_claims.exp, timestamp(cutoff)))
    );
    assert!(
        sqlite
            .delete_workspace_runtime_binding(WORKSPACE, RUNTIME)
            .unwrap()
    );
    assert_eq!(receipt(&retired_claims), None);
    let denied = verify_at(&retired_proof, revoked_at).await.unwrap_err();
    assert_eq!(denied.reason, "runtime_trust_missing_or_revoked");
    assert_eq!(receipt(&retired_claims), None);

    let replacement = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
    let (_, replacement) = sqlite
        .put_workspace_runtime_binding_key(
            runtime_binding(&replacement, &timestamp(replaced_at)),
            None,
            &actor.account_id,
        )
        .unwrap();
    assert_ne!(
        replacement.public_key_fingerprint,
        binding.public_key_fingerprint
    );
    assert_ne!(replacement.binding_id, binding.binding_id);
    let denied = verify_at(&retired_proof, replaced_at).await.unwrap_err();
    assert_eq!(denied.reason, "invalid_signature");
    assert_eq!(receipt(&retired_claims), None);
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn signed_runtime_jti_remains_consumed_across_sqlite_catalog_import() {
    let mut fixture = PgFixture::start().await;
    let pg = fixture.config();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    let scratch = tempfile::tempdir_in(root).unwrap();
    let path = scratch.path().join("legacy.db");
    let archive = scratch.path().join("archive.db");
    let sqlite = Arc::new(SqliteWorkspaceStore::open(&path).unwrap());
    let at = crate::auth::now_rfc3339();
    let (actor, workspace, materials) = bootstrap_sqlite(&sqlite, &at);
    // The rehearsal importer requires at least one Ticket in the synthetic archive.
    sqlite.with_conn(|db| {
        db.execute("INSERT INTO typed_tickets
            (workspace_id, ticket_id, slug, title, status, kind, priority, workflow_state, workflow_state_explicit)
            VALUES (?1, 'fixture-ticket', 'fixture-ticket', 'Synthetic import sentinel', 'open', 'task', 'P2', 'open', 1)", [WORKSPACE])?;
        db.execute("INSERT INTO typed_ticket_events
            (workspace_id, ticket_id, event_index, event_ref, kind, at, body)
            VALUES (?1, 'fixture-ticket', -1, 'fixture-ticket:-1', 'comment', ?2, 'Synthetic import sentinel')", [WORKSPACE, &at])?;
        Ok(())
    }).unwrap();
    let legacy = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
    let binding = sqlite
        .put_workspace_runtime_binding_key(runtime_binding(&legacy, &at), None, &actor.account_id)
        .unwrap()
        .1;
    let config = ServerConfig {
        backend_base_url: Some(AUDIENCE.into()),
        database_path: path.clone(),
        data_root: scratch.path().into(),
        embedded_runtime_store_root: scratch.path().join("embedded"),
        ..ServerConfig::local_dev(scratch.path(), workspace)
    };
    let digest = request_body_digest(b"");
    let (proof, claims) = issue(&legacy);
    let verify_sqlite = || {
        verify_runtime_request_source_proof_with_store(
            sqlite.clone(),
            &config,
            &proof,
            WORKSPACE,
            PERMISSION,
            METHOD,
            PATH,
            &digest,
        )
    };
    let accepted = verify_sqlite().await.unwrap();
    assert_eq!(accepted.authentication_binding_id, binding.binding_id);
    assert_eq!(accepted.runtime_id, RUNTIME);
    let denied = verify_sqlite().await.unwrap_err();
    assert_eq!(
        (denied.reason, denied.verification),
        ("replay", "request_verified")
    );
    drop(sqlite);

    // No SQLite writers remain. Compare the same receipt in the source, the
    // closed SQLite backup and PG; do not synthesize or renew the receipt.
    let sqlite_receipt = |db: &Connection| -> Receipt {
        db.query_row(
            SOURCE_JTI,
            [&WORKSPACE, &RUNTIME, claims.jti.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    let (source_version, receipt) = {
        let source = read_archive(&path);
        crate::test_support::verify_current_sqlite_source(&source).unwrap();
        let source_version: i64 = source
            .query_row(
                "SELECT MAX(version) FROM __yoi_schema_migrations",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let receipt = sqlite_receipt(&source);
        assert_eq!(receipt.0, claims.exp);
        assert!(!receipt.1.is_empty());
        let mut target = Connection::open(&archive).unwrap();
        Backup::new(&source, &mut target)
            .unwrap()
            .run_to_completion(100, Duration::ZERO, None)
            .unwrap();
        target
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        (source_version, receipt)
    };
    {
        let sealed = read_archive(&archive);
        crate::test_support::verify_current_sqlite_source(&sealed).unwrap();
        assert_eq!(sqlite_receipt(&sealed), receipt);
    }
    println!(
        "SQLite v{source_version}: exact proof accepted and committed; duplicate reached replay; sealed backup matched"
    );

    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&pg))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, endpoint(&pg))
        .await
        .unwrap();
    let (observer, connection) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    observer
        .batch_execute("SET default_transaction_read_only = on; SET statement_timeout = '5s'")
        .await
        .unwrap();
    let target_version: i32 = observer
        .query_one(
            "SELECT schema_version FROM yoi_catalog.catalog_identity",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let catalog = PostgresCatalog::open(endpoint(&pg), OpenCatalog::Existing)
        .await
        .unwrap();
    assert_eq!(pg_receipt(&observer, &claims.jti).await, receipt);
    let verify_pg = |candidate| {
        catalog.verify_runtime_config_source(AUDIENCE, candidate, WORKSPACE, METHOD, PATH, &digest)
    };
    assert!(now() < claims.exp, "original proof expired during import");
    let quarantined = verify_pg(&proof).await.unwrap_err();
    assert_eq!(quarantined.reason, "runtime_trust_missing_or_revoked");

    // This storage-only assertion cannot be inferred from the trust denial.
    let check_at = now();
    assert!(check_at < claims.exp);
    assert!(
        !catalog
            .authority()
            .consume_jti(
                WORKSPACE,
                RUNTIME,
                &claims.jti,
                claims.exp.try_into().unwrap(),
                check_at.try_into().unwrap(),
                "2099-01-01T00:00:00Z",
            )
            .await
            .unwrap(),
        "PG accepted an unexpired migrated replay key"
    );
    assert_eq!(pg_receipt(&observer, &claims.jti).await, receipt);
    println!(
        "PG catalog v{target_version}: import and comparison passed; exact proof denied by quarantine; storage returned Ok(false) and retained the original receipt"
    );

    let current = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
    let replacement = catalog
        .replace_imported_runtime_key(
            WorkspaceRuntimeBinding {
                public_key: current.public_key.clone(),
                public_key_fingerprint: String::new(),
                binding_id: String::new(),
                updated_at: crate::auth::now_rfc3339(),
                ..binding.clone()
            },
            &binding.binding_id,
            &actor,
            materials.as_ref(),
        )
        .await
        .unwrap();
    assert_ne!(
        replacement.public_key_fingerprint,
        binding.public_key_fingerprint
    );
    assert_ne!(replacement.binding_id, binding.binding_id);
    assert!(
        now() < claims.exp,
        "original proof expired before supported reauthorization"
    );
    let stale_key = verify_pg(&proof).await.unwrap_err();
    assert_eq!(stale_key.reason, "invalid_signature");
    assert!(
        now() < claims.exp,
        "original proof expired during PG denial checks"
    );
    let (fresh, fresh_claims) = issue(&current);
    assert_ne!(fresh_claims.jti, claims.jti);
    let verified = verify_pg(&fresh).await.unwrap();
    assert_eq!(verified.runtime_id, RUNTIME);
    assert_eq!(verified.authentication_binding_id, replacement.binding_id);
    assert_eq!(
        pg_receipt(&observer, &fresh_claims.jti).await.0,
        fresh_claims.exp
    );
    assert_eq!(pg_receipt(&observer, &claims.jti).await, receipt);
    println!(
        "PG: supported owner CAS accepted fresh proof and committed its receipt; exact old proof denied by signature while unexpired"
    );

    // PostgreSQL admission is intentionally not a global prune. Exercise
    // the separate bounded maintenance operation at equality, after a
    // backstep, and then past expiry. Never present the proof after pruning.
    for (seconds, retained) in [
        (claims.exp, true),
        (claims.exp - 1, true),
        (claims.exp + 1, false),
    ] {
        let removed = catalog
            .authority()
            .prune_expired(seconds.try_into().unwrap(), 16)
            .await
            .unwrap();
        assert_eq!(removed == 0, retained, "maintenance sample {seconds}");
        let row = observer
            .query_opt(TARGET_JTI, &[&WORKSPACE, &RUNTIME, &claims.jti])
            .await
            .unwrap();
        let observed = row.map(|row| (row.get(0), row.get(1)));
        assert_eq!(
            observed,
            retained.then(|| receipt.clone()),
            "maintenance sample {seconds}"
        );
    }
    assert_eq!(sqlite_receipt(&read_archive(&archive)), receipt);
    println!(
        "PG: migrated JTI retained at equality and after a backstep; faster cleanup pruned it without altering the sealed archive"
    );

    drop(catalog);
    drop(observer);
    driver.await.unwrap().unwrap();
    fixture.stop();
}
