-- Finite recording is an extension of a common Job, not a Worker attempt.
-- Zero is reserved for a Host. Keep the deferred current-attempt foreign key
-- for every Worker Job and prohibit attaching any attempts to a Host.
ALTER TABLE yoi_catalog.backend_jobs
    DROP CONSTRAINT backend_job_current_attempt,
    DROP CONSTRAINT backend_jobs_current_attempt_check,
    ADD CHECK (current_attempt BETWEEN 0 AND 3),
    ADD COLUMN worker_attempt BIGINT GENERATED ALWAYS AS (NULLIF(current_attempt, 0)) STORED,
    ADD COLUMN recording_host BOOLEAN GENERATED ALWAYS AS (current_attempt = 0) STORED,
    ADD UNIQUE (workspace_id, job_id, recording_host),
    ADD CONSTRAINT backend_job_current_attempt FOREIGN KEY (workspace_id, job_id, worker_attempt)
        REFERENCES yoi_catalog.backend_job_attempts(workspace_id, job_id, attempt)
        DEFERRABLE INITIALLY DEFERRED;

ALTER TABLE yoi_catalog.backend_job_attempts
    ADD COLUMN recording_host BOOLEAN GENERATED ALWAYS AS (false) STORED,
    ADD CONSTRAINT backend_job_attempt_worker_only FOREIGN KEY (workspace_id, job_id, recording_host)
        REFERENCES yoi_catalog.backend_jobs(workspace_id, job_id, recording_host) ON DELETE CASCADE;

-- Text preserves the serialized bytes used for digests and byte limits.
CREATE TABLE yoi_catalog.backend_job_recording_inputs (
    workspace_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    recording_host BOOLEAN GENERATED ALWAYS AS (true) STORED,
    scope_json TEXT NOT NULL CHECK (octet_length(scope_json) <= 16384
        AND json_typeof(scope_json::json) = 'object'),
    scope_digest TEXT NOT NULL CHECK (length(scope_digest) = 64),
    chunk_count INTEGER NOT NULL CHECK (chunk_count BETWEEN 0 AND 4096),
    total_bytes INTEGER NOT NULL CHECK (total_bytes BETWEEN 0 AND 67108864),
    current_child_job_id TEXT,
    PRIMARY KEY (workspace_id, job_id),
    FOREIGN KEY (workspace_id, job_id, recording_host)
        REFERENCES yoi_catalog.backend_jobs(workspace_id, job_id, recording_host) ON DELETE CASCADE
);

CREATE TABLE yoi_catalog.backend_job_recording_chunks (
    workspace_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    chunk_index INTEGER NOT NULL CHECK (chunk_index BETWEEN 0 AND 4095),
    capture_json TEXT NOT NULL CHECK (octet_length(capture_json) <= 131072
        AND json_typeof(capture_json::json) = 'object'),
    capture_digest TEXT NOT NULL CHECK (length(capture_digest) = 64),
    PRIMARY KEY (workspace_id, job_id, chunk_index),
    FOREIGN KEY (workspace_id, job_id)
        REFERENCES yoi_catalog.backend_job_recording_inputs(workspace_id, job_id) ON DELETE CASCADE
);

CREATE TABLE yoi_catalog.backend_job_recording_children (
    workspace_id TEXT NOT NULL,
    host_job_id TEXT NOT NULL,
    child_job_id TEXT NOT NULL CHECK (child_job_id <> host_job_id),
    recording_host BOOLEAN GENERATED ALWAYS AS (false) STORED,
    PRIMARY KEY (workspace_id, host_job_id, child_job_id),
    UNIQUE (workspace_id, child_job_id),
    FOREIGN KEY (workspace_id, host_job_id)
        REFERENCES yoi_catalog.backend_job_recording_inputs(workspace_id, job_id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, child_job_id, recording_host)
        REFERENCES yoi_catalog.backend_jobs(workspace_id, job_id, recording_host)
        DEFERRABLE INITIALLY DEFERRED
);

ALTER TABLE yoi_catalog.backend_job_recording_inputs
    ADD CONSTRAINT backend_job_recording_current_child
    FOREIGN KEY (workspace_id, job_id, current_child_job_id)
        REFERENCES yoi_catalog.backend_job_recording_children(workspace_id, host_job_id, child_job_id)
        DEFERRABLE INITIALLY DEFERRED;

CREATE FUNCTION yoi_catalog.reject_backend_job_recording_update() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Backend Job recording scope, chunks and child links are immutable';
END;
$$;

CREATE TRIGGER backend_job_recording_scope_immutable BEFORE UPDATE OF
    workspace_id, job_id, scope_json, scope_digest, chunk_count, total_bytes
    ON yoi_catalog.backend_job_recording_inputs FOR EACH ROW
    EXECUTE FUNCTION yoi_catalog.reject_backend_job_recording_update();
CREATE TRIGGER backend_job_recording_chunk_immutable BEFORE UPDATE
    ON yoi_catalog.backend_job_recording_chunks FOR EACH ROW
    EXECUTE FUNCTION yoi_catalog.reject_backend_job_recording_update();
CREATE TRIGGER backend_job_recording_child_immutable BEFORE UPDATE
    ON yoi_catalog.backend_job_recording_children FOR EACH ROW
    EXECUTE FUNCTION yoi_catalog.reject_backend_job_recording_update();
