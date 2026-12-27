-- Native Job records, separate from Runtime allocation and recovery ledgers.
-- Retain the original JSON/timestamp text and failure envelopes; JSONB would
-- normalize saved representations. Common record decoders own their meaning.
CREATE TABLE yoi_catalog.backend_jobs (
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    job_id TEXT NOT NULL,
    purpose TEXT NOT NULL,
    input_digest TEXT NOT NULL,
    input_ref TEXT NOT NULL,
    resource_key TEXT,
    request_json TEXT NOT NULL,
    intent_fingerprint TEXT NOT NULL,
    memory_origin_json TEXT CHECK (octet_length(memory_origin_json) <= 16384
        AND json_typeof(memory_origin_json::json) = 'object'),
    input_disposition TEXT NOT NULL DEFAULT 'available'
        CHECK (input_disposition IN ('available', 'reclaimed', 'erased')),
    state TEXT NOT NULL CHECK (state IN ('pending', 'finalizing', 'completed', 'failed')),
    current_attempt BIGINT NOT NULL CHECK (current_attempt BETWEEN 1 AND 3),
    result_json TEXT,
    result_digest TEXT,
    failure_category TEXT,
    failure_detail TEXT,
    failure_cause TEXT CHECK (octet_length(failure_cause) <= 32768),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT,
    PRIMARY KEY (workspace_id, job_id),
    CHECK ((result_json IS NULL) = (result_digest IS NULL)),
    CHECK (state = 'finalizing' OR ((state = 'completed') = (result_json IS NOT NULL)))
);

CREATE TABLE yoi_catalog.backend_job_attempts (
    workspace_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    attempt BIGINT NOT NULL CHECK (attempt BETWEEN 1 AND 3),
    input_digest TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('reserved', 'dispatching', 'dispatched', 'completed', 'failed')),
    runtime_id TEXT,
    worker_id TEXT,
    runtime_run_id TEXT,
    dispatched_at TEXT,
    deadline_at TEXT NOT NULL,
    result_json TEXT,
    result_digest TEXT,
    failure_category TEXT,
    failure_detail TEXT,
    failure_cause TEXT CHECK (octet_length(failure_cause) <= 32768),
    worker_cleanup_state TEXT CHECK (worker_cleanup_state IN ('pending', 'executing', 'completed', 'failed')),
    worker_cleanup_failure_category TEXT,
    worker_cleanup_failure_detail TEXT,
    worker_cleanup_failure_cause TEXT CHECK (octet_length(worker_cleanup_failure_cause) <= 32768),
    worker_cleanup_updated_at TEXT,
    worker_cleanup_completed_at TEXT,
    result_application_disposition TEXT CHECK (result_application_disposition IN ('applied', 'not_required')),
    result_application_recorded_at TEXT,
    allocation_precluded_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT,
    PRIMARY KEY (workspace_id, job_id, attempt_id),
    UNIQUE (workspace_id, job_id, attempt),
    UNIQUE (workspace_id, runtime_id, worker_id),
    FOREIGN KEY (workspace_id, job_id)
        REFERENCES yoi_catalog.backend_jobs(workspace_id, job_id) ON DELETE CASCADE,
    CHECK ((runtime_id IS NULL) = (worker_id IS NULL)),
    CHECK ((result_json IS NULL) = (result_digest IS NULL)),
    CHECK ((state = 'completed') = (result_json IS NOT NULL)),
    CHECK ((result_application_disposition IS NULL AND result_application_recorded_at IS NULL)
        OR (result_application_disposition IS NOT NULL AND result_application_recorded_at IS NOT NULL
            AND btrim(result_application_recorded_at) <> ''))
);

-- The first attempt and its Job are inserted in one transaction. Attempt
-- Worker identity intentionally has no FK: history survives Worker removal.
ALTER TABLE yoi_catalog.backend_jobs ADD CONSTRAINT backend_job_current_attempt
    FOREIGN KEY (workspace_id, job_id, current_attempt)
    REFERENCES yoi_catalog.backend_job_attempts(workspace_id, job_id, attempt)
    DEFERRABLE INITIALLY DEFERRED;

-- The continuation reads only pending jobs with a retained Memory origin.
CREATE INDEX backend_jobs_memory_scan ON yoi_catalog.backend_jobs (workspace_id, job_id COLLATE "C")
    WHERE state = 'pending' AND input_disposition = 'available' AND memory_origin_json IS NOT NULL;
