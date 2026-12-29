//! Supplemental authority rows for the combined SQLite import rehearsal.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use rusqlite::{Connection, OptionalExtension as _, params};
use server_api::{RuntimeEnrollmentIntent, RuntimePublicIdentityBundle, runtime_enrollment_id};
use ssh_key::{HashAlg, PrivateKey, private::Ed25519Keypair};

use crate::{
    auth::token_hash,
    store::runtime_enrollment_store::{intent_deadline, validate_new_intent},
};

pub(super) fn seed(db: &rusqlite::Connection) {
    let (admin_user, admin_account): (String, String) = db
        .query_row(
            "SELECT u.user_id,u.account_id FROM users u
             JOIN hosting_administrators h USING (user_id) WHERE u.handle='rehearsal-admin'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("combined rehearsal must already have its hosting administrator");
    seed_account_and_device(db, &admin_user);
    seed_passkey(db, &admin_user);
    seed_repository_access(db, &admin_account);
    seed_retained_ssh_create(db, &admin_account);
    seed_workspace_signing_history(db, &admin_account);
    seed_enrollment(db);
}

fn seed_account_and_device(db: &Connection, admin: &str) {
    const UNDELIVERED_TOKEN: &str = "synthetic-rehearsal-undelivered-token";

    db.execute_batch(
        "INSERT INTO accounts (account_id,kind,handle,display_name,created_at,updated_at)
         VALUES ('authority-other-account','user','rehearsal-invitee','Synthetic invitee',
                 '2025-01-01T00:00:00Z','2025-01-01T00:00:00Z');
         INSERT INTO users (user_id,account_id,handle,display_name,created_at,updated_at)
         VALUES ('authority-other-user','authority-other-account','rehearsal-invitee','Synthetic invitee',
                 '2025-01-01T00:00:00Z','2025-01-01T00:00:00Z');
         INSERT INTO user_activations (user_id,issuance_id,code_hash,expires_at,failed_attempts)
         VALUES ('authority-other-user','authority-activation','fixture-activation-hash',
                 '2025-01-01T00:10:00Z',3);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO api_tokens (token_id,token_hash,user_id,label,created_at,expires_at,revoked_at,last_used_at)
         VALUES ('authority-token-consumed',?1,?3,'Synthetic used token','2025-01-01T00:00:01Z',
                 '2025-01-01T01:00:00Z',NULL,'2025-01-01T00:01:00Z'),
                ('authority-token-undelivered',?2,?3,'Synthetic undelivered token','2025-01-01T00:00:01Z',
                 NULL,'2025-01-01T00:00:03Z',NULL)",
        params![token_hash("synthetic-rehearsal-consumed-token"), token_hash(UNDELIVERED_TOKEN), admin],
    )
    .unwrap();
    db.execute(
        "INSERT INTO browser_sessions (session_id,token_hash,user_id,created_at,expires_at,revoked_at)
         VALUES ('authority-browser-session',?1,?2,'2025-01-01T00:00:00Z',
                 '2025-01-01T01:00:00Z','2025-01-01T00:02:00Z')",
        params![token_hash("synthetic-rehearsal-browser-session"), admin],
    )
    .unwrap();

    // An unconsumed approval may only be imported after it expires. Its old
    // bearer must match the persisted digest, and must not be reissued.
    db.execute(
        "INSERT INTO device_login_flows VALUES
         ('authority-device-pending','PENDING','https://fixture.test/login/device','Synthetic CLI',
           NULL,NULL,NULL,'2025-01-01T00:00:00Z','2099-01-01T00:00:00.123456789Z',NULL,NULL),
         ('authority-device-erased','ERASED','https://fixture.test/login/device',NULL,
           NULL,NULL,NULL,'2025-01-01T00:00:00Z','2099-01-01T00:00:00Z',
           '2025-01-01T00:00:01Z','2025-01-01T00:00:02Z'),
         ('authority-device-consumed','LINKED','https://fixture.test/login/device',NULL,
           ?1,'authority-token-consumed',NULL,'2025-01-01T00:00:00Z','2099-01-01T00:00:00Z',
           '2025-01-01T00:00:01Z','2025-01-01T00:00:02Z'),
         ('authority-device-undelivered','UNDELIVERED','https://fixture.test/login/device',NULL,
           ?1,'authority-token-undelivered',?2,'2025-01-01T00:00:00Z','2025-01-01T00:10:00Z',
           '2025-01-01T00:00:01Z',NULL)",
        params![admin, UNDELIVERED_TOKEN],
    )
    .unwrap();
}

fn seed_passkey(db: &Connection, admin: &str) {
    // The credential insert initializes metadata. Only make this fixture's
    // generated reference deterministic; unrelated credentials stay untouched.
    db.execute(
        "INSERT INTO passkey_credentials
            (credential_id,user_id,public_key_cose,transports_json,sign_count,created_at,last_used_at)
         VALUES ('authority-passkey',?1,'fixture-cose',NULL,31,'2025-01-01T00:00:00Z','2025-01-01T00:02:00Z')",
        [admin],
    )
    .unwrap();
    db.execute_batch(
        "UPDATE passkey_metadata SET key_reference='authority-passkey-reference',
             normal_login_verified_at='2025-01-01T00:02:00Z' WHERE credential_id='authority-passkey';
         INSERT INTO auth_challenges
             (challenge_id,ceremony,challenge,user_id,rp_id,origin,state_json,expires_at,created_at,consumed_at)
         VALUES ('authority-login','passkey_login','fixture-login-value',NULL,'fixture.test','https://fixture.test',NULL,
                 '2099-01-01T00:00:00Z','2025-01-01T00:00:00Z',NULL);
         INSERT INTO passkey_addition_codes
             (user_id,issuance_id,code_hash,target_origin,rp_id,expires_at,failed_attempts)
         VALUES ('authority-other-user','authority-addition-locked','fixture-locked-addition-hash',
                 'https://fixture.test','fixture.test','2025-01-01T00:10:00Z',5);",
    )
    .unwrap();
    db.execute(
        r#"INSERT INTO auth_challenges
              (challenge_id,ceremony,challenge,user_id,rp_id,origin,state_json,expires_at,created_at,consumed_at)
           VALUES ('authority-registration','passkey_registration','fixture-registration-value',?1,'fixture.test',
                   'https://fixture.test','{  "target" : "対照" }','2025-01-01T00:10:00Z',
                   '2025-01-01T00:00:00Z','2025-01-01T00:01:00Z')"#,
        [admin],
    )
    .unwrap();
    db.execute(
        "INSERT INTO passkey_addition_codes
            (user_id,issuance_id,code_hash,target_origin,rp_id,expires_at,failed_attempts)
         VALUES (?1,'authority-addition','fixture-addition-hash','https://fixture.test',
                 'fixture.test','2099-01-01T00:00:00Z',2)",
        [admin],
    )
    .unwrap();
    // The older ceremony has been pruned; only its result and credential remain.
    db.execute(
        "INSERT INTO passkey_addition_receipts (challenge_id,credential_id,user_id,authentication_reference)
         VALUES ('authority-pruned-challenge','authority-passkey',?1,'authority-original-authentication')",
        [admin],
    )
    .unwrap();
}

fn seed_repository_access(db: &Connection, admin: &str) {
    // As in the Repository access rehearsal, retain a deleted credential's
    // legacy receipt without inventing a live credential or sealed key object.
    db.execute_batch(
        "INSERT INTO repository_secret_operations
             (workspace_id,operation_id,request_fingerprint,resource_kind,resource_id,result_operation_id,created_at)
         VALUES ('workspace','authority-ssh-delete','fixture-delete-intent','credential','authority-deleted-key',
                 'authority-ssh-delete','t1'),
                ('also-rehearsal','authority-ssh-host','fixture-host-intent','host_trust','authority-host',
                 'authority-ssh-host','t0');
         INSERT INTO repository_secret_legacy_receipts
             (workspace_id,operation_id,request_fingerprint,resource_kind,resource_id,legacy_result_counter,created_at)
         VALUES ('workspace','authority-ssh-delete','fixture-delete-intent','credential','authority-deleted-key',7,'t1');",
    )
    .unwrap();
    db.execute(
        "INSERT INTO repository_secret_audit_events
            (workspace_id,event_id,kind,resource_id,operation_id,actor_account_id,created_at)
         VALUES ('workspace','authority-delete-audit','credential_deleted','authority-deleted-key','authority-ssh-delete',?1,'t1'),
                ('also-rehearsal','authority-host-audit','host_trust_created','authority-host','authority-ssh-host',?1,'t0')",
        [admin],
    )
    .unwrap();

    // Host trust is public-only. Application validation can check the actual
    // key/fingerprint pair without an original Host secret master key or files.
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&[207; 32]));
    let public = key.public_key().to_openssh().unwrap();
    let fingerprint = key.public_key().fingerprint(HashAlg::Sha256).to_string();
    db.execute(
        "INSERT INTO repository_ssh_host_trusts
            (workspace_id,host_trust_id,hostname,port,key_algorithm,host_key,fingerprint,current_operation_id,created_at,updated_at)
         VALUES ('also-rehearsal','authority-host','authority-repository.example.test',2222,'ssh-ed25519',
                 ?1,?2,'authority-ssh-host','t0','t0')",
        params![public, fingerprint],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO repository_ssh_host_trust_keys
             (workspace_id,host_trust_id,operation_id,hostname,port,key_algorithm,host_key,fingerprint,created_at)
         SELECT workspace_id,host_trust_id,current_operation_id,hostname,port,key_algorithm,host_key,fingerprint,created_at
         FROM repository_ssh_host_trusts WHERE workspace_id='also-rehearsal' AND host_trust_id='authority-host';",
    )
    .unwrap();
}

