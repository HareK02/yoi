// Included in store::tests. Exercise the production preflight/open boundary and
// schema148 transaction against isolated tempfile DBs, never a running DB. The
// small verifier matrix owns provenance rules; file tests own durability/rollback.
mod schema_convergence_contract {
    use super::*;
    use rusqlite::types::Value;
    use std::collections::BTreeMap;

    const INDEXES: [(&str, i64); 3] = [
        ("idx_worker_mutation_source_proof_jtis_expiry", 51),
        ("ux_worker_workdir_attachment_reservation_id", 64),
        ("idx_worker_registry_workspace_runtime_worker", 75),
    ];
    const GUARDS: [&str; 2] = [
        "workdir_registry_insert_blocked_by_runtime_removal",
        "workdir_registry_update_blocked_by_runtime_removal",
    ];

    fn rows(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
        let mut stmt = conn.prepare(sql).unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |row| {
            (0..columns)
                .map(|i| row.get(i))
                .collect::<rusqlite::Result<Vec<Value>>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    fn snapshot(conn: &Connection) -> BTreeMap<String, Vec<Vec<Value>>> {
        let names = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let mut saved = BTreeMap::new();
        saved.insert(
            "!schema".into(),
            rows(conn, "SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name"),
        );
        for name in names {
            let columns = conn
                .prepare(&format!("SELECT * FROM \"{name}\" LIMIT 0"))
                .unwrap()
                .column_count();
            let order = (1..=columns)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",");
            saved.insert(
                name.clone(),
                rows(conn, &format!("SELECT * FROM \"{name}\" ORDER BY {order}")),
            );
        }
        saved
    }

    fn program(conn: &Connection, name: &str) -> String {
        conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE name=?1",
            [name],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn carried_history(conn: &Connection, baseline: i64, current: i64) {
        conn.execute("DELETE FROM __yoi_schema_migrations", [])
            .unwrap();
        conn.execute(
            "INSERT INTO __yoi_schema_migrations(version,name,applied_at) VALUES(?1,?2,'original-baseline-time')",
            params![baseline, SCHEMA_BASELINE_NAME],
        ).unwrap();
        let mut names = HISTORICAL_MIGRATION_NAMES.to_vec();
        names.extend([
            (
                119,
                "Published schema tail convergence and canonical config source history",
            ),
            (
                120,
                "Worker removal original Subject release validation checkpoints",
            ),
            (121, "Backend cleanup complete invocation history origins"),
            (146, worker_management::MIGRATION_NAME),
            (147, objective_retirement::MIGRATION_NAME),
        ]);
        names.sort_by_key(|(version, _)| *version);
        for (version, name) in names
            .into_iter()
            .filter(|(version, _)| *version > baseline && *version <= current)
        {
            conn.execute(
                "INSERT INTO __yoi_schema_migrations(version,name,applied_at) VALUES(?1,?2,'original-carried-time')",
                params![version, name],
            ).unwrap();
        }
    }

    fn fixture(version: i64, baseline: i64) -> (tempfile::TempDir, std::path::PathBuf, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schema-convergence.db");
        prepare_retained_schema(&path, version);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        carried_history(&conn, baseline, version);
        storage_formats::verify_history(&conn, version).unwrap();
        (dir, path, conn)
    }

    fn replace_guard(conn: &Connection, name: &str, sql: &str) {
        conn.execute_batch(&format!("DROP TRIGGER {name}; {sql};"))
            .unwrap();
    }

    fn legacy_guard(sql: &str) -> String {
        assert!(sql.contains("WHEN EXISTS"));
        sql.replacen(
            "WHEN EXISTS",
            "WHEN NEW.runtime_id IS NOT NULL AND EXISTS",
            1,
        )
    }

    fn legacy_physical_shape(conn: &Connection) {
        for (name, _) in INDEXES {
            conn.execute_batch(&format!("DROP INDEX {name};")).unwrap();
        }
        for name in GUARDS {
            replace_guard(conn, name, &legacy_guard(&program(conn, name)));
        }
    }

    // Rebuild the three empty Ticket assignment tables together to select the
    // other complete Host-FK generation accepted by Ticket's owning verifier.
    fn toggle_ticket_workspace_fks(conn: &Connection) {
        let reference = Connection::open_in_memory().unwrap();
        reference
            .execute_batch(ticket::TICKET_ASSIGNMENT_SCHEMA_SQL)
            .unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        for name in [
            "ticket_assignment_operations",
            "ticket_worker_assignment_events",
            "ticket_worker_assignments",
        ] {
            let sql = program(conn, name);
            let variant = program(&reference, name);
            assert_ne!(variant, sql, "{name}");
            let programs = conn
                .prepare("SELECT sql FROM sqlite_schema WHERE tbl_name=?1 AND type IN ('index','trigger') AND sql IS NOT NULL ORDER BY name")
                .unwrap()
                .query_map([name], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            conn.execute_batch(&format!("DROP TABLE {name}; {variant};"))
                .unwrap();
            for sql in programs {
                conn.execute_batch(&sql).unwrap();
            }
        }
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        ticket_worker_separation::verify_ticket_boundary(conn, false).unwrap();
    }

    fn populate(conn: &Connection) {
        conn.execute_batch("INSERT INTO accounts VALUES('convergence-owner','user','convergence-owner','Owner','created','updated');
            INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at) VALUES('w','convergence-owner','Original Workspace','active','created','updated');
            INSERT INTO repositories(workspace_id,repository_id,repository_key,kind,provider,uri,default_ref,created_at,updated_at,source_kind,source_uri,source_fingerprint,observed_status) VALUES('w','repo','main','git','git','/fixture','develop','1','2','local_path','/fixture','sha256:fixture','unverified');
            INSERT INTO workdir_registry(workspace_id,workdir_id,source_kind,runtime_id,repository_id,materialization_status,cleanliness,created_at,updated_at) VALUES('w','first','repository','runtime','repo','present','clean','1','2'),('w','second','repository','runtime','repo','present','dirty','3','4');
            INSERT INTO worker_workdir_attachment_reservations VALUES('w','first','original-reservation','original-time');
            INSERT INTO worker_registry(workspace_id,worker_id,runtime_id,display_name,retention_state,created_at,updated_at) VALUES('w','worker','runtime','Original Worker','pinned','created','updated');
            INSERT INTO worker_mutation_source_proof_jtis VALUES('w','runtime','original-jti',123456,'original-time');
            INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,created_by,created_at,updated_at,workflow_state,workflow_state_explicit) VALUES('w','ticket','original-ticket','Original title','open','task','P1','original-user','created','updated','open',1);
            INSERT INTO workspace_resource_keys VALUES('w','ticket','ticket',1,'T-1','original-allocation');
            INSERT INTO workspace_resource_key_counters VALUES('w','ticket',2);
            INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,author,at,body) VALUES('w','ticket',-1,'ticket:-1','comment','original-user','original-time','Original bytes 日本語\r\n');
            INSERT INTO typed_ticket_artifacts VALUES('w','ticket','original.bin',X'00FF0102');
            INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,assigned_by,assigned_at) VALUES('w','ticket','original-assignment','orchestrator','subject','original-subject','original-user','original-time');").unwrap();
    }