CREATE INDEX backend_jobs_active ON yoi_catalog.backend_jobs(workspace_id, state, updated_at);
CREATE INDEX backend_jobs_resource ON yoi_catalog.backend_jobs
    (workspace_id, resource_key, created_at COLLATE "C", job_id COLLATE "C") WHERE resource_key IS NOT NULL;
CREATE INDEX backend_job_attempts_recovery ON yoi_catalog.backend_job_attempts(workspace_id, state, deadline_at);
CREATE INDEX backend_job_attempts_worker_cleanup ON yoi_catalog.backend_job_attempts
    (workspace_id, worker_cleanup_state, updated_at);
CREATE INDEX backend_job_attempts_reserved ON yoi_catalog.backend_job_attempts
    (workspace_id, created_at COLLATE "C", attempt_id COLLATE "C") WHERE state = 'reserved';

CREATE FUNCTION yoi_catalog.backend_job_reject_identity_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'immutable Backend Job identity' USING ERRCODE = '23514';
END;
$$;
CREATE TRIGGER backend_job_identity_immutable BEFORE UPDATE OF
    workspace_id, job_id, purpose, input_digest, input_ref, resource_key, intent_fingerprint, memory_origin_json
    ON yoi_catalog.backend_jobs FOR EACH ROW EXECUTE FUNCTION yoi_catalog.backend_job_reject_identity_update();

CREATE FUNCTION yoi_catalog.backend_job_require_input_retirement() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (
        ((OLD.input_disposition = 'available' AND NEW.input_disposition IN ('reclaimed', 'erased'))
         OR (OLD.input_disposition = 'reclaimed' AND NEW.input_disposition = 'erased'))
        AND (NEW.request_json::jsonb - 'input') = (OLD.request_json::jsonb - 'input')
        AND NEW.request_json::jsonb -> 'input' = 'null'::jsonb
    ) IS NOT TRUE THEN
        RAISE EXCEPTION 'immutable Backend Job input retirement' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER backend_job_input_retirement BEFORE UPDATE OF request_json, input_disposition
    ON yoi_catalog.backend_jobs FOR EACH ROW EXECUTE FUNCTION yoi_catalog.backend_job_require_input_retirement();

CREATE FUNCTION yoi_catalog.backend_job_guard_attempt_evidence() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.allocation_precluded_at IS NOT NULL THEN
            RAISE EXCEPTION 'allocation preclusion requires the Reserved transition' USING ERRCODE = '23514';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.allocation_precluded_at IS DISTINCT FROM OLD.allocation_precluded_at AND (
        OLD.allocation_precluded_at IS NOT NULL OR OLD.state <> 'reserved' OR NEW.state <> 'failed'
        OR OLD.runtime_id IS NOT NULL OR OLD.worker_id IS NOT NULL
        OR OLD.runtime_run_id IS NOT NULL OR OLD.dispatched_at IS NOT NULL
        OR NEW.runtime_id IS NOT NULL OR NEW.worker_id IS NOT NULL
        OR NEW.runtime_run_id IS NOT NULL OR NEW.dispatched_at IS NOT NULL
        OR NEW.allocation_precluded_at IS DISTINCT FROM NEW.completed_at
        OR COALESCE(btrim(NEW.failure_category), '') = ''
    ) THEN
        RAISE EXCEPTION 'immutable pre-allocation rejection proof' USING ERRCODE = '23514';
    END IF;
    IF OLD.allocation_precluded_at IS NOT NULL AND (
        NEW.state <> 'failed' OR NEW.runtime_id IS NOT NULL OR NEW.worker_id IS NOT NULL
        OR NEW.runtime_run_id IS NOT NULL OR NEW.dispatched_at IS NOT NULL
        OR NEW.completed_at IS DISTINCT FROM OLD.completed_at
    ) THEN
        RAISE EXCEPTION 'allocation was conclusively precluded' USING ERRCODE = '23514';
    END IF;
    IF OLD.result_application_disposition IS NOT NULL AND (
        NEW.result_application_disposition IS DISTINCT FROM OLD.result_application_disposition
        OR NEW.result_application_recorded_at IS DISTINCT FROM OLD.result_application_recorded_at
    ) THEN
        RAISE EXCEPTION 'immutable Backend Job result application disposition' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER backend_job_attempt_evidence BEFORE INSERT OR UPDATE ON yoi_catalog.backend_job_attempts
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.backend_job_guard_attempt_evidence();
