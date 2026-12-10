CREATE TABLE repository_unregistration_receipts (
    workspace_id TEXT NOT NULL,
    operation_key TEXT NOT NULL,
    repository_key TEXT NOT NULL,
    registration_id TEXT NOT NULL,
    registration_json TEXT NOT NULL,
    unregistered_by_account_id TEXT NOT NULL,
    unregistered_at TEXT NOT NULL,
    PRIMARY KEY(workspace_id, operation_key),
    UNIQUE(workspace_id, registration_id),
    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);
CREATE TRIGGER repository_retired_identity
BEFORE INSERT ON repositories WHEN EXISTS (
    SELECT 1 FROM repository_unregistration_receipts
    WHERE workspace_id=NEW.workspace_id AND registration_id=NEW.repository_id)
BEGIN SELECT RAISE(ABORT, 'Repository registration identity was unregistered'); END;
CREATE TRIGGER workdir_create_repository_insert
BEFORE INSERT ON workdir_create_operations WHEN NEW.state='pending' AND NOT EXISTS (
    SELECT 1 FROM repositories WHERE workspace_id=NEW.workspace_id AND repository_id=NEW.repository_id)
BEGIN SELECT RAISE(ABORT, 'Repository registration is absent'); END;
CREATE TRIGGER workdir_create_repository_retry
BEFORE UPDATE OF state ON workdir_create_operations WHEN NEW.state='pending' AND NOT EXISTS (
    SELECT 1 FROM repositories WHERE workspace_id=NEW.workspace_id AND repository_id=NEW.repository_id)
BEGIN SELECT RAISE(ABORT, 'Repository registration is absent'); END;
