//! SQLite component coverage of the historical reader. No Runtime or Worker registry
//! is installed: Ticket evidence must be readable without either authority. Public
//! authorization, related-worker writes and schema conversion are outside this suite.

use super::*;
use tempfile::tempdir;

fn assign(backend: &SqliteTicketBackend, ticket: &str, id: &str, worker: &str, role: &str) {
    backend.open_connection().unwrap().execute(
        "INSERT INTO ticket_worker_assignments
         (workspace_id,ticket_id,assignment_id,role,principal_kind,runtime_id,worker_id,assigned_by,assigned_at)
         VALUES(?1,?2,?3,?4,'worker','runtime',?5,'original-actor','original-time')",
        params![backend.workspace_id, ticket, id, role, worker],
    ).unwrap();
}

fn page(
    backend: &SqliteTicketBackend,
    ticket: &str,
    cursor: Option<String>,
    limit: usize,
) -> Result<TicketWorkerAssignmentHistoryPage> {
    backend.worker_assignment_history(
        ticket.to_owned().into(),
        TicketWorkerAssignmentHistoryQuery {
            cursor,
            limit: Some(limit),
        },
    )
}

#[test]
fn repeated_and_distinct_workers_remain_assignment_evidence_without_live_registry() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("history.db"), "workspace").unwrap();
    let ticket = backend.create(NewTicket::new("Evidence")).unwrap().id;
    let before = backend.show(ticket.clone().into()).unwrap();
    assign(&backend, &ticket, "a", "removed-worker", "worker");
    assign(&backend, &ticket, "b", "second-worker", "contributor");
    assign(&backend, &ticket, "c", "removed-worker", "worker");
    let history = page(&backend, &ticket, None, 100).unwrap();
    assert_eq!(
        history
            .items
            .iter()
            .map(|row| (
                row.assignment_id.as_str(),
                row.worker_id.as_str(),
                row.role.as_str()
            ))
            .collect::<Vec<_>>(),
        vec![
            ("a", "removed-worker", "worker"),
            ("b", "second-worker", "contributor"),
            ("c", "removed-worker", "worker")
        ]
    );
    assert!(history.items.iter().all(|row| row.runtime_id == "runtime"
        && row.assigned_by == "original-actor"
        && row.assigned_at == "original-time"));
    assert!(history.next_cursor.is_none());
    let reopened = SqliteTicketBackend::open_verified(backend.db_path(), "workspace").unwrap();
    assert_eq!(page(&reopened, &ticket, None, 100).unwrap(), history);
    let after = reopened.show(ticket.into()).unwrap();
    assert_eq!(before.document, after.document);
    assert_eq!(before.meta, after.meta);
    assert_eq!(before.current_closure, after.current_closure);
    assert_eq!(before.events, after.events);
}

#[test]
fn keyset_pages_are_scoped_and_do_not_include_subject_principals() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.db");
    let backend = SqliteTicketBackend::open(&path, "workspace").unwrap();
    let ticket = backend.create(NewTicket::new("Evidence")).unwrap().id;
    let other_ticket = backend.create(NewTicket::new("Other")).unwrap().id;
    assign(&backend, &ticket, "a", "first", "worker");
    assign(&backend, &ticket, "b", "second", "worker");
    assign(&backend, &ticket, "c", "third", "worker");
    assign(&backend, &other_ticket, "d", "not-this-ticket", "worker");
    backend.open_connection().unwrap().execute(
        "INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,assigned_by,assigned_at)
         VALUES(?1,?2,'subject','orchestrator','subject','subject-id','actor','time')",
        params![backend.workspace_id, ticket],
    ).unwrap();
    let first = page(&backend, &ticket, None, 2).unwrap();
    assert_eq!(first.items.len(), 2);
    let cursor = first.next_cursor.unwrap();
    assert!(page(&backend, &other_ticket, Some(cursor.clone()), 2).is_err());
    let other_workspace = SqliteTicketBackend::open(&path, "other-workspace").unwrap();
    let conn = other_workspace.open_connection().unwrap();
    assert!(
        sqlite_ticket_worker_assignment_history(
            &conn,
            "other-workspace",
            &ticket,
            TicketWorkerAssignmentHistoryQuery {
                cursor: Some(cursor.clone()),
                limit: Some(2)
            }
        )
        .is_err()
    );
    let second = page(&backend, &ticket, Some(cursor), 2).unwrap();
    assert_eq!(
        second
            .items
            .iter()
            .map(|row| row.assignment_id.as_str())
            .collect::<Vec<_>>(),
        vec!["c"]
    );
    assert!(second.next_cursor.is_none());
    // Exactly full final pages do not manufacture a continuation cursor.
    assert!(
        page(&backend, &ticket, None, 3)
            .unwrap()
            .next_cursor
            .is_none()
    );
}

#[test]
fn invalid_limits_cursors_and_missing_tickets_are_not_empty_successes() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("history.db"), "workspace").unwrap();
    let ticket = backend.create(NewTicket::new("Evidence")).unwrap().id;
    for limit in [0, 101, usize::MAX] {
        assert!(page(&backend, &ticket, None, limit).is_err());
    }
    assert!(page(&backend, &ticket, Some("not-json".into()), 1).is_err());
    assert!(matches!(
        page(&backend, "missing", None, 1),
        Err(TicketError::NotFound(_))
    ));
    let empty = page(&backend, &ticket, None, 1).unwrap();
    assert!(empty.items.is_empty());
    assert!(empty.next_cursor.is_none());
}
