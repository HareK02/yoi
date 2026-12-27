CREATE TABLE yoi_catalog.backend_job_execution_fences (
    workspace_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    owner_json TEXT NOT NULL CHECK (jsonb_typeof(owner_json::jsonb) = 'object'),
    history_json TEXT NOT NULL CHECK (jsonb_typeof(history_json::jsonb) = 'array'),
    controller_json TEXT NOT NULL CHECK (octet_length(controller_json) <= 65536),
    host_json TEXT NOT NULL CHECK (octet_length(host_json) <= 8192),
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, job_id, attempt_id),
    FOREIGN KEY (workspace_id, job_id, attempt_id)
        REFERENCES yoi_catalog.backend_job_attempts (workspace_id, job_id, attempt_id) ON DELETE CASCADE
);
CREATE TRIGGER backend_job_execution_fence_immutable BEFORE UPDATE ON yoi_catalog.backend_job_execution_fences
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.backend_job_reject_identity_update();

CREATE TABLE yoi_catalog.backend_job_result_handling (
    workspace_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'failed', 'completed')),
    detail TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, job_id, attempt_id),
    FOREIGN KEY (workspace_id, job_id, attempt_id)
        REFERENCES yoi_catalog.backend_job_attempts (workspace_id, job_id, attempt_id) ON DELETE CASCADE
);
CREATE TRIGGER backend_job_result_handling_completed BEFORE UPDATE ON yoi_catalog.backend_job_result_handling
    FOR EACH ROW WHEN (OLD.state = 'completed') EXECUTE FUNCTION yoi_catalog.backend_job_reject_identity_update();

-- Reuse the common ledger. Ticket/MR sources still require their Ticket FK.
ALTER TABLE yoi_catalog.notification_sources ALTER COLUMN ticket_id DROP NOT NULL;
ALTER TABLE yoi_catalog.notification_sources ADD CONSTRAINT notification_source_job_ticket
    CHECK ((ticket_id IS NULL) = (role = 'backend_job'));
CREATE UNIQUE INDEX notification_job_identity ON yoi_catalog.notification_sources (workspace_id, input_event_id)
    WHERE role = 'backend_job';

CREATE FUNCTION yoi_catalog.require_backend_job_notification_outcome() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM yoi_catalog.backend_job_attempts a
        JOIN yoi_catalog.backend_job_result_handling h USING (workspace_id, job_id, attempt_id)
        WHERE a.workspace_id = NEW.workspace_id
          AND a.job_id = NEW.facts_json::jsonb #>> '{backend_job,job_id}'
          AND a.attempt_id = NEW.facts_json::jsonb #>> '{backend_job,attempt_id}'
          AND a.state IN ('completed', 'failed')
          AND a.result_digest IS NOT DISTINCT FROM NEW.facts_json::jsonb ->> 'result_digest'
    ) THEN
        RAISE EXCEPTION 'Job notification requires a captured execution outcome' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER notification_job_source_guard BEFORE INSERT ON yoi_catalog.notification_sources
    FOR EACH ROW WHEN (NEW.role = 'backend_job') EXECUTE FUNCTION yoi_catalog.require_backend_job_notification_outcome();
