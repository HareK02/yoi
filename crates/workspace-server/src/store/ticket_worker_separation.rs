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
    let component_error = |error| {
        Error::Store(format!(
            "Workspace Ticket schema boundary verification failed: {error}"
        ))
    };
    if current_ticket {
        ticket::verify_sqlite_ticket_schema(conn).map_err(component_error)?;
    } else {
        // The component historical API verifies the actual supported version at
        // or above its boundary. Published Workspace146..150 specifically carried
        // Ticket17, so also reject a premature component upgrade, without repair.
        ticket::verify_historical_sqlite_ticket_schema(
            conn,
            ticket::HistoricalTicketSchemaTarget::PlanRetired17,
        )
        .map_err(component_error)?;
        let version: i64 = conn.query_row(
            "SELECT MAX(version) FROM ticket_schema_migrations",
            [],
            |row| row.get(0),
        )?;
        if version != 17 {
            return Err(Error::Store(
                "retained Workspace schema requires the published Ticket17 boundary".into(),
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
    ticket::migrate_sqlite_ticket_schema_in_transaction(&tx).map_err(|error| {
        Error::Store(format!("Ticket Worker relation migration failed: {error}"))
    })?;
    tx.execute_batch(REMOVE_WORKER_VETOES)?;
    managed_workdirs::migrate_managed_workdir_operations(&tx)?;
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

    #[test]
    fn retained_inputs_upgrade_to_fresh_shape_without_rewriting_assignment_or_claim_evidence() {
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
            assert_eq!(plan.migrations.last().unwrap().version, 151);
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
                let mut expected = storage_formats::convergence_schema_signature(&storage_formats::current_reference()?)?;
                // Database identity is installed by open, not by schema composition.
                actual.remove("__yoi_storage_identity");
                expected.remove("__yoi_storage_identity");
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
    }

    #[test]
    fn final_receipt_failure_rolls_back_component_upgrade_veto_removal_and_managed_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollback.db");
        super::super::tests::prepare_retained_schema(&path, 150);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        seed_legacy_evidence(&conn);
        conn.execute_batch("CREATE TRIGGER fail_workspace151 BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=151 BEGIN SELECT RAISE(ABORT,'injected151'); END;").unwrap();
        let before = snapshot(&conn);
        let error = migrate(&conn).unwrap_err();
        assert!(error.to_string().contains("injected151"), "{error}");
        assert!(conn.is_autocommit());
        assert_eq!(snapshot(&conn), before);
        storage_formats::verify_history(&conn, 150).unwrap();
        conn.execute_batch("DROP TRIGGER fail_workspace151")
            .unwrap();
        drop(conn);
        drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        storage_formats::verify_history(&conn, 151).unwrap();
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

        let latest = storage_formats::current_reference().unwrap();
        latest
            .execute(
                "INSERT INTO __yoi_schema_migrations(version,name) VALUES(151,?1)",
                [SCHEMA_BASELINE_NAME],
            )
            .unwrap();
        storage_formats::verify_history(&latest, 151).unwrap();
        latest
            .execute_batch(legacy_worker_veto_schema().unwrap())
            .unwrap();
        let before = snapshot(&latest);
        assert!(storage_formats::verify_history(&latest, 151).is_err());
        assert_eq!(snapshot(&latest), before);
    }
}
