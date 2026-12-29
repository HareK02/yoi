//! Retained Ticket, MR and Backend Job facts for the combined synthetic archive.

use std::collections::BTreeMap;

use rusqlite::{Connection, params};
use serde_json::json;
use ticket::{
    TicketIdOrSlug, TicketLinkSummary, TicketParentLink, TicketParentObservation,
    TicketParentSetRequest, TicketRelatedWorkerAddRequest, TicketRelatedWorkerProvenance,
    TicketState, TicketTagSetRequest, WorkspaceTag, WorkspaceTagAction, WorkspaceTagMutation,
};

use super::super::{legacy_recording_tests, seed_personal_notice};

const AT: &str = "2026-01-01T00:00:00+00:00";

/// Extend `archive_at` and `seed_worker_with_recipient` without reallocating their
/// Ticket/Worker keys, replacing their receipts, or dispatching anything.
pub(super) fn seed(db: &Connection) {
    seed_personal_notice(db);
    db.execute_batch(&format!(
        "INSERT INTO repositories (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
         VALUES ('workspace','history-repo','history-repo','git','https://example.invalid/mr','{AT}','{AT}','https','https://example.invalid/mr','fp');",
    )).unwrap();
    seed_ticket(db);
    seed_ticket_operations(db);
    seed_mr(db);
    seed_jobs(db);
}

