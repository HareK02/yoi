use super::*;
use crate::authority::TicketAuthority;
use crate::store::{ControlPlaneStore, SqliteWorkspaceStore, WorkspaceRecord};
use rusqlite::params;
use ticket::{SqliteTicketBackend, TicketBackend, TicketClosureReason, TicketState};

struct Fixture {
    _dir: tempfile::TempDir,
    authority: SqliteWorkspaceAuthority,
    backend: SqliteTicketBackend,
}
impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("browse.db");
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        for workspace in ["w", "foreign"] {
            store
                .upsert_workspace(&WorkspaceRecord {
                    workspace_id: workspace.into(),
                    owner_account_id: "owner-account".into(),
                    display_name: workspace.into(),
                    state: "active".into(),
                    created_at: "1".into(),
                    updated_at: "1".into(),
                })
                .await
                .unwrap();
        }
        Self {
            authority: SqliteWorkspaceAuthority::new(&path, "w").unwrap(),
            backend: SqliteTicketBackend::open_verified(&path, "w").unwrap(),
            _dir: dir,
        }
    }
    fn ticket(&self, title: &str, time: Option<&str>) -> String {
        let id = self
            .backend
            .create(ticket::NewTicket::new(title))
            .unwrap()
            .id;
        self.authority.store.with_conn(|conn| {
            conn.execute("UPDATE typed_tickets SET updated_at=?1 WHERE workspace_id='w' AND ticket_id=?2", params![time,id])?;
            Ok(())
        }).unwrap();
        id
    }
    fn run(&self, query: TicketBrowseQueryRequest) -> TicketBrowseQueryResponse {
        self.authority.query_ticket_browse(query).unwrap()
    }
    fn tag(&self, ticket: &str, tag: &str) {
        self.authority.store.with_conn(|conn| {
            conn.execute("INSERT OR IGNORE INTO workspace_tags(workspace_id,tag_id,name,normalized_name,last_operation_key,deleted) VALUES('w',?1,?1,?1,?1,0)",[tag])?;
            conn.execute("INSERT INTO typed_ticket_tags(workspace_id,ticket_id,tag_id) VALUES('w',?1,?2)",params![ticket,tag])?;
            Ok(())
        }).unwrap();
    }
    fn closure(&self, id: &str, operation: &str, reason: TicketClosureReason, closed: bool) {
        let entry = ticket::TicketCaseHistoryEntry {
            operation_key: operation.into(),
            previous_closure_operation_key: None,
            action: ticket::TicketCaseAction::Close { reason },
            explanation: "test judgment".into(),
            references: vec![],
            author: "owner-account".into(),
            at: "1".into(),
        };
        self.authority.store.with_conn(|conn| {
            conn.execute("INSERT INTO typed_ticket_case_history(workspace_id,ticket_id,ordinal,operation_key,request_fingerprint,judgment_json)
                SELECT 'w',?1,coalesce(max(ordinal),0)+1,?2,'fixture',?3 FROM typed_ticket_case_history WHERE workspace_id='w' AND ticket_id=?1",
                params![id,operation,serde_json::to_string(&entry).unwrap()])?;
            conn.execute("INSERT INTO typed_ticket_case_metadata(workspace_id,ticket_id,closure_operation_key) VALUES('w',?1,?2)
                ON CONFLICT(workspace_id,ticket_id) DO UPDATE SET closure_operation_key=excluded.closure_operation_key",params![id,operation])?;
            conn.execute("UPDATE typed_tickets SET workflow_state=?1 WHERE workspace_id='w' AND ticket_id=?2",params![if closed {"closed"} else {"open"},id])?;
            Ok(())
        }).unwrap();
    }
    fn assign(&self, id: &str, assignment: &str, status: Option<&str>, current: bool) {
        self.authority.store.with_conn(|conn| {
            conn.execute("INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,assigned_by,assigned_at)
                VALUES('w',?1,?2,'orchestrator','subject','subject-a','owner-account','1')",params![id,assignment])?;
            conn.execute("UPDATE ticket_worker_assignments SET tracking_json=?1,tracking_updated_at=?2 WHERE workspace_id='w' AND assignment_id=?3",
                params![status.map(|s| serde_json::json!({"status":s,"waiting_reason":null,"progress":null,"next_action":null,"result":null}).to_string()),status.map(|_|"1"),assignment])?;
            if current {
                conn.execute("INSERT INTO ticket_current_worker_assignments(workspace_id,ticket_id,role,assignment_id,principal_kind,principal_id,updated_at)
                    VALUES('w',?1,'orchestrator',?2,'subject','subject-a','1')",params![id,assignment])?;
            }
            Ok(())
        }).unwrap();
    }
    fn event(&self, id: &str, index: i64, body: &str, archived: bool) {
        self.authority.store.with_conn(|conn| {
            if index == -1 {
                conn.execute("UPDATE typed_ticket_events SET body=?1 WHERE workspace_id='w' AND ticket_id=?2 AND event_index=-1",params![body,id])?;
            } else {
                conn.execute("INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,kind,body,event_ref,archived)
                    VALUES('w',?1,?2,'comment',?3,?4,?5)",params![id,index,body,format!("{id}-event-{index}"),archived])?;
            }
            Ok(())
        }).unwrap();
    }
}
fn assigned_subject() -> ticket::TicketAssignmentPrincipalSnapshot {
    ticket::TicketAssignmentPrincipalSnapshot::Subject {
        subject_id: "subject-a".into(),
    }
}
fn ids(response: &TicketBrowseQueryResponse) -> Vec<String> {
    response.items.iter().map(|item| item.id.clone()).collect()
}

#[tokio::test]
async fn ticket_browse_unicode_search_uses_same_case_mapping_before_pagination() {
    let f = Fixture::new().await;
    f.ticket("newer nonmatch", Some("9"));
    let title = f.ticket("ÉCOLE", Some("4"));
    let body = f.ticket("body", Some("3"));
    f.event(&body, -1, "ÜBER", false);
    let thread = f.ticket("thread", Some("2"));
    f.event(&thread, 0, "ΜΉΝΥΜΑ", false);
    let closure = f.ticket("closure", Some("1"));
    f.closure(
        &closure,
        "unicode-close",
        TicketClosureReason::Other("ÖFFEN".into()),
        true,
    );
    let special = f.ticket("special", Some("0"));
    f.event(&special, 0, "ascii\0ÜNIT Kelvin", false);
    for (needle, expected) in [
        ("ünit", &special),
        ("kelvin", &special),
        ("ÉCOLE", &title),
        ("école", &title),
        ("ÜBER", &body),
        ("über", &body),
        ("ΜΉΝΥΜΑ", &thread),
        ("μήνυμα", &thread),
        ("ÖFFEN", &closure),
        ("öffen", &closure),
    ] {
        let response = f.run(TicketBrowseQueryRequest {
            query: Some(needle.into()),
            limit: Some(1),
            ..Default::default()
        });
        assert_eq!(ids(&response), vec![expected.clone()], "{needle}");
        assert!(!response.page.has_more);
    }
}

#[tokio::test]
async fn ticket_browse_keyset_ties_null_dates_and_scoped_canonical_cursors() {
    let f = Fixture::new().await;
    let mut tied = vec![
        f.ticket("tie 1", Some("2")),
        f.ticket("tie 2", Some("2")),
        f.ticket("tie 3", Some("2")),
    ];
    tied.sort();
    let newer = f.ticket("new", Some("3"));
    let older = f.ticket("old", Some("1"));
    let empty = f.ticket("empty", Some(""));
    let mut nulls = vec![f.ticket("null 1", None), f.ticket("null 2", None)];
    nulls.sort();
    let mut expected = vec![newer];
    expected.extend(tied);
    expected.extend([older, empty]);
    expected.extend(nulls);
    let mut query = TicketBrowseQueryRequest {
        states: vec![TicketState::Closed, TicketState::Open, TicketState::Open],
        limit: Some(2),
        ..Default::default()
    };
    let first = f.run(query.clone());
    assert_eq!(first.page.returned, 2);
    assert!(first.page.has_more);
    assert!(!first.page.source_truncated);
    assert_eq!(first.page.source_limit, None);
    let cursor = first.page.next_cursor.clone();
    let mut seen = ids(&first);
    query.states = vec![TicketState::Open, TicketState::Closed];
    query.sort = Some("updated_desc".into());
    query.limit = Some(3);
    query.cursor = cursor.clone();
    loop {
        let page = f.run(query.clone());
        seen.extend(ids(&page));
        if !page.page.has_more {
            assert!(page.page.next_cursor.is_none());
            break;
        }
        assert_eq!(page.items.len(), 3);
        query.cursor = page.page.next_cursor;
    }
    assert_eq!(seen, expected);
    let changed = TicketBrowseQueryRequest {
        cursor: cursor.clone(),
        states: vec![TicketState::Closed],
        ..Default::default()
    };
    assert!(f.authority.query_ticket_browse(changed).is_err());
    let foreign =
        SqliteWorkspaceAuthority::new(f._dir.path().join("browse.db"), "foreign").unwrap();
    assert!(
        foreign
            .query_ticket_browse(TicketBrowseQueryRequest {
                cursor: cursor.clone(),
                states: vec![TicketState::Open, TicketState::Closed],
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        f.authority
            .query_tickets(server_api::TicketQueryRequest {
                cursor,
                ..Default::default()
            })
            .is_err()
    );
    for sort in ["title", "relevance", "created_desc"] {
        assert!(
            f.authority
                .query_ticket_browse(TicketBrowseQueryRequest {
                    sort: Some(sort.into()),
                    ..Default::default()
                })
                .is_err()
        );
    }
    assert!(
        f.authority
            .query_ticket_browse(TicketBrowseQueryRequest {
                cursor: Some("v1:garbage".into()),
                ..Default::default()
            })
            .is_err()
    );
}

#[tokio::test]
async fn ticket_browse_all_filters_are_applied_before_limit_and_batch_fields_match() {
    let f = Fixture::new().await;
    for i in 0..8 {
        f.ticket(&format!("irrelevant {i}"), Some("9"));
    }
    let one = f.ticket("Needle one", Some("2"));
    let two = f.ticket("Needle two", Some("1"));
    let partial = f.ticket("Needle partial", Some("8"));
    for id in [&one, &two, &partial] {
        f.tag(id, "a");
        f.closure(
            id,
            &format!("close-{id}"),
            TicketClosureReason::Other("custom reason".into()),
            true,
        );
        f.assign(id, &format!("assignment-{id}"), Some("done"), true);
    }
    f.tag(&one, "b");
    f.tag(&two, "b");
    let query = TicketBrowseQueryRequest {
        query: Some("NEEDLE".into()),
        states: vec![TicketState::Closed],
        tag_ids: vec!["b".into(), "a".into(), "a".into()],
        assigned_principal: Some(assigned_subject()),
        handling_status: Some(ticket::TicketAssignmentTrackingStatus::Done),
        closure_reason: Some(TicketClosureReason::Other("custom reason".into())),
        limit: Some(1),
        ..Default::default()
    };
    let first = f.run(query.clone());
    assert_eq!(ids(&first), vec![one.clone()]);
    assert!(first.page.has_more);
    assert_eq!(
        first.items[0]
            .tags
            .iter()
            .map(|tag| tag.id.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    let detail = f.authority.ticket(&one).unwrap();
    assert_eq!(
        first.items[0].assignment_tracking,
        detail.assignment_tracking
    );
    assert_eq!(first.items[0].current_closure, detail.current_closure);
    let second = f.run(TicketBrowseQueryRequest {
        cursor: first.page.next_cursor,
        tag_ids: vec!["a".into(), "b".into()],
        query: Some("needle".into()),
        ..query.clone()
    });
    assert_eq!(ids(&second), vec![two]);
    assert!(!second.page.has_more);
    for missing in ["missing", "deleted"] {
        assert!(
            f.run(TicketBrowseQueryRequest {
                tag_ids: vec![missing.into()],
                ..query.clone()
            })
            .items
            .is_empty()
        );
    }
    f.authority
        .store
        .with_conn(|conn| {
            conn.execute(
                "UPDATE workspace_tags SET deleted=1 WHERE workspace_id='w' AND tag_id='b'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(f.run(query).items.is_empty());
}

#[tokio::test]
async fn ticket_browse_assignment_current_missing_unknown_and_cleared_semantics() {
    let f = Fixture::new().await;
    let unassigned = f.ticket("unassigned", Some("1"));
    let unknown = f.ticket("unknown", Some("1"));
    let cleared = f.ticket("cleared", Some("1"));
    let current = f.ticket("current", Some("1"));
    f.assign(&unknown, "unknown", None, true);
    f.authority.store.with_conn(|conn| {
        conn.execute("INSERT INTO ticket_worker_assignment_events(workspace_id,ticket_id,role,event_id,action,assignment_id,actor,created_at) VALUES('w',?1,'orchestrator','legacy-assign','assigned','unknown','owner-account','1')",[&unknown])?;
        Ok(())
    }).unwrap();
    f.assign(&cleared, "cleared", Some("done"), true);
    f.authority.store.with_conn(|conn| {
        conn.execute("DELETE FROM ticket_current_worker_assignments WHERE workspace_id='w' AND assignment_id='cleared'",[])?; Ok(())
    }).unwrap();
    f.assign(&current, "historical", Some("done"), false);
    f.assign(&current, "current", Some("waiting"), true);
    let all = f.run(Default::default());
    assert_eq!(all.items.len(), 4);
    for id in [&unassigned, &cleared] {
        assert!(
            all.items
                .iter()
                .find(|item| &item.id == id)
                .unwrap()
                .assignment_tracking
                .is_empty()
        );
    }
    assert!(
        all.items
            .iter()
            .find(|item| item.id == unknown)
            .unwrap()
            .assignment_tracking[0]
            .tracking
            .is_none()
    );
    let unknown_projection = &all
        .items
        .iter()
        .find(|item| item.id == unknown)
        .unwrap()
        .assignment_tracking;
    assert_eq!(
        unknown_projection[0].last_event_id.as_deref(),
        Some("legacy-assign")
    );
    assert_eq!(
        *unknown_projection,
        f.authority.ticket_assignment_tracking(&unknown).unwrap()
    );
    let mut assigned = ids(&f.run(TicketBrowseQueryRequest {
        assigned_principal: Some(assigned_subject()),
        ..Default::default()
    }));
    assigned.sort();
    let mut expected = vec![current.clone(), unknown];
    expected.sort();
    assert_eq!(assigned, expected);
    assert!(
        f.run(TicketBrowseQueryRequest {
            handling_status: Some(ticket::TicketAssignmentTrackingStatus::Done),
            ..Default::default()
        })
        .items
        .is_empty()
    );
    assert_eq!(
        ids(&f.run(TicketBrowseQueryRequest {
            handling_status: Some(ticket::TicketAssignmentTrackingStatus::Waiting),
            ..Default::default()
        })),
        vec![current]
    );
    for principal in [
        ticket::TicketAssignmentPrincipalSnapshot::User {
            account_id: "missing".into(),
        },
        ticket::TicketAssignmentPrincipalSnapshot::Worker {
            runtime_id: "missing".into(),
            worker_id: "missing".into(),
        },
    ] {
        assert!(
            f.run(TicketBrowseQueryRequest {
                assigned_principal: Some(principal),
                ..Default::default()
            })
            .items
            .is_empty()
        );
    }
}

#[tokio::test]
async fn ticket_browse_search_literal_title_initial_thread_and_closure_history() {
    let f = Fixture::new().await;
    let title = f.ticket("Literal %_ title", Some("1"));
    let body = f.ticket("body", Some("1"));
    f.event(&body, -1, "Initial %_ BODY", false);
    let thread = f.ticket("thread", Some("1"));
    f.event(&thread, 80, "Thread %_ needle", false);
    let historical = f.ticket("historical", Some("1"));
    f.closure(
        &historical,
        "old",
        TicketClosureReason::Other("%_ custom".into()),
        true,
    );
    f.closure(&historical, "new", TicketClosureReason::Completed, false);
    let archived = f.ticket("archived", Some("1"));
    f.event(&archived, 90, "Archived %_", true);
    f.ticket("anything", Some("1"));
    let mut expected = vec![title, body, thread, historical.clone()];
    expected.sort();
    let result = f.run(TicketBrowseQueryRequest {
        query: Some("%_".into()),
        ..Default::default()
    });
    assert_eq!(ids(&result), expected);
    assert!(
        result
            .items
            .iter()
            .find(|item| item.id == historical)
            .unwrap()
            .current_closure
            .is_none()
    );
    assert_eq!(
        ids(&f.run(TicketBrowseQueryRequest {
            query: Some("other %_ custom".into()),
            ..Default::default()
        })),
        vec![historical]
    );
    assert!(
        f.run(TicketBrowseQueryRequest {
            closure_reason: Some(TicketClosureReason::Other("%_ custom".into())),
            ..Default::default()
        })
        .items
        .is_empty()
    );
    assert!(
        f.run(TicketBrowseQueryRequest {
            query: Some("archived %_".into()),
            ..Default::default()
        })
        .items
        .is_empty()
    );
}

#[tokio::test]
async fn ticket_browse_current_closure_not_prior_or_reopened_and_workspace_isolation() {
    let f = Fixture::new().await;
    let id = f.ticket("same identity", Some("1"));
    f.closure(&id, "previous", TicketClosureReason::Completed, true);
    f.closure(&id, "current", TicketClosureReason::NotPlanned, true);
    assert!(
        f.run(TicketBrowseQueryRequest {
            closure_reason: Some(TicketClosureReason::Completed),
            ..Default::default()
        })
        .items
        .is_empty()
    );
    assert_eq!(
        ids(&f.run(TicketBrowseQueryRequest {
            closure_reason: Some(TicketClosureReason::NotPlanned),
            ..Default::default()
        })),
        vec![id.clone()]
    );
    f.authority.store.with_conn(|conn| {
        let columns: Vec<String> = conn.prepare("PRAGMA table_info(typed_tickets)")?.query_map([],|row| row.get(1))?.collect::<rusqlite::Result<_>>()?;
        let expressions = columns.iter().map(|name| match name.as_str() { "workspace_id" => "'foreign'".into(), "title" => "'foreign secret'".into(), _ => format!("\"{name}\"") }).collect::<Vec<_>>().join(",");
        conn.execute(&format!("INSERT INTO typed_tickets SELECT {expressions} FROM typed_tickets WHERE workspace_id='w' AND ticket_id=?1"),[&id])?;
        conn.execute("INSERT INTO workspace_resource_keys(workspace_id,resource_kind,resource_id,sequence,resource_key,allocated_at) VALUES('foreign','ticket',?1,1,'T-1','1')",[&id])?;
        conn.execute("INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,kind,body,event_ref,archived) VALUES('foreign',?1,-1,'comment','foreign secret','foreign-event',0)",[&id])?;
        conn.execute("INSERT INTO workspace_tags(workspace_id,tag_id,name,normalized_name,last_operation_key,deleted) VALUES('foreign','foreign-tag','Foreign','foreign','tag-op',0)",[])?;
        conn.execute("INSERT INTO typed_ticket_tags(workspace_id,ticket_id,tag_id) VALUES('foreign',?1,'foreign-tag')",[&id])?;
        Ok(())
    }).unwrap();
    let local = f.run(TicketBrowseQueryRequest {
        page_number: Some(1),
        ..Default::default()
    });
    assert_eq!(local.items.len(), 1);
    assert_eq!(
        local.state_totals,
        TicketBrowseStateTotals { open: 0, closed: 1 }
    );
    assert_eq!(local.pagination.as_ref().unwrap().total_items, 1);
    assert!(local.items[0].tags.is_empty());
    assert!(
        f.run(TicketBrowseQueryRequest {
            query: Some("foreign secret".into()),
            ..Default::default()
        })
        .items
        .is_empty()
    );
    assert!(
        f.run(TicketBrowseQueryRequest {
            tag_ids: vec!["foreign-tag".into()],
            ..Default::default()
        })
        .items
        .is_empty()
    );
    let foreign =
        SqliteWorkspaceAuthority::new(f._dir.path().join("browse.db"), "foreign").unwrap();
    let foreign = foreign.query_ticket_browse(Default::default()).unwrap();
    assert_eq!(foreign.items[0].title, "foreign secret");
    assert!(foreign.items[0].current_closure.is_none());
    assert_eq!(foreign.items[0].tags[0].id, "foreign-tag");
}

#[tokio::test]
async fn ticket_browse_user_worker_principals_are_exact_current_identity_not_handling() {
    let f = Fixture::new().await;
    let id = f.ticket("current roles", Some("1"));
    f.assign(&id, "orchestrator", Some("waiting"), true);
    f.authority.store.with_conn(|conn| {
        conn.execute("INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at) VALUES('w','runtime','worker','Fixture','normal','1','1')",[])?;
        conn.execute("INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,assigned_by,assigned_at) VALUES('w',?1,'owner','owner','user','owner-account','owner-account','1')",[&id])?;
        conn.execute("INSERT INTO ticket_current_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,updated_at) VALUES('w',?1,'owner','owner','user','owner-account','1')",[&id])?;
        conn.execute("INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,runtime_id,worker_id,assigned_by,assigned_at) VALUES('w',?1,'worker','worker','worker','runtime','worker','owner-account','1')",[&id])?;
        conn.execute("INSERT INTO ticket_current_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,runtime_id,worker_id,updated_at) VALUES('w',?1,'worker','worker','worker','runtime','worker','1')",[&id])?;
        Ok(())
    }).unwrap();
    for principal in [
        ticket::TicketAssignmentPrincipalSnapshot::User {
            account_id: "owner-account".into(),
        },
        ticket::TicketAssignmentPrincipalSnapshot::Worker {
            runtime_id: "runtime".into(),
            worker_id: "worker".into(),
        },
    ] {
        let query = TicketBrowseQueryRequest {
            assigned_principal: Some(principal),
            ..Default::default()
        };
        let result = f.run(query.clone());
        assert_eq!(ids(&result), vec![id.clone()]);
        assert_eq!(result.items[0].assignment_tracking.len(), 1);
        assert!(
            f.run(TicketBrowseQueryRequest {
                handling_status: Some(ticket::TicketAssignmentTrackingStatus::Waiting),
                ..query
            })
            .items
            .is_empty()
        );
    }
    assert!(
        f.run(TicketBrowseQueryRequest {
            assigned_principal: Some(ticket::TicketAssignmentPrincipalSnapshot::Worker {
                runtime_id: "different-runtime".into(),
                worker_id: "worker".into()
            }),
            ..Default::default()
        })
        .items
        .is_empty()
    );
}

#[tokio::test]
async fn ticket_browse_plain_page_sql_uses_recent_index_without_history_or_graph() {
    let f = Fixture::new().await;
    f.ticket("first", Some("1"));
    let (sql, values) = page_sql("w", &TicketBrowseQueryRequest::default(), None, 30, None);
    for forbidden in [
        "typed_ticket_events",
        "typed_ticket_case_history",
        "typed_ticket_relations",
        "merge_request",
        "tracking_history",
    ] {
        assert!(!sql.contains(forbidden), "{sql}");
    }
    f.authority
        .store
        .with_conn(|conn| {
            let plans: Vec<String> = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?
                .query_map(params_from_iter(values.iter()), |row| row.get(3))?
                .collect::<rusqlite::Result<_>>()?;
            assert!(
                plans
                    .iter()
                    .any(|plan| plan.contains("typed_tickets_workspace_updated")),
                "{plans:?}"
            );
            assert!(
                !plans.iter().any(|plan| plan.contains("TEMP B-TREE")),
                "{plans:?}"
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn parent_filters_match_browse_and_authoritative_queries_and_bind_cursor_scope() {
    let f = Fixture::new().await;
    let parent = f.ticket("Parent", Some("1"));
    let other = f.ticket("Other", Some("1"));
    let a = f.ticket("Child A", Some("1"));
    let b = f.ticket("Child B", Some("1"));
    for (child, key) in [(&a, "a"), (&b, "b")] {
        f.backend
            .set_ticket_parent(
                child.clone().into(),
                ticket::TicketParentSetRequest {
                    expected: Default::default(),
                    parent: Some(parent.clone()),
                    operation_key: key.into(),
                },
            )
            .unwrap();
    }
    let key = f
        .backend
        .show(parent.clone().into())
        .unwrap()
        .meta
        .resource_key
        .unwrap();
    let parent_filter = Some(ticket::TicketParentFilter::Parent { ticket: key });
    let page = f.run(TicketBrowseQueryRequest {
        parent: parent_filter.clone(),
        limit: Some(1),
        ..Default::default()
    });
    assert_eq!(page.items.len(), 1);
    assert!(page.page.has_more);
    let mismatch = TicketBrowseQueryRequest {
        parent: Some(ticket::TicketParentFilter::Parent {
            ticket: other.clone(),
        }),
        cursor: page.page.next_cursor.clone(),
        limit: Some(1),
        ..Default::default()
    };
    assert!(f.authority.query_ticket_browse(mismatch).is_err());
    let mut expected = vec![a.clone(), b.clone()];
    expected.sort();
    let mut browse = ids(&f.run(TicketBrowseQueryRequest {
        parent: parent_filter.clone(),
        ..Default::default()
    }));
    browse.sort();
    assert_eq!(browse, expected);
    let authoritative = f
        .authority
        .query_tickets(server_api::TicketQueryRequest {
            parent: parent_filter,
            ..Default::default()
        })
        .unwrap();
    let mut actual: Vec<_> = authoritative
        .items
        .into_iter()
        .map(|item| item.id)
        .collect();
    actual.sort();
    assert_eq!(actual, expected);
    let observed = f
        .backend
        .get_ticket_parent(a.clone().into())
        .unwrap()
        .observation;
    f.backend
        .set_ticket_parent(
            a.clone().into(),
            ticket::TicketParentSetRequest {
                expected: observed,
                parent: None,
                operation_key: "unlink".into(),
            },
        )
        .unwrap();
    let mut roots = ids(&f.run(TicketBrowseQueryRequest {
        parent: Some(ticket::TicketParentFilter::None {}),
        ..Default::default()
    }));
    roots.sort();
    let mut expected_roots = vec![parent, other, a];
    expected_roots.sort();
    assert_eq!(roots, expected_roots);
}

#[tokio::test]
async fn ticket_browse_numbered_lookup_is_direct_stable_clamped_and_bounded() {
    let f = Fixture::new().await;
    let mut expected = Vec::new();
    for i in 0..11 {
        expected.push(f.ticket(&format!("match {i}"), Some("2")));
    }
    expected.sort();
    let older = f.ticket("match older", Some("1"));
    let null = f.ticket("match null", None);
    expected.extend([older, null]);
    f.ticket("not selected", Some("9"));
    // A malformed off-page projection would fail rich/all-ticket hydration.
    // Counts must not decode it, and a direct jump must not visit earlier pages.
    f.assign(&expected[0], "off-page", Some("waiting"), true);
    f.authority.store.with_conn(|conn| {
        conn.execute("UPDATE ticket_worker_assignments SET tracking_json=json_object('status','waiting','progress',42) WHERE workspace_id='w' AND assignment_id='off-page'", [])?;
        Ok(())
    }).unwrap();
    let query = TicketBrowseQueryRequest {
        query: Some("match".into()),
        page_number: Some(4),
        limit: Some(3),
        ..Default::default()
    };
    let page = f.run(query.clone());
    assert_eq!(ids(&page), expected[9..12]);
    assert_eq!(
        page.state_totals,
        TicketBrowseStateTotals {
            open: 13,
            closed: 0
        }
    );
    assert_eq!(
        page.pagination,
        Some(TicketBrowsePagination {
            page_number: 4,
            page_size: 3,
            total_items: 13,
            total_pages: 5,
        })
    );
    assert!(page.page.has_more);
    assert!(page.page.next_cursor.is_none());
    for requested in [5, 9, 1_000_000] {
        let last = f.run(TicketBrowseQueryRequest {
            page_number: Some(requested),
            ..query.clone()
        });
        assert_eq!(ids(&last), expected[12..]);
        assert_eq!(last.pagination.as_ref().unwrap().page_number, 5);
        assert!(!last.page.has_more);
    }
    let empty = f.run(TicketBrowseQueryRequest {
        query: Some("absent".into()),
        page_number: Some(9),
        ..query
    });
    assert!(empty.items.is_empty());
    assert_eq!(empty.state_totals, TicketBrowseStateTotals::default());
    assert_eq!(
        empty.pagination,
        Some(TicketBrowsePagination {
            page_number: 1,
            page_size: 3,
            total_items: 0,
            total_pages: 1,
        })
    );
    assert!(!empty.page.has_more);
    assert!(
        f.authority
            .query_ticket_browse(TicketBrowseQueryRequest {
                query: Some("match".into()),
                page_number: Some(1),
                limit: Some(3),
                ..Default::default()
            })
            .is_err(),
        "the off-page sentinel must fail if actually hydrated"
    );
}

#[tokio::test]
async fn ticket_browse_state_totals_ignore_only_states_and_numbered_total_respects_them() {
    let f = Fixture::new().await;
    let parent = f.ticket("Parent", Some("9"));
    let open = f.ticket("needle open", Some("3"));
    let closed = f.ticket("needle closed", Some("2"));
    let noise = f.ticket("not selected", Some("4"));
    for id in [&open, &closed, &noise] {
        f.tag(id, "selected");
        f.assign(id, &format!("assign-{id}"), Some("waiting"), true);
        f.backend
            .set_ticket_parent(
                id.clone().into(),
                ticket::TicketParentSetRequest {
                    expected: Default::default(),
                    parent: Some(parent.clone()),
                    operation_key: format!("parent-{id}"),
                },
            )
            .unwrap();
    }
    f.closure(&closed, "close", TicketClosureReason::Completed, true);
    // Parent mutations touch updated_at; pin ordering after all fixture writes.
    f.authority.store.with_conn(|conn| {
        for (id, time) in [(&open, "3"), (&closed, "2"), (&noise, "4")] {
            conn.execute("UPDATE typed_tickets SET updated_at=?1 WHERE workspace_id='w' AND ticket_id=?2", params![time, id])?;
        }
        Ok(())
    }).unwrap();
    let query = TicketBrowseQueryRequest {
        parent: Some(ticket::TicketParentFilter::Parent { ticket: parent }),
        query: Some("needle".into()),
        states: vec![TicketState::Open],
        tag_ids: vec!["selected".into()],
        assigned_principal: Some(assigned_subject()),
        handling_status: Some(ticket::TicketAssignmentTrackingStatus::Waiting),
        page_number: Some(2),
        limit: Some(1),
        ..Default::default()
    };
    let both_totals = TicketBrowseStateTotals { open: 1, closed: 1 };
    for (states, expected, total) in [
        (vec![TicketState::Open], vec![open.clone()], 1),
        (vec![TicketState::Closed], vec![closed.clone()], 1),
        (vec![], vec![closed.clone()], 2),
    ] {
        let page = f.run(TicketBrowseQueryRequest {
            states,
            ..query.clone()
        });
        assert_eq!(ids(&page), expected);
        assert_eq!(page.state_totals, both_totals);
        assert_eq!(page.pagination.as_ref().unwrap().total_items, total);
    }
    // Closure-reason is not a state facet; it must still constrain the totals.
    let reason = f.run(TicketBrowseQueryRequest {
        closure_reason: Some(TicketClosureReason::Completed),
        ..query.clone()
    });
    assert_eq!(
        reason.state_totals,
        TicketBrowseStateTotals { open: 0, closed: 1 }
    );
    assert_eq!(reason.pagination.as_ref().unwrap().total_items, 0);
    assert!(reason.items.is_empty());
    for filtered in [
        TicketBrowseQueryRequest {
            tag_ids: vec!["missing".into()],
            ..query.clone()
        },
        TicketBrowseQueryRequest {
            handling_status: Some(ticket::TicketAssignmentTrackingStatus::Done),
            ..query.clone()
        },
        TicketBrowseQueryRequest {
            assigned_principal: Some(ticket::TicketAssignmentPrincipalSnapshot::Subject {
                subject_id: "missing".into(),
            }),
            ..query.clone()
        },
        TicketBrowseQueryRequest {
            parent: Some(ticket::TicketParentFilter::None {}),
            ..query
        },
    ] {
        let result = f.run(filtered);
        assert_eq!(result.state_totals, TicketBrowseStateTotals::default());
        assert_eq!(result.pagination.as_ref().unwrap().total_items, 0);
    }
}

#[tokio::test]
async fn ticket_browse_numbered_input_validation_precedes_sql() {
    let f = Fixture::new().await;
    for query in [
        TicketBrowseQueryRequest {
            page_number: Some(0),
            ..Default::default()
        },
        TicketBrowseQueryRequest {
            page_number: Some(1_000_001),
            ..Default::default()
        },
        TicketBrowseQueryRequest {
            page_number: Some(1),
            cursor: Some("anything".into()),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            f.authority.query_ticket_browse(query),
            Err(Error::InvalidInput(_))
        ));
    }
    let response = f.run(TicketBrowseQueryRequest {
        page_number: Some(1),
        limit: Some(1000),
        ..Default::default()
    });
    assert_eq!(response.pagination.as_ref().unwrap().page_size, 100);
    let cursor_mode = f.run(Default::default());
    assert!(cursor_mode.pagination.is_none());
}

// Commit a real competing write between the aggregate read and page statement.
// WAL must let it commit without changing the already-established read snapshot.
#[tokio::test]
async fn ticket_browse_counts_and_numbered_rows_share_one_read_snapshot() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{Arc, Mutex};
    let f = Fixture::new().await;
    let id = f.ticket("snapshot", Some("1"));
    let writer = Connection::open(f._dir.path().join("browse.db")).unwrap();
    let outcome = Arc::new(Mutex::new(None));
    let observed = outcome.clone();
    f.authority.store.with_conn(|conn| {
        conn.authorizer(Some(move |context: AuthContext<'_>| {
            if matches!(context.action, AuthAction::Read { table_name: "typed_tickets", column_name: "title" }) {
                let mut outcome = outcome.lock().unwrap();
                if outcome.is_none() {
                    *outcome = Some(writer.execute("UPDATE typed_tickets SET workflow_state='closed' WHERE workspace_id='w' AND ticket_id=?1", [&id]));
                }
            }
            Authorization::Allow
        }));
        Ok(())
    }).unwrap();
    let query = TicketBrowseQueryRequest {
        page_number: Some(1),
        states: vec![TicketState::Open],
        ..Default::default()
    };
    let before = f.run(query.clone());
    f.authority
        .store
        .with_conn(|conn| {
            conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            Ok(())
        })
        .unwrap();
    assert_eq!(observed.lock().unwrap().take().unwrap().unwrap(), 1);
    assert_eq!(
        before.state_totals,
        TicketBrowseStateTotals { open: 1, closed: 0 }
    );
    assert_eq!(before.pagination.as_ref().unwrap().total_items, 1);
    assert_eq!(before.items.len(), 1);
    assert_eq!(before.items[0].state, BrowserTicketState::Open);
    let after = f.run(query);
    assert_eq!(
        after.state_totals,
        TicketBrowseStateTotals { open: 0, closed: 1 }
    );
    assert_eq!(after.pagination.as_ref().unwrap().total_items, 0);
    assert!(after.items.is_empty());
}
