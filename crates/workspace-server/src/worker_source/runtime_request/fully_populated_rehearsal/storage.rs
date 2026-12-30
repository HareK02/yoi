//! Storage-side additions to the combined offline SQLite import fixture.

use rusqlite::{Connection, params};

const WORKSPACE: &str = "workspace";
const NOW: &str = "2026-01-01T00:00:00Z";

pub(super) fn seed(db: &Connection) {
    let (owner, worker): (String, String) = db
        .query_row(
            "SELECT w.owner_account_id, r.worker_id FROM workspaces w
             JOIN worker_create_reservations r USING (workspace_id)
             JOIN workspace_resource_keys k ON k.workspace_id=r.workspace_id
                AND k.resource_kind='worker' AND k.resource_key='W-1'
                AND k.resource_id=hex(r.runtime_id)||':'||hex(r.worker_id)
             WHERE w.workspace_id=?1 AND r.runtime_id='external'
                AND r.allocation_key='done' AND r.state='created'",
            [WORKSPACE],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("base rehearsal must supply the owner and W-1");

    seed_workspace_history(db, &owner, &worker);
    seed_launch_config_grants(db, &owner, &worker);
    seed_repository_workdirs(db, &owner, &worker);
    seed_external_workdirs(db, &owner, &worker);
    seed_feature_create(db, &owner);
    seed_removal_receipts(db, &worker);
    seed_worker_retention(db, &worker);
    seed_legacy_assets(db);
}

fn seed_workspace_history(db: &Connection, owner: &str, worker: &str) {
    db.execute_batch(
        r#"INSERT INTO workspace_create_operations
             (operation_key,request_fingerprint,workspace_id,created_at)
           VALUES ('storage-workspace-create','storage-workspace-fingerprint','workspace','t0');
           INSERT INTO workspace_resource_key_counters VALUES ('also-rehearsal','worker',13);
           INSERT INTO subjektiv_memory_settings (workspace_id,language,created_at,updated_at)
           VALUES ('workspace','English','t0','t0') ON CONFLICT(workspace_id) DO NOTHING;
           INSERT INTO workspace_deletion_operations
             (operation_id,request_fingerprint,workspace_id,workspace_display_name,
              workspace_updated_at,owner_account_id,actor_account_id,state,resource_counts_json,
              child_operation_ids_json,blockers_json,created_at,updated_at,completed_at)
           SELECT 'storage-workspace-deleted','storage-deletion-fp','storage-gone-workspace',
                  'Retired Workspace','t0',owner_account_id,owner_account_id,'succeeded',
                  '{"workers":1,"workdirs":0,"repositories":0,"runtime_bindings":0,"secrets":0,"artifacts":0}',
                  '[ "storage-prior-child" ]','[]','t1','t2','t2'
             FROM workspaces WHERE workspace_id='workspace';"#,
    )
    .unwrap();
    db.execute(
        "INSERT INTO audit_events
           (workspace_id,audit_event_id,created_at,actor_kind,actor_key,actor_display,
            action,target_kind,target_id,outcome,request_id,summary)
         VALUES ('workspace','storage-drive-audit','t2','account',?1,'Rehearsal administrator',
                 'drive.grant','worker',?2,'succeeded','storage-drive-request','Retained Drive evidence')",
        params![owner, worker],
    )
    .unwrap();
    db.execute(
        "INSERT INTO workspace_drive_grants
           (workspace_id,grant_id,runtime_id,worker_id,access,revoked,created_by,created_at,revoked_by,revoked_at)
         VALUES ('workspace',5,'external',?1,'read_only',0,?2,'t0',NULL,NULL),
                ('workspace',9,'external','compensated','read_write',1,?2,'t0','server:worker-removal','t1'),
                ('also-rehearsal',17,'storage-removed-runtime','storage-removed-worker','read_only',1,
                 ?2,'t1',?2,'t2')",
        params![worker, owner],
    )
    .unwrap();
    // Advance the source allocator beyond the highest surviving grant.
    db.execute("DELETE FROM workspace_drive_grants WHERE grant_id=17", [])
        .unwrap();
}

fn seed_launch_config_grants(db: &Connection, owner: &str, worker: &str) {
    use server_api::launch_policy::{
        WorkerLaunchPolicyAction as Action, WorkerLaunchPolicyMutation,
    };

    let profiles = vec!["builtin:coder".to_owned()];
    let mut expected = None;
    for (operation, action) in [
        (
            "storage-policy-issue",
            Action::Create {
                name: "Initial".into(),
                allowed_profiles: profiles.clone(),
                child_permissions: Default::default(),
            },
        ),
        (
            "storage-policy-rename",
            Action::Rename {
                name: "Updated".into(),
            },
        ),
        (
            "storage-policy-replace",
            Action::ReplaceAuthorization {
                allowed_profiles: profiles,
                child_permissions: Default::default(),
            },
        ),
        ("storage-policy-revoke", Action::Revoke),
        ("storage-policy-delete", Action::Delete),
    ] {
        let receipt = crate::launch_policy::mutate(
            db,
            WORKSPACE,
            owner,
            &WorkerLaunchPolicyMutation {
                policy_id: "storage-coder".into(),
                operation_key: operation.into(),
                expected,
                action,
            },
        )
        .unwrap();
        expected = Some(receipt.policy.observation());
    }

    db.execute(
        "INSERT INTO workspace_config_grants
           (workspace_id,grant_id,runtime_id,worker_id,workdir_id,access,revoked,created_by,created_at)
         VALUES ('workspace','storage-config-old','external',?1,'storage-config-old-dir','read_write',1,?2,'t0'),
                ('workspace','storage-config-current','external',?1,'storage-config-dir','read_only',0,?2,'t1')",
        params![worker, owner],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO workdir_registry
           (workspace_id,workdir_id,source_kind,workspace_config_grant_id,
            materialization_status,cleanliness,created_at,updated_at)
         VALUES ('workspace','storage-config-old-dir','workspace_config','storage-config-old','not_found','clean','t0','t1'),
                ('workspace','storage-config-dir','workspace_config','storage-config-current','present','clean','t1','t1');",
    )
    .unwrap();
}

fn seed_repository_workdirs(db: &Connection, owner: &str, worker: &str) {
    db.execute_batch(
        "INSERT INTO repositories
           (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,
            source_kind,source_uri,source_fingerprint)
         VALUES ('workspace','storage-repository','storage-repo','git','https://example.invalid/storage',
                 't0','t0','url','https://example.invalid/storage','storage-source-fp');
         INSERT INTO workdir_registry
           (workspace_id,workdir_id,source_kind,runtime_id,repository_id,creation_selector,creation_ref,
            creation_tree,current_selector,current_ref,current_tree,materialization_status,cleanliness,
            created_at,updated_at,observed_at_epoch_seconds)
         VALUES ('workspace','storage-occupied','repository','external','storage-repository','refs/heads/main',
                 'old-ref','old-tree',NULL,'current-ref','current-tree','present','clean','t0','t2',4294967297),
                ('workspace','storage-unlinked','repository','external','storage-repository',NULL,NULL,NULL,
                 NULL,NULL,NULL,'present','unknown','t0','t4',NULL),
                ('workspace','storage-reserved','repository','external','storage-repository',NULL,NULL,NULL,
                 NULL,NULL,NULL,'present','unknown','t0','t4',NULL),
                ('workspace','storage-removing','repository','external','storage-repository',NULL,NULL,NULL,
                 NULL,NULL,NULL,'present','unknown','t0','t4',NULL);
         INSERT INTO workdir_create_operations
           (workspace_id,operation_id,request_fingerprint,repository_id,resolved_runtime_id,
            config_projection_digest,working_directory_id,state,created_at,updated_at)
         VALUES ('workspace','storage-create','storage-create-fp','storage-repository','external','storage-config',
                 'storage-gone-dir','succeeded','t0','t1'),
                ('workspace','storage-create-pending','storage-pending-fp','storage-repository','external','storage-config',
                 'storage-creating','pending','t4','t4');
         -- Completed SSH receipts preserve selected candidate identities, not current keys or holds.
         INSERT INTO workdir_create_operations
           (workspace_id,operation_id,request_fingerprint,repository_id,resolved_runtime_id,
            config_projection_digest,working_directory_id,state,created_at,updated_at,source_kind,
            source_uri,source_fingerprint,credential_id,credential_fingerprint,host_trust_id,
            host_trust_fingerprint,repository_access_mode)
         VALUES ('workspace','storage-create-ssh','storage-ssh-create-fp','storage-repository','external',
                 'storage-config','storage-gone-ssh','succeeded','t0','t1','ssh',
                 'ssh://git@example.invalid/storage','storage-prior-source','storage-retired-key',
                 'storage-retired-key-fp','storage-retired-trust','storage-retired-trust-fp','read_only');
         INSERT INTO workdir_create_credential_candidates
           (workspace_id,operation_id,ordinal,role,credential_id,credential_fingerprint)
         VALUES ('workspace','storage-create-ssh',0,'primary','storage-retired-key','storage-retired-key-fp'),
                ('workspace','storage-create-ssh',1,'workspace_default_fallback','storage-fallback-key','storage-fallback-fp');
         INSERT INTO worker_workdir_attachment_reservations
         VALUES ('workspace','storage-reserved','storage-attachment-reservation','t4');
         INSERT INTO workdir_removal_operations
           (workspace_id,operation_id,request_fingerprint,workdir_id,runtime_id,repository_id,
            materialization_fingerprint,source_actor,reason,state,attempt_id,retryable,disposition,
            attempt_owner_pid,attempt_owner_start_marker,created_at,updated_at,completed_at)
         VALUES ('workspace','storage-remove-gone','storage-remove-fp','storage-gone-dir','external',
                 'storage-repository','materialization-fp','actor','test removal','completed','old-attempt',0,
                 'removed',NULL,NULL,'t1','t2','t2'),
                ('workspace','storage-remove-pending','storage-removing-fp','storage-removing','external',
                 'storage-repository','materialization-fp','actor','test removal','pending','pending-attempt',1,
                 NULL,17,4294967298,'t4','t5',NULL);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO worker_workdir_links
           (workspace_id,runtime_id,worker_id,workdir_id,alias,linked_at,unlinked_at,connection_id,capabilities)
         VALUES ('workspace','external',?1,'storage-occupied','storage-live','t0',NULL,'storage-current-connection','read_only'),
                ('workspace','external',?1,'storage-unlinked','storage-former','t0','t3','storage-former-connection','read_command')",
        [worker],
    )
    .unwrap();
    db.execute(
        r#"INSERT INTO managed_worker_workdir_operations
             (workspace_id,operation_id,source_namespace,request_json,runtime_request_json,state_json)
           VALUES ('workspace','storage-managed','account:'||?1,
              '{"operation_id":"storage-managed","target":{"runtime_id":"external","worker_id":"unknown"},"alias":"work","expected_connection":null,"desired":{"working_directory_id":"storage-unlinked","capabilities":"read_only"}}',
              '{"request_id":"storage-managed-child","expected_generation":"saved-generation","logical_workdir_attachments":[]}',
              '{ "state": "unknown", "reason": "outcome not saved" }')"#,
        [owner],
    )
    .unwrap();
}

fn seed_external_workdirs(db: &Connection, owner: &str, worker: &str) {
    use serde_json::{Value, json};

    use crate::grant_cleanup_operation::{decode_resource_owner, encode_intent};

    const PROVIDER: &str = "storage-provider";
    let checkpoint = |grant: &str, workdir: &str, target: Option<Value>| {
        let dispatched = target.is_some();
        json!({
            "format": "external_workdir_cleanup_v1",
            "request": {
                "operation_id": format!("cleanup-{grant}"), "workspace_id": WORKSPACE,
                "grant_id": grant, "provider_instance_id": PROVIDER,
                "grant_generation": 2, "working_directory_id": workdir, "target": target,
            },
            "release_confirmed": true, "runtime_dispatched": dispatched, "runtime_status": null,
            "settled": !dispatched, "resources_absent": !dispatched, "observation_only": false,
            "failures": [],
        })
        .to_string()
    };

    // The registration and grant reference each other through deferred FKs.
    let tx = db.unchecked_transaction().unwrap();
    for (grant, workdir, generation) in [
        ("storage-offline", "storage-external-dir", 3),
        ("storage-uncertain", "storage-uncertain-dir", 2),
        ("storage-awaiting", "storage-awaiting-dir", 2),
    ] {
        tx.execute(
            "INSERT INTO workdir_registry
               (workspace_id,workdir_id,source_kind,external_grant_id,materialization_status,cleanliness,created_at,updated_at)
             VALUES ('workspace',?1,'external_grant',?2,'unknown','unknown',?3,?3)",
            params![workdir, grant, NOW],
        )
        .unwrap();
        tx.execute(
            r#"INSERT INTO external_workdir_grants
               (grant_id,workspace_id,workdir_id,provider_instance_id,display_name,permissions,
                created_by,created_at,generation,status,updated_at,resource_owner)
             VALUES (?1,'workspace',?2,?3,'Storage Share','read_only',?4,?5,?6,'offline',?5,
                     '{ "state" : "never_attached" }')"#,
            params![grant, workdir, PROVIDER, owner, NOW, generation],
        )
        .unwrap();
    }
    tx.commit().unwrap();

    // Let the SQLite link trigger capture the original ownership locators.
    db.execute(
        "INSERT INTO worker_workdir_links
           (workspace_id,runtime_id,worker_id,workdir_id,alias,linked_at,connection_id,capabilities)
         VALUES ('workspace','external',?1,'storage-uncertain-dir','storage-released',?2,'storage-released-conn','read_only'),
                ('workspace','external',?1,'storage-awaiting-dir','storage-held',?2,'storage-held-conn','read_only')",
        params![worker, NOW],
    )
    .unwrap();
    db.execute(
        "UPDATE worker_workdir_links SET unlinked_at='2026-01-01T00:00:01Z'
         WHERE workspace_id='workspace' AND workdir_id='storage-uncertain-dir'",
        [],
    )
    .unwrap();
    let dispatched = checkpoint(
        "storage-uncertain",
        "storage-uncertain-dir",
        Some(json!({
            "worker": {"runtime_id": "external", "worker_id": worker},
            "connection_id": "storage-released-conn", "alias": "storage-released",
            "expected_generation": "observed", "logical_workdir_attachments": [],
        })),
    );
    let saved_owner: String = db
        .query_row(
            "SELECT resource_owner FROM external_workdir_grants WHERE grant_id='storage-awaiting'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let intent = encode_intent(
        WORKSPACE,
        "storage-awaiting",
        PROVIDER,
        2,
        "storage-awaiting-dir",
        decode_resource_owner(Some(&saved_owner)).unwrap(),
    )
    .unwrap();
    for (grant, evidence) in [
        ("storage-uncertain", dispatched),
        ("storage-awaiting", intent),
    ] {
        db.execute(
            "UPDATE external_workdir_grants SET status='revoked',cleanup_state='pending',
                    cleanup_error=?2,cleanup_updated_at=?3 WHERE grant_id=?1",
            params![grant, evidence, NOW],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO external_workdir_connection_observations VALUES
           (9,'workspace','storage-offline',?1,1,2,'activation_failed','[ ]',?2),
           (54,'workspace','storage-offline',?1,3,3,'heartbeat_timeout',NULL,?2)",
        params![PROVIDER, NOW],
    )
    .unwrap();
    let response = json!({
        "workspace_id": WORKSPACE, "grant_id": "storage-retired", "working_directory_id": "storage-retired-dir",
        "provider_instance_id": PROVIDER, "display_name": "Retired share",
        "permissions": {"read": true, "write": false, "command": false},
        "generation": 2, "status": "revoked", "cleanup_state": "completed", "cleanup_failures": [],
    });
    let history = json!([{
        "grant_generation": 2, "connection_generation": 2, "closed_reason": "peer_closed",
        "failures_json": null, "observed_at": NOW,
    }]);
    db.execute(
        "INSERT INTO external_workdir_cleanup_receipts
         VALUES ('workspace','storage-retired','storage-retired-dir',?1,?2,?3,?4,?5)",
        params![
            owner,
            checkpoint("storage-retired", "storage-retired-dir", None),
            response.to_string(),
            history.to_string(),
            NOW,
        ],
    )
    .unwrap();
}

// A terminal Feature create fence needs no native Subject. Do not manufacture
// a live Subject or change the existing Core allocations to get alias coverage.
fn seed_feature_create(db: &Connection, owner: &str) {
    use protocol::feature_initialization::{FeatureInitialization, FeatureInitializations};
    use server_api::{SubjectBodyStartRequest, authorization::SUBJECT_CONVERSATION_PROFILE};
    use sha2::{Digest, Sha256};
    use subjektiv::subject_worker_singleton_key;
    use subjektiv_api::worker_initialization::{
        FEATURE_ID, ResolvedWorkerConnection, VERSION, WorkerConnectionKind,
    };
    use worker_runtime::{
        catalog::ProfileSelector,
        config_bundle::{
            ConfigBundle, ConfigBundleMetadata, ConfigBundleProvenance, ConfigProfileDescriptor,
        },
        identity::RuntimeWorkerRef,
    };

    use crate::store::{bound_worker_create_fingerprint, feature_initialization::CreateEvidence};

    let subject = "storage-removed-subject";
    let worker = RuntimeWorkerRef::new("external", "018f0000-0000-7000-8000-000000000003");
    let digest = |value: &[u8]| {
        Sha256::digest(value)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let request = format!(
        "sha256:{}",
        digest(b"storage resolved Subject Body Start request")
    );
    let settings = manifest::SubjektivMemorySettingsSnapshot {
        workspace_id: WORKSPACE.into(),
        language: "English".into(),
    };
    let initialization = FeatureInitializations::new(vec![
        FeatureInitialization::encode(
            FEATURE_ID,
            VERSION,
            &ResolvedWorkerConnection {
                workspace_id: WORKSPACE.into(),
                subject_id: Some(subject.into()),
                kind: WorkerConnectionKind::SubjectBody,
            },
        )
        .unwrap(),
    ])
    .unwrap();
    let initialization = serde_json::to_string(&initialization).unwrap();
    let create =
        bound_worker_create_fingerprint(&request, WORKSPACE, Some(&settings), &initialization);
    let binding = CreateEvidence {
        workspace: WORKSPACE,
        worker: &worker,
        request: &request,
        create: &create,
        initialization: &initialization,
        memory_language: Some(&settings.language),
        plugin_plan: None,
    }
    .fingerprint();

    let profile = SUBJECT_CONVERSATION_PROFILE;
    let selector = ProfileSelector::Builtin(profile.into());
    let archive = crate::profile_settings::builtin_profile_source_archive(&selector).unwrap();
    let bundle = ConfigBundle {
        metadata: ConfigBundleMetadata {
            id: "storage-feature-bundle".into(),
            digest: String::new(),
            workspace_id: WORKSPACE.into(),
            created_at: NOW.into(),
            provenance: ConfigBundleProvenance {
                source: "rehearsal".into(),
                detail: None,
            },
        },
        profiles: vec![ConfigProfileDescriptor {
            selector,
            label: None,
        }],
        declarations: vec![],
        prompt_catalog: None,
        profile_source_archive: Some(archive),
        profile_source_archive_handle: None,
    }
    .with_computed_digest();
    let bundle = serde_json::to_string(&bundle).unwrap();
    let operation = |request_id: &str| {
        let identity = serde_json::to_vec(&(owner, WORKSPACE, subject, request_id)).unwrap();
        let input = SubjectBodyStartRequest {
            request_id: request_id.into(),
            expected_current: None,
            expected_observation_token: None,
        };
        let input = serde_json::to_vec(&(owner, WORKSPACE, subject, input)).unwrap();
        (
            format!("subject-body-start:{}", digest(&identity)),
            format!("sha256:{}", digest(&input)),
        )
    };
    let root = operation("storage-feature-original");
    let allocation = format!("manual:{}", root.0);
    let tx = db.unchecked_transaction().unwrap();
    tx.execute(
        "INSERT INTO worker_create_reservations
           (workspace_id,allocation_key,worker_id,runtime_id,create_fingerprint,state,created_at,updated_at,
            request_fingerprint,initialization_binding,subjektiv_memory_language,singleton_key,
            singleton_generation,feature_initialization_json)
         VALUES ('workspace',?1,?2,'external',?3,'removed',?4,?4,?5,?6,?7,?8,1,?9)",
        params![
            allocation, worker.worker_id, create, NOW, request, binding, settings.language,
            subject_worker_singleton_key(subject).unwrap(), initialization,
        ],
    )
    .unwrap();
    for (operation, caller) in [root, operation("storage-feature-alias")] {
        tx.execute(
            "INSERT INTO worker_create_operation_bindings
               (workspace_id,operation_id,caller_fingerprint,allocation_key,profile,config_bundle_json)
             VALUES ('workspace',?1,?2,?3,?4,?5)",
            params![operation, caller, allocation, profile, bundle],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

fn seed_removal_receipts(db: &Connection, worker: &str) {
    db.execute(
        "INSERT INTO worker_restore_intents
         VALUES ('workspace','external',?1,'internal','storage-awaiting-restore','pinned',0),
                ('workspace','external',?1,'internal','storage-prior-restore','original',1)",
        [worker],
    )
    .unwrap();
    db.execute_batch(
        r#"INSERT INTO repository_unregistration_receipts
             (workspace_id,operation_key,repository_key,registration_id,registration_json,
              unregistered_by_account_id,unregistered_at)
           SELECT 'workspace','storage-unregister','storage-repo','storage-retired-repository',
                  '{ "workspace_id" : "workspace", "repository_id" : "storage-retired-repository",
                     "repository_key" : "storage-repo", "kind" : "git", "provider" : "git",
                     "source" : { "kind" : "local_path", "uri" : "/retained/対照" },
                     "default_ref" : "main", "source_fingerprint" : "storage-original",
                     "observed_status" : "unverified", "observed_at" : null,
                     "created_at" : "t0", "updated_at" : "t1" }', owner_account_id,'t2'
             FROM workspaces WHERE workspace_id='workspace';
           INSERT INTO workspace_runtime_bindings
             (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
              binding_id,authentication_mode,created_at,updated_at)
           VALUES ('workspace','storage-removal-runtime','Pending removal','http://127.0.0.1:12347',
                   'storage-public','storage-runtime-fp','storage-removal-generation','workspace_identity','t0','t1');
           INSERT INTO runtime_removal_operations
             (operation_id,workspace_id,runtime_id,request_fingerprint,expected_binding_id,
              config_digest,state,failure_category,binding_removed,runtime_registration_removed,
              created_at,updated_at,completed_at)
           VALUES ('storage-runtime-pending','workspace','storage-removal-runtime','request-pending',
                   'storage-removal-generation','config-pending','pending',NULL,0,NULL,'t2','t2',NULL),
                  ('storage-runtime-cleanup','workspace','storage-cleanup-runtime','request-cleanup',
                   'storage-old-generation','config-cleanup','cleanup_pending',NULL,1,NULL,'t2','t3',NULL),
                  ('storage-runtime-failed','workspace','storage-failed-runtime','request-failed',
                   'storage-failed-generation','config-failed','failed','active_worker',0,NULL,'t1','t3','t3'),
                  ('storage-runtime-kept','also-rehearsal','storage-kept-runtime','request-kept',
                   'storage-kept-generation','config-kept','succeeded',NULL,1,0,'t2','t4','t4'),
                  ('storage-runtime-removed','workspace','storage-gone-runtime','request-gone',
                   'storage-gone-generation','config-gone','succeeded',NULL,1,1,'t3','t5','t5');"#,
    )
    .unwrap();
}

fn seed_worker_retention(db: &Connection, worker: &str) {
    db.execute(
        "INSERT INTO worker_registry_observations
           (workspace_id,runtime_id,worker_id,availability,worker_json,observed_at)
         VALUES ('workspace','external',?1,'unavailable',NULL,'t3')",
        [worker],
    )
    .unwrap();
    // The base already marks `compensated` removed, with a retained launch
    // binding and projection removal. Its history needs no changes to W-1.
    db.execute_batch(
        r#"INSERT INTO workspace_worker_retention_policy_snapshots
             (workspace_id,policy_id,policy_digest,session_disposition,metadata_disposition,
              archive_retention_kind,archive_retention_seconds,diagnostics_disposition,
              diagnostics_retention_seconds,created_at)
           VALUES ('workspace','storage-retention','storage-policy-fp','archive','tombstone',
                   'forever',NULL,'retain',86400,'t0');
           INSERT INTO worker_removal_operations
             (operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,worker_updated_at,
              policy_id,policy_digest,session_disposition,metadata_disposition,archive_retention_kind,
              diagnostics_disposition,diagnostics_retention_seconds,archive_id,blockers_json,state,
              reason,created_at,updated_at)
           VALUES ('storage-worker-removal','storage-worker-plan','storage-retirement-fp','workspace','external',
                   'compensated','t1','storage-retention','storage-policy-fp','archive','tombstone','forever',
                   'retain',86400,'storage-session-archive','[ ]','succeeded','retained rehearsal history','t2','t3');
           INSERT INTO worker_retention_audit_events VALUES
             ('storage-retention-audit','storage-worker-removal','workspace','worker_removed','Original detail','t3');
           INSERT INTO worker_session_archives VALUES
             ('storage-session-archive','workspace','external','compensated','storage-session',printf('%064d',1),
              4294967298,'storage-retention','storage-policy-fp','storage-worker-removal','t3',NULL);
           INSERT INTO worker_diagnostics_archives VALUES
             ('storage-worker-removal','workspace','external','compensated',
              'storage-retention','storage-policy-fp','2026-01-01T00:00:00Z','2026-01-02T00:00:00Z');
           INSERT INTO worker_tombstones VALUES
             ('workspace','external','compensated','Compensated','builtin:coder','t0','t3','storage-session-archive',
              'storage-retention','storage-policy-fp','storage-worker-removal');
           INSERT INTO worker_orphan_diagnostics VALUES
             ('storage-orphan','workspace','storage-gone-runtime','storage-gone-worker','orphan','詳細','t0');
           INSERT INTO worker_registry_projection_diagnostics VALUES
             (83,'workspace','storage-gone-runtime','storage-gone-worker','reason','t0');
           UPDATE sqlite_sequence SET seq=87 WHERE name='worker_registry_projection_diagnostics';
           INSERT INTO workspace_runtime_binding_verification_archive VALUES
             ('workspace','storage-gone-runtime','storage-old-binding','verified',NULL,'fp','trust','t0');
           INSERT INTO workspace_runtime_verification_archive VALUES
             ('workspace','storage-gone-runtime','storage-old-binding','key','fp','trust','runtime-fp',
              'challenge','verified','saved',NULL,'t0');"#,
    )
    .unwrap();
    db.execute(
        "INSERT INTO worker_session_archive_observe_grants
           (workspace_id,archive_id,controller_runtime_id,controller_worker_id,subject_runtime_id,subject_worker_id,
            source_grant_id,granted_at,revoked_at)
         VALUES ('workspace','storage-session-archive','external',?1,'external','compensated',
                 'storage-retired-observe','t2','t4')",
        [worker],
    )
    .unwrap();
}

fn seed_legacy_assets(db: &Connection) {
    // This is a completed, nonauthorizing SSH archive, not a live candidate
    // or key-version hold. The repository authority fixture owns those rows.
    db.execute_batch(
        r#"INSERT INTO workdir_create_operations
             (workspace_id,operation_id,request_fingerprint,repository_id,resolved_runtime_id,
              config_projection_digest,working_directory_id,state,created_at,updated_at)
           VALUES ('workspace','storage-archived-ssh','frozen-request','storage-repository','former-runtime',
                   'storage-config','storage-old-ssh-dir','succeeded','t0','t1');
           INSERT INTO workdir_create_legacy_ssh_archives VALUES
             ('workspace','storage-archived-ssh','{ "state": "succeeded", "credential_id": "gone-key" }',
              '[ { "ordinal": 0, "credential_id": "gone-key" } ]');
           INSERT INTO ticket_objective_origins
           VALUES ('workspace','storage-retired-objective','ticket','O-53','open','t0','t1');
           INSERT INTO typed_ticket_resources VALUES
             ('workspace','ticket','Design/概要','行1'||char(0)||char(10)||'行2','text/plain','t0','t2');
           INSERT INTO ticket_objective_link_origins VALUES
             ('workspace','storage-retired-objective','storage-historical-child','part','t1',
              'related_existing_parent','old-parent','superseded-key'),
             ('workspace','storage-retired-objective','storage-historical-child','member','t2',
              'related_multiple',NULL,NULL);
           INSERT INTO artifacts
             (workspace_id,artifact_id,kind,uri,size_bytes,summary,created_at,created_by_kind,created_by_key,
              created_by_display,created_by_source_kind,created_by_source_key,ticket_id,objective_id,
              objective_ticket_id,event_id,worker_ref_kind,worker_ref_key,worker_display,repository_id,
              source_kind,source_reference)
           VALUES ('workspace','storage-asset','legacy-note','file:///not-read',4294967298,'記録','t2',
                   'account','historic-author','Author','user','old-signer','ticket','storage-retired-objective',
                   'ticket','ticket:-1','runtime','storage-gone-worker','Worker','storage-repository','legacy','saved-origin');
           INSERT INTO artifacts
             (workspace_id,artifact_id,kind,uri,created_at,created_by_kind,created_by_key,created_by_display)
           VALUES ('also-rehearsal','storage-asset','legacy-note','file:///also-not-read','t1','account','other','Other');"#,
    )
    .unwrap();
}
