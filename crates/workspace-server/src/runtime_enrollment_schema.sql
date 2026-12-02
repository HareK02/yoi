CREATE TABLE runtime_enrollment_clock (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    observed_at_unix INTEGER NOT NULL
);
CREATE TABLE runtime_enrollments (
    workspace_id TEXT NOT NULL,
    enrollment_id TEXT NOT NULL,
    expires_at_unix INTEGER NOT NULL,
    intent_json TEXT NOT NULL CHECK (json_valid(intent_json)),
    state TEXT NOT NULL CHECK (state IN ('pending', 'approved', 'rejected', 'expired')),
    binding_id TEXT,
    PRIMARY KEY (workspace_id, enrollment_id),
    CHECK ((state = 'approved' AND binding_id IS NOT NULL) OR
           (state IN ('pending', 'rejected', 'expired') AND binding_id IS NULL)),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);
CREATE INDEX idx_runtime_enrollments_pending
    ON runtime_enrollments(workspace_id, state, enrollment_id);
CREATE TRIGGER runtime_enrollments_immutable
BEFORE UPDATE ON runtime_enrollments
WHEN NEW.workspace_id != OLD.workspace_id OR NEW.enrollment_id != OLD.enrollment_id
    OR NEW.expires_at_unix != OLD.expires_at_unix
    OR NEW.intent_json != OLD.intent_json
    OR (OLD.state != 'pending' AND
        (NEW.state != OLD.state OR NEW.binding_id IS NOT OLD.binding_id))
BEGIN
    SELECT RAISE(ABORT, 'Runtime enrollment intent and terminal receipt are immutable');
END;
