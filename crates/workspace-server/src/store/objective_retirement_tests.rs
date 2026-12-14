// Included in store::tests. These fixtures exercise the real retained migration
// and ordinary open/preflight paths; no running DB or historical author is used.
mod objective_retirement_contract {
    use super::*;
    use rusqlite::types::Value;
    use std::collections::BTreeMap;

    fn fixture() -> (tempfile::TempDir, std::path::PathBuf, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("objective-retirement.db");
        prepare_retained_schema(&path, 146);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        (dir, path, conn)
    }

    fn rows(conn: &Connection, query: &str) -> Vec<Vec<Value>> {
        let mut stmt = conn.prepare(query).unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |r| {
            (0..columns)
                .map(|i| r.get(i))
                .collect::<rusqlite::Result<Vec<Value>>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    fn without_assignee(rows: &[Vec<Value>]) -> Vec<Vec<Value>> {
        rows.iter()
            .cloned()
            .map(|mut row| {
                assert_eq!(row.remove(10), Value::Text("unchanged-assignee".into()));
                row
            })
            .collect()
    }
    fn snapshot(conn: &Connection) -> BTreeMap<String, Vec<Vec<Value>>> {
        let names = conn.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap().query_map([],|r|r.get::<_,String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        let mut saved = BTreeMap::new();
        saved.insert("schema".into(),rows(conn,"SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type,name"));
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

    fn populate(conn: &Connection) -> String {
        conn.execute_batch("INSERT INTO accounts VALUES('objective-owner','user','objective-owner','Owner','created','updated');
            INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at) VALUES('w','objective-owner','First','active','created','updated'),('other','objective-owner','Second','active','created','updated');
            INSERT INTO audit_events(workspace_id,audit_event_id,created_at,actor_kind,actor_key,actor_display,action,target_kind,target_id,outcome) VALUES('w','original-audit','old-time','user','original-user','Original user','objective.edit','objective','active','success');").unwrap();
        for ws in ["w", "other"] {
            conn.execute("INSERT INTO repositories(workspace_id,repository_id,repository_key,kind,provider,uri,default_ref,created_at,updated_at,source_kind,source_uri,source_fingerprint,observed_status) VALUES(?1,?1 || '-repo','main','git','git','/fixture','develop','1','1','local_path','/fixture','sha256:fixture','unverified')",[ws]).unwrap();
            for (index, (id, case)) in [
                ("single", "open"),
                ("multiple", "open"),
                ("has-parent", "closed"),
                ("old-parent", "open"),
                ("T-1", "open"),
                ("cleared-parent", "open"),
            ]
            .into_iter()
            .enumerate()
            {
                conn.execute("INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,created_by,created_at,updated_at,workflow_state,workflow_state_explicit,assignee) VALUES(?1,?2,?2,'Existing title',?3,'task','P1','original-user','ticket-created','ticket-updated',?3,1,'unchanged-assignee')",params![ws,id,case]).unwrap();
                // Valid retained Tickets already have canonical keys; parent/child
                // projections deliberately reject keyless linked records.
                let sequence = index as i64 + 10;
                conn.execute(
                    "INSERT INTO workspace_resource_keys VALUES(?1,'ticket',?2,?3,?4,'original-ticket-allocation')",
                    params![ws, id, sequence, format!("T-{sequence}")],
                )
                .unwrap();
                conn.execute("INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,author,at,body) VALUES(?1,?2,-1,?2 || ':-1','comment','original-user','ticket-created','Existing body bytes 日本語')",params![ws,id]).unwrap();
            }
            conn.execute(
                "INSERT INTO workspace_resource_key_counters VALUES(?1,'ticket',16)",
                [ws],
            )
            .unwrap();
            conn.execute("INSERT INTO typed_ticket_parent_links VALUES(?1,'has-parent','old-parent','original-parent-key')",[ws]).unwrap();
            conn.execute("INSERT INTO typed_ticket_parent_links VALUES(?1,'cleared-parent',NULL,'original-unlink-key')",[ws]).unwrap();
            conn.execute("INSERT INTO typed_ticket_relations VALUES(?1,'single','depends_on','has-parent','Original dependency','original-user','old-time')",[ws]).unwrap();
            conn.execute(
                "INSERT INTO typed_ticket_artifacts VALUES(?1,'single','existing.bin',X'00FF0102')",
                [ws],
            )
            .unwrap();
            conn.execute("INSERT INTO typed_ticket_event_attributes VALUES(?1,'single',-1,'original','metadata')",[ws]).unwrap();
            let judgment = ticket::TicketCaseHistoryEntry {
                operation_key: "existing-closure".into(),
                previous_closure_operation_key: None,
                action: ticket::TicketCaseAction::Close {
                    reason: ticket::TicketClosureReason::NotPlanned,
                },
                explanation: "Original judgment".into(),
                references: Vec::new(),
                author: "original-user".into(),
                at: "original-time".into(),
            };
            conn.execute("INSERT INTO typed_ticket_case_history VALUES(?1,'has-parent',0,'existing-closure','original-fingerprint',?2)",params![ws,serde_json::to_string(&judgment).unwrap()]).unwrap();
            conn.execute(
                "INSERT INTO typed_ticket_case_metadata VALUES(?1,'has-parent','existing-closure')",
                [ws],
            )
            .unwrap();
            // Subject delegation/tracking is independent of new parent links.
            conn.execute("INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,assigned_by,assigned_at) VALUES(?1,'single','original-assignment','orchestrator','subject','original-subject','original-user','original-time')",[ws]).unwrap();
            conn.execute("INSERT INTO typed_ticket_targets(workspace_id,ticket_id,ordinal,repository_key,ref_selector,access) VALUES(?1,'single',0,'main','develop','read_write')",[ws]).unwrap();
            conn.execute("INSERT INTO merge_requests(workspace_id,merge_request_id,repository_id,state,selector_from,selector_to,created_at,updated_at) VALUES(?1,'original-mr',?1 || '-repo',json_object('kind','completed','completion',json_object('kind','legacy','merge_event_id','original-merge')),'work/original','develop','1','2')",[ws]).unwrap();
            conn.execute("INSERT INTO merge_request_ticket_relations(workspace_id,merge_request_id,ticket_id,relation_kind,created_at) VALUES(?1,'original-mr','single','implements','1')",[ws]).unwrap();
            for state in [
                "active",
                "paused",
                "unknown",
                "done",
                "archived",
                "unrecognized-state",
                "",
            ] {
                conn.execute("INSERT INTO objectives VALUES(?1,?2,?3,?2,?4,'objective-created','objective-updated')",params![ws,state,format!("Title 日本語 {state}"),if state=="paused" {""} else {"# Original\r\n```rust\nlet x = 1;\n```\n[O-1](../O-1) 🦀\n"}]).unwrap();
            }
            for (objective, child, kind) in [
                ("active", "single", "original-kind"),
                ("active", "single", "second-kind"),
                ("active", "multiple", "member"),
                ("done", "multiple", "member"),
                ("archived", "has-parent", "member"),
                ("active", "cleared-parent", "member"),
            ] {
                conn.execute(
                    "INSERT INTO objective_ticket_links VALUES(?1,?2,?3,?4,'link-time')",
                    params![ws, objective, child, kind],
                )
                .unwrap();
            }
            for (event, kind, body) in [
                ("null-event", "state", None),
                ("empty-event", "custom-kind", Some("")),
                ("body-event", "comment", Some("Original event 日本語\r\n")),
            ] {
                conn.execute(
                    "INSERT INTO objective_events VALUES(?1,'active',?2,?3,?4,'event-time')",
                    params![ws, event, kind, body],
                )
                .unwrap();
            }
            conn.execute("INSERT INTO objective_resources VALUES(?1,'active','notes/日本語.md','Resource\r\nbody','text/markdown','resource-created','resource-updated')",[ws]).unwrap();
            conn.execute(
                "INSERT INTO objective_resources VALUES(?1,'paused','empty','',NULL,'1','2')",
                [ws],
            )
            .unwrap();
            // Distinct workspaces deliberately reuse source ID and O-* keys.
            conn.execute("INSERT INTO workspace_resource_keys VALUES(?1,'objective','active',42,'O-42','original-allocation')",[ws]).unwrap();
            conn.execute(
                "INSERT INTO workspace_resource_key_counters VALUES(?1,'objective',43)",
                [ws],
            )
            .unwrap();
            for (artifact, ticket, objective) in [
                ("dual", Some("single"), Some("active")),
                ("objective-only", None, Some("done")),
                ("ticket-only", Some("single"), None),
                ("unassociated", None, None),
            ] {
                conn.execute("INSERT INTO artifacts(workspace_id,artifact_id,kind,uri,media_type,sha256,size_bytes,summary,created_at,created_by_kind,created_by_key,created_by_display,created_by_source_kind,created_by_source_key,ticket_id,objective_id,event_id,worker_ref_kind,worker_ref_key,worker_display,repository_id,source_kind,source_reference) VALUES(?1,?2,'file','drive://original','application/octet-stream','original-sha',123,'Original summary','artifact-time','user','original-user','Original user','account','original-account',?3,?4,'body-event','worker','original-worker','Original worker',NULL,'original-source','original-reference')",params![ws,artifact,ticket,objective]).unwrap();
            }
        }
        let long = "長いMarkdown 🦀\r\n```text\n[O-42](/objectives/O-42)\n```\n".repeat(4096);
        conn.execute(
            "UPDATE objectives SET body_md=?1 WHERE workspace_id='w' AND objective_id='active'",
            [&long],
        )
        .unwrap();
        long
    }

    fn mapped(conn: &Connection, ws: &str, source: &str) -> String {
        conn.query_row("SELECT ticket_id FROM ticket_objective_origins WHERE workspace_id=?1 AND objective_id=?2",params![ws,source],|r|r.get(0)).unwrap()
    }

    #[test]
    fn objective_internal_id_collision_preserves_both_ticket_identities_after_146_upgrade() {
        let (_dir, path, conn) = fixture();
        populate(&conn);
        // populate gives both Workspaces single/T-10 and multiple/T-11, and
        // active/O-42. Add collisions only in w, using unused Objective keys.
        assert_eq!(
            rows(
                &conn,
                "SELECT count(*) FROM workspace_resource_keys WHERE workspace_id='w' AND resource_kind='objective' AND (sequence IN (43,44) OR resource_key IN ('O-43','O-44'))"
            ),
            vec![vec![Value::Integer(0)]]
        );
        conn.execute_batch("UPDATE typed_tickets SET slug='objective:alpha' WHERE workspace_id='w' AND ticket_id='single';
            UPDATE typed_tickets SET slug='O-43' WHERE workspace_id='w' AND ticket_id='multiple';
            INSERT INTO objectives(workspace_id,objective_id,title,state,body_md,created_at,updated_at) VALUES
                ('w','single','Colliding Objective','paused','Original Objective bytes 日本語','old-created','old-updated'),
                ('w','alpha','Slug collision Objective','done','Alpha Objective bytes 日本語','alpha-created','alpha-updated');
            INSERT INTO workspace_resource_keys VALUES('w','objective','single',43,'O-43','old-allocation');
            INSERT INTO workspace_resource_keys VALUES('w','objective','alpha',44,'O-44','alpha-allocation');
            UPDATE workspace_resource_key_counters SET next_sequence=45 WHERE workspace_id='w' AND resource_kind='objective';").unwrap();
        assert_eq!(current_schema_version(&conn).unwrap(), 146);
        let before = snapshot(&conn);
        drop(conn);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        // A=single, D=multiple are retained Tickets; B/C are the distinct
        // migrated Objectives alpha/single, never alternate identities of A/D.
        let (b, c) = store
            .with_conn(|conn| Ok((mapped(conn, "w", "alpha"), mapped(conn, "w", "single"))))
            .unwrap();
        assert_ne!(b, c);
        for id in [&b, &c] {
            assert_ne!(id, "single");
            assert_ne!(id, "multiple");
        }
        let assert_identities = |store: &SqliteWorkspaceStore| {
            store.with_conn(|conn| {
                assert_eq!(current_schema_version(conn)?, LATEST_SCHEMA_VERSION);
                assert_eq!(mapped(conn, "w", "alpha"), b);
                assert_eq!(mapped(conn, "w", "single"), c);
                // Preserve every old Ticket row/event (including the slugs),
                // and Objective title/body/state/timestamps in both Workspaces.
                assert_eq!(rows(conn,"SELECT * FROM typed_tickets WHERE ticket_id IN ('single','multiple','has-parent','old-parent','T-1','cleared-parent') ORDER BY workspace_id,ticket_id"), without_assignee(&before["typed_tickets"]));
                assert_eq!(rows(conn,"SELECT * FROM typed_ticket_events WHERE ticket_id IN ('single','multiple','has-parent','old-parent','T-1','cleared-parent') ORDER BY workspace_id,ticket_id,event_index"), before["typed_ticket_events"]);
                assert_eq!(rows(conn,"SELECT o.workspace_id,o.objective_id,t.title,o.state,e.body,t.created_at,t.updated_at FROM ticket_objective_origins o JOIN typed_tickets t USING(workspace_id,ticket_id) JOIN typed_ticket_events e USING(workspace_id,ticket_id) WHERE e.event_index=-1 ORDER BY o.workspace_id,o.objective_id"), before["objectives"]);
                assert_eq!(rows(conn,"SELECT o.objective_id,o.resource_key,t.workflow_state FROM ticket_objective_origins o JOIN typed_tickets t USING(workspace_id,ticket_id) WHERE o.workspace_id='w' AND o.objective_id IN ('alpha','single') ORDER BY o.objective_id"), vec![
                    vec![Value::Text("alpha".into()),Value::Text("O-44".into()),Value::Text("closed".into())],
                    vec![Value::Text("single".into()),Value::Text("O-43".into()),Value::Text("open".into())],
                ]);
                assert_eq!(rows(conn,"SELECT count(*) FROM pragma_foreign_key_check"), vec![vec![Value::Integer(0)]]);
                Ok(())
            }).unwrap();
            let backend = ticket::SqliteTicketBackend::open_verified(&path, "w").unwrap();
            for (reference, expected, body) in [
                ("single", "single", "Existing body bytes 日本語"),
                ("T-10", "single", "Existing body bytes 日本語"),
                ("objective:alpha", "single", "Existing body bytes 日本語"),
                ("multiple", "multiple", "Existing body bytes 日本語"),
                ("T-11", "multiple", "Existing body bytes 日本語"),
                ("O-43", "multiple", "Existing body bytes 日本語"),
                (b.as_str(), b.as_str(), "Alpha Objective bytes 日本語"),
                (c.as_str(), c.as_str(), "Original Objective bytes 日本語"),
                // With no ordinary Ticket collision, legacy O-key fallback works.
                ("O-44", b.as_str(), "Alpha Objective bytes 日本語"),
            ] {
                let shown = ticket::TicketBackend::show(&backend, reference.into()).unwrap();
                assert_eq!(shown.meta.id, expected, "ordinary {reference}");
                assert_eq!(shown.document.body.as_str(), body);
                assert_eq!(
                    store
                        .resolve_resource_reference("w", WorkspaceResourceKind::Ticket, reference)
                        .unwrap()
                        .as_deref(),
                    Some(expected)
                );
            }
            for (reference, expected, body) in [
                ("alpha", b.as_str(), "Alpha Objective bytes 日本語"),
                ("O-44", b.as_str(), "Alpha Objective bytes 日本語"),
                ("single", c.as_str(), "Original Objective bytes 日本語"),
                ("O-43", c.as_str(), "Original Objective bytes 日本語"),
            ] {
                // Legacy kind is an API choice, not a magic Ticket/grant string.
                let resolved = backend.resolve_migrated_objective(reference).unwrap();
                assert_eq!(resolved, expected, "kinded {reference}");
                let shown = ticket::TicketBackend::show(&backend, resolved.into()).unwrap();
                assert_eq!(shown.meta.id, expected);
                assert_eq!(shown.document.body.as_str(), body);
            }
            for id in [&b, &c] {
                let key = store
                    .resource_key("w", WorkspaceResourceKind::Ticket, id)
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    ticket::TicketBackend::show(&backend, key.clone().into())
                        .unwrap()
                        .meta
                        .id,
                    *id
                );
                assert_eq!(
                    store
                        .resolve_resource_reference("w", WorkspaceResourceKind::Ticket, &key)
                        .unwrap()
                        .as_deref(),
                    Some(id.as_str())
                );
            }
            for reference in ["alpha", "objective:single", "objective:O-43"] {
                assert!(
                    matches!(
                        ticket::TicketBackend::show(&backend, reference.into()),
                        Err(ticket::TicketError::NotFound(_))
                    ),
                    "ordinary {reference} must not imply legacy kind"
                );
                assert_eq!(
                    store
                        .resolve_resource_reference("w", WorkspaceResourceKind::Ticket, reference)
                        .unwrap(),
                    None
                );
            }
            let other = ticket::SqliteTicketBackend::open_verified(&path, "other").unwrap();
            for (reference, expected) in [
                ("single", "single"),
                ("T-10", "single"),
                ("multiple", "multiple"),
                ("T-11", "multiple"),
            ] {
                assert_eq!(
                    ticket::TicketBackend::show(&other, reference.into())
                        .unwrap()
                        .meta
                        .id,
                    expected
                );
                assert_eq!(
                    store
                        .resolve_resource_reference(
                            "other",
                            WorkspaceResourceKind::Ticket,
                            reference
                        )
                        .unwrap()
                        .as_deref(),
                    Some(expected)
                );
            }
            for reference in ["objective:alpha", "alpha", b.as_str(), c.as_str()] {
                assert!(matches!(
                    ticket::TicketBackend::show(&other, reference.into()),
                    Err(ticket::TicketError::NotFound(_))
                ));
                assert_eq!(
                    store
                        .resolve_resource_reference(
                            "other",
                            WorkspaceResourceKind::Ticket,
                            reference
                        )
                        .unwrap(),
                    None
                );
            }
            for reference in ["alpha", "single"] {
                assert!(matches!(
                    other.resolve_migrated_objective(reference),
                    Err(ticket::TicketError::NotFound(_))
                ));
            }
            for reference in ["O-43", "O-44"] {
                // Other's migration legitimately allocates these O-keys too.
                // Assert its own origin, not NotFound or w's mapped identity.
                let local: String = store.with_conn(|conn| {
                    Ok(conn.query_row("SELECT ticket_id FROM ticket_objective_origins WHERE workspace_id='other' AND resource_key=?1", [reference], |r| r.get(0))?)
                }).unwrap();
                assert_ne!(local, b);
                assert_ne!(local, c);
                assert_eq!(other.resolve_migrated_objective(reference).unwrap(), local);
                assert_eq!(
                    ticket::TicketBackend::show(&other, reference.into())
                        .unwrap()
                        .meta
                        .id,
                    local
                );
                assert_eq!(
                    store
                        .resolve_resource_reference(
                            "other",
                            WorkspaceResourceKind::Ticket,
                            reference
                        )
                        .unwrap(),
                    Some(local)
                );
            }
        };
        assert_identities(&store);
        let after = store
            .with_conn(|conn| {
                let after = snapshot(conn);
                apply_migrations(conn)?;
                assert_eq!(
                    snapshot(conn),
                    after,
                    "second application changed identities or contents"
                );
                Ok(after)
            })
            .unwrap();
        assert_identities(&store);
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        reopened
            .with_conn(|conn| {
                assert_eq!(
                    snapshot(conn),
                    after,
                    "reopen/reapply changed identities or contents"
                );
                Ok(())
            })
            .unwrap();
        assert_identities(&reopened);
    }

    #[test]
    fn full_retirement_preserves_bytes_metadata_memberships_and_existing_tickets_on_reopen() {
        let (_dir, path, conn) = fixture();
        let long = populate(&conn);
        let before = snapshot(&conn);
        let plan = SqliteWorkspaceStore::migration_plan(&path).unwrap();
        assert_eq!(snapshot(&conn), before, "preflight wrote the source");
        assert_eq!(
            plan.migrations
                .into_iter()
                .filter(|step| step.version <= 151)
                .collect::<Vec<_>>(),
            vec![
                WorkspaceSchemaMigrationStep {
                    version: 147,
                    name: objective_retirement::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 148,
                    name: schema_convergence::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 149,
                    name: external_workdir_owner::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 150,
                    name: runtime_enrollment_store::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 151,
                    name: ticket_worker_separation::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 152,
                    name: external_workdir_retirement::MIGRATION_NAME.into()
                },
            ]
        );
        drop(conn);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store.with_conn(|conn| {
            assert_eq!(current_schema_version(conn)?,LATEST_SCHEMA_VERSION);
            assert_eq!(rows(conn,"SELECT count(*) FROM ticket_objective_origins"),vec![vec![Value::Integer(14)]]);
            assert_eq!(rows(conn,"SELECT * FROM __yoi_schema_migrations WHERE version<147 ORDER BY version"),before["__yoi_schema_migrations"]);
            assert_eq!(rows(conn,"SELECT o.workspace_id,o.objective_id,t.title,o.state,e.body,t.created_at,t.updated_at FROM ticket_objective_origins o JOIN typed_tickets t USING(workspace_id,ticket_id) JOIN typed_ticket_events e USING(workspace_id,ticket_id) WHERE e.event_index=-1 ORDER BY o.workspace_id,o.objective_id"),before["objectives"]);
            assert_eq!(rows(conn,"SELECT workspace_id,objective_id,ticket_id,kind,created_at FROM ticket_objective_link_origins ORDER BY workspace_id,objective_id,ticket_id,kind"),before["objective_ticket_links"]);
            assert_eq!(rows(conn,"SELECT r.workspace_id,o.objective_id,r.resource_path,r.body,r.media_type,r.created_at,r.updated_at FROM typed_ticket_resources r JOIN ticket_objective_origins o USING(workspace_id,ticket_id) ORDER BY r.workspace_id,o.objective_id,r.resource_path"),before["objective_resources"]);
            assert_eq!(rows(conn,"SELECT workspace_id,json_extract(value,'$.objective_id'),json_extract(value,'$.event_id'),json_extract(value,'$.kind'),json_extract(value,'$.body_md'),json_extract(value,'$.created_at') FROM typed_ticket_event_attributes WHERE key='objective_origin' ORDER BY workspace_id,json_extract(value,'$.objective_id'),json_extract(value,'$.event_id')"),before["objective_events"]);
            assert_eq!(rows(conn,"SELECT * FROM workspace_resource_keys WHERE resource_kind='objective' AND resource_id='active' ORDER BY workspace_id"),before["workspace_resource_keys"].iter().filter(|row| row[1] == Value::Text("objective".into())).cloned().collect::<Vec<_>>());
            assert_eq!(rows(conn,"SELECT * FROM workspace_resource_keys WHERE resource_kind='ticket' AND allocated_at='original-ticket-allocation' ORDER BY workspace_id,resource_id"),before["workspace_resource_keys"].iter().filter(|row| row[1] == Value::Text("ticket".into())).cloned().collect::<Vec<_>>());
            for table in ["objectives","objective_events","objective_resources","objective_ticket_links"] { assert!(!table_exists(conn,table)?); }
            for table in ["typed_ticket_artifacts","audit_events","typed_ticket_targets","merge_requests","merge_request_ticket_relations"] {
                assert_eq!(snapshot(conn)[table],before[table],"changed {table}");
            }
            assert_eq!(rows(conn,"SELECT * FROM typed_tickets WHERE ticket_id IN ('single','multiple','has-parent','old-parent','T-1','cleared-parent') ORDER BY workspace_id,ticket_id"), {
                // Snapshot orders all columns, whose first two are workspace/id.
                without_assignee(&before["typed_tickets"])
            });
            assert_eq!(rows(conn,"SELECT * FROM typed_ticket_events WHERE ticket_id IN ('single','multiple','has-parent','old-parent','T-1','cleared-parent') ORDER BY workspace_id,ticket_id,event_index"),before["typed_ticket_events"]);
            assert_eq!(rows(conn,"SELECT * FROM typed_ticket_case_history WHERE ticket_id='has-parent' ORDER BY workspace_id"),before["typed_ticket_case_history"]);
            assert_eq!(rows(conn,"SELECT * FROM typed_ticket_case_metadata WHERE ticket_id='has-parent' ORDER BY workspace_id"),before["typed_ticket_case_metadata"]);
            let active = mapped(conn,"w","active");
            assert_eq!(rows(conn,"SELECT count(*) FROM workspace_resource_keys k JOIN ticket_objective_origins o ON o.workspace_id=k.workspace_id AND o.ticket_id=k.resource_id WHERE k.resource_kind='ticket' AND k.resource_key='T-1'"),vec![vec![Value::Integer(0)]]);
            assert_ne!(active,mapped(conn,"other","active"));
            let body: String = conn.query_row("SELECT body FROM typed_ticket_events WHERE workspace_id='w' AND ticket_id=?1 AND event_index=-1",[&active],|r|r.get(0))?;
            assert_eq!(body.as_bytes(),long.as_bytes());
            let saved:(String,String,String,Option<String>) = conn.query_row("SELECT title,created_at,updated_at,created_by FROM typed_tickets WHERE workspace_id='w' AND ticket_id=?1",[&active],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            assert_eq!(saved,("Title 日本語 active".into(),"objective-created".into(),"objective-updated".into(),None));
            assert_eq!(rows(conn,"SELECT resource_key,state,created_at,updated_at FROM ticket_objective_origins WHERE workspace_id='w' AND objective_id='active'"),vec![vec![Value::Text("O-42".into()),Value::Text("active".into()),Value::Text("objective-created".into()),Value::Text("objective-updated".into())]]);
            for state in ["active","paused","unknown","done","archived","unrecognized-state",""] {
                let id = mapped(conn,"w",state);
                let case:String=conn.query_row("SELECT workflow_state FROM typed_tickets WHERE workspace_id='w' AND ticket_id=?1",[&id],|r|r.get(0))?;
                assert_eq!(case,if matches!(state,"done"|"archived") {"closed"} else {"open"});
                let judgment:Option<String>=conn.query_row("SELECT judgment_json FROM typed_ticket_case_history WHERE workspace_id='w' AND ticket_id=?1",[&id],|r|r.get(0)).optional()?;
                if let Some(judgment)=judgment {
                    let judgment:ticket::TicketCaseHistoryEntry=serde_json::from_str(&judgment).unwrap();
                    assert_eq!(judgment.author,"objective-retirement-migration-v147");
                    assert!(judgment.explanation.contains("historical judgment author was not recorded"));
                    assert_eq!(judgment.action,ticket::TicketCaseAction::Close {reason:if state=="done" {ticket::TicketClosureReason::Completed} else {ticket::TicketClosureReason::Unknown}});
                } else { assert!(!matches!(state,"done"|"archived")); }
            }
            for child in ["single","cleared-parent"] {
                let parent:String=conn.query_row("SELECT parent_ticket_id FROM typed_ticket_parent_links WHERE workspace_id='w' AND ticket_id=?1",[child],|r|r.get(0))?;
                assert_eq!(parent,active);
            }
            assert_eq!(rows(conn,"SELECT parent_ticket_id,last_operation_key FROM typed_ticket_parent_links WHERE workspace_id='w' AND ticket_id='has-parent'"),vec![vec![Value::Text("old-parent".into()),Value::Text("original-parent-key".into())]]);
            assert_eq!(rows(conn,"SELECT count(*) FROM typed_ticket_parent_links WHERE workspace_id='w' AND ticket_id='multiple'"),vec![vec![Value::Integer(0)]]);
            assert_eq!(rows(conn,"SELECT decision,count(*) FROM ticket_objective_link_origins WHERE workspace_id='w' GROUP BY decision ORDER BY decision"),vec![vec![Value::Text("parent".into()),Value::Integer(3)],vec![Value::Text("related_existing_parent".into()),Value::Integer(1)],vec![Value::Text("related_multiple".into()),Value::Integer(2)]]);
            assert_eq!(rows(conn,"SELECT previous_parent_operation_key FROM ticket_objective_link_origins WHERE workspace_id='w' AND ticket_id='cleared-parent'"),vec![vec![Value::Text("original-unlink-key".into())]]);
            assert_eq!(rows(conn,"SELECT count(*) FROM typed_ticket_relations WHERE kind='related'"),vec![vec![Value::Integer(6)]]);
            assert_eq!(rows(conn,"SELECT count(*) FROM typed_ticket_relations WHERE kind='depends_on'"),vec![vec![Value::Integer(2)]]);
            let attrs=rows(conn,"SELECT json_extract(value,'$.event_id'),json_type(value,'$.body_md') FROM typed_ticket_event_attributes WHERE workspace_id='w' AND key='objective_origin' ORDER BY json_extract(value,'$.event_id')");
            assert_eq!(attrs,vec![vec![Value::Text("body-event".into()),Value::Text("text".into())],vec![Value::Text("empty-event".into()),Value::Text("text".into())],vec![Value::Text("null-event".into()),Value::Text("null".into())]]);
            assert_eq!(rows(conn,"SELECT count(*) FROM typed_ticket_resources"),vec![vec![Value::Integer(4)]]);
            let dual:(Option<String>,Option<String>,Option<String>)=conn.query_row("SELECT ticket_id,objective_id,objective_ticket_id FROM artifacts WHERE workspace_id='w' AND artifact_id='dual'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            assert_eq!(dual,(Some("single".into()),Some("active".into()),Some(active.clone())));
            let old_columns="workspace_id,artifact_id,kind,uri,media_type,sha256,size_bytes,summary,created_at,created_by_kind,created_by_key,created_by_display,created_by_source_kind,created_by_source_key,ticket_id,objective_id,event_id,worker_ref_kind,worker_ref_key,worker_display,repository_id,source_kind,source_reference";
            assert_eq!(rows(conn,&format!("SELECT {old_columns} FROM artifacts ORDER BY workspace_id,artifact_id")),before["artifacts"]);
            assert!(conn.execute("UPDATE ticket_objective_origins SET state='changed'",[]).is_err());
            assert!(conn.execute("DELETE FROM ticket_objective_link_origins",[]).is_err());
            assert_eq!(rows(conn,"SELECT count(*) FROM pragma_foreign_key_check"),vec![vec![Value::Integer(0)]]);
            let after=snapshot(conn);
            apply_migrations(conn)?;
            assert_eq!(snapshot(conn),after,"second application changed data");
            Ok(())
        }).unwrap();
        let id = store.with_conn(|c| Ok(mapped(c, "w", "active"))).unwrap();
        assert_eq!(
            store
                .resolve_resource_reference("w", WorkspaceResourceKind::Ticket, "O-42")
                .unwrap(),
            Some(id.clone())
        );
        assert_eq!(
            store
                .resolve_resource_reference("w", WorkspaceResourceKind::Ticket, "objective:active")
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .resolve_resource_reference("missing", WorkspaceResourceKind::Ticket, "O-42")
                .unwrap(),
            None
        );
        // Representative production caller-to-result path: normal Ticket reads,
        // parent navigation and authoring after the persistence migration.
        let backend = ticket::SqliteTicketBackend::open_verified(&path, "w").unwrap();
        assert_eq!(backend.resolve_migrated_objective("active").unwrap(), id);
        assert_eq!(backend.resolve_migrated_objective("O-42").unwrap(), id);
        let shown = ticket::TicketBackend::show(&backend, id.clone().into()).unwrap();
        assert_eq!(shown.meta.title, "Title 日本語 active");
        assert_eq!(shown.document.body.as_str().as_bytes(), long.as_bytes());
        project_record::validate_record_id(&shown.meta.id).unwrap();
        let resource = shown
            .events
            .iter()
            .find(|event| event.kind.as_str() == "migration_resource")
            .unwrap();
        assert_eq!(resource.body.as_str(), "Resource\r\nbody");
        let resource_metadata: serde_json::Value =
            serde_json::from_str(&resource.attributes["migration_source"]).unwrap();
        assert_eq!(resource_metadata["resource_path"], "notes/日本語.md");
        assert_eq!(resource.at.as_deref(), Some("resource-created"));
        let membership = shown
            .events
            .iter()
            .find(|event| event.kind.as_str() == "migration_membership")
            .unwrap();
        assert!(
            serde_json::from_str::<serde_json::Value>(membership.body.as_str())
                .unwrap()
                .get("decision")
                .is_some()
        );
        let artifact = shown
            .events
            .iter()
            .find(|event| event.kind.as_str() == "migration_artifact")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(artifact.body.as_str()).unwrap()["uri"],
            "drive://original"
        );
        assert!(shown.events.iter().all(|event| event.author.is_none()));
        let parent = ticket::TicketBackend::get_ticket_parent(&backend, "single".into()).unwrap();
        assert_eq!(parent.observation.parent_ticket_id, Some(id.clone()));
        let children = ticket::TicketBackend::query_ticket_children(
            &backend,
            id.clone().into(),
            ticket::TicketChildrenRequest::default(),
        )
        .unwrap();
        assert_eq!(
            children
                .items
                .iter()
                .map(|child| child.id.as_str())
                .collect::<Vec<_>>(),
            vec!["cleared-parent", "single"]
        );
        let edited = ticket::TicketBackend::edit_item(
            &backend,
            id.clone().into(),
            ticket::TicketItemEdit {
                title: Some("Ordinary edited Ticket".into()),
                body: Some("Ordinary edited body".into()),
                author: Some("current-user".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(edited.document.body.as_str(), "Ordinary edited body");
        assert_eq!(
            store.with_conn(|c| Ok(mapped(c, "w", "active"))).unwrap(),
            id
        );
        drop(backend);
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        reopened
            .with_conn(|c| {
                storage_formats::verify_history(c, LATEST_SCHEMA_VERSION)?;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn receipt_failure_rolls_back_even_source_drops_then_reopens_and_retries_exactly_once() {
        let (_dir, path, conn) = fixture();
        populate(&conn);
        conn.execute_batch("CREATE TRIGGER reject_objective_retirement BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=147 BEGIN SELECT RAISE(ABORT,'injected v147 receipt failure'); END;").unwrap();
        let before = snapshot(&conn);
        let error = objective_retirement::migrate(&conn).unwrap_err();
        assert!(
            error.to_string().contains("injected v147 receipt failure"),
            "{error}"
        );
        assert_eq!(snapshot(&conn), before);
        assert_eq!(current_schema_version(&conn).unwrap(), 146);
        drop(conn);
        assert!(SqliteWorkspaceStore::open_for_test(&path).is_err());
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        assert_eq!(snapshot(&conn), before);
        conn.execute_batch("DROP TRIGGER reject_objective_retirement")
            .unwrap();
        drop(conn);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store
            .with_conn(|c| {
                assert_eq!(
                    rows(c, "SELECT count(*) FROM ticket_objective_origins"),
                    vec![vec![Value::Integer(14)]]
                );
                assert_eq!(
                    rows(
                        c,
                        "SELECT count(*) FROM __yoi_schema_migrations WHERE version=147"
                    ),
                    vec![vec![Value::Integer(1)]]
                );
                let after = snapshot(c);
                apply_migrations(c)?;
                assert_eq!(snapshot(c), after);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn inconsistent_links_cycles_and_unknown_columns_block_without_writes() {
        for corruption in [
            "PRAGMA foreign_keys=OFF; INSERT INTO objective_ticket_links VALUES('w','active','missing-ticket','member','time'); PRAGMA foreign_keys=ON;",
            "INSERT INTO typed_ticket_parent_links VALUES('w','old-parent','has-parent','cycle');",
            "ALTER TABLE objective_resources ADD COLUMN unknown_payload TEXT;",
            "ALTER TABLE artifacts ADD COLUMN unknown_payload TEXT;",
        ] {
            let (_dir, _path, conn) = fixture();
            populate(&conn);
            conn.execute_batch(corruption).unwrap();
            let before = snapshot(&conn);
            assert!(objective_retirement::migrate(&conn).is_err());
            assert_eq!(snapshot(&conn), before);
        }
    }

    #[test]
    fn retained_management_generation_preserves_its_receipt_through_retirement_and_convergence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retained-management.db");
        prepare_retained_schema(&path, 146);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        let original_body = populate(&conn);
        let receipts = rows(
            &conn,
            "SELECT * FROM __yoi_schema_migrations ORDER BY version",
        );
        let plan = SqliteWorkspaceStore::migration_plan(&path).unwrap();
        assert_eq!(
            plan.migrations
                .into_iter()
                .filter(|step| step.version <= 151)
                .collect::<Vec<_>>(),
            vec![
                WorkspaceSchemaMigrationStep {
                    version: 147,
                    name: objective_retirement::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 148,
                    name: schema_convergence::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 149,
                    name: external_workdir_owner::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 150,
                    name: runtime_enrollment_store::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 151,
                    name: ticket_worker_separation::MIGRATION_NAME.into()
                },
                WorkspaceSchemaMigrationStep {
                    version: 152,
                    name: external_workdir_retirement::MIGRATION_NAME.into()
                },
            ]
        );
        drop(conn);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store.with_conn(|conn| {
            storage_formats::verify_history(conn, LATEST_SCHEMA_VERSION)?;
            assert_eq!(rows(conn, "SELECT * FROM __yoi_schema_migrations WHERE version<=146 ORDER BY version"), receipts);
            assert_eq!(rows(conn, "SELECT name FROM __yoi_schema_migrations WHERE version=148"), vec![vec![Value::Text(schema_convergence::MIGRATION_NAME.into())]]);
            assert!(column_exists(conn, "worker_control_grants", "continuation_key")?);
            let body: String = conn.query_row("SELECT e.body FROM ticket_objective_origins o JOIN typed_ticket_events e USING(workspace_id,ticket_id) WHERE o.workspace_id='w' AND o.objective_id='active' AND e.event_index=-1", [], |r| r.get(0))?;
            assert_eq!(body.as_bytes(), original_body.as_bytes());
            let after = snapshot(conn);
            apply_migrations(conn)?;
            assert_eq!(snapshot(conn), after);
            Ok(())
        }).unwrap();
        drop(store);
        SqliteWorkspaceStore::open_for_test(&path).unwrap();
    }

    #[test]
    fn fresh_and_migrated_shapes_match_and_original_baseline_receipts_are_untouched() {
        let (_dir, _path, conn) = fixture();
        // Model a real schema146 fresh baseline with its original receipt time.
        conn.execute_batch("DELETE FROM __yoi_schema_migrations;")
            .unwrap();
        conn.execute("INSERT INTO __yoi_schema_migrations(version,name,applied_at) VALUES(146,?1,'original-baseline-time')",[SCHEMA_BASELINE_NAME]).unwrap();
        storage_formats::verify_history(&conn, 146).unwrap();
        let before = rows(
            &conn,
            "SELECT version,name,applied_at FROM __yoi_schema_migrations",
        );
        apply_migrations(&conn).unwrap();
        assert_eq!(
            rows(
                &conn,
                "SELECT version,name,applied_at FROM __yoi_schema_migrations WHERE version=146"
            ),
            before
        );
        let fresh = SqliteWorkspaceStore::in_memory_for_test().unwrap();
        let select = |c: &Connection| {
            storage_formats::convergence_schema_signature(c)
                .unwrap()
                .into_iter()
                .filter(|(_, object)| {
                    [
                        "ticket_objective_origins",
                        "ticket_objective_link_origins",
                        "typed_ticket_resources",
                        "artifacts",
                    ]
                    .contains(&object.1.as_str())
                })
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(select(&conn), fresh.with_conn(|c| Ok(select(c))).unwrap());
        fresh
            .with_conn(|c| {
                objective_retirement::verify_shape(c, 147)?;
                assert_eq!(
                    rows(c, "SELECT version,name FROM __yoi_schema_migrations"),
                    vec![vec![
                        Value::Integer(LATEST_SCHEMA_VERSION),
                        Value::Text(SCHEMA_BASELINE_NAME.into())
                    ]]
                );
                Ok(())
            })
            .unwrap();
    }
}
