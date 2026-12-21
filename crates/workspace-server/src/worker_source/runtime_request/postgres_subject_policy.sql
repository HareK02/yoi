CREATE TABLE workspace_configuration_policies (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE RESTRICT,
    subject_id TEXT NOT NULL,
    policy_json TEXT NOT NULL,
    PRIMARY KEY(workspace_id, subject_id)
);
CREATE TABLE subject_permission_operations (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE RESTRICT,
    operation_id TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    request_json TEXT NOT NULL,
    result_json TEXT NOT NULL,
    PRIMARY KEY(workspace_id, operation_id)
);
CREATE INDEX subject_permission_operations_subject
    ON subject_permission_operations(workspace_id, subject_id);
CREATE TABLE subject_permission_enrollments (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE RESTRICT,
    subject_id TEXT NOT NULL,
    source_json TEXT NOT NULL,
    PRIMARY KEY(workspace_id, subject_id)
);
CREATE TABLE subject_permission_tombstones (
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE RESTRICT,
    subject_id TEXT NOT NULL,
    change_id TEXT NOT NULL,
    PRIMARY KEY(workspace_id, subject_id)
);

-- Match the old immutable-operation and immutable-enrollment constraints.
CREATE FUNCTION reject_subject_policy_evidence_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Subject permission evidence is immutable';
END;
$$;
CREATE TRIGGER subject_permission_operations_immutable
    BEFORE UPDATE OR DELETE ON subject_permission_operations
    FOR EACH ROW EXECUTE FUNCTION reject_subject_policy_evidence_change();
CREATE TRIGGER subject_permission_enrollments_immutable
    BEFORE UPDATE OR DELETE ON subject_permission_enrollments
    FOR EACH ROW EXECUTE FUNCTION reject_subject_policy_evidence_change();