    fn comparable_shape(conn: &Connection) -> BTreeMap<String, (String, String, Vec<String>)> {
        storage_formats::convergence_schema_signature(conn)
            .unwrap()
            .into_iter()
            // Existing owning verifiers accept these historical table variants.
            // Their exact definitions are separately checked as unchanged below.
            .filter(|(name, _)| name.as_str() != "worker_create_reservations")
            .collect()
    }

    #[test]
    fn carried_146_and_147_dry_run_preserves_source_then_open_converges_without_rewriting_rows() {
        for version in [146, 147] {
            let (_dir, path, conn) = fixture(version, 50);
            legacy_physical_shape(&conn);
            if version == 147 {
                toggle_ticket_workspace_fks(&conn);
            }
            populate(&conn);
            storage_formats::verify_history(&conn, version).unwrap();
            let before = snapshot(&conn);
            let tables = rows(
                &conn,
                "SELECT name,sql FROM sqlite_schema WHERE type='table' AND name!='__yoi_storage_identity' ORDER BY name",
            );
            let plan = SqliteWorkspaceStore::migration_plan(&path).unwrap();
            assert_eq!(plan.current_schema_version, version);
            let mut expected = Vec::new();
            if version == 146 {
                expected.push(WorkspaceSchemaMigrationStep {
                    version: 147,
                    name: objective_retirement::MIGRATION_NAME.into(),
                });
            }
            expected.push(WorkspaceSchemaMigrationStep {
                version: 148,
                name: schema_convergence::MIGRATION_NAME.into(),
            });
            expected.push(WorkspaceSchemaMigrationStep {
                version: 149,
                name: external_workdir_owner::MIGRATION_NAME.into(),
            });
            expected.push(WorkspaceSchemaMigrationStep {
                version: 150,
                name: runtime_enrollment_store::MIGRATION_NAME.into(),
            });
            expected.push(WorkspaceSchemaMigrationStep {
                version: 151,
                name: ticket_worker_separation::MIGRATION_NAME.into(),
            });
            expected.push(WorkspaceSchemaMigrationStep {
                version: 152,
                name: external_workdir_retirement::MIGRATION_NAME.into(),
            });
            expected.extend([
                WorkspaceSchemaMigrationStep {
                    version: 153,
                    name: ticket_comment_inputs::MIGRATION_NAME.into(),
                },
                WorkspaceSchemaMigrationStep {
                    version: 154,
                    name: backend_job_result_handling::CONVERGENCE_NAME.into(),
                },
                WorkspaceSchemaMigrationStep {
                    version: 155,
                    name: job_repository_convergence::MIGRATION_NAME.into(),
                },
                WorkspaceSchemaMigrationStep {
                    version: 156,
                    name: crate::user_notifications::MIGRATION_NAME.into(),
                },
                WorkspaceSchemaMigrationStep {
                    version: 157,
                    name: retire_ticket_assignments::MIGRATION_NAME.into(),
                },
                WorkspaceSchemaMigrationStep {
                    version: 158,
                    name: runtime_cleanup_schema::MIGRATION_NAME.into(),
                },
            ]);
            assert_eq!(plan.migrations, expected);
            assert_eq!(snapshot(&conn), before, "dry-run changed schema{version}");
            // Check this migration's row/table preservation at its own boundary;
            // later schema changes have separate conversion contracts.
            if version == 146 {
                objective_retirement::migrate(&conn).unwrap();
            }
            schema_convergence::migrate(&conn).unwrap();
            storage_formats::verify_history(&conn, 148).unwrap();
            ticket_worker_separation::verify_ticket_boundary(&conn, false).unwrap();
            let after = snapshot(&conn);
            for (table, saved) in &before {
                if table == "!schema" || table == "__yoi_schema_migrations" {
                    continue;
                }
                if [
                    "objectives",
                    "objective_events",
                    "objective_resources",
                    "objective_ticket_links",
                ]
                .contains(&table.as_str())
                {
                    assert!(saved.is_empty()); // Objective conversion is owned by its suite.
                    continue;
                }
                assert_eq!(&after[table], saved, "schema{version}: changed {table}");
            }
            assert_eq!(
                rows(
                    &conn,
                    &format!(
                        "SELECT * FROM __yoi_schema_migrations WHERE version<={version} ORDER BY version"
                    )
                ),
                before["__yoi_schema_migrations"]
            );
            assert_eq!(
                rows(
                    &conn,
                    "SELECT version,name FROM __yoi_schema_migrations WHERE version=148"
                ),
                vec![vec![
                    Value::Integer(148),
                    Value::Text(schema_convergence::MIGRATION_NAME.into())
                ]]
            );
            if version == 147 {
                assert_eq!(
                    rows(
                        &conn,
                        "SELECT name,sql FROM sqlite_schema WHERE type='table' AND name!='__yoi_storage_identity' ORDER BY name"
                    ),
                    tables,
                    "convergence must not rebuild tables or FKs"
                );
            }
            external_workdir_owner::migrate(&conn).unwrap();
            runtime_enrollment_store::migrate(&conn).unwrap();
            // Open owns storage-identity adoption, which is not a domain migration.
            // Compare fully opened stores, then verify that the next open is inert.
            drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
            let after = snapshot(&conn);
            let fresh_dir = tempfile::tempdir().unwrap();
            let fresh =
                SqliteWorkspaceStore::open_for_test(fresh_dir.path().join("server.db")).unwrap();
            let actual = comparable_shape(&conn);
            let expected = fresh.with_conn(|c| Ok(comparable_shape(c))).unwrap();
            let differences = actual
                .iter()
                .filter(|(name, program)| expected.get(*name) != Some(*program))
                .map(|(name, _)| name)
                .collect::<Vec<_>>();
            assert!(
                differences.is_empty(),
                "schema objects differ: {differences:?}"
            );
            assert_eq!(actual.len(), expected.len());
            assert_eq!(
                rows(&conn, "SELECT count(*) FROM pragma_foreign_key_check"),
                vec![vec![Value::Integer(0)]]
            );
            drop(conn);
            drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
            assert_eq!(
                snapshot(&Connection::open(&path).unwrap()),
                after,
                "reopen appended a receipt or changed rows"
            );
        }
    }