fn seed_enrollment(db: &Connection) {
    // Use a saved clock, not the clock of the machine running the rehearsal.
    const CLOCK: i64 = 1_800_000_000;
    db.execute(
        "INSERT INTO runtime_enrollment_clock (workspace_id,observed_at_unix)
         VALUES ('workspace',?1),('also-rehearsal',2000000000)",
        [CLOCK],
    )
    .unwrap();
    let workspace_key_id: String = db
        .query_row(
            "SELECT key_id FROM workspace_signing_identities WHERE workspace_id='workspace' AND state='active'",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
        // The archived intent may outlive its signer. Do not provision material.
        .unwrap_or_else(|| "WK-authority-former".into());
    for (runtime, seed, state, binding) in [
        ("authority-pending-runtime", 41, "pending", None),
        (
            "authority-retired-runtime",
            42,
            "approved",
            Some("authority-retired-binding"),
        ),
        ("authority-rejected-runtime", 43, "rejected", None),
        ("authority-expired-runtime", 44, "expired", None),
    ] {
        let key = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
        let requested = if state == "expired" {
            CLOCK - server_api::RUNTIME_ENROLLMENT_LIFETIME_SECONDS
        } else {
            CLOCK
        };
        let intent = RuntimeEnrollmentIntent {
            workspace_id: "workspace".into(),
            workspace_key_id: workspace_key_id.clone(),
            requested_at: chrono::DateTime::from_timestamp(requested, 0)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            public_bundle: RuntimePublicIdentityBundle {
                identity_id: runtime.into(),
                public_key: format!(
                    "yoi-ed25519-pub:v1:{}",
                    URL_SAFE_NO_PAD.encode(key.public_key().as_ref())
                ),
            },
            endpoint: "https://authority-runtime.example.test".into(),
            display_name: None,
        };
        let expires = if state == "pending" {
            validate_new_intent(&intent, CLOCK).unwrap()
        } else {
            intent_deadline(&intent).unwrap()
        };
        // Approval can outlive its exact binding. No row in this seed creates,
        // updates, or revives Runtime trust or changes a consumed JTI.
        db.execute(
            "INSERT INTO runtime_enrollments
                (workspace_id,enrollment_id,expires_at_unix,intent_json,state,binding_id)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                intent.workspace_id,
                runtime_enrollment_id(&intent),
                expires,
                serde_json::to_string_pretty(&intent).unwrap(),
                state,
                binding,
            ],
        )
        .unwrap();
    }
}

