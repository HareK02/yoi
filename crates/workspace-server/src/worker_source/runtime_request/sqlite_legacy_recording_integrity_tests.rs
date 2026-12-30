//! Archive controls for retained, corrupt and explicitly erased recording inputs.

use rusqlite::{Connection, params};
use session_store::{
    capture::{
        CaptureBody, CaptureEntryDto, CaptureLimits, CaptureSource, CaptureUsePolicy,
        RecordingPosition, SessionCapture,
    },
    public_material::{
        PublicMaterialDescriptor, PublicMaterialIdentity, PublicMaterialOrigin, PublicRunBoundary,
    },
};
use worker_runtime::identity::RuntimeWorkerRef;

use super::{Cell, Rows, Snapshot, archive_with, imported_tables};
use crate::{
    backend_job::BackendJobRequest,
    store::backend_job_recording_input::{
        BackendJobRecordingScope, PreparedInput, digest, prepare, scope_digest_input,
    },
};

const SEGMENT: &str = "019a4ea8-0000-7000-8000-000000000001";
const HOST: &str = "recording-host";

fn scope(end: RecordingPosition) -> BackendJobRecordingScope {
    BackendJobRecordingScope {
        subject_id: "subject".into(),
        session_id: "session".into(),
        worker: RuntimeWorkerRef::new("removed-runtime", "removed-worker"),
        binding_id: "lifetime".into(),
        database: feature_storage::DatabaseIdentity {
            scope: "workspace".into(),
            feature: subjektiv::SUBJEKTIV_FEATURE_ID.into(),
            physical: "legacy-recording-db".into(),
        },
        start: RecordingPosition::default(),
        end,
    }
}

fn nonempty_recording() -> PreparedInput {
    let boundary = PublicRunBoundary::Yielded;
    let body = serde_json::json!({"kind":"run_boundary","boundary":boundary}).to_string();
    let cut = body.len() / 2;
    let chunks = [(0, &body[..cut]), (cut, &body[cut..])].map(|(offset, text)| {
        SessionCapture::from_entries(
            "session",
            SEGMENT,
            1,
            vec![CaptureEntryDto {
                entry_id: "1".into(),
                order: 0,
                source: CaptureSource {
                    segment_id: SEGMENT.into(),
                    entry_index: 0,
                    provenance: protocol::SessionEntryProvenance::BackendInstruction,
                    history_origin: None,
                    derived_from: Vec::new(),
                },
                policy: CaptureUsePolicy {
                    recording_material: true,
                    memory_evidence: false,
                    observation_readable: false,
                },
                body: CaptureBody::CanonicalPublic {
                    descriptor: PublicMaterialDescriptor {
                        identity: PublicMaterialIdentity {
                            segment_id: SEGMENT.parse().unwrap(),
                            entry_ref: "E1".into(),
                        },
                        canonical_order: 0,
                        origin: PublicMaterialOrigin::HostRunBoundary,
                        sha256: digest(body.as_bytes()),
                        total_bytes: body.len() as u64,
                    },
                    byte_offset: offset as u64,
                    text: text.into(),
                    boundary: Some(boundary),
                },
            }],
            CaptureLimits::default(),
        )
        .unwrap()
    });
    prepare(
        &scope(RecordingPosition {
            canonical_order: 1,
            byte_offset: 0,
        }),
        &chunks,
    )
    .unwrap()
}

fn insert_chunk(db: &Connection, job: &str, index: usize, value: &str, hash: &str) {
    db.execute(
        "INSERT INTO backend_job_recording_chunks (workspace_id,job_id,chunk_index,capture_json,capture_digest)
         VALUES ('workspace',?1,?2,?3,?4)",
        params![job, index, value, hash],
    )
    .unwrap();
}

fn seed_recording_host(db: &Connection, job: &str, prepared: &PreparedInput) {
    seed_recording_host_with_input(db, job, prepared, &prepared.digest);
}