    #[test]
    fn missing_indexes_and_legacy_guards_require_a_baseline_before_their_carried_receipt() {
        let (_dir, path, conn) = fixture(147, 50);
        for (name, origin) in INDEXES {
            let sql = program(&conn, name);
            for baseline in [origin - 1, origin, 147] {
                carried_history(&conn, baseline, 147);
                storage_formats::verify_history(&conn, 147).unwrap();
                conn.execute_batch(&format!("DROP INDEX {name};")).unwrap();
                let before = snapshot(&conn);
                assert_eq!(
                    storage_formats::verify_history(&conn, 147).is_ok(),
                    baseline < origin,
                    "{name}, baseline {baseline}"
                );
                if baseline == 147 {
                    assert!(
                        SqliteWorkspaceStore::migration_plan(&path).is_err(),
                        "fresh147: {name}"
                    );
                    assert!(
                        SqliteWorkspaceStore::open_for_test(&path).is_err(),
                        "fresh147: {name}"
                    );
                }
                assert_eq!(snapshot(&conn), before);
                conn.execute_batch(&sql).unwrap();
            }
        }
        for name in GUARDS {
            let sql = program(&conn, name);
            for baseline in [63, 64, 147] {
                carried_history(&conn, baseline, 147);
                replace_guard(&conn, name, &legacy_guard(&sql));
                let before = snapshot(&conn);
                assert_eq!(
                    storage_formats::verify_history(&conn, 147).is_ok(),
                    baseline < 64,
                    "{name}, baseline {baseline}"
                );
                assert_eq!(snapshot(&conn), before);
                replace_guard(&conn, name, &sql);
            }
        }
    }