fn seed_workspace_signing_history(db: &Connection, admin: &str) {
    // Only offline catalog metadata; no private key is saved, read or used.
    let key = Ed25519KeyPair::from_seed_unchecked(&[54; 32]).unwrap();
    let public = format!(
        "yoi-ed25519-pub:v1:{}",
        URL_SAFE_NO_PAD.encode(key.public_key().as_ref())
    );
    let fingerprint = crate::workspace_signing_identity::public_key_fingerprint(&public).unwrap();
    db.execute(
        "INSERT INTO workspace_signing_identities VALUES
        ('workspace','WK-fixture','ed25519',?1,?2,'fixture-signer-ref','active','t0','t1','t1')",
        params![public, fingerprint],
    )
    .unwrap();
    db.execute("INSERT INTO workspace_signing_identity_provisioning_operations VALUES
        ('fixture-signing-provision','fixture-signing-fp','existing_workspace','workspace','WK-fixture','fixture-signer-ref',?1,'completed','t0','t1')", [admin]).unwrap();
    db.execute(
        "INSERT INTO workspace_signing_identity_audit VALUES
        ('fixture-signing-audit','workspace','WK-fixture','provisioned',?1,?2,'t1')",
        params![fingerprint, admin],
    )
    .unwrap();
    db.execute(
        "INSERT INTO workspace_members VALUES ('workspace','authority-other-account','grant-01')",
        [],
    )
    .unwrap();
}

fn seed_retained_ssh_create(db: &Connection, admin: &str) {
    use crate::{SqliteWorkspaceStore, repository_access::RepositorySecretService};
    use server_api::{GenerateRepositorySshCredentialRequest, PutRepositorySshHostTrustRequest};
    use std::{path::Path, sync::Arc};

    // Same synthetic Host and original sealed bytes as the SSH import fixture.
    // Nothing opens a checkout or contacts the reserved .invalid endpoint.
    let source = Path::new(db.path().unwrap());
    let store = Arc::new(SqliteWorkspaceStore::open(source).unwrap());
    let ssh = RepositorySecretService::open(store, source).unwrap();
    ssh.generate_credential(
        "workspace",
        GenerateRepositorySshCredentialRequest {
            operation_id: "rehearsal-ssh-key-version".into(),
            credential_id: "rehearsal-ssh-key".into(),
            name: "Synthetic SSH key".into(),
        },
        admin,
    )
    .unwrap();
    let before = ssh
        .credential_public_key("workspace", "rehearsal-ssh-key")
        .unwrap()
        .unwrap();
    ssh.put_host_trust(
        "workspace",
        PutRepositorySshHostTrustRequest {
            operation_id: "rehearsal-ssh-trust-version".into(),
            host_trust_id: "rehearsal-ssh-trust".into(),
            hostname: "rehearsal-ssh.example.invalid".into(),
            port: 2222,
            host_key: before.public_key,
            expected_fingerprint: None,
        },
        admin,
    )
    .unwrap();
    let fingerprint = before.public_key_fingerprint;
    db.execute_batch("INSERT INTO repositories
        (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
        VALUES ('workspace','rehearsal-ssh-repo','rehearsal-ssh-repo','git',
            'ssh://git@rehearsal-ssh.example.invalid/repo','t0','t0',
            'ssh','ssh://git@rehearsal-ssh.example.invalid/repo','rehearsal-ssh-source');").unwrap();
    let tx = db.unchecked_transaction().unwrap();
    tx.execute("INSERT INTO workdir_create_operations
        (workspace_id,operation_id,request_fingerprint,repository_id,resolved_runtime_id,
         config_projection_digest,working_directory_id,state,created_at,updated_at,source_kind,
         source_uri,source_fingerprint,credential_id,credential_fingerprint,host_trust_id,
         host_trust_fingerprint,repository_access_mode)
        VALUES ('workspace','rehearsal-ssh-create','rehearsal-ssh-intent','rehearsal-ssh-repo','external',
            'rehearsal-ssh-config','rehearsal-ssh-dir','pending','t0','t0','ssh',
            'ssh://git@rehearsal-ssh.example.invalid/repo','rehearsal-ssh-source',
            'rehearsal-ssh-key',?1,'rehearsal-ssh-trust',?1,'read_only')", [&fingerprint]).unwrap();
    tx.execute(
        "INSERT INTO workdir_create_credential_candidates VALUES
        ('workspace','rehearsal-ssh-create',0,'primary','rehearsal-ssh-key',?1)",
        [&fingerprint],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO workdir_create_credential_retentions VALUES
        ('workspace','rehearsal-ssh-create',0,'rehearsal-ssh-key',?1,'rehearsal-ssh-key-version')",
        [&fingerprint],
    )
    .unwrap();
    tx.commit().unwrap();
}
