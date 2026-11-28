//! Supported-schema upgrades use the real store and SQLite; no Git effects run.
use super::*;

fn freeze_supported_schema(c: &Connection, version: i64) {
    assert!(matches!(version, 15 | 16));
    c.execute_batch(
        "DROP TABLE merge_request_publications; UPDATE merge_request_schema SET version=15;",
    )
    .unwrap();
    if version == 16 {
        // Frozen publication schema before history-only storage; never invoke a
        // product migration to manufacture the historical input under test.
        c.execute_batch("CREATE TABLE merge_request_publications(
        workspace_id TEXT NOT NULL,operation_id TEXT NOT NULL,merge_request_id TEXT NOT NULL,
        repository_id TEXT NOT NULL,target TEXT NOT NULL,approval_event_id TEXT NOT NULL,
        confirmed INTEGER NOT NULL CHECK(confirmed IN(0,1)),payload_json TEXT NOT NULL CHECK(json_valid(payload_json)),
        PRIMARY KEY(workspace_id,operation_id),
        FOREIGN KEY(workspace_id,merge_request_id) REFERENCES merge_requests(workspace_id,merge_request_id));
        CREATE UNIQUE INDEX merge_request_publication_approval ON merge_request_publications(workspace_id,merge_request_id,approval_event_id) WHERE confirmed=0 OR json_extract(payload_json,'$.outcome.kind')='published';
        CREATE UNIQUE INDEX merge_request_publication_target_claim ON merge_request_publications(workspace_id,repository_id,target) WHERE confirmed=0;
        CREATE TRIGGER merge_request_publication_result_immutable BEFORE UPDATE ON merge_request_publications WHEN OLD.confirmed=1 BEGIN SELECT RAISE(ABORT,'publication evidence is immutable'); END;
        CREATE TRIGGER merge_request_publication_no_delete BEFORE DELETE ON merge_request_publications BEGIN SELECT RAISE(ABORT,'publication evidence is retained'); END;
        UPDATE merge_request_schema SET version=16;").unwrap();
    }
}

fn schema(c: &Connection) -> Vec<(String, String, Option<String>)> {
    c.prepare("SELECT type,name,sql FROM sqlite_master WHERE name GLOB 'merge_request*' ORDER BY type,name").unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
        .collect::<Result<_, _>>().unwrap()
}