    #[test]
    fn schema148_requires_named_indexes_and_canonical_guards_even_with_old_provenance() {
        let (_dir, path, conn) = fixture(147, 50);
        legacy_physical_shape(&conn);
        schema_convergence::migrate(&conn).unwrap();
        for (name, _) in INDEXES {
            let sql = program(&conn, name);
            conn.execute_batch(&format!("DROP INDEX {name};")).unwrap();
            let before = snapshot(&conn);
            assert!(
                storage_formats::verify_history(&conn, 148).is_err(),
                "{name}"
            );
            assert!(SqliteWorkspaceStore::migration_plan(&path).is_err());
            assert!(SqliteWorkspaceStore::open_for_test(&path).is_err());
            assert_eq!(snapshot(&conn), before);
            conn.execute_batch(&sql).unwrap();
        }
        for name in GUARDS {
            let sql = program(&conn, name);
            replace_guard(&conn, name, &legacy_guard(&sql));
            let before = snapshot(&conn);
            assert!(
                storage_formats::verify_history(&conn, 148).is_err(),
                "{name}"
            );
            assert!(SqliteWorkspaceStore::migration_plan(&path).is_err());
            assert!(SqliteWorkspaceStore::open_for_test(&path).is_err());
            assert_eq!(snapshot(&conn), before);
            replace_guard(&conn, name, &sql);
        }
    }

