//! Workspace composition boundary for Ticket relation evidence and managed Workdirs.
//! Historical assignment and claim ledgers are not rewritten or released here.
use super::*;

pub(super) const MIGRATION_NAME: &str =
    "Ticket related Worker evidence and managed Workdir operation ownership";

const REMOVE_WORKER_VETOES: &str = "
DROP TRIGGER ticket_unfinished_work_blocks_worker_delete;
DROP TRIGGER ticket_unfinished_work_blocks_worker_move;
";

/// Frozen published host programs, used only to reconstruct retained references.
/// Fresh composition and migration must not reinstall these lifecycle vetoes.
pub(super) fn legacy_worker_veto_schema() -> Result<&'static str> {
    let sql = include_str!("../fixtures/retained_server146.sql");
    let start = sql
        .find("DROP TRIGGER IF EXISTS ticket_unfinished_work_blocks_worker_delete;")
        .ok_or_else(|| Error::Store("missing retained Ticket Worker veto programs".into()))?;
    let end = sql[start..]
        .find("-- Subject deletion schema is composed by store.rs.")
        .ok_or_else(|| Error::Store("missing retained Ticket Worker veto boundary".into()))?;
    Ok(&sql[start..start + end])
}

pub(super) fn verify_ticket_boundary(conn: &Connection, current_ticket: bool) -> Result<()> {
    if !current_ticket {
        return verify_workspace_ticket_boundary(conn, 150);
    }
    let workspace_version = current_schema_version(conn)?;
    if workspace_version != 0 {
        return verify_workspace_ticket_boundary(conn, workspace_version);
    }
    // Shared Host composition runs before its receipt exists. Both the frozen
    // Ticket18 reference and the fresh current schema have related Workers;
    // owning Workspace history verification below pins their exact boundary.
    ticket::verify_historical_sqlite_ticket_schema(
        conn,
        ticket::HistoricalTicketSchemaTarget::RelatedWorkers18,
    )
    .map_err(component_error)
}

fn component_error(error: ticket::TicketError) -> Error {
    Error::Store(format!(
        "Workspace Ticket schema boundary verification failed: {error}"
    ))
}

pub(super) fn verify_workspace_ticket_boundary(
    conn: &Connection,
    workspace_version: i64,
) -> Result<()> {
    if workspace_version >= 154
        || (workspace_version == 153
            && !backend_job_result_handling::results_first_history(conn, workspace_version)?)
    {
        return ticket::verify_sqlite_ticket_schema(conn).map_err(component_error);
    }
    let (target, expected) = if workspace_version >= 151 {
        (ticket::HistoricalTicketSchemaTarget::RelatedWorkers18, 18)
    } else {
        (ticket::HistoricalTicketSchemaTarget::PlanRetired17, 17)
    };
    ticket::verify_historical_sqlite_ticket_schema(conn, target).map_err(component_error)?;
    // The historical component API also accepts supported later versions. A
    // retained Workspace must carry exactly its published component generation.
    let version: i64 = conn.query_row(
        "SELECT MAX(version) FROM ticket_schema_migrations",
        [],
        |row| row.get(0),
    )?;
    if version != expected {
        return Err(Error::Store(format!(
            "retained Workspace schema requires the published Ticket{expected} boundary"
        )));
    }
    Ok(())
}

