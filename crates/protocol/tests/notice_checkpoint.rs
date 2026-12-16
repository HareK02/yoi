//! Exercises the Server fixture's lazy failure gate, emission, and snapshot projection.
//! Snapshot reads and the output sink are fixture adapters, not a Worker factory or stderr.
//! The assertion predicate is shared; storage and notification delivery are not exercised.
#[path = "../../../tests/support/notice_checkpoint.rs"]
mod notice_checkpoint;

use notice_checkpoint::{
    PREFIX, ReadSnapshot, Role, emit_on_delivery_failure, project_checkpoint, project_worker,
};
use protocol::{
    SessionEntryProvenance, SessionSnapshot, SessionSnapshotEntry, SessionSnapshotEntryData,
};
use serde_json::{Value, json};

const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const CODER: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
const SESSION: &str = "cccccccc-cccc-cccc-cccc-cccccccccccc";
const NOTICE: &str =
    "mr-event:dddddddd-dddd-dddd-dddd-dddddddddddd:eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee";
const OTHER_NOTICE: &str =
    "mr-event:dddddddd-dddd-dddd-dddd-dddddddddddd:ffffffff-ffff-ffff-ffff-ffffffffffff";
const SECRET: &str = "SYNTHETIC_BODY_PROMPT_POLICY_ERROR_SENTINEL";

fn entry(kind: &str, content: &str, data: Option<Value>) -> SessionSnapshotEntry {
    SessionSnapshotEntry {
        entry_id: SESSION.into(),
        timestamp: 1,
        provenance: SessionEntryProvenance::BackendInstruction,
        derived_from: Vec::new(),
        use_policy: None,
        data: SessionSnapshotEntryData::SystemItem {
            item_kind: kind.into(),
            content: content.into(),
            data,
        },
    }
}

fn snapshot(entries: Vec<SessionSnapshotEntry>) -> SessionSnapshot {
    SessionSnapshot {
        pending_submissions: Default::default(),
        entries,
    }
}

fn available(snapshot: &SessionSnapshot) -> ReadSnapshot<'_> {
    ReadSnapshot::Available {
        session_id: SESSION,
        segment_id: SESSION,
        snapshot,
    }
}

fn output(snapshot: &SessionSnapshot) -> Value {
    let checkpoint = project_checkpoint(
        NOTICE,
        [
            project_worker(NOTICE, Role::Subject, SUBJECT, available(snapshot)),
            project_worker(NOTICE, Role::MrWorker, CODER, ReadSnapshot::Failed),
        ],
    );
    let value = serde_json::to_value(checkpoint).unwrap();
    assert!(!value.to_string().contains(SECRET));
    // The bounded real Rust output is consumed by the offline decoder/redactor check.
    println!("\n{PREFIX}{value}");
    value
}

#[test]
fn delivery_success_does_not_read_snapshots_or_emit_diagnostics() {
    let delivered: Result<(), &str> = Ok(());
    emit_on_delivery_failure(
        &delivered,
        NOTICE,
        [SUBJECT, CODER],
        |_, _| panic!("successful delivery must not read diagnostic snapshots"),
        |_| panic!("successful delivery must not emit a failure checkpoint"),
    );
    assert!(delivered.is_ok());
}