    #[test]
    fn receipt_insert_fault_rolls_back_indexes_guards_rows_and_history_then_retry_commits_once() {
        let (_dir, path, conn) = fixture(147, 50);
        legacy_physical_shape(&conn);
        populate(&conn);
        conn.execute_batch("CREATE TRIGGER reject_schema_convergence BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=148 BEGIN SELECT RAISE(ABORT,'injected v148 receipt failure'); END;").unwrap();
        let before = snapshot(&conn);
        let error = schema_convergence::migrate(&conn).unwrap_err();
        assert!(
            error.to_string().contains("injected v148 receipt failure"),
            "{error}"
        );
        assert_eq!(snapshot(&conn), before);
        drop(conn);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        assert_eq!(snapshot(&conn), before, "rollback was not durable");
        conn.execute_batch("DROP TRIGGER reject_schema_convergence;")
            .unwrap();
        drop(conn);
        drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            rows(
                &conn,
                "SELECT * FROM __yoi_schema_migrations WHERE version<148 ORDER BY version"
            ),
            before["__yoi_schema_migrations"]
        );
        let after = snapshot(&conn);
        drop(conn);
        drop(SqliteWorkspaceStore::open_for_test(&path).unwrap());
        assert_eq!(snapshot(&Connection::open(&path).unwrap()), after);
    }

    #[test]
    fn attachment_unique_conflict_rolls_back_all_ddl_without_deduplicating_saved_rows() {
        let (_dir, path, conn) = fixture(147, 50);
        legacy_physical_shape(&conn);
        populate(&conn);
        conn.execute("INSERT INTO worker_workdir_attachment_reservations VALUES('w','second','original-reservation','second-time')", []).unwrap();
        storage_formats::verify_history(&conn, 147).unwrap();
        let before = snapshot(&conn);
        let error = schema_convergence::migrate(&conn).unwrap_err();
        assert!(
            error.to_string().contains("UNIQUE constraint failed"),
            "{error}"
        );
        assert_eq!(snapshot(&conn), before);
        drop(conn);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        assert_eq!(snapshot(&conn), before);
        assert!(SqliteWorkspaceStore::migration_plan(&path).is_err());
        assert!(SqliteWorkspaceStore::open_for_test(&path).is_err());
        assert_eq!(snapshot(&conn), before);
        conn.execute(
            "DELETE FROM worker_workdir_attachment_reservations WHERE workdir_id='second'",
            [],
        )
        .unwrap();
        schema_convergence::migrate(&conn).unwrap();
        assert_eq!(
            rows(
                &conn,
                "SELECT reservation_id,reserved_at FROM worker_workdir_attachment_reservations"
            ),
            vec![vec![
                Value::Text("original-reservation".into()),
                Value::Text("original-time".into())
            ]]
        );
        storage_formats::verify_history(&conn, 148).unwrap();
    }

    #[test]
    fn carried_provenance_does_not_authorize_unknown_index_or_guard_programs() {
        let (_dir, path, conn) = fixture(147, 50);
        // Each altered program retains its known name. Neither preflight nor the
        // migration may silently replace an unknown definition with a reference.
        let corruptions = [
            (
                "idx_worker_mutation_source_proof_jtis_expiry",
                "CREATE INDEX idx_worker_mutation_source_proof_jtis_expiry ON worker_mutation_source_proof_jtis(consumed_at)",
            ),
            (
                "ux_worker_workdir_attachment_reservation_id",
                "CREATE INDEX ux_worker_workdir_attachment_reservation_id ON worker_workdir_attachment_reservations(workspace_id,reservation_id)",
            ),
            (
                "idx_worker_registry_workspace_runtime_worker",
                "CREATE UNIQUE INDEX idx_worker_registry_workspace_runtime_worker ON worker_registry(workspace_id,runtime_id,worker_id) WHERE retention_state='pinned'",
            ),
        ];
        for (name, corrupted) in corruptions {
            let original = program(&conn, name);
            conn.execute_batch(&format!("DROP INDEX {name}; {corrupted};"))
                .unwrap();
            let before = snapshot(&conn);
            assert!(
                SqliteWorkspaceStore::migration_plan(&path).is_err(),
                "{name}"
            );
            assert!(
                SqliteWorkspaceStore::open_for_test(&path).is_err(),
                "{name}"
            );
            assert!(schema_convergence::migrate(&conn).is_err(), "{name}");
            assert_eq!(snapshot(&conn), before);
            conn.execute_batch(&format!("DROP INDEX {name}; {original};"))
                .unwrap();
        }
        for name in GUARDS {
            let original = program(&conn, name);
            let corrupted =
                legacy_guard(&original).replace("'pending', 'cleanup_pending'", "'pending'");
            assert_ne!(corrupted, legacy_guard(&original));
            replace_guard(&conn, name, &corrupted);
            let before = snapshot(&conn);
            assert!(
                SqliteWorkspaceStore::migration_plan(&path).is_err(),
                "{name}"
            );
            assert!(
                SqliteWorkspaceStore::open_for_test(&path).is_err(),
                "{name}"
            );
            assert!(schema_convergence::migrate(&conn).is_err(), "{name}");
            assert_eq!(snapshot(&conn), before);
            replace_guard(&conn, name, &original);
        }
    }
}