fn seed_ticket(db: &Connection) {
    // T-3 is below the already-retained next Ticket key (5). Preserve the
    // base initial event and outbox entry; only enrich their existing history.
    db.execute_batch(
        r#"
        INSERT INTO typed_tickets
            (workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
        VALUES ('workspace','history-child','history-child','Rehearsal child','open','task','P2','open',1);
        INSERT INTO workspace_resource_keys VALUES ('workspace','ticket','history-child',3,'T-3','t0');
        INSERT INTO typed_ticket_events (workspace_id,ticket_id,event_index,event_ref,kind,at,body)
        VALUES ('workspace','history-child',-1,'history-child:-1','comment','t0','Child requirements');
        INSERT INTO typed_ticket_labels VALUES ('workspace','ticket',0,'legacy label');
        INSERT INTO typed_ticket_risk_flags VALUES ('workspace','ticket',0,'external_dependency');
        INSERT INTO typed_ticket_targets VALUES ('workspace','ticket',0,'history-repo',NULL,'read_only');
        INSERT INTO typed_ticket_relations VALUES
            ('workspace','ticket','related','history-child','Retained cross-reference','old-actor','t1');
        INSERT INTO typed_ticket_event_references VALUES ('workspace','ticket',-1,0,'ticket','historical-target');
        UPDATE typed_ticket_events SET edited_at='t1'
            WHERE workspace_id='workspace' AND ticket_id='ticket' AND event_index=-1;
        INSERT INTO typed_ticket_content_changes VALUES
            ('00000000000000000000000000000002','workspace','ticket','content_edit',NULL,'t1',0,1,0,'ticket:-1'),
            ('00000000000000000000000000000003','workspace','ticket','content_edit',NULL,'t2',1,0,0,NULL);
        INSERT INTO typed_ticket_service_outbox VALUES
            (5,'00000000000000000000000000000004','workspace','ticket','changed','t1',
             '00000000000000000000000000000002',printf('%064d',1),
             '00000000000000000000000000000004','00000000000000000000000000000002'),
            (6,'00000000000000000000000000000005','workspace','ticket','changed','t2',
             '00000000000000000000000000000003',printf('%064d',2),
             '00000000000000000000000000000005','00000000000000000000000000000003');
        INSERT INTO typed_ticket_artifacts VALUES ('workspace','ticket','evidence.bin',X'00FF017F');
        INSERT INTO typed_ticket_resources VALUES
            ('workspace','history-child','Design/概要','行1'||char(0)||char(10)||'行2','text/plain','t0','t2');
        INSERT INTO ticket_objective_origins VALUES
            ('workspace','history-objective','history-child','O-17','done','t0','t1');
        INSERT INTO ticket_objective_link_origins VALUES
            ('workspace','history-objective','retired-child','part','t1','related_existing_parent','retired-parent','old-parent-key');
        INSERT INTO artifacts
            (workspace_id,artifact_id,kind,uri,size_bytes,created_at,created_by_kind,
             created_by_key,created_by_display,ticket_id,objective_id,objective_ticket_id,event_id)
        VALUES ('workspace','history-artifact','legacy-note','file:///not-read',4294967298,'t2',
                'account','historic-author','Author','history-child','history-objective','history-child','history-child:-1');
        INSERT INTO typed_ticket_legacy_workflow_snapshot VALUES
            ('workspace','ticket','{"workflow_state":"queued","workflow_state_explicit":true,"status":"open","queued_by":null,"queued_at":null,"resolution":null}');
        INSERT INTO typed_ticket_related_workers VALUES
            ('workspace','history','ticket','removed-runtime','removed-worker','old-actor','t0','{"kind":"historical"}',NULL,NULL,NULL);
        INSERT INTO notification_sources
            (workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,actor,event_index,facts_json)
        VALUES ('workspace','ticket','history-subject-post','conversation_subject','','comment','author',-1,'{"principal_kind":"subject"}');
        INSERT INTO notification_decisions
        SELECT sequence,workspace_id,'history-subject-delivery','suppress','explicit','attention',4
        FROM notification_sources WHERE workspace_id='workspace' AND input_event_id='history-subject-post';
        "#,
    )
    .unwrap();
    db.execute(
        "INSERT INTO typed_ticket_raw_frontmatter VALUES ('workspace','ticket',?1,?2)",
        ["quotes\"\\\0key", " \r\n\t対照📝e\u{301}\0 "],
    )
    .unwrap();
}

fn seed_ticket_operations(db: &Connection) {
    // The old writers compare the serialized request tuple, not just JSON
    // equivalence. Use the domain request types and the retained admin identity.
    let (account, user): (String, String) = db
        .query_row(
            "SELECT account_id,user_id FROM users WHERE handle='rehearsal-admin'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let identity = BTreeMap::from([
        ("source_account_id", account.as_str()),
        ("source_user_id", user.as_str()),
    ]);
    let context = serde_json::to_string(&identity).unwrap();
    let tag = WorkspaceTag {
        workspace_id: "workspace".into(),
        id: "history-tag".into(),
        name: "Réhearsal".into(),
        last_operation_key: "history-tag-create".into(),
        deleted: false,
    };
    let create = WorkspaceTagMutation {
        operation_key: tag.last_operation_key.clone(),
        action: WorkspaceTagAction::Create {
            name: tag.name.clone(),
        },
    };
    let create_input =
        serde_json::to_string(&("mutate_workspace_tag", "", &create, &identity)).unwrap();
    let selector = TicketIdOrSlug::Id("history-child".into());
    let set = TicketTagSetRequest {
        expected_tag_ids: vec![],
        tag_ids: vec![tag.id.clone()],
        operation_key: "history-tag-set".into(),
    };
    let set_input =
        serde_json::to_string(&("set_ticket_tags", "", (&selector, &set), &identity)).unwrap();
    let tags_after = serde_json::to_string(&[&tag]).unwrap();
    db.execute_batch(
        "INSERT INTO workspace_tags VALUES ('workspace','history-tag','Réhearsal','réhearsal','history-tag-create',0);
         INSERT INTO typed_ticket_tags VALUES ('workspace','history-child','history-tag');
         INSERT INTO typed_ticket_parent_links VALUES ('workspace','history-child','ticket','history-parent');
         INSERT INTO typed_ticket_events (workspace_id,ticket_id,event_index,event_ref,kind,at,body) VALUES
            ('workspace','history-child',0,'history-child:0','tags_changed','t1','Ticket tags changed'),
            ('workspace','history-child',1,'history-child:1','parent_changed','t2','Ticket parent changed');",
    ).unwrap();
    db.execute(
        "INSERT INTO workspace_tag_operations VALUES
            ('workspace','history-tag-create','create','history-tag',?1,?2,'null',?3,'t0'),
            ('workspace','history-tag-set','set_ticket_tags','history-child',?4,?2,'[]',?5,'t1')",
        params![
            create_input,
            context,
            serde_json::to_string(&tag).unwrap(),
            set_input,
            tags_after
        ],
    )
    .unwrap();

    let parent = TicketParentSetRequest {
        expected: TicketParentObservation::default(),
        parent: Some("T-2".into()),
        operation_key: "history-parent".into(),
    };
    let result = TicketParentLink {
        ticket_id: "history-child".into(),
        observation: TicketParentObservation {
            parent_ticket_id: Some("ticket".into()),
            last_operation_key: Some(parent.operation_key.clone()),
        },
        parent: Some(TicketLinkSummary {
            id: "ticket".into(),
            resource_key: "T-2".into(),
            title: "Original".into(),
            state: TicketState::Open,
            closure_reason: None,
        }),
    };
    let parent_before = serde_json::to_string(&parent.expected).unwrap();
    db.execute(
        "INSERT INTO typed_ticket_parent_operations VALUES
            ('workspace','history-parent','history-child',?1,?2,?3,?4,'t2')",
        params![
            serde_json::to_string(&(&selector, &parent, &identity)).unwrap(),
            parent_before,
            serde_json::to_string(&result).unwrap(),
            context,
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO typed_ticket_event_attributes VALUES
            ('workspace','history-child',0,'operation_key','history-tag-set'),
            ('workspace','history-child',0,'tags_before','[]'),
            ('workspace','history-child',0,'tags_after',?1),
            ('workspace','history-child',0,'source_account_id',?2),
            ('workspace','history-child',0,'source_user_id',?3),
            ('workspace','history-child',1,'operation_key','history-parent'),
            ('workspace','history-child',1,'parent_before',?4),
            ('workspace','history-child',1,'parent_after',?5),
            ('workspace','history-child',1,'source_account_id',?2),
            ('workspace','history-child',1,'source_user_id',?3)",
        params![
            tags_after,
            account,
            user,
            parent_before,
            serde_json::to_string(&result.observation).unwrap()
        ],
    )
    .unwrap();

    let worker_id: String = db
        .query_row(
            "SELECT w.worker_id FROM worker_registry w JOIN workspace_resource_keys k
                ON k.workspace_id=w.workspace_id AND k.resource_kind='worker'
               AND k.resource_id=hex(w.runtime_id)||':'||hex(w.worker_id)
             WHERE w.workspace_id='workspace' AND w.runtime_id='external' AND k.resource_key='W-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let request = TicketRelatedWorkerAddRequest {
        runtime_id: "external".into(),
        worker_id,
        operation_key: "history-worker-add".into(),
    };
    let (source, actor) = crate::ticket_related_worker_source::RelatedWorkerAddSource::User {
        account_id: &account,
        user_id: &user,
    }
    .saved()
    .unwrap();
    let provenance = TicketRelatedWorkerProvenance::Added {
        operation_key: request.operation_key.clone(),
    };
    db.execute(
        "INSERT INTO typed_ticket_related_workers VALUES
            ('workspace','related:history-worker','ticket','external',?1,?2,'t2',?3,?4,?5,?6)",
        params![
            request.worker_id,
            actor,
            serde_json::to_string(&provenance).unwrap(),
            request.operation_key,
            serde_json::to_string(&request).unwrap(),
            serde_json::to_string(&source).unwrap(),
        ],
    )
    .unwrap();
}

fn seed_mr(db: &Connection) {
    db.execute_batch(&format!(
        "INSERT INTO merge_requests (workspace_id,merge_request_id,repository_id,selector_from,selector_to,created_at,updated_at)
         VALUES ('workspace','mr','history-repo','topic','develop','{AT}','{AT}');
         INSERT INTO merge_request_ticket_relations VALUES ('workspace','mr','ticket','implements','{AT}');
         INSERT INTO merge_request_reviewer_child_sessions VALUES ('workspace','child','runtime','owner','reviewer','{AT}','consumed');",
    )).unwrap();
    let owner = json!({"runtime_id":"runtime","worker_id":"owner"});
    let reviewer = json!({"runtime_id":"runtime","worker_id":"reviewer"});
    for (id, sequence, kind, operation, mut payload) in [
        (
            "assigned",
            1,
            "worker_assigned",
            Some("owner-op"),
            json!({
                "operation_id":"owner-op","previous_operation_id":null,"worker":owner,"assigned_by":owner
            }),
        ),
        (
            "request",
            2,
            "review_requested",
            None,
            json!({
                "requested_by":owner,"reviewer":reviewer,"subject_ref":"source"
            }),
        ),
        (
            "comment",
            3,
            "comment",
            Some("history-mr-comment"),
            json!({
                "operation_id":"history-mr-comment","owner_operation_id":"owner-op","author":owner,"body":"Retained review context"
            }),
        ),
        (
            "approve",
            4,
            "review",
            None,
            json!({
                "reviewer":reviewer,"request_event_id":"request","subject_ref":"source","decision":"approve","body":"OK","findings":[]
            }),
        ),
        (
            "published",
            6,
            "merge",
            Some("merge-op"),
            json!({
                "operation_id":"merge-op","owner_operation_id":"owner-op","approval_event_id":"approve",
                "approved_source_ref":"source","target_ref_before":"earlier","target_ref_after":"source",
                "strategy":"fast_forward","resolution":"none","merged_by":owner
            }),
        ),
    ] {
        payload["event_id"] = json!(id);
        payload["sequence"] = json!(sequence);
        payload["created_at"] = json!(AT);
        db.execute(
            "INSERT INTO merge_request_thread_events VALUES ('workspace','mr',?1,?2,?3,?4,?5,?6)",
            params![id, sequence, kind, payload.to_string(), operation, AT],
        )
        .unwrap();
    }
    db.execute_batch(&format!(
        r#"UPDATE merge_requests SET state='{{"kind":"integration","started_by":"approve"}}'
            WHERE workspace_id='workspace' AND merge_request_id='mr';
         UPDATE merge_requests SET state='{{"kind":"completed","completion":{{"kind":"published","started_by":"approve","merge_event_id":"published"}}}}'
            WHERE workspace_id='workspace' AND merge_request_id='mr';
         INSERT INTO merge_request_review_grants VALUES
            ('workspace','mr','request','source','runtime','reviewer','rehearsal-review-token','{AT}','{AT}',NULL,'consumed');
         INSERT INTO merge_request_source_observations VALUES (3,'workspace','mr','earlier',NULL,'{AT}'),(8,'workspace','mr','source','earlier','{AT}');
         UPDATE sqlite_sequence SET seq=max(seq,18) WHERE name='merge_request_source_observations';"#,
    )).unwrap();
    seed_publication_history(db, &owner);

    db.execute_batch(&format!(
        r#"INSERT INTO notification_decisions
            SELECT sequence,workspace_id,'history-mr-delivery-'||sequence,'suppress','fixture','attention',0
            FROM notification_sources WHERE workspace_id='workspace' AND role='mr_worker' AND ticket_id='ticket'
                AND NOT EXISTS (SELECT 1 FROM notification_decisions d WHERE d.source_sequence=notification_sources.sequence);
         INSERT INTO ticket_implementation_results VALUES
            ('workspace','ticket','saved-result-op','saved-result','retired-runtime','retired-worker',
             '{{ "operation_key":"saved-result-op", "kind":"result", "body":"Synthetic retained result",
                 "merge_request":{{"merge_request_id":"mr","subject_ref":"source"}} }}','{AT}');"#,
    )).unwrap();
}