fn seed_recording_host_with_input(
    db: &Connection,
    job: &str,
    prepared: &PreparedInput,
    request_scope_digest: &str,
) {
    let request = BackendJobRequest {
        job_id: job.into(),
        purpose: "finite_recording".into(),
        input_ref: "saved:recording".into(),
        input: scope_digest_input(request_scope_digest),
        instruction: "Use the saved recording".into(),
        profile: "builtin:backend-job".into(),
        limits: Default::default(),
        grants: Default::default(),
        source_worker: None,
        notification_target: None,
        serialization_key: None,
    };
    db.execute(
        "INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,
            request_json,intent_fingerprint,state,current_attempt,created_at,updated_at)
         VALUES ('workspace',?1,?2,?3,?4,?5,?6,'pending',1,'t0','t2')",
        params![
            job,
            request.purpose,
            request.input_digest().unwrap(),
            request.input_ref,
            serde_json::to_string(&request).unwrap(),
            request.fingerprint().unwrap(),
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO backend_job_recording_inputs (workspace_id,job_id,scope_json,scope_digest,chunk_count,total_bytes)
         VALUES ('workspace',?1,?2,?3,?4,?5)",
        params![
            job,
            prepared.scope_json,
            prepared.digest,
            prepared.chunks.len(),
            prepared.total_bytes,
        ],
    )
    .unwrap();
    for (index, value) in prepared.chunks.iter().enumerate() {
        insert_chunk(db, job, index, value, &digest(value.as_bytes()));
    }
}

/// For archive tests that need a Host Job without a Worker attempt or payload.
pub(super) fn seed_empty_recording_host(db: &Connection, job: &str) {
    let empty = prepare(&scope(RecordingPosition::default()), &[]).unwrap();
    seed_recording_host(db, job, &empty);
}

/// Include both preserved bytes and erased metadata in the PG reconciliation.
pub(super) fn seed_recording_history(db: &Connection) {
    let prepared = nonempty_recording();
    seed_recording_host(db, "retained-recording", &prepared);
    seed_recording_host(db, HOST, &prepared);
    mark_erased(db);
    db.execute(
        "DELETE FROM backend_job_recording_chunks WHERE job_id=?1",
        [HOST],
    )
    .unwrap();
}

fn projected_rows<'a>(snapshot: &'a Snapshot, name: &str) -> &'a Rows {
    imported_tables()
        .zip(&snapshot.tables)
        .find_map(|(table, rows)| (table.name == name).then_some(rows))
        .unwrap()
}

fn assert_rejected(seed: impl FnOnce(&Connection), reason: &str) {
    let (_dir, path) = archive_with(seed);
    let error = Snapshot::read(&path)
        .err()
        .expect("inconsistent recording archive must be rejected");
    assert!(error.to_string().contains(reason), "{error}");
}

#[test]
fn legacy_job_recording_accepts_exact_nonempty_and_empty_inputs() {
    let prepared = nonempty_recording();
    let (_dir, path) = archive_with(|db| {
        seed_recording_host(db, HOST, &prepared);
        seed_empty_recording_host(db, "empty-host");
    });
    let snapshot = Snapshot::read(&path).expect("valid recording archive");
    assert_eq!(
        projected_rows(&snapshot, "backend_job_recording_inputs").len(),
        2
    );
    let saved = projected_rows(&snapshot, "backend_job_recording_chunks");
    assert_eq!(saved.len(), prepared.chunks.len());
    for (index, (row, value)) in saved.iter().zip(&prepared.chunks).enumerate() {
        assert!(row[2] == Cell::Int32(index as i32));
        assert!(row[3] == Cell::Text(Some(value.clone())));
        assert!(row[4] == Cell::Text(Some(digest(value.as_bytes()))));
    }
}

#[test]
fn legacy_job_recording_rejects_missing_and_out_of_sequence_chunks() {
    let prepared = nonempty_recording();
    for (extra_predicate, reason) in [
        ("", "recording chunk count or byte size mismatch"),
        (
            " AND chunk_index=0",
            "recording chunk index or count mismatch",
        ),
    ] {
        assert_rejected(
            |db| {
                seed_recording_host(db, HOST, &prepared);
                db.execute(
                    &format!(
                        "DELETE FROM backend_job_recording_chunks WHERE job_id=?1{extra_predicate}"
                    ),
                    [HOST],
                )
                .unwrap();
            },
            reason,
        );
    }
    assert_rejected(
        |db| {
            seed_empty_recording_host(db, HOST);
            let value = &prepared.chunks[0];
            insert_chunk(db, HOST, 0, value, &digest(value.as_bytes()));
        },
        "recording chunk index or count mismatch",
    );
}