fn rows(c: &Connection, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let mut query = c
        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
        .unwrap();
    let columns = query.column_count();
    query
        .query_map([], |r| (0..columns).map(|i| r.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn reopen(dir: &tempfile::TempDir) -> MergeRequestStore {
    MergeRequestStore::open(
        dir.path().join("db"),
        Arc::new(Assignments(Arc::new(Mutex::new(CurrentAssignment {
            assignment_id: "A".into(),
            ticket_id: "T".into(),
            runtime_id: "runtime".into(),
            worker_id: "coder".into(),
        })))),
        Arc::new(Repositories),
    )
    .unwrap()
}

#[test]
fn retained_schemas_preserve_evidence_grants_ownership_and_match_fresh_on_reopen() {
    let (fresh_dir, _fresh_store) = fixture();
    let fresh = Connection::open(fresh_dir.path().join("db")).unwrap();
    for version in [15, 16] {
        let (dir, store) = fixture();
        open(&store);
        let approved = approve(&store, "source", "consumed");
        request(&store, "source", "issued");
        let before = store.get_by_id("W", "MR").unwrap();
        let c = Connection::open(dir.path().join("db")).unwrap();
        c.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        freeze_supported_schema(&c, version);
        let tables = [
            "merge_requests",
            "merge_request_thread_events",
            "merge_request_review_grants",
            "merge_request_ticket_relations",
            "merge_request_reviewer_child_sessions",
            "typed_ticket_events",
            "typed_ticket_event_attributes",
        ];
        let before_rows: Vec<_> = tables.iter().map(|table| rows(&c, table)).collect();
        c.execute_batch("CREATE TABLE notification_probe(event_id TEXT); CREATE TRIGGER notification_probe_event AFTER INSERT ON merge_request_thread_events BEGIN INSERT INTO notification_probe VALUES(NEW.event_id); END;").unwrap();
        drop(store);
        let store = reopen(&dir);
        assert_eq!(schema(&c), schema(&fresh));
        assert_eq!(store.get_by_id("W", "MR").unwrap(), before);
        assert_eq!(
            tables
                .iter()
                .map(|table| rows(&c, table))
                .collect::<Vec<_>>(),
            before_rows
        );
        assert_eq!(
            store
                .get_by_id("W", "MR")
                .unwrap()
                .effective_review("source"),
            Some(&approved)
        );
        store.authorize_review_submission("MR", "issued").unwrap();
        assert!(store.authorize_review_submission("MR", "consumed").is_err());
        assert_eq!(
            c.query_row("SELECT count(*) FROM notification_probe", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        migrate(&c).unwrap();
        drop(store);
        let store = reopen(&dir);
        assert_eq!(store.get_by_id("W", "MR").unwrap(), before);
        assert_eq!(
            tables
                .iter()
                .map(|table| rows(&c, table))
                .collect::<Vec<_>>(),
            before_rows
        );
        assert!(
            !c.prepare("PRAGMA foreign_key_check")
                .unwrap()
                .exists([])
                .unwrap()
        );
        request(&store, "source", "after-upgrade");
        assert_eq!(
            c.query_row("SELECT count(*) FROM notification_probe", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}

#[test]
fn history_only_upgrade_rolls_back_retries_and_preserves_receipt_and_legacy_data_bytes() {
    let (dir, store) = fixture();
    open(&store);
    let review = approve(&store, "source", "approved");
    let completion = integration::completion(&review);
    let merged = store.complete(completion.clone()).unwrap();
    let c = Connection::open(dir.path().join("db")).unwrap();
    freeze_supported_schema(&c, 16);
    let transition: String = c
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='merge_request_lifecycle_transition'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    // Supported databases can retain legacy lifecycle and completion payloads.
    // These are data, not permission to reopen an unsupported schema.
    c.execute_batch("DROP TRIGGER merge_request_lifecycle_transition;
        UPDATE merge_requests SET state=json_object('kind','completed','completion',json_object('kind','legacy','merge_event_id',(SELECT event_id FROM merge_request_thread_events WHERE kind='merge')));
        UPDATE merge_request_thread_events SET payload_json=json_remove(payload_json,'$.owner_operation_id') WHERE kind='merge';
        INSERT INTO merge_requests(workspace_id,merge_request_id,repository_id,state,selector_to,created_at,updated_at)
            SELECT workspace_id,'missing','R','{\"kind\":\"completed\",\"completion\":{\"kind\":\"legacy\",\"merge_event_id\":null}}',selector_to,created_at,updated_at FROM merge_requests WHERE merge_request_id='MR';
        INSERT INTO merge_requests(workspace_id,merge_request_id,repository_id,state,selector_to,created_at,updated_at)
            SELECT workspace_id,'canceled','R','{\"kind\":\"canceled\",\"from\":{\"kind\":\"legacy\"}}',selector_to,created_at,updated_at FROM merge_requests WHERE merge_request_id='MR';").unwrap();
    c.execute_batch(&transition).unwrap();
    let before = store.get_by_id("W", "MR").unwrap();
    for (operation, confirmed, outcome) in [
        ("unknown", 0, serde_json::json!({"kind":"unconfirmed"})),
        (
            "failed",
            1,
            serde_json::json!({"kind":"not_published","reason":"historical failure"}),
        ),
        (
            "published",
            1,
            serde_json::json!({"kind":"published","target_after":"source","observed_at":"historical"}),
        ),
    ] {
        let payload = serde_json::json!({
            "binding": {"workspace_id":"W", "merge_request_id":"MR", "operation_id":operation,
                "repository_id":"R", "repository_source_fingerprint":"provider", "alias":"source",
                "target":format!("refs/heads/{operation}"), "source":"source", "approval_event_id":operation,
                "owner_operation_id":"historical-owner", "worker":{"runtime_id":"runtime","worker_id":"coder"},
                "working_directory_id":"workdir", "connection_id":"connection", "target_before":"before"},
            "ticket_content_digest":"historical-digest", "outcome":outcome, "created_at":"historical"
        }).to_string();
        c.execute(
            "INSERT INTO merge_request_publications VALUES('W',?1,'MR','R',?4,?1,?2,?3)",
            rusqlite::params![
                operation,
                confirmed,
                payload,
                format!("refs/heads/{operation}")
            ],
        )
        .unwrap();
    }
    let receipts = rows(&c, "merge_request_publications");
    let events = rows(&c, "merge_request_thread_events");
    let before_schema = schema(&c);
    c.execute_batch("CREATE TRIGGER fail_history_schema BEFORE UPDATE ON merge_request_schema WHEN NEW.version=17 BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    assert!(migrate(&c).is_err());
    assert_eq!(schema(&c), before_schema);
    assert_eq!(rows(&c, "merge_request_publications"), receipts);
    assert_eq!(
        c.query_row("SELECT version FROM merge_request_schema", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        16
    );
    c.execute_batch("DROP TRIGGER fail_history_schema").unwrap();
    drop(store);
    let store = reopen(&dir);
    migrate(&c).unwrap();
    assert_eq!(rows(&c, "merge_request_publications"), receipts);
    assert_eq!(rows(&c, "merge_request_thread_events"), events);
    assert_eq!(store.get_by_id("W", "MR").unwrap(), before);
    assert_eq!(
        store.get_by_id("W", "missing").unwrap().merged_result(),
        Err(MergeRequestEvidenceError::MergeResultMissing)
    );
    assert_eq!(store.current_worker("W", "missing").unwrap(), None);
    assert_eq!(
        store.get_by_id("W", "canceled").unwrap().state,
        MergeRequestState::Canceled {
            from: MergeRequestCancellationOrigin::Legacy {}
        }
    );
    assert!(c.execute("UPDATE merge_requests SET state='{\"kind\":\"implementation\"}' WHERE merge_request_id='MR'", []).is_err());
    assert_eq!(store.publications("W", "MR").unwrap().len(), 3);
    let replay = store.complete(completion).unwrap();
    assert_eq!(replay.event_id, merged.event_id);
    assert_eq!(replay.owner_operation_id, None);
    for sql in [
        "INSERT INTO merge_request_publications SELECT * FROM merge_request_publications LIMIT 1",
        "UPDATE merge_request_publications SET confirmed=1 WHERE operation_id='unknown'",
        "DELETE FROM merge_request_publications",
    ] {
        assert!(c.execute_batch(sql).is_err(), "{sql}");
    }
    assert_eq!(c.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('merge_request_publication_target_claim','merge_request_publication_approval')", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
}

#[test]
fn unsupported_future_and_corrupt_schemas_are_rejected_without_mutation() {
    for version in [-1, 0, 1, 12, 13, 14, 18, i64::MAX] {
        let (dir, _store) = fixture();
        let c = Connection::open(dir.path().join("db")).unwrap();
        c.execute("UPDATE merge_request_schema SET version=?1", [version])
            .unwrap();
        let before_schema = schema(&c);
        let before_rows = rows(&c, "merge_request_schema");
        assert!(
            matches!(migrate(&c), Err(MergeRequestError::Operation(message)) if message == format!("unsupported schema {version}"))
        );
        assert_eq!(schema(&c), before_schema);
        assert_eq!(rows(&c, "merge_request_schema"), before_rows);
    }
    for damage in [
        "DROP TABLE merge_request_schema",
        "DELETE FROM merge_request_schema",
        "DROP TABLE merge_request_schema; CREATE TABLE merge_request_schema(singleton,version); INSERT INTO merge_request_schema VALUES(1,17),(1,17)",
        "DROP TABLE merge_request_schema; CREATE TABLE merge_request_schema(singleton,version); INSERT INTO merge_request_schema VALUES(1,NULL)",
        "DROP TABLE merge_request_review_grants",
    ] {
        let (dir, _store) = fixture();
        let c = Connection::open(dir.path().join("db")).unwrap();
        c.execute_batch(damage).unwrap();
        let before = schema(&c);
        assert!(migrate(&c).is_err(), "{damage}");
        assert_eq!(schema(&c), before);
    }
    for version in [15, 16] {
        let (dir, _store) = fixture();
        let c = Connection::open(dir.path().join("db")).unwrap();
        freeze_supported_schema(&c, version);
        c.execute_batch("DROP TABLE merge_request_review_grants")
            .unwrap();
        let before = schema(&c);
        assert!(migrate(&c).is_err());
        assert_eq!(schema(&c), before);
        assert_eq!(
            c.query_row("SELECT version FROM merge_request_schema", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            version
        );
    }
}