fn seed_publication_history(db: &Connection, owner: &serde_json::Value) {
    // Only this synthetic history insert may bypass the SQLite insert denial.
    // Restore the original trigger definition before sealing the archive.
    let guard: String = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='merge_request_publication_history_no_insert'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    db.execute_batch("DROP TRIGGER merge_request_publication_history_no_insert;")
        .unwrap();
    for (rowid, operation, confirmed, outcome) in [
        (
            9,
            "first",
            1,
            json!({"kind":"not_published","reason":"not dispatched"}),
        ),
        (16, "unknown", 0, json!({"kind":"unconfirmed"})),
    ] {
        let receipt = json!({"binding":{
            "workspace_id":"workspace","merge_request_id":"mr","operation_id":operation,
            "repository_id":"history-repo","repository_source_fingerprint":"fp","alias":"fixture",
            "target":"refs/heads/develop","source":"source","approval_event_id":"approve",
            "owner_operation_id":"owner-op","worker":owner,"working_directory_id":"workdir",
            "connection_id":"connection","target_before":"earlier"
        },"ticket_content_digest":"fixture-digest","outcome":outcome,"created_at":AT});
        db.execute(
            "INSERT INTO merge_request_publications
                (rowid,workspace_id,operation_id,merge_request_id,repository_id,target,approval_event_id,confirmed,payload_json)
             VALUES (?1,'workspace',?2,'mr','history-repo','refs/heads/develop','approve',?3,?4)",
            params![rowid, operation, confirmed, serde_json::to_string_pretty(&receipt).unwrap()],
        ).unwrap();
    }
    db.execute_batch(&guard).unwrap();
}

