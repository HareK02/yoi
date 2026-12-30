//! Validate retained SQLite recording payloads before copying or comparing rows.

use rusqlite::{Connection, params};
use session_store::capture::SessionCapture;

use super::reject;
use crate::{
    Result,
    backend_job::BackendJobRequest,
    store::backend_job_recording_input::{
        BackendJobRecordingScope, MAX_RECORDING_CHUNK_BYTES, MAX_RECORDING_CHUNKS,
        MAX_RECORDING_INPUT_BYTES, digest, prepare, scope_digest_input,
    },
};

// Production prepare limits each of the eight scope identities to 512 UTF-8
// bytes. Leave room for JSON escapes and the fixed fields/positions.
const MAX_SCOPE_JSON_BYTES: usize = 32 * 1024;

pub(super) fn validate(conn: &Connection) -> Result<()> {
    let mut inputs = conn.prepare(
        "SELECT r.workspace_id,r.job_id,j.input_disposition,
                r.scope_json,r.scope_digest,r.chunk_count,r.total_bytes,
                CASE WHEN j.input_disposition='erased'
                     THEN json_type(j.request_json,'$.input') IS 'null'
                     ELSE 0 END,
                CASE WHEN j.input_disposition='available' THEN j.request_json END
         FROM main.backend_job_recording_inputs r JOIN main.backend_jobs j USING(workspace_id,job_id)",
    )?;
    let mut chunks = conn.prepare(
        "SELECT chunk_index,capture_json,capture_digest FROM main.backend_job_recording_chunks
         WHERE workspace_id=?1 AND job_id=?2 ORDER BY chunk_index LIMIT ?3",
    )?;
    let mut has_chunks = conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM main.backend_job_recording_chunks
                       WHERE workspace_id=?1 AND job_id=?2)",
    )?;
    let mut inputs = inputs.query([])?;
    while let Some(input) = inputs.next()? {
        let workspace: String = input.get(0)?;
        let job: String = input.get(1)?;
        let disposition: String = input.get(2)?;
        let count: usize = input.get(5)?;
        let bytes: usize = input.get(6)?;
        if count > MAX_RECORDING_CHUNKS || bytes > MAX_RECORDING_INPUT_BYTES {
            return Err(reject("SQLite recording input exceeds finite limits"));
        }
        let scope_json = input
            .get_ref(3)?
            .as_str()
            .map_err(|_| reject("invalid SQLite recording scope encoding"))?;
        if scope_json.len() > MAX_SCOPE_JSON_BYTES {
            return Err(reject("SQLite recording scope exceeds finite limits"));
        }
        match disposition.as_str() {
            "erased" => {
                // Session erasure removes the chunks and nulls the request input.
                // The original scope, digest, count and byte size are not rewritten.
                if !input.get::<_, bool>(7)?
                    || has_chunks.query_row(params![workspace, job], |row| row.get::<_, bool>(0))?
                {
                    return Err(reject("SQLite erased recording still has input payload"));
                }
                continue;
            }
            "available" => {}
            // Completed-input reclamation requires a completed current Worker
            // attempt (store.rs). A valid SQLite recording Host has no attempt.
            _ => return Err(reject("unsupported SQLite recording input disposition")),
        }

        let scope: BackendJobRecordingScope = serde_json::from_str(scope_json)
            .map_err(|_| reject("invalid SQLite recording scope encoding"))?;
        let scope_digest = input
            .get_ref(4)?
            .as_str()
            .map_err(|_| reject("invalid SQLite recording scope digest encoding"))?;

        // Limit validation to one Host's bounded DTOs at a time. Read one extra
        // row to catch an appended chunk, including for a declared empty input.
        let mut rows = chunks.query(params![workspace, job, count + 1])?;
        let mut captures: Vec<SessionCapture> = Vec::with_capacity(count);
        let mut digests = Vec::with_capacity(count);
        let mut total = 0;
        while let Some(row) = rows.next()? {
            let index: usize = row.get(0)?;
            if captures.len() == count || index != captures.len() {
                return Err(reject("SQLite recording chunk index or count mismatch"));
            }
            let value = row
                .get_ref(1)?
                .as_str()
                .map_err(|_| reject("invalid SQLite recording capture encoding"))?;
            if value.len() > MAX_RECORDING_CHUNK_BYTES || value.len() > bytes - total {
                return Err(reject("SQLite recording chunk exceeds its byte limit"));
            }
            let saved_digest = row
                .get_ref(2)?
                .as_str()
                .map_err(|_| reject("invalid SQLite recording chunk digest encoding"))?;
            let actual_digest = digest(value.as_bytes());
            if actual_digest != saved_digest {
                return Err(reject("SQLite recording chunk digest mismatch"));
            }
            total += value.len();
            captures.push(
                serde_json::from_str(value)
                    .map_err(|_| reject("invalid SQLite recording capture encoding"))?,
            );
            digests.push(actual_digest);
        }
        if captures.len() != count || total != bytes {
            return Err(reject("SQLite recording chunk count or byte size mismatch"));
        }

        let prepared = prepare(&scope, &captures)
            .map_err(|_| reject("SQLite recording input does not cover its exact finite scope"))?;
        if prepared.scope_json != scope_json
            || prepared.digest != scope_digest
            || prepared.total_bytes != bytes
            || prepared
                .chunks
                .iter()
                .zip(digests)
                .any(|(value, saved_digest)| digest(value.as_bytes()) != saved_digest)
        {
            return Err(reject("SQLite recording input digest or encoding mismatch"));
        }
        // Validate the original Host request against the verified payload,
        // not just the agreement of the separate chunks and metadata tables.
        let saved_request: String = input.get(8)?;
        let request: BackendJobRequest = serde_json::from_str(&saved_request)
            .map_err(|_| reject("invalid SQLite recording Host request encoding"))?;
        if request.input != scope_digest_input(&prepared.digest) {
            return Err(reject(
                "SQLite recording Host request disagrees with its input scope digest",
            ));
        }
    }
    Ok(())
}
