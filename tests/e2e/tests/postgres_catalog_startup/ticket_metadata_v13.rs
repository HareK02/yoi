//! Fresh current-catalog rehearsal only. Do not turn this into an upgrade or cutover test.
use super::super::super::{CURRENT_CATALOG_VERSION, catalog_version};
use super::super::ticket_history_import::PlacedSubject;
use super::*;

fn client() -> Client {
    Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .unwrap()
}

const TABLES: [(&str, i64); 6] = [
    ("workspace_tags", 3),
    ("typed_ticket_tags", 1),
    ("typed_ticket_parent_links", 2),
    ("typed_ticket_relations", 1),
    ("workspace_tag_operations", 8),
    ("typed_ticket_parent_operations", 3),
];

// The importer's fresh-connection verifier checks all values (including exact
// JSON receipt bytes); these independent oracles also pin nonempty coverage.
struct Source {
    workspace: String,
    account: String,
    user: String,
    tag: Value,
    tag_result: Value,
    parent: Value,
    parent_result: Value,
    next_ticket: i64,
}

impl Source {
    fn read(path: &Path, mixed: bool) -> Self {
        let db = checked_sqlite(path);
        for (table, count) in TABLES {
            let actual: i64 = db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(actual, count, "{table}");
        }
        if mixed {
            for table in [
                "typed_ticket_event_references",
                "typed_ticket_content_changes",
                "typed_ticket_related_workers",
                "notification_sources",
                "notification_decisions",
                "user_notifications",
                "user_notification_changes",
            ] {
                let exists: bool = db
                    .query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table})"), [], |r| {
                        r.get(0)
                    })
                    .unwrap();
                assert!(exists, "{table} must be part of the same raw backup");
            }
        }
        let (workspace, account, user) = db
            .query_row(
                "SELECT w.workspace_id,u.account_id,u.user_id
            FROM workspaces w JOIN users u ON u.account_id=w.owner_account_id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let receipt = |table: &str, key: &str| {
            let (input, result, context): (String, String, String) = db
                .query_row(
                    &format!("SELECT input_json,result_json,source_context_json FROM {table} WHERE operation_key=?1"),
                    [key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            let context: Value = serde_json::from_str(&context).unwrap();
            assert_eq!(context["source_account_id"], account);
            assert_eq!(context["source_user_id"], user);
            (
                serde_json::from_str::<Value>(&input).unwrap(),
                serde_json::from_str::<Value>(&result).unwrap(),
            )
        };
        let (tag, tag_result) = receipt("workspace_tag_operations", "tag-both");
        let (parent, parent_result) = receipt("typed_ticket_parent_operations", "link-then-detach");
        assert_eq!(tag[2][0]["Query"], "T-1");
        assert_eq!(parent[0]["Query"], "T-3");
        let next_ticket = db.query_row("SELECT next_sequence FROM workspace_resource_key_counters WHERE resource_kind='ticket'",[],|r|r.get(0)).unwrap();
        Self {
            workspace,
            account,
            user,
            tag: tag[2][1].clone(),
            tag_result,
            parent: parent[1].clone(),
            parent_result,
            next_ticket,
        }
    }

    async fn observe(&self, db: &tokio_postgres::Client) -> Value {
        // Observe application facts, not connection timestamps or API-token use.
        let row = db.query_one("SELECT jsonb_build_object(
            'tag_ops',(SELECT jsonb_agg(to_jsonb(r) ORDER BY operation_key) FROM yoi_catalog.workspace_tag_operations r WHERE workspace_id=$1),
            'parent_ops',(SELECT jsonb_agg(to_jsonb(r) ORDER BY operation_key) FROM yoi_catalog.typed_ticket_parent_operations r WHERE workspace_id=$1),
            'tags',(SELECT jsonb_agg(to_jsonb(r) ORDER BY tag_id) FROM yoi_catalog.workspace_tags r WHERE workspace_id=$1),
            'links',(SELECT jsonb_agg(to_jsonb(r) ORDER BY ticket_id) FROM yoi_catalog.typed_ticket_parent_links r WHERE workspace_id=$1),
            'membership',(SELECT jsonb_agg(to_jsonb(r) ORDER BY ticket_id,tag_id) FROM yoi_catalog.typed_ticket_tags r WHERE workspace_id=$1),
            'relations',(SELECT jsonb_agg(to_jsonb(r) ORDER BY ticket_id,kind,target) FROM yoi_catalog.typed_ticket_relations r WHERE workspace_id=$1),
            'events',(SELECT jsonb_agg(to_jsonb(r) ORDER BY ticket_id,event_index) FROM yoi_catalog.typed_ticket_events r WHERE workspace_id=$1),
            'event_attrs',(SELECT jsonb_agg(to_jsonb(r) ORDER BY ticket_id,event_index,key) FROM yoi_catalog.typed_ticket_event_attributes r WHERE workspace_id=$1),
            'outbox_next',(SELECT jsonb_build_array(last_value,is_called) FROM yoi_catalog.typed_ticket_service_outbox_sequence_seq),
            'outbox',(SELECT jsonb_agg(to_jsonb(r) ORDER BY sequence) FROM yoi_catalog.typed_ticket_service_outbox r WHERE workspace_id=$1),
            'allocators',(SELECT jsonb_agg(to_jsonb(r) ORDER BY resource_kind) FROM yoi_catalog.workspace_resource_key_counters r WHERE workspace_id=$1))::text", &[&self.workspace]).await.unwrap();
        serde_json::from_str(row.get(0)).unwrap()
    }

    async fn observe_preserved_history(&self, db: &tokio_postgres::Client) -> Value {
        let row = db.query_one("SELECT jsonb_build_object(
            'refs',(SELECT jsonb_agg(to_jsonb(r) ORDER BY ticket_id,event_index,ordinal) FROM yoi_catalog.typed_ticket_event_references r WHERE workspace_id=$1),
            'edits',(SELECT jsonb_agg(to_jsonb(r) ORDER BY change_id) FROM yoi_catalog.typed_ticket_content_changes r WHERE workspace_id=$1),
            'participation',(SELECT jsonb_agg(to_jsonb(r) ORDER BY record_id) FROM yoi_catalog.typed_ticket_related_workers r WHERE workspace_id=$1),
            'sources',(SELECT jsonb_agg(to_jsonb(r) ORDER BY sequence) FROM yoi_catalog.notification_sources r WHERE workspace_id=$1),
            'decisions',(SELECT jsonb_agg(to_jsonb(r) ORDER BY source_sequence) FROM yoi_catalog.notification_decisions r WHERE workspace_id=$1),
            'notifications',(SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM yoi_catalog.user_notifications r WHERE workspace_id=$1),
            'notification_changes',(SELECT jsonb_agg(to_jsonb(r) ORDER BY sequence) FROM yoi_catalog.user_notification_changes r WHERE workspace_id=$1),
            'notification_next',(SELECT jsonb_build_array(n.last_value,n.is_called,c.last_value,c.is_called,s.last_value,s.is_called)
                FROM yoi_catalog.user_notifications_id_seq n,yoi_catalog.user_notification_changes_sequence_seq c,yoi_catalog.notification_sources_sequence_seq s))::text", &[&self.workspace]).await.unwrap();
        serde_json::from_str(row.get(0)).unwrap()
    }
}

// Archived setup credentials can expire and their plaintext is not retained.
// Seed only a fresh short-lived fixture credential for the existing synthetic
// actor on this owned PG database, after the independent import comparison.
// Do not alter old credentials, role grants, or the input archive.
async fn fixture_bearer(db: &tokio_postgres::Client, source: &Source) -> String {
    let token = mint_secret("yoi_api");
    let now = chrono::Utc::now();
    let expires = now + chrono::Duration::minutes(5);
    let inserted = db
        .execute(
            "INSERT INTO yoi_catalog.api_tokens
        (token_id,token_hash,user_id,label,created_at,expires_at)
        SELECT $1,$2,user_id,'synthetic v13 replay', $5,$6
        FROM yoi_catalog.users WHERE user_id=$3 AND account_id=$4",
            &[
                &new_id("api-token"),
                &token_hash(&token),
                &source.user,
                &source.account,
                &now.to_rfc3339(),
                &expires.to_rfc3339(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(inserted, 1);
    token
}

// Each control changes one fact in a copy of the same raw archive. Restore
// the exact SQLite trigger definition where the synthetic edit needs to bypass
// an immutability trigger, so source-schema admission is unchanged.
async fn assert_invalid_ticket_facts(
    path: &Path,
    product: &Product,
    pg: &tokio_postgres::Config,
    db: &tokio_postgres::Client,
    subject: &PlacedSubject,
) {
    for (case, expected, trigger, sql) in [
        (
            "edit-target",
            "Ticket edit history post mismatch",
            Some("typed_ticket_content_changes_no_update"),
            "UPDATE typed_ticket_content_changes SET source_event_ref=ticket_id || ':98765'
             WHERE kind='comment_edit'",
        ),
        (
            "missing-edit-fact",
            "Ticket edit history outbox mismatch",
            None,
            "DELETE FROM typed_ticket_content_changes WHERE kind='comment_edit'",
        ),
        (
            "notification-target",
            "invalid SQLite User notification target",
            Some("user_notification_identity_immutable"),
            "UPDATE user_notifications SET target_json=json_set(target_json,'$.unknown',1) WHERE id=2",
        ),
        (
            "missing-notification-author",
            "missing conversation author",
            None,
            "DELETE FROM typed_ticket_event_attributes WHERE key='conversation_author' AND event_index=2",
        ),
        (
            "missing-notification-recipient",
            "stored conversation references differ",
            None,
            "DELETE FROM typed_ticket_event_references WHERE kind='mention_user' AND event_index=2",
        ),
        (
            "tag-result",
            "result_json",
            None,
            "UPDATE workspace_tag_operations SET result_json='{}' WHERE operation_key='tag-other'",
        ),
        (
            "missing-tag-receipt",
            "missing final Workspace tag receipt",
            None,
            "DELETE FROM workspace_tag_operations WHERE operation_key='tag-other'",
        ),
        (
            "parent-result",
            "result_json",
            None,
            "UPDATE typed_ticket_parent_operations SET result_json='{}' WHERE operation_key='link-child'",
        ),
        (
            "missing-parent-receipt",
            "missing or inconsistent final Ticket parent receipt",
            None,
            "DELETE FROM typed_ticket_parent_operations WHERE operation_key='unlink-child'",
        ),
        (
            "dangling-outbox-reference",
            "outbox mismatch",
            None,
            "UPDATE typed_ticket_service_outbox SET domain_event_ref=ticket_id || ':98765',
               causation_id=ticket_id || ':98765'
             WHERE domain_event_ref=(SELECT change_id FROM typed_ticket_content_changes WHERE kind='comment_edit')",
        ),
        (
            "outbox-cause",
            "outbox mismatch",
            None,
            "UPDATE typed_ticket_service_outbox SET causation_id=ticket_id || ':0'
             WHERE domain_event_ref=(SELECT change_id FROM typed_ticket_content_changes WHERE kind='comment_edit')",
        ),
        (
            "conversation-spurious-reply",
            "references differ",
            None,
            "INSERT INTO typed_ticket_event_references
             SELECT workspace_id,ticket_id,event_index,1,'reply_to',ticket_id || ':0'
             FROM typed_ticket_event_references WHERE kind='mention_user' AND event_index=2",
        ),
        (
            "conversation-missing-reply",
            "references differ",
            None,
            "DELETE FROM typed_ticket_event_references WHERE kind='reply_to'",
        ),
        (
            "notification-delivery-identity",
            "decision delivery ID",
            Some("notification_decisions_identity_no_update"),
            "UPDATE notification_decisions SET delivery_id='unrelated' WHERE source_sequence=2",
        ),
        (
            "missing-historical-tag-receipt",
            "receipt",
            None,
            "DELETE FROM workspace_tag_operations WHERE operation_key='tag-both'",
        ),
        (
            "missing-historical-parent-receipt",
            "receipt",
            None,
            "DELETE FROM typed_ticket_parent_operations WHERE operation_key='link-then-detach'",
        ),
        (
            "missing-tag-predecessor",
            "receipt",
            None,
            "DELETE FROM workspace_tag_operations WHERE operation_key='tag-new'",
        ),
        (
            "historical-tag-receipt-divergence",
            "receipt",
            None,
            "UPDATE workspace_tag_operations SET result_json=json_set(result_json,'$[0].name','Other label')
               WHERE operation_key='tag-attach'",
        ),
        (
            "missing-final-unlinked-projection",
            "parent",
            None,
            "DELETE FROM typed_ticket_parent_links WHERE last_operation_key='unlink-child'",
        ),
        (
            "unreplayable-conversation-time",
            "missing original comment time",
            None,
            "UPDATE typed_ticket_events SET at=NULL WHERE (workspace_id,ticket_id,event_index) IN
               (SELECT workspace_id,ticket_id,event_index FROM typed_ticket_event_attributes
                WHERE key='operation_key' AND value='history-reply')",
        ),
        (
            "historical-tag-replay-identity",
            "replay identity differs from saved Ticket event",
            None,
            "UPDATE workspace_tag_operations SET input_json=json_set(input_json,'$[3]',json('{}')),
               source_context_json='{}' WHERE operation_key='tag-both'",
        ),
        (
            "historical-parent-replay-identity",
            "replay identity differs from saved Ticket event",
            None,
            "UPDATE typed_ticket_parent_operations SET input_json=json_set(input_json,'$[2]',json('{}')),
               source_context_json='{}' WHERE operation_key='link-then-detach'",
        ),
        (
            "notification-creation-order",
            "User notification creation order mismatch",
            None,
            "UPDATE user_notification_changes SET notification_id=CASE sequence WHEN 1 THEN 2 ELSE 1 END
               WHERE sequence IN (1,2)",
        ),
        (
            "duplicate-event-outbox",
            "duplicate SQLite Ticket changed outbox entry",
            None,
            "UPDATE typed_ticket_service_outbox SET domain_event_ref=ticket_id || ':0',
               causation_id=ticket_id || ':0', occurred_at=(SELECT at FROM typed_ticket_events e
               WHERE (e.workspace_id,e.ticket_id,e.event_index)=(typed_ticket_service_outbox.workspace_id,
                      typed_ticket_service_outbox.ticket_id,0))
               WHERE domain_event_ref=(SELECT change_id FROM typed_ticket_content_changes WHERE kind='comment_edit')",
        ),
        (
            "changed-event-outbox-time",
            "outbox mismatch",
            None,
            "UPDATE typed_ticket_service_outbox SET occurred_at='2000-01-01T00:00:00Z'
               WHERE sequence=2",
        ),
        (
            "changed-edit-outbox-correlation",
            "outbox mismatch",
            None,
            "UPDATE typed_ticket_service_outbox SET correlation_id='unrelated'
               WHERE domain_event_ref=(SELECT change_id FROM typed_ticket_content_changes WHERE kind='comment_edit')",
        ),
        (
            "related-worker-provenance-shape",
            "invalid provenance",
            Some("typed_ticket_related_workers_no_update"),
            "UPDATE typed_ticket_related_workers SET provenance_json=json_set(provenance_json,'$.extra',1)
               WHERE operation_key='history-related-worker'",
        ),
        (
            "related-worker-replay-input",
            "replay input differs from the saved association",
            Some("typed_ticket_related_workers_no_update"),
            "UPDATE typed_ticket_related_workers SET worker_id='other' WHERE operation_key='history-related-worker'",
        ),
        (
            "related-worker-replay-source",
            "invalid source context",
            Some("typed_ticket_related_workers_no_update"),
            "UPDATE typed_ticket_related_workers SET source_context_json='{}' WHERE operation_key='history-related-worker'",
        ),
        (
            "related-worker-user-source-mismatch",
            "saved source context differs from adding actor",
            Some("typed_ticket_related_workers_no_update"),
            "UPDATE typed_ticket_related_workers SET source_context_json=json_set(source_context_json,'$.account_id','other')
               WHERE operation_key='history-related-worker'",
        ),
        (
            "related-worker-worker-actor-mismatch",
            "saved source context differs from adding actor",
            Some("typed_ticket_related_workers_no_update"),
            "UPDATE typed_ticket_related_workers SET actor='worker:historical-runtime/different'
               WHERE operation_key='history-related-worker-actor'",
        ),
        (
            "related-worker-unreplayable-user-context",
            "saved source context differs from adding actor",
            Some("typed_ticket_related_workers_no_update"),
            "UPDATE typed_ticket_related_workers SET source_context_json=json_set(source_context_json,'$.worker_id','other')
               WHERE operation_key='history-related-worker'",
        ),
        (
            "related-worker-unreplayable-worker-context",
            "saved source context differs from adding actor",
            Some("typed_ticket_related_workers_no_update"),
            "UPDATE typed_ticket_related_workers SET source_context_json=json_object(
               'kind','worker','runtime_id',json_extract(source_context_json,'$.runtime_id'),
               'user_id','other','worker_id',json_extract(source_context_json,'$.worker_id'))
               WHERE operation_key='history-related-worker-actor'",
        ),
        (
            "unreadable-legacy-workflow-jsonb",
            "SQLite legacy Workflow snapshot is not representable as PostgreSQL jsonb",
            Some("typed_ticket_legacy_workflow_no_update"),
            r#"UPDATE typed_ticket_legacy_workflow_snapshot
               SET snapshot_json=json_set(snapshot_json,'$.resolution',json('"old\u0000note"'))"#,
        ),
        (
            "incomplete-legacy-workflow-handoff",
            "invalid SQLite legacy Workflow snapshot",
            Some("typed_ticket_legacy_workflow_no_update"),
            "UPDATE typed_ticket_legacy_workflow_snapshot SET snapshot_json=json_remove(snapshot_json,'$.workflow_state_explicit')",
        ),
        (
            "unedited-conversation-body-mismatch",
            "unedited comment body differs from original input",
            None,
            "UPDATE typed_ticket_events SET body='different' WHERE edited_at IS NULL
               AND (workspace_id,ticket_id,event_index) IN
               (SELECT workspace_id,ticket_id,event_index FROM typed_ticket_event_attributes
                WHERE key='operation_key' AND value='sqlite-personal-first')",
        ),
        (
            "related-worker-control-in-adding-actor",
            "invalid replay identity",
            Some("typed_ticket_related_workers_no_update"),
            "UPDATE typed_ticket_related_workers
               SET actor='worker:historical-runtime/old'||char(10)||'worker',
                   source_context_json=json_set(source_context_json,'$.worker_id','old'||char(10)||'worker')
               WHERE operation_key='history-related-worker-actor'",
        ),
        (
            "related-worker-empty-target-worker",
            "invalid replay identity",
            Some("typed_ticket_related_workers_no_update"),
            "UPDATE typed_ticket_related_workers SET worker_id='', input_json=json_set(input_json,'$.worker_id','')
               WHERE operation_key='history-related-worker'",
        ),
        (
            "related-worker-blank-operation-key",
            "invalid replay identity",
            Some("typed_ticket_related_workers_no_update"),
            "UPDATE typed_ticket_related_workers SET operation_key=' ',
               input_json=json_set(input_json,'$.operation_key',' '),
               provenance_json=json_set(provenance_json,'$.operation_key',' ')
               WHERE operation_key='history-related-worker'",
        ),
        (
            "duplicate-conversation-receipt",
            "duplicate conversation replay key",
            None,
            "UPDATE typed_ticket_event_attributes SET value=CASE key WHEN 'operation_key' THEN 'sqlite-personal-first'
                 ELSE json_set(value,'$.operation_key','sqlite-personal-first') END
             WHERE event_index=0 AND (key='operation_key' AND value='history-reply'
                 OR key='conversation_comment_input' AND json_extract(value,'$.operation_key')='history-reply')",
        ),
        (
            "edit-retargeted-to-unedited-post",
            "Ticket edit history post mismatch",
            Some("typed_ticket_content_changes_no_update"),
            "UPDATE typed_ticket_content_changes SET source_event_ref=ticket_id || ':2'
               WHERE kind='comment_edit'",
        ),
        (
            "edit-by-other-actor",
            "Ticket edit history post mismatch",
            Some("typed_ticket_content_changes_no_update"),
            "UPDATE typed_ticket_content_changes SET actor='other' WHERE kind='comment_edit'",
        ),
        (
            "retained-outbox-post-edit-order",
            "Ticket post/edit outbox order mismatch",
            None,
            "WITH retained AS MATERIALIZED (SELECT * FROM typed_ticket_service_outbox WHERE sequence IN (2,6))
             UPDATE typed_ticket_service_outbox AS o SET (occurred_at,domain_event_ref,causation_id) = (
               SELECT occurred_at,domain_event_ref,causation_id FROM retained WHERE sequence=8-o.sequence
             ) WHERE o.sequence IN (2,6)",
        ),
    ] {
        let fault = product.fixture.root().join(format!("{case}.db"));
        fs::copy(path, &fault).unwrap();
        {
            let sqlite = rusqlite::Connection::open(&fault).unwrap();
            let definition = trigger.map(|name| {
                let definition: String = sqlite
                    .query_row(
                        "SELECT sql FROM sqlite_schema WHERE type='trigger' AND name=?1",
                        [name],
                        |r| r.get(0),
                    )
                    .unwrap();
                sqlite
                    .execute_batch(&format!("DROP TRIGGER {name}"))
                    .unwrap();
                definition
            });
            let expected_rows = match case {
                "notification-creation-order" | "duplicate-conversation-receipt" | "retained-outbox-post-edit-order" => 2,
                _ => 1,
            };
            assert_eq!(sqlite.execute(sql, []).unwrap(), expected_rows, "{case}");
            if let Some(definition) = definition {
                sqlite.execute_batch(&definition).unwrap();
            }
        }
        let original = Sha256::digest(fs::read(&fault).unwrap());
        let import = PostgresCatalog::import_synthetic_sqlite_workspace_with_subjects(
            &fault,
            endpoint(pg),
            &subject.data_root,
            &subject.native,
        )
        .await
        .unwrap_err();
        let verify = PostgresCatalog::verify_synthetic_sqlite_workspace_with_subjects(
            &fault,
            endpoint(pg),
            &subject.data_root,
            &subject.native,
        )
        .await
        .unwrap_err();
        let (
            yoi_workspace_server::Error::Config(import),
            yoi_workspace_server::Error::Config(verify),
        ) = (import, verify)
        else {
            panic!("{case}: expected snapshot validation to reject both calls");
        };
        assert_eq!(import, verify, "{case}");
        assert!(import.contains(expected), "{case}: {import}");
        assert!(
            db.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
                .await
                .unwrap()
                .get::<_, bool>(0),
            "{case}"
        );
        assert_eq!(
            Sha256::digest(fs::read(&fault).unwrap()),
            original,
            "{case}"
        );
        eprintln!("{case}: {import}; both paths rejected the snapshot without committing a schema");
    }
}

async fn combined(path: &Path, product: &Product, http: &Client, subject: Option<&PlacedSubject>) {
    let mixed = subject.is_some();
    let digest = Sha256::digest(fs::read(path).unwrap());
    let source = Source::read(path, mixed);
    let mut cluster = PgFixture::start().await;
    let pg = cluster.config();
    let (db, connection) = pg.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    if let Some(subject) = subject {
        let sqlite = checked_sqlite(path);
        for table in [
            "workspace_configuration_policies",
            "subject_permission_enrollments",
            "subject_permission_operations",
            "subject_permission_tombstones",
        ] {
            let nonempty: bool = sqlite
                .query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table})"), [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert!(nonempty, "{table} must be in the same raw backup");
        }
        drop(sqlite);
        assert_invalid_ticket_facts(path, product, &pg, &db, subject).await;
        // Corrupt a copy, not the original. The target relation CHECK is
        // reached after inserting Subject rows in the same transaction.
        let fault = product.fixture.root().join("bad-relationship.db");
        fs::copy(path, &fault).unwrap();
        assert_eq!(
            rusqlite::Connection::open(&fault)
                .unwrap()
                .execute("UPDATE typed_ticket_relations SET kind='unsupported'", [])
                .unwrap(),
            1
        );
        let rejected = PostgresCatalog::import_synthetic_sqlite_workspace_with_subjects(
            &fault,
            endpoint(&pg),
            &subject.data_root,
            &subject.native,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            rejected,
            yoi_workspace_server::Error::DbExecutorUnavailable
        ));
        assert!(
            db.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
                .await
                .unwrap()
                .get::<_, bool>(0)
        );
        eprintln!(
            "mixed fault control: PG relation CHECK rejected the row; no schema or partial writes survived"
        );
    }
    if let Some(subject) = subject {
        PostgresCatalog::import_synthetic_sqlite_workspace_with_subjects(
            path,
            endpoint(&pg),
            &subject.data_root,
            &subject.native,
        )
        .await
        .unwrap();
        PostgresCatalog::verify_synthetic_sqlite_workspace_with_subjects(
            path,
            endpoint(&pg),
            &subject.data_root,
            &subject.native,
        )
        .await
        .unwrap();
        // Comparison has validated and bound the native placement. Park only
        // the original shared catalog, not its Host or its native stores.
        let parked = subject.catalog.with_file_name("parked-server.db");
        assert!(!parked.exists());
        fs::rename(&subject.catalog, parked).unwrap();
        assert!(!subject.catalog.exists());
        eprintln!(
            "Subject/Ticket/notification backup reconciled in place; old shared SQLite parked"
        );
    } else {
        PostgresCatalog::import_synthetic_sqlite_workspace(path, endpoint(&pg))
            .await
            .unwrap();
        PostgresCatalog::verify_synthetic_sqlite_workspace(path, endpoint(&pg))
            .await
            .unwrap();
    }
    assert_eq!(catalog_version(&db).await, CURRENT_CATALOG_VERSION);
    for (table, count) in TABLES {
        assert_eq!(
            db.query_one(&format!("SELECT count(*) FROM yoi_catalog.{table}"), &[])
                .await
                .unwrap()
                .get::<_, i64>(0),
            count,
            "{table}"
        );
    }
    let outbox = db
        .query_one(
            "SELECT last_value,is_called FROM yoi_catalog.typed_ticket_service_outbox_sequence_seq",
            &[],
        )
        .await
        .unwrap();
    let old_outbox_next: i64 = checked_sqlite(path)
        .query_row(
            "SELECT seq+1 FROM sqlite_sequence WHERE name='typed_ticket_service_outbox'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        (outbox.get::<_, i64>(0), outbox.get::<_, bool>(1)),
        (old_outbox_next, false)
    );
    // v14 records dispatch phases only for native removal admission. This
    // archive must not synthesize a native removal, before or after startup.
    let assert_no_native_removal =
        || async {
            let row = db.query_one(
            "SELECT count(*), count(dispatch_phase) FROM yoi_catalog.worker_removal_operations",
            &[],
        ).await.unwrap();
            assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (0, 0));
        };
    assert_no_native_removal().await;
    let original = source.observe(&db).await;
    let preserved = source.observe_preserved_history(&db).await;
    eprintln!(
        "Fresh current catalog: six tables, exact receipts and allocator reconciled on separate connections"
    );

    let cfg = product.config("ticket-metadata-import.toml", &pg, CATALOG_ID);
    if let Some(subject) = subject {
        Product::set_drive_root(&cfg, &subject.data_root);
        let restored: bool = db.query_one(
            "SELECT tgenabled='O' FROM pg_trigger
              WHERE tgrelid='yoi_catalog.user_notifications'::regclass AND tgname='user_notification_created'",
            &[],
        ).await.unwrap().get(0);
        assert!(
            restored,
            "notification trigger must be re-enabled on commit"
        );
    }
    let token = fixture_bearer(&db, &source).await;
    let outsider = product.hosting_admin(&cfg, "outside-metadata");
    let outsider = outsider["access_token"].as_str().unwrap();
    let first = Listener::ready(product.serve(&cfg, false), http).await;
    let first_collection = ticket_collection(&first.url, &source.workspace);
    let detail = workspace_json(
        http.get(format!("{first_collection}/T-1"))
            .bearer_auth(&token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(detail["parent_link"]["parent"]["resource_key"], "T-2");
    first.fence(false).await;
    let restarted = Listener::ready(product.serve(&cfg, false), http).await;
    assert_no_native_removal().await;
    if let Some(subject) = subject {
        let policy = workspace_json(
            http.get(format!(
                "{}/api/w/{}/subjektiv/subjects/{}/permission-policy",
                restarted.url, source.workspace, subject.removed
            ))
            .bearer_auth(&token),
            StatusCode::OK,
        )
        .await;
        assert_eq!(policy["change_id"], subject.removal_change);
        assert_eq!(policy["policy"], Value::Null);
        assert!(!subject.catalog.exists());
        eprintln!("PG process restart reopens native Subject and preserves the removed policy");
    }
    let collection = ticket_collection(&restarted.url, &source.workspace);
    let get = |key| http.get(format!("{collection}/{key}")).bearer_auth(&token);
    let child = workspace_json(get("T-1"), StatusCode::OK).await;
    if mixed {
        let page = workspace_json(http.get(&collection).bearer_auth(&token), StatusCode::OK).await;
        let summary = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["resource_key"] == "T-1")
            .unwrap();
        assert_eq!(summary["legacy_handoff"], legacy_workflow_handoff());
        assert_eq!(child["legacy_handoff"], legacy_workflow_handoff());
        assert!(
            child["related_workers"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["actor"] == "worker:historical-runtime/former-worker")
        );
    }
    let detached = workspace_json(get("T-3"), StatusCode::OK).await;
    assert_eq!(
        child["parent_link"]["observation"],
        detail["parent_link"]["observation"]
    );
    assert_eq!(child["tags"][0]["name"], "予行済");
    assert_eq!(child["relations"]["outgoing"][0]["kind"], "depends_on");
    assert_eq!(
        detached["parent_link"]["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":"unlink-child"})
    );
    let children = workspace_json(get("T-2/children"), StatusCode::OK).await;
    assert_eq!(children["items"][0]["resource_key"], "T-1");
    assert_denied_reads(http, &collection, "T-1", outsider).await;
    assert_eq!(source.observe(&db).await, original);

    let tag = |body: &Value| {
        http.put(format!("{collection}/T-1/tags"))
            .bearer_auth(&token)
            .json(body)
    };
    let parent = |body: &Value| {
        http.put(format!("{collection}/T-3/parent"))
            .bearer_auth(&token)
            .json(body)
    };
    let replay_tag = workspace_json(tag(&source.tag), StatusCode::OK).await;
    let replay_parent = workspace_json(parent(&source.parent), StatusCode::OK).await;
    assert_eq!(replay_tag, source.tag_result);
    assert_eq!(replay_parent, source.parent_result);
    let mut changed = source.tag.clone();
    changed["tag_ids"] = json!([]);
    denied(tag(&changed), StatusCode::CONFLICT).await;
    let mut changed = source.parent.clone();
    changed["parent"] = Value::Null;
    denied(parent(&changed), StatusCode::CONFLICT).await;
    let mut stale = source.parent.clone();
    stale["operation_key"] = json!("stale-parent-import");
    denied(parent(&stale), StatusCode::CONFLICT).await;
    denied(
        tag(&json!({"operation_key":"stale-tag-import","expected_tag_ids":[],"tag_ids":[]})),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(source.observe(&db).await, original);
    eprintln!(
        "restart: one intentional exact replay per saved receipt, changed inputs/stale CAS rejected, no Ticket fact changed"
    );

    let old_tag = &child["tags"][0];
    let tag_catalog = format!("{}/api/w/{}/ticket-tags", restarted.url, source.workspace);
    let mutate = |body: Value| http.post(&tag_catalog).bearer_auth(&token).json(&body);
    let renamed = workspace_json(mutate(json!({"operation_key":"pg-rename","action":{"kind":"rename","tag_id":old_tag["id"],"name":"After import","expected_last_operation_key":old_tag["last_operation_key"]}})),StatusCode::OK).await;
    assert_eq!(renamed["id"], old_tag["id"]);
    workspace_json(
        tag(&json!({"operation_key":"pg-detach","expected_tag_ids":[old_tag["id"]],"tag_ids":[]})),
        StatusCode::OK,
    )
    .await;
    workspace_json(mutate(json!({"operation_key":"pg-delete","action":{"kind":"delete","tag_id":old_tag["id"],"expected_last_operation_key":"pg-rename"}})),StatusCode::OK).await;
    let replacement = workspace_json(
        mutate(
            json!({"operation_key":"pg-recreate","action":{"kind":"create","name":"After import"}}),
        ),
        StatusCode::OK,
    )
    .await;
    assert_ne!(replacement["id"], old_tag["id"]);
    workspace_json(tag(&json!({"operation_key":"pg-attach","expected_tag_ids":[],"tag_ids":[replacement["id"]]})),StatusCode::OK).await;
    let linked = workspace_json(parent(&json!({"operation_key":"pg-link","expected":detached["parent_link"]["observation"],"parent":"T-2"})),StatusCode::OK).await;
    let cleared = workspace_json(
        parent(
            &json!({"operation_key":"pg-unlink","expected":linked["observation"],"parent":null}),
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        cleared["observation"],
        json!({"parent_ticket_id":null,"last_operation_key":"pg-unlink"})
    );
    let relations = format!("{collection}/T-1/relations");
    workspace_json(
        http.delete(&relations)
            .bearer_auth(&token)
            .json(&json!({"kind":"depends_on","target":"T-2"})),
        StatusCode::OK,
    )
    .await;
    workspace_json(
        http.post(&relations)
            .bearer_auth(&token)
            .json(&json!({"kind":"related","target":"T-3","note":"After import"})),
        StatusCode::OK,
    )
    .await;
    let renewed = workspace_json(get("T-1"), StatusCode::OK).await;
    assert_eq!(renewed["tags"], json!([replacement]));
    assert_eq!(
        renewed["relations"]["outgoing"].as_array().unwrap().len(),
        1
    );
    assert_eq!(renewed["relations"]["outgoing"][0]["kind"], "related");
    let next = create_ticket(
        http,
        &collection,
        &token,
        "After six-table import",
        "Fresh allocation",
        "open",
    )
    .await;
    assert_eq!(next["resource_key"], format!("T-{}", source.next_ticket));
    let after = source.observe(&db).await;
    for (key, added) in [("tag_ops", 5), ("parent_ops", 2)] {
        let before = original[key].as_array().unwrap();
        let rows = after[key].as_array().unwrap();
        assert_eq!(rows.len(), before.len() + added);
        assert!(before.iter().all(|r| rows.contains(r)), "immutable {key}");
    }
    for key in ["events", "event_attrs", "outbox"] {
        let before = original[key].as_array().unwrap();
        let rows = after[key].as_array().unwrap();
        assert!(
            before.iter().all(|r| rows.contains(r)),
            "preserve old {key}"
        );
    }
    let outbox = after["outbox"].as_array().unwrap();
    let old_outbox = original["outbox"].as_array().unwrap();
    assert_eq!(&outbox[..old_outbox.len()], old_outbox);
    assert_eq!(outbox[old_outbox.len()]["sequence"], old_outbox_next);
    assert_eq!(source.observe_preserved_history(&db).await, preserved);
    eprintln!(
        "fresh PG tag/link/relation changes and next Ticket succeeded; historic receipts and mixed data remained intact"
    );
    restarted.fence(false).await;
    assert_eq!(Sha256::digest(fs::read(path).unwrap()), digest);
    drop(db);
    driver.await.unwrap().unwrap();
    cluster.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a sealed #33 synthetic archive; never select an existing database"]
async fn v13_retained_six_table_archive() {
    let path = PathBuf::from(
        std::env::var_os("YOI_E2E_TICKET_RAW_ARCHIVE").expect("supply the preserved #33 backup"),
    );
    assert_eq!(
        Sha256::digest(fs::read(&path).unwrap())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
        "113324cff9ed5abb9bab5ae081171731241b781e05876ef8b797db94891af8bf"
    );
    tokio::time::timeout(Duration::from_secs(105), async {
        let product = Product::new();
        combined(&path, &product, &client(), None).await;
        product.finish();
    })
    .await
    .expect("retained archive rehearsal deadline exceeded");
}

fn legacy_workflow_handoff() -> Value {
    json!({"workflow_state":"queued", "workflow_state_explicit":true, "status":"open",
        "queued_by":null, "queued_at":null, "resolution":r"old\u0000note"})
}

fn add_legacy_receipt_controls(raw: &Path) -> PathBuf {
    // Keep the product backup unchanged. Enrich a separate synthetic archive
    // with retained history that the current SQLite HTTP writer cannot create.
    let path = raw.with_file_name("mixed-with-legacy-receipts.db");
    fs::copy(raw, &path).unwrap();
    let mut db = rusqlite::Connection::open(&path).unwrap();
    let tx = db.transaction().unwrap();
    assert_eq!(tx.execute(
        "INSERT INTO typed_ticket_legacy_workflow_snapshot(workspace_id,ticket_id,snapshot_json)
         SELECT workspace_id,resource_id,?1 FROM workspace_resource_keys
         WHERE resource_kind='ticket' AND resource_key='T-1'",
        [legacy_workflow_handoff().to_string()],
    ).unwrap(), 1);
    assert_eq!(tx.execute(
        "INSERT INTO typed_ticket_related_workers(workspace_id,record_id,ticket_id,runtime_id,worker_id,
             actor,at,provenance_json,operation_key,input_json,source_context_json)
         SELECT workspace_id,'related:synthetic-worker-actor',ticket_id,runtime_id,worker_id,
             'worker:historical-runtime/former-worker',at,
             json_set(provenance_json,'$.operation_key',?1),?1,json_set(input_json,'$.operation_key',?1),?2
         FROM typed_ticket_related_workers WHERE operation_key='history-related-worker'",
        rusqlite::params!["history-related-worker-actor",
            json!({"kind":"worker", "runtime_id":"historical-runtime", "worker_id":"former-worker"}).to_string()],
    ).unwrap(), 1);
    tx.commit().unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires fresh initialization and a legacy SQLite Server binary"]
async fn synthetic_ticket_notifications_and_subjects_resume_together() {
    tokio::time::timeout(Duration::from_secs(140), async {
        let product = Product::new();
        let mut old = Product::new();
        old.binary = fs::canonicalize(
            std::env::var_os("YOI_E2E_TICKET_LEGACY_SERVER_BIN")
                .expect("supply the old product binary"),
        )
        .unwrap();
        let legacy = Legacy::new();
        let http = client();
        let (path, subject) =
            super::super::ticket_history_import::legacy_combined_archive(&old, &legacy, &http)
                .await;
        let with_legacy_receipts = add_legacy_receipt_controls(&path);
        combined(&with_legacy_receipts, &product, &http, Some(&subject)).await;
        drop(subject);
        product.finish();
        old.finish();
        legacy.fixture.cleanup().unwrap();
    })
    .await
    .expect("synthetic mixed archive rehearsal deadline exceeded");
}