fn seed_jobs(db: &Connection) {
    // Adapt legacy_jobs_reconcile_and_do_not_authorize_execution. Leave the
    // uncertain/reserved attempts as saved; no recurrence or recovery is run.
    db.execute_batch(
        r#"
        INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,request_json,
            intent_fingerprint,state,current_attempt,result_json,result_digest,created_at,updated_at,completed_at)
        VALUES ('workspace','kept','fixture','input','ref',
                '{"job_id":"kept","purpose":"fixture","input_ref":"ref","input":{},"instruction":"saved job","profile":"builtin:backend-job","notification_target":{"runtime_id":"old","worker_id":"old-worker"}}',
                'intent','completed',2,'{"value":1}','result','t0','t3','t3'),
               ('workspace','uncertain','fixture','input','ref',
                '{"job_id":"uncertain","purpose":"fixture","input_ref":"ref","input":{},"instruction":"Saved uncertain Job","profile":"builtin:backend-job"}',
                'intent','pending',1,NULL,NULL,'t0','t2',NULL),
               ('workspace','queued','fixture','input','ref',
                '{"job_id":"queued","purpose":"fixture","input_ref":"ref","input":{},"instruction":"Saved reserved Job","profile":"builtin:backend-job"}',
                'intent','pending',1,NULL,NULL,'t0','t2',NULL);
        INSERT INTO backend_job_attempts (workspace_id,job_id,attempt_id,attempt,input_digest,state,
            deadline_at,created_at,updated_at)
        VALUES ('workspace','kept','exact-first-id',1,'input','reserved','t5','t0','t0'),
               ('workspace','uncertain','exact-unknown-id',1,'input','dispatching','t5','t0','t2'),
               ('workspace','queued','exact-reserved-id',1,'input','reserved','t5','t0','t2');
        INSERT INTO backend_job_attempts (workspace_id,job_id,attempt_id,attempt,input_digest,state,
            deadline_at,created_at,updated_at,result_json,result_digest,completed_at,
            runtime_id,worker_id,runtime_run_id,dispatched_at,worker_cleanup_state,
            worker_cleanup_updated_at,worker_cleanup_completed_at,
            result_application_disposition,result_application_recorded_at)
        VALUES ('workspace','kept','exact-second-id',2,'input','completed','t5','t2','t4','{"value":1}',
                'result','t3','retired-runtime','retired-job-worker','retained-run','t2',
                'completed','t4','t4','applied','t4');
        UPDATE backend_job_attempts SET state='failed',failure_category='allocation_rejected',
            completed_at='t1',allocation_precluded_at='t1',updated_at='t1'
            WHERE workspace_id='workspace' AND job_id='kept' AND attempt_id='exact-first-id';
        INSERT INTO backend_job_result_handling VALUES
            ('workspace','kept','exact-second-id','completed',NULL,'t3'),
            ('workspace','kept','exact-first-id','completed',NULL,'t1');
        INSERT INTO backend_job_reconciliation VALUES
            ('workspace','uncertain','exact-unknown-id','uncertain_runtime','original receipt unknown','operator_inspection','t2');
        INSERT INTO backend_job_recovery_probes VALUES ('workspace','uncertain','exact-unknown-id',4);
        "#,
    )
    .unwrap();
    seed_job_operations(db);
    seed_job_notifications(db);

    legacy_recording_tests::seed_empty_recording_host(db, "host");
    legacy_recording_tests::seed_recording_history(db);
    db.execute_batch(
        "INSERT INTO backend_job_recording_children VALUES ('workspace','retained-recording','kept');
         UPDATE backend_job_recording_inputs SET current_child_job_id='kept'
            WHERE workspace_id='workspace' AND job_id='retained-recording';",
    )
    .unwrap();
}