#[test]
fn legacy_job_recording_rejects_corrupt_bytes_and_digests() {
    let prepared = nonempty_recording();
    let wrong_session = prepared.chunks[1].replace("\"session\"", "\"sessioN\"");
    assert_ne!(wrong_session, prepared.chunks[1]);
    for (value, hash, reason) in [
        (
            prepared.chunks[1].as_str(),
            "0".repeat(64),
            "recording chunk digest mismatch",
        ),
        (
            wrong_session.as_str(),
            digest(wrong_session.as_bytes()),
            "recording input does not cover its exact finite scope",
        ),
    ] {
        assert_rejected(
            |db| {
                seed_recording_host(db, HOST, &prepared);
                db.execute(
                    "DELETE FROM backend_job_recording_chunks WHERE job_id=?1 AND chunk_index=1",
                    [HOST],
                )
                .unwrap();
                insert_chunk(db, HOST, 1, value, &hash);
            },
            reason,
        );
    }

    let mut wrong_size = nonempty_recording();
    wrong_size.total_bytes += 1;
    assert_rejected(
        |db| seed_recording_host(db, HOST, &wrong_size),
        "recording chunk count or byte size mismatch",
    );
    let mut wrong_digest = nonempty_recording();
    wrong_digest.digest = "0".repeat(64);
    assert_rejected(
        |db| seed_recording_host(db, HOST, &wrong_digest),
        "recording input digest or encoding mismatch",
    );
}

fn mark_erased(db: &Connection) {
    db.execute(
        "UPDATE backend_jobs SET request_json=json_set(request_json,'$.input',NULL),
         input_disposition='erased' WHERE job_id=?1",
        [HOST],
    )
    .unwrap();
}

#[test]
fn legacy_job_recording_accepts_explicit_erasure_without_restoring_payload() {
    let prepared = nonempty_recording();
    let (_dir, path) = archive_with(|db| {
        seed_recording_host(db, HOST, &prepared);
        mark_erased(db);
        db.execute(
            "DELETE FROM backend_job_recording_chunks WHERE job_id=?1",
            [HOST],
        )
        .unwrap();
    });
    let snapshot = Snapshot::read(&path).expect("explicitly erased recording archive");
    let metadata = projected_rows(&snapshot, "backend_job_recording_inputs");
    assert_eq!(metadata.len(), 1);
    assert!(metadata[0][2] == Cell::Text(Some(prepared.scope_json.clone())));
    assert!(metadata[0][3] == Cell::Text(Some(prepared.digest.clone())));
    assert!(metadata[0][4] == Cell::Int32(prepared.chunks.len() as i32));
    assert!(metadata[0][5] == Cell::Int32(prepared.total_bytes as i32));
    assert!(projected_rows(&snapshot, "backend_job_recording_chunks").is_empty());

    assert_rejected(
        |db| {
            seed_recording_host(db, HOST, &prepared);
            mark_erased(db);
        },
        "erased recording still has input payload",
    );
}

#[test]
fn legacy_job_recording_rejects_request_bound_to_different_finite_input() {
    let actual_scope = scope(RecordingPosition::default());
    let mut other_scope = actual_scope.clone();
    other_scope.session_id = "another-session".into();
    let actual = prepare(&actual_scope, &[]).unwrap();
    let other = prepare(&other_scope, &[]).unwrap();
    assert_ne!(actual.digest, other.digest);
    assert_rejected(
        |db| seed_recording_host_with_input(db, HOST, &actual, &other.digest),
        "recording Host request disagrees with its input scope digest",
    );
}

#[test]
fn legacy_job_recording_rejects_unsupported_reclaimed_host() {
    assert_rejected(
        |db| {
            seed_empty_recording_host(db, HOST);
            db.execute(
                "UPDATE backend_jobs SET request_json=json_set(request_json,'$.input',NULL),
                    input_disposition='reclaimed',state='completed',result_json='null',
                    result_digest=?2,completed_at='t2' WHERE job_id=?1",
                params![HOST, digest(b"null")],
            )
            .unwrap();
        },
        "unsupported SQLite recording input disposition",
    );
}