/// One-time refinement of the Host-issued legacy full-manager grant. Never call
/// this from readers, grant replay, or management continuation/adoption paths.
/// Partial/custom/revoked grants retain their exact saved permissions. Continuity
/// still uses worker_management's independent source and current-owner checks.
fn migrate_spawn_workdir_connections(conn: &Connection) -> Result<()> {
    let candidates = {
        let mut statement = conn.prepare(
            "SELECT g.workspace_id,g.grant_id,g.permissions_json,
                    g.continuation_key,g.continuation_connection_json
             FROM worker_control_grants g
             WHERE g.origin='worker_spawn' AND g.relation IN ('spawned','assigned')
               AND g.revoked_at IS NULL
               AND EXISTS(SELECT 1 FROM workspaces w WHERE w.workspace_id=g.workspace_id)
               AND EXISTS(SELECT 1 FROM worker_registry child
                   WHERE child.workspace_id=g.workspace_id
                     AND child.runtime_id=g.subject_runtime_id AND child.worker_id=g.subject_worker_id)
               AND ((g.continuation_key IS NULL AND EXISTS(SELECT 1 FROM worker_registry parent
                       WHERE parent.workspace_id=g.workspace_id
                         AND parent.runtime_id=g.controller_runtime_id AND parent.worker_id=g.controller_worker_id))
                   OR (g.relation='spawned' AND g.continuation_side='controller'
                       AND EXISTS(SELECT 1 FROM worker_create_reservations source
                           WHERE source.workspace_id=g.workspace_id
                             AND source.runtime_id=g.controller_runtime_id AND source.worker_id=g.controller_worker_id
                             AND source.singleton_key=g.continuation_key)))
             ORDER BY g.workspace_id,g.grant_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (workspace, grant_id, original, continuation_key, connection) in candidates {
        // A Vec decode excludes malformed JSON, objects and non-string entries;
        // sorted equality checks length as well as membership (no duplicates).
        let Ok(mut permissions) = serde_json::from_str::<Vec<String>>(&original) else {
            continue;
        };
        let mut sorted = permissions.iter().map(String::as_str).collect::<Vec<_>>();
        sorted.sort_unstable();
        if sorted
            != [
                "cancel",
                "notify",
                "observe",
                "remove",
                "restore",
                "send_input",
                "stop",
            ]
        {
            continue;
        }
        if let Some(key) = continuation_key {
            // Source may be historical, but never borrow another Workspace's
            // source or infer a continuation from a matching Worker ID/name.
            let Some(connection) = connection else {
                continue;
            };
            let Ok(connection) = serde_json::from_str::<
                worker::feature::contracts::WorkerManagementConnection,
            >(&connection) else {
                continue;
            };
            if connection.owner_key != key || connection.spawn_grant_id != grant_id {
                continue;
            }
        }
        permissions.push("workdir_connections".into());
        let encoded =
            serde_json::to_string(&permissions).map_err(|error| Error::Store(error.to_string()))?;
        let changed = conn.execute(
            "UPDATE worker_control_grants SET permissions_json=?3
             WHERE workspace_id=?1 AND grant_id=?2 AND permissions_json=?4 AND revoked_at IS NULL",
            params![workspace, grant_id, encoded, original],
        )?;
        if changed != 1 {
            return Err(Error::Store(
                "legacy spawn-manager grant changed during schema151 migration".into(),
            ));
        }
    }
    Ok(())
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 150 {
        return Err(Error::Store(
            "Ticket Worker separation migration requires schema 150".into(),
        ));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    storage_formats::verify_history(&tx, 150)?;
    // The component owns relation DDL and legacy provenance conversion. In
    // particular, pending assignment-operation claims are not success evidence.
    ticket::migrate_historical_sqlite_ticket_schema_in_transaction(
        &tx,
        ticket::HistoricalTicketSchemaTarget::RelatedWorkers18,
    )
    .map_err(|error| Error::Store(format!("Ticket Worker relation migration failed: {error}")))?;
    tx.execute_batch(REMOVE_WORKER_VETOES)?;
    managed_workdirs::migrate_managed_workdir_operations(&tx)?;
    migrate_spawn_workdir_connections(&tx)?;
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(151,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 151)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    // Real isolated SQLite files through production preflight/open and the
    // Workspace151 transaction. No Runtime effects or authority grants are faked.
    use super::*;
    use rusqlite::types::Value;
    use std::collections::BTreeMap;

    fn rows(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
        let mut statement = conn.prepare(sql).unwrap();
        let columns = statement.column_count();
        statement
            .query_map([], |row| {
                (0..columns)
                    .map(|column| row.get(column))
                    .collect::<rusqlite::Result<Vec<Value>>>()
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    fn table_rows(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
        let columns = conn
            .prepare(&format!("SELECT * FROM \"{table}\" LIMIT 0"))
            .unwrap()
            .column_count();
        let order = (1..=columns)
            .map(|column| column.to_string())
            .collect::<Vec<_>>()
            .join(",");
        rows(conn, &format!("SELECT * FROM \"{table}\" ORDER BY {order}"))
    }

    fn snapshot(conn: &Connection) -> BTreeMap<String, Vec<Vec<Value>>> {
        let tables = conn.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        let mut result = BTreeMap::new();
        result.insert("!schema".into(), rows(conn, "SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name"));
        for table in tables {
            result.insert(table.clone(), table_rows(conn, &table));
        }
        result
    }

    fn seed_legacy_evidence(conn: &Connection) {
        conn.execute_batch(r#"
INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
VALUES('owner','user','owner','Owner','1','1');
INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at)
VALUES('w','owner','Workspace','active','1','1');
INSERT INTO worker_registry(workspace_id,worker_id,runtime_id,display_name,retention_state,created_at,updated_at)
VALUES('w','legacy','r','Legacy','normal','1','1'),
      ('w','pending','r','Pending','normal','1','1');
INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit,updated_at)
VALUES('w','t1','t1','Ticket','open','task','normal','open',1,'1'),
      ('w','t2','t2','Pending Ticket','open','task','normal','open',1,'1');
INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,body)
VALUES('w','t1',-1,'t1-initial','comment','Initial'),
      ('w','t2',-1,'t2-initial','comment','Initial');
INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,runtime_id,worker_id,assigned_by,assigned_at)
VALUES('w','t1','immutable-worker','worker','worker',NULL,'r','legacy','assigner','original-time'),
      ('w','t1','immutable-contributor','contributor','worker',NULL,'r','legacy','contributor-actor','earlier-time'),
      ('w','t1','immutable-owner','owner','user','owner',NULL,NULL,'assigner','original-time');
INSERT INTO ticket_current_worker_assignments(workspace_id,ticket_id,role,assignment_id,principal_kind,principal_id,runtime_id,worker_id,updated_at)
VALUES('w','t1','worker','immutable-worker','worker',NULL,'r','legacy','original-time'),
      ('w','t1','owner','immutable-owner','user','owner',NULL,NULL,'original-time');
INSERT INTO ticket_worker_assignment_events(workspace_id,ticket_id,role,event_id,action,assignment_id,actor,created_at,operation_id)
VALUES('w','t1','worker','assigned-worker','assigned','immutable-worker','assigner','original-time','assign-worker'),
      ('w','t1','contributor','released-contributor','unassigned','immutable-contributor','releaser','release-time','release-contributor');
INSERT INTO ticket_assignment_operations(workspace_id,operation_id,action,ticket_id,role,runtime_id,worker_id,created_at,request_fingerprint,claim_state,binding_recovery_json)
VALUES('w','pending-operation','assign','t2','worker','r','pending','claim-time','original-fingerprint','pending','{"recovery":"unknown"}');
"#).unwrap();
    }

    const LEGACY_MANAGER: &str =
        r#"["send_input","notify","cancel","stop","restore","remove","observe"]"#;

    fn seed_spawn_manager_grants(conn: &Connection) {
        let cases = [
            ("spawned", "spawned", "worker_spawn", LEGACY_MANAGER, None),
            ("assigned", "assigned", "worker_spawn", LEGACY_MANAGER, None),
            (
                "permuted",
                "spawned",
                "worker_spawn",
                r#"[ "observe", "remove", "restore", "stop", "cancel", "notify", "send_input" ]"#,
                None,
            ),
            ("partial", "spawned", "worker_spawn", r#"["observe"]"#, None),
            ("peer", "peer", "worker_spawn", LEGACY_MANAGER, None),
            ("reply", "reply", "worker_spawn", LEGACY_MANAGER, None),
            (
                "other-origin",
                "spawned",
                "execution_grant",
                LEGACY_MANAGER,
                None,
            ),
            (
                "revoked",
                "spawned",
                "worker_spawn",
                LEGACY_MANAGER,
                Some("revoked-time"),
            ),
            (
                "custom",
                "spawned",
                "worker_spawn",
                r#"["send_input","notify","cancel","stop","restore","remove","observe","custom"]"#,
                None,
            ),
            (
                "duplicate",
                "spawned",
                "worker_spawn",
                r#"["send_input","notify","cancel","stop","restore","remove","remove"]"#,
                None,
            ),
            (
                "nonstring",
                "spawned",
                "worker_spawn",
                r#"["send_input","notify","cancel","stop","restore","remove",7]"#,
                None,
            ),
            (
                "object",
                "spawned",
                "worker_spawn",
                r#"{"observe":true}"#,
                None,
            ),
            ("malformed", "spawned", "worker_spawn", "[", None),
            (
                "already",
                "spawned",
                "worker_spawn",
                r#"["send_input","notify","cancel","stop","restore","remove","observe","workdir_connections"]"#,
                None,
            ),
        ];
        for (id, relation, origin, permissions, revoked) in cases {
            conn.execute("INSERT INTO worker_control_grants(grant_id,workspace_id,controller_runtime_id,controller_worker_id,subject_runtime_id,subject_worker_id,relation,origin,permissions_json,operation_id,created_at,revoked_at)
                VALUES(?1,'w','r','legacy','r','pending',?2,?3,?4,?1,'original-time',?5)",
                params![id,relation,origin,permissions,revoked]).unwrap();
        }
        conn.execute_batch("INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at) VALUES('other','owner','Other','active','1','1');
            INSERT INTO worker_registry(workspace_id,worker_id,runtime_id,display_name,retention_state,created_at,updated_at)
                VALUES('other','legacy','r','Other parent','normal','1','1'),('other','pending','r','Other child','normal','1','1'),
                      ('w','historical','r','Old parent','normal','1','1'),('other','historical','r','Other old parent','normal','1','1');
            INSERT INTO worker_create_reservations(workspace_id,allocation_key,worker_id,runtime_id,create_fingerprint,state,created_at,updated_at,singleton_key,singleton_generation)
                VALUES('w','source-allocation','historical','r','original-fingerprint','removed','1','1','manager-owner',1);").unwrap();
        // Same grant id in another Workspace must not be updated by the eligible
        // row's grant_id alone. This remains a non-manager peer relation.
        conn.execute("INSERT INTO worker_control_grants(grant_id,workspace_id,controller_runtime_id,controller_worker_id,subject_runtime_id,subject_worker_id,relation,origin,permissions_json,operation_id,created_at)
            VALUES('spawned','other','r','legacy','r','pending','peer','worker_spawn',?1,'peer-operation','original-time')", [LEGACY_MANAGER]).unwrap();
        for (workspace, id, saved_grant) in [
            ("w", "continued", "continued"),
            ("w", "wrong-continuation", "different-grant"),
            ("other", "foreign-source", "foreign-source"),
        ] {
            let connection = serde_json::json!({
                "allocation_key":"source-allocation", "owner_key":"manager-owner", "owner_generation":1,
                "controller":{"runtime_id":"r","worker_id":"historical"}, "spawn_grant_id":saved_grant,
            }).to_string();
            conn.execute("INSERT INTO worker_control_grants(grant_id,workspace_id,controller_runtime_id,controller_worker_id,subject_runtime_id,subject_worker_id,relation,origin,permissions_json,operation_id,created_at,continuation_key,continuation_side,continuation_connection_json)
                VALUES(?1,?2,'r','historical','r','pending','spawned','worker_spawn',?3,?1,'original-time','manager-owner','controller',?4)",
                params![id,workspace,LEGACY_MANAGER,connection]).unwrap();
        }
        // The real continuation-aware deletion trigger preserves the grant but
        // removes its old endpoint. Only w has the saved same-Workspace source.
        conn.execute(
            "DELETE FROM worker_registry WHERE worker_id='historical'",
            [],
        )
        .unwrap();
    }

    #[test]
    fn schema151_refines_only_exact_legacy_spawn_managers_once_without_changing_provenance() {
        for version in OLDEST_SCHEMA_VERSION..=150 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("spawn-managers.db");
            super::super::tests::prepare_retained_schema(&path, version);
            let conn = Connection::open(&path).unwrap();
            configure_sqlite(&conn).unwrap();
            seed_legacy_evidence(&conn);
            seed_spawn_manager_grants(&conn);
            let before = snapshot(&conn);
            let mut expected = before["worker_control_grants"].clone();
            for row in &mut expected {
                if row[1] == Value::Text("w".into())
                    && matches!(&row[0], Value::Text(id) if ["spawned", "assigned", "permuted", "continued"].contains(&id.as_str()))
                {
                    let Value::Text(original) = &row[8] else {
                        panic!("permission encoding");
                    };
                    let mut permissions: Vec<String> = serde_json::from_str(original).unwrap();
                    permissions.push("workdir_connections".into());
                    row[8] = Value::Text(serde_json::to_string(&permissions).unwrap());
                }
            }
            // Real migration preflight is read-only, including permission data.
            SqliteWorkspaceStore::migration_plan(&path).unwrap();
            assert_eq!(snapshot(&conn), before);
            drop(conn);
            let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
            store.with_conn(|conn| {
                assert_eq!(table_rows(conn, "worker_control_grants"), expected);
                assert_eq!(table_rows(conn, "worker_create_reservations"), before["worker_create_reservations"]);
                assert_eq!(table_rows(conn, "worker_singleton_owners"), before["worker_singleton_owners"]);
                // A later exact-legacy-shaped grant is NOT widened by reopen or
                // reads. Only the versioned migration may refine saved grants.
                conn.execute("INSERT INTO worker_control_grants(grant_id,workspace_id,controller_runtime_id,controller_worker_id,subject_runtime_id,subject_worker_id,relation,origin,permissions_json,operation_id,created_at)
                    VALUES('after-migration','w','r','legacy','r','pending','spawned','worker_spawn',?1,'after-migration','later')", [LEGACY_MANAGER])?;
                Ok(())
            }).unwrap();
            drop(store);
            let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
            let late = reopened
                .get_worker_control_grant("w", "after-migration")
                .unwrap()
                .unwrap();
            assert_eq!(
                late.permissions,
                serde_json::from_str::<Vec<String>>(LEGACY_MANAGER).unwrap()
            );
            reopened
                .with_conn(|conn| {
                    let mut grants = table_rows(conn, "worker_control_grants");
                    grants.retain(|row| row[0] != Value::Text("after-migration".into()));
                    assert_eq!(grants, expected);
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn retained_inputs_upgrade_to_fresh_shape_without_rewriting_assignment_or_claim_evidence() {
        let body_started = std::time::Instant::now();
        let mut reference_elapsed = std::time::Duration::ZERO;
        for version in OLDEST_SCHEMA_VERSION..=150 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("server.db");
            super::super::tests::prepare_retained_schema(&path, version);
            let conn = Connection::open(&path).unwrap();
            configure_sqlite(&conn).unwrap();
            seed_legacy_evidence(&conn);
            let before = snapshot(&conn);
            let plan = SqliteWorkspaceStore::migration_plan(&path).unwrap();
            assert_eq!(plan.current_schema_version, version);
            assert_eq!(
                plan.migrations.last().unwrap().version,
                LATEST_SCHEMA_VERSION
            );
            assert_eq!(
                snapshot(&conn),
                before,
                "preflight changed schema {version}"
            );
            // Before151 this current, open assignment really vetoed lifecycle.
            assert!(
                conn.execute("DELETE FROM worker_registry WHERE worker_id='legacy'", [])
                    .is_err()
            );
            drop(conn);
            let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
            store.with_conn(|conn| {
                for table in ["ticket_worker_assignments", "ticket_current_worker_assignments", "ticket_worker_assignment_events", "ticket_assignment_operations", "ticket_assignment_work_releases"] {
                    assert_eq!(table_rows(conn, table), before[table], "changed {table} from {version}");
                }
                assert_eq!(rows(conn, &format!("SELECT * FROM __yoi_schema_migrations WHERE version <= {version} ORDER BY version")), before["__yoi_schema_migrations"]);
                assert_eq!(rows(conn, "SELECT * FROM ticket_schema_migrations WHERE version <= 17 ORDER BY version"), before["ticket_schema_migrations"]);
                let mut actual = storage_formats::convergence_schema_signature(conn)?;
                let reference_started = std::time::Instant::now();
                let mut expected = storage_formats::convergence_schema_signature(&storage_formats::current_reference()?)?;
                expected.remove("__yoi_storage_identity");
                reference_elapsed += reference_started.elapsed();
                // Database identity is installed by open, not by schema composition.
                actual.remove("__yoi_storage_identity");
                let differences = actual.keys().chain(expected.keys()).filter(|name| actual.get(*name) != expected.get(*name)).collect::<std::collections::BTreeSet<_>>();
                assert!(differences.is_empty(), "schema differences: {differences:?}");
                assert_eq!(rows(conn, "SELECT record_id,worker_id,actor,at,json_extract(provenance_json,'$.assignment_id'),json_extract(provenance_json,'$.role') FROM typed_ticket_related_workers ORDER BY record_id"), vec![
                    vec![Value::Text("legacy-assignment:immutable-contributor".into()), Value::Text("legacy".into()), Value::Text("contributor-actor".into()), Value::Text("earlier-time".into()), Value::Text("immutable-contributor".into()), Value::Text("contributor".into())],
                    vec![Value::Text("legacy-assignment:immutable-worker".into()), Value::Text("legacy".into()), Value::Text("assigner".into()), Value::Text("original-time".into()), Value::Text("immutable-worker".into()), Value::Text("worker".into())],
                ]);
                // Pending claims still fence competing work. They were not
                // converted to relations or marked successful by this upgrade.
                assert!(ensure_no_competing_ticket_claim(conn, "w", "t2", None, "competitor").is_err());
                assert!(conn.execute("UPDATE ticket_worker_assignments SET role='owner' WHERE assignment_id='immutable-worker'", []).is_err());
                assert!(conn.execute("UPDATE typed_ticket_related_workers SET actor='rewritten'", []).is_err());
                assert!(conn.execute("DELETE FROM typed_ticket_related_workers", []).is_err());
                assert!(conn.execute("INSERT INTO managed_worker_workdir_operations VALUES('missing','op','source','{}','{}','{}')", []).is_err());
                conn.execute("UPDATE worker_registry SET runtime_id='moved' WHERE worker_id='legacy'", [])?;
                conn.execute("DELETE FROM worker_registry WHERE worker_id='legacy'", [])?;
                assert_eq!(table_rows(conn, "ticket_current_worker_assignments"), before["ticket_current_worker_assignments"]);
                validate_workspace_resource_references(conn)?;
                ticket::verify_sqlite_ticket_schema(conn)?;
                Ok(())
            }).unwrap();
        }
        eprintln!(
            "retained_schema_fixture_timing reference_ns={} body_ns={} inputs={}",
            reference_elapsed.as_nanos(),
            body_started.elapsed().as_nanos(),
            150 - OLDEST_SCHEMA_VERSION + 1
        );
    }

    #[test]
    fn final_receipt_failure_rolls_back_component_upgrade_veto_removal_and_managed_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollback.db");
        super::super::tests::prepare_retained_schema(&path, 150);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        seed_legacy_evidence(&conn);
        seed_spawn_manager_grants(&conn);
        conn.execute_batch("CREATE TRIGGER fail_workspace151 BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=151 BEGIN SELECT RAISE(ABORT,'injected151'); END;").unwrap();
        let before = snapshot(&conn);
        let error = migrate(&conn).unwrap_err();
        assert!(error.to_string().contains("injected151"), "{error}");
        assert!(conn.is_autocommit());
        assert_eq!(snapshot(&conn), before);
        storage_formats::verify_history(&conn, 150).unwrap();
        conn.execute_batch("DROP TRIGGER fail_workspace151")
            .unwrap();
        migrate(&conn).unwrap();
        storage_formats::verify_history(&conn, 151).unwrap();
        drop(conn);
        drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        storage_formats::verify_history(&conn, LATEST_SCHEMA_VERSION).unwrap();
    }

    #[test]
    fn retained_and_latest_verification_reject_wrong_component_boundary_and_worker_veto_drift() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("historical.db");
        super::super::tests::prepare_retained_schema(&path, 150);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        // A historical verifier must not silently compose Ticket18 as its
        // reference, nor accept a missing published lifecycle program.
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute_batch("DROP TRIGGER ticket_unfinished_work_blocks_worker_delete")
            .unwrap();
        assert!(storage_formats::verify_history(&tx, 150).is_err());
        tx.rollback().unwrap();
        ticket::migrate_sqlite_ticket_schema(&conn).unwrap();
        let before = snapshot(&conn);
        assert!(storage_formats::verify_history(&conn, 150).is_err());
        assert_eq!(snapshot(&conn), before);

        let retained_path = dir.path().join("retained151.db");
        super::super::tests::prepare_retained_schema(&retained_path, 151);
        let retained = Connection::open(&retained_path).unwrap();
        configure_sqlite(&retained).unwrap();
        let latest = storage_formats::current_reference().unwrap();
        latest
            .execute(
                "INSERT INTO __yoi_schema_migrations(version,name) VALUES(?1,?2)",
                params![LATEST_SCHEMA_VERSION, SCHEMA_BASELINE_NAME],
            )
            .unwrap();
        for (conn, version) in [(&retained, 151), (&latest, LATEST_SCHEMA_VERSION)] {
            storage_formats::verify_history(conn, version).unwrap();
            conn.execute_batch(legacy_worker_veto_schema().unwrap())
                .unwrap();
            let before = snapshot(conn);
            assert!(storage_formats::verify_history(conn, version).is_err());
            assert_eq!(snapshot(conn), before);
        }
    }
}