#[test]
fn delivery_failure_emits_one_redacted_checkpoint_even_if_notice_arrives_late() {
    for late_notice in [false, true] {
        let snap = snapshot(if late_notice {
            vec![entry(
                "notification",
                &format!("{NOTICE} {SECRET}"),
                Some(
                    json!({"presentation":{"message":format!("{NOTICE} {SECRET}")},"prompt":SECRET}),
                ),
            )]
        } else {
            Vec::new()
        });
        let delivered: Result<(), &str> = Err(SECRET);
        let mut reads = Vec::new();
        let mut lines = Vec::new();
        emit_on_delivery_failure(
            &delivered,
            NOTICE,
            [SUBJECT, CODER],
            |role, worker| {
                reads.push((role, worker.to_owned()));
                let retained = match role {
                    Role::Subject => available(&snap),
                    Role::MrWorker => ReadSnapshot::Failed,
                };
                project_worker(NOTICE, role, worker, retained)
            },
            |line| lines.push(line),
        );
        assert!(
            delivered.is_err(),
            "diagnostics must not replace the verdict"
        );
        assert_eq!(
            reads,
            [
                (Role::Subject, SUBJECT.into()),
                (Role::MrWorker, CODER.into())
            ]
        );
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains(SECRET));
        let value: Value = serde_json::from_str(lines[0].strip_prefix(PREFIX).unwrap()).unwrap();
        assert_eq!(value["notice_id"], NOTICE);
        assert_eq!(value["event_kind"], "mr_comment");
        assert_eq!(value["observation_phase"], "after_original_timeout");
        assert_eq!(value["volatile_staging_observed"], false);
        assert_eq!(value["workers"].as_array().unwrap().len(), 2);
        assert_eq!(value["workers"][0]["role"], "subject");
        assert_eq!(value["workers"][0]["worker_id"], SUBJECT);
        assert_eq!(value["workers"][0]["read_failed"], false);
        assert_eq!(
            value["workers"][0]["matching_count"],
            u64::from(late_notice)
        );
        assert_eq!(
            value["workers"][1],
            json!({"role":"mr_worker","worker_id":CODER,"read_failed":true})
        );
    }
}

#[test]
fn raw_rendered_and_missing_values_preserve_three_valued_observation() {
    for (raw, rendered, expected_raw, expected_rendered) in [
        (Some(json!(NOTICE)), NOTICE, Some(true), true),
        (Some(json!(NOTICE)), SECRET, Some(true), false),
        (Some(json!(OTHER_NOTICE)), NOTICE, Some(false), true),
        (None, NOTICE, None, true),
        (Some(Value::Null), NOTICE, None, true),
        (Some(json!(17)), NOTICE, None, true),
    ] {
        let data = raw.map(|value| json!({"presentation":{"message":value}}));
        let value = output(&snapshot(vec![entry("notification", rendered, data)]));
        let worker = &value["workers"][0];
        assert_eq!(worker["matching_count"], 1);
        assert_eq!(
            worker["matching_entries"][0]["raw_contains_notice"],
            json!(expected_raw)
        );
        assert_eq!(
            worker["matching_entries"][0]["rendered_contains_notice"],
            expected_rendered
        );
        assert_eq!(value["observation_phase"], "after_original_timeout");
        assert_eq!(value["volatile_staging_observed"], false);
        assert!(value.get("productVerdict").is_none());
    }
}

#[test]
fn unrelated_system_items_and_other_entry_variants_do_not_match() {
    let mut message = entry("notification", NOTICE, None);
    message.data = SessionSnapshotEntryData::ToolResult {
        call_id: SECRET.into(),
        summary: NOTICE.into(),
        content: Some(SECRET.into()),
        is_error: true,
        attachments: Vec::new(),
    };
    let value = output(&snapshot(vec![
        entry(
            "policy",
            NOTICE,
            Some(json!({"presentation":{"message":NOTICE}})),
        ),
        entry(
            "notification",
            OTHER_NOTICE,
            Some(json!({"presentation":{"message":OTHER_NOTICE}})),
        ),
        message,
    ]));
    assert_eq!(value["workers"][0]["matching_count"], 0);
    assert_eq!(value["workers"][0]["matching_entries"], json!([]));
}

