-- Retained Subject lifecycle evidence. Neither a pending intent nor a removed
-- create reservation alone permits replacement of the Subject singleton.
CREATE TABLE subject_create_recoveries (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    singleton_key TEXT NOT NULL,
    singleton_generation BIGINT NOT NULL CHECK (singleton_generation > 0),
    operation_id TEXT NOT NULL CHECK (length(operation_id) > 0),
    create_fingerprint TEXT NOT NULL,
    completed INTEGER NOT NULL DEFAULT 0 CHECK (completed IN (0, 1)),
    PRIMARY KEY (workspace_id, operation_id),
    UNIQUE (workspace_id, runtime_id, worker_id, singleton_key, singleton_generation),
    FOREIGN KEY (workspace_id, worker_id)
        REFERENCES worker_create_reservations(workspace_id, worker_id) ON DELETE CASCADE
);

CREATE TABLE subject_worker_releases (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    singleton_key TEXT NOT NULL,
    singleton_generation BIGINT NOT NULL CHECK (singleton_generation > 0),
    binding_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    proof TEXT CHECK (proof IN ('runtime_disconnected', 'erased')),
    completed INTEGER NOT NULL DEFAULT 0 CHECK (completed IN (0, 1)),
    cancelled INTEGER NOT NULL DEFAULT 0 CHECK (cancelled IN (0, 1)),
    -- Existing SQLite recording column, retained as original text. The Journal
    -- input handoff writer is not part of this storage port.
    recording_json TEXT CHECK (recording_json IS NULL OR recording_json::json IS NOT NULL),
    PRIMARY KEY (workspace_id, operation_id),
    CHECK (cancelled = 0 OR (completed = 0 AND proof IS NULL)),
    FOREIGN KEY (workspace_id, worker_id)
        REFERENCES worker_create_reservations(workspace_id, worker_id) ON DELETE CASCADE
);

CREATE UNIQUE INDEX subject_worker_release_active
    ON subject_worker_releases(workspace_id, worker_id) WHERE cancelled = 0;

-- Do not replace an existing handoff's frozen scope or undo its legacy
-- completion bit. Progress fields are not part of the frozen scope.
CREATE FUNCTION subject_release_guard_recording() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.recording_json IS NOT NULL AND (
        NEW.recording_json IS NULL OR
        (NEW.workspace_id, NEW.runtime_id, NEW.worker_id, NEW.operation_id,
         NEW.singleton_key, NEW.singleton_generation, NEW.binding_id) IS DISTINCT FROM
        (OLD.workspace_id, OLD.runtime_id, OLD.worker_id, OLD.operation_id,
         OLD.singleton_key, OLD.singleton_generation, OLD.binding_id)
    ) THEN
        RAISE EXCEPTION 'Subject release recording identity is immutable';
    END IF;
    IF OLD.recording_json IS NOT NULL AND NEW.recording_json IS DISTINCT FROM OLD.recording_json AND (
        NULLIF(NEW.recording_json::jsonb -> 'binding', 'null'::jsonb) IS DISTINCT FROM
        NULLIF(OLD.recording_json::jsonb -> 'binding', 'null'::jsonb) OR
        NULLIF(NEW.recording_json::jsonb -> 'members', 'null'::jsonb) IS DISTINCT FROM
        NULLIF(OLD.recording_json::jsonb -> 'members', 'null'::jsonb) OR
        (OLD.recording_json::jsonb -> 'completed' IN ('true'::jsonb, '1'::jsonb) AND
         NOT COALESCE(NEW.recording_json::jsonb -> 'completed' IN ('true'::jsonb, '1'::jsonb), false))
    ) THEN
        RAISE EXCEPTION 'Subject release recording identity is immutable';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER subject_release_recording_immutable BEFORE UPDATE ON subject_worker_releases
    FOR EACH ROW EXECUTE FUNCTION subject_release_guard_recording();
