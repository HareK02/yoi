CREATE TABLE yoi_catalog.runtime_enrollment_clock (
    workspace_id TEXT PRIMARY KEY REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    observed_at_unix BIGINT NOT NULL
);
CREATE TABLE yoi_catalog.runtime_enrollments (
    workspace_id TEXT NOT NULL REFERENCES yoi_catalog.workspaces(workspace_id) ON DELETE CASCADE,
    enrollment_id TEXT NOT NULL,
    expires_at_unix BIGINT NOT NULL,
    intent_json TEXT NOT NULL CHECK (json_typeof(intent_json::json) = 'object'),
    state TEXT NOT NULL CHECK (state IN ('pending', 'approved', 'rejected', 'expired')),
    binding_id TEXT,
    PRIMARY KEY (workspace_id, enrollment_id),
    CHECK ((state = 'approved') = (binding_id IS NOT NULL))
);
CREATE INDEX runtime_enrollments_pending ON yoi_catalog.runtime_enrollments(workspace_id, enrollment_id) WHERE state='pending';
CREATE FUNCTION yoi_catalog.guard_runtime_enrollment() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (NEW.workspace_id,NEW.enrollment_id,NEW.expires_at_unix,NEW.intent_json)
        IS DISTINCT FROM (OLD.workspace_id,OLD.enrollment_id,OLD.expires_at_unix,OLD.intent_json)
        OR (OLD.state <> 'pending' AND (NEW.state,NEW.binding_id) IS DISTINCT FROM (OLD.state,OLD.binding_id)) THEN
        RAISE EXCEPTION 'Runtime enrollment intent and terminal receipt are immutable';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER runtime_enrollments_immutable BEFORE UPDATE ON yoi_catalog.runtime_enrollments
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.guard_runtime_enrollment();