#[test]
fn bounded_entries_keep_total_count_without_retaining_unknown_material() {
    let entries = (0..19).map(|i| {
        let mut e = entry(
            "notification",
            &format!("{NOTICE} {SECRET}"),
            Some(json!({"presentation":{"message":format!("{NOTICE} {SECRET}"),"prompt":SECRET},"policy":SECRET,"body":SECRET,"unknown":SECRET})),
        );
        e.entry_id = uuid::Uuid::from_u128(i + 1).to_string();
        e
    }).collect();
    let value = output(&snapshot(entries));
    let worker = &value["workers"][0];
    assert_eq!(worker["matching_count"], 19);
    assert_eq!(worker["matching_entries"].as_array().unwrap().len(), 16);
    assert_eq!(worker["matching_entries"][0].as_object().unwrap().len(), 3);
    assert_eq!(value.as_object().unwrap().len(), 5);
}

#[test]
fn failed_read_has_no_snapshot_fields_and_invalid_identities_emit_fixed_invalid() {
    let failed = output(&snapshot(Vec::new()));
    assert_eq!(
        failed["workers"][1],
        json!({"role":"mr_worker","worker_id":CODER,"read_failed":true})
    );
    let snap = snapshot(vec![entry("notification", NOTICE, None)]);
    for (notice, worker, session, segment) in [
        (SECRET, SUBJECT, SESSION, SESSION),
        (NOTICE, SECRET, SESSION, SESSION),
        (NOTICE, SUBJECT, SECRET, SESSION),
        (NOTICE, SUBJECT, SESSION, SECRET),
        (
            NOTICE,
            "AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA",
            SESSION,
            SESSION,
        ),
    ] {
        let result = project_checkpoint(
            notice,
            [
                project_worker(
                    notice,
                    Role::Subject,
                    worker,
                    ReadSnapshot::Available {
                        session_id: session,
                        segment_id: segment,
                        snapshot: &snap,
                    },
                ),
                project_worker(notice, Role::MrWorker, CODER, ReadSnapshot::Failed),
            ],
        );
        let value = serde_json::to_value(result).unwrap();
        assert_eq!(value, json!({"status":"invalid"}));
        println!("\n{PREFIX}{value}");
    }
    // Validation still covers a matching entry beyond the retained output cap.
    let mut entries = vec![entry("notification", NOTICE, None); 17];
    entries[16].entry_id = SECRET.into();
    assert_eq!(output(&snapshot(entries)), json!({"status":"invalid"}));
}

#[test]
fn duplicate_recipients_roles_and_cross_notice_projection_are_invalid() {
    for workers in [
        [
            project_worker(NOTICE, Role::Subject, SUBJECT, ReadSnapshot::Failed),
            project_worker(NOTICE, Role::MrWorker, SUBJECT, ReadSnapshot::Failed),
        ],
        [
            project_worker(NOTICE, Role::MrWorker, SUBJECT, ReadSnapshot::Failed),
            project_worker(NOTICE, Role::Subject, CODER, ReadSnapshot::Failed),
        ],
        [
            project_worker(OTHER_NOTICE, Role::Subject, SUBJECT, ReadSnapshot::Failed),
            project_worker(NOTICE, Role::MrWorker, CODER, ReadSnapshot::Failed),
        ],
    ] {
        assert_eq!(
            serde_json::to_value(project_checkpoint(NOTICE, workers)).unwrap(),
            json!({"status":"invalid"})
        );
    }
}

#[test]
fn notice_requires_raw_and_rendered_identity_on_one_committed_notification() {
    let message = |id: &str| Some(json!({"presentation":{"message":format!("input: {id}.")}}));
    let mut retained = snapshot(vec![
        entry("worker_event", NOTICE, message(NOTICE)),
        entry("notification", NOTICE, None),
        entry("notification", NOTICE, message(OTHER_NOTICE)),
        entry("notification", OTHER_NOTICE, message(NOTICE)),
    ]);
    assert!(!notice_checkpoint::has_committed_notice(&retained, NOTICE));
    retained.entries.push(entry(
        "notification",
        &format!("wrapped {NOTICE}"),
        message(NOTICE),
    ));
    assert!(notice_checkpoint::has_committed_notice(&retained, NOTICE));
}