fn seed_job_operations(db: &Connection) {
    // A historical normal-Stopped fence and Host drain for the completed retry.
    // Its Worker is intentionally not a live registry row or the notice target.
    let worker = json!({"runtime_id":"retired-runtime","worker_id":"retired-job-worker"});
    let owner = json!({"workspace_id":"workspace","job_id":"kept","attempt_id":"exact-second-id",
        "input_digest":"input","worker":worker,"runtime_run_id":"retained-run"});
    let history = json!([
        {"attempt_id":"exact-first-id","attempt":1,"input_digest":"input","worker":null,"runtime_run_id":null},
        {"attempt_id":"exact-second-id","attempt":2,"input_digest":"input","worker":worker,"runtime_run_id":"retained-run"}
    ]);
    let controller =
        json!({"normal_stopped":true,"worker":worker,"observation_token":"retained-token"});
    db.execute(
        "INSERT INTO backend_job_execution_fences VALUES
            ('workspace','kept','exact-second-id',?1,?2,?3,?1,'t4')",
        params![
            owner.to_string(),
            history.to_string(),
            controller.to_string()
        ],
    )
    .unwrap();
}

fn seed_job_notifications(db: &Connection) {
    // Let SQLite allocate source sequences in the combined ledger; identify
    // the sources by their fixed delivery IDs rather than isolated-test rowids.
    db.execute_batch(
        r#"
        INSERT INTO notification_sources
            (workspace_id,input_event_id,role,mr_owner_operation_id,kind,facts_json)
        VALUES ('workspace','fixed-delivery','backend_job','','backend_job_result',
            '{"runtime_id":"old","worker_id":"old-worker","backend_job":{"job_id":"kept","attempt_id":"exact-second-id","delivery_id":"fixed-delivery"},"result_digest":"result"}'),
               ('workspace','saved-failure','backend_job','','backend_job_result',
            '{"runtime_id":"old","worker_id":"old-worker","backend_job":{"job_id":"kept","attempt_id":"exact-first-id","delivery_id":"saved-failure"},"result_digest":null}');
        INSERT INTO notification_decisions
            SELECT sequence,workspace_id,input_event_id,'deliver','result','result',5
            FROM notification_sources WHERE workspace_id='workspace' AND role='backend_job' AND input_event_id='fixed-delivery';
        INSERT INTO notification_requests VALUES ('workspace','fixed-delivery','saved body','{"runtime_id":"old","worker_id":"old-worker"}');
        INSERT INTO notification_job_targets VALUES
            ('workspace','fixed-delivery','{ "worker":{"runtime_id":"old","worker_id":"old-worker"}, "authentication_binding_id":"old-binding" }');
        INSERT INTO notification_acknowledgements
            SELECT * FROM notification_job_targets WHERE workspace_id='workspace' AND delivery_id='fixed-delivery';
        INSERT INTO notification_failures (workspace_id,delivery_id,code,recorded_at)
            VALUES ('workspace','fixed-delivery','transport_failure','t1');
        INSERT INTO notification_source_offers
            SELECT sequence,8 FROM notification_sources
            WHERE workspace_id='workspace' AND role='backend_job' AND input_event_id='fixed-delivery';
        INSERT INTO notification_source_preparation_failures (source_sequence,code,recorded_at)
            SELECT sequence,'source_lookup_failed','t1' FROM notification_sources
            WHERE workspace_id='workspace' AND role='backend_job' AND input_event_id='saved-failure';
        UPDATE sqlite_sequence SET seq=max(seq,19) WHERE name='notification_sources';
        UPDATE sqlite_sequence SET seq=max(seq,25) WHERE name='notification_failures';
        UPDATE sqlite_sequence SET seq=max(seq,32) WHERE name='notification_source_preparation_failures';
        "#,
    )
    .unwrap();
}
