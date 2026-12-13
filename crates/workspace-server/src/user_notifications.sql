CREATE TABLE user_notifications (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    account_id TEXT NOT NULL,
    source_domain TEXT NOT NULL,
    source_event_id TEXT NOT NULL,
    target_json TEXT NOT NULL CHECK(json_valid(target_json)),
    at TEXT NOT NULL,
    read_at TEXT,
    UNIQUE(workspace_id, account_id, source_domain, source_event_id)
);
CREATE INDEX user_notifications_recipient ON user_notifications(workspace_id, account_id, id);
CREATE TABLE user_notification_changes (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    notification_id INTEGER NOT NULL REFERENCES user_notifications(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL,
    account_id TEXT NOT NULL
);
CREATE INDEX user_notification_changes_recipient ON user_notification_changes(workspace_id, account_id, sequence);
CREATE TRIGGER user_notification_created AFTER INSERT ON user_notifications BEGIN
    INSERT INTO user_notification_changes(notification_id, workspace_id, account_id)
    VALUES(NEW.id, NEW.workspace_id, NEW.account_id);
END;
CREATE TRIGGER user_notification_read_changed AFTER UPDATE OF read_at ON user_notifications
WHEN OLD.read_at IS NULL AND NEW.read_at IS NOT NULL BEGIN
    INSERT INTO user_notification_changes(notification_id, workspace_id, account_id)
    VALUES(NEW.id, NEW.workspace_id, NEW.account_id);
END;
CREATE TRIGGER user_notification_identity_immutable BEFORE UPDATE ON user_notifications
WHEN NEW.id IS NOT OLD.id OR NEW.workspace_id IS NOT OLD.workspace_id
  OR NEW.account_id IS NOT OLD.account_id OR NEW.source_domain IS NOT OLD.source_domain
  OR NEW.source_event_id IS NOT OLD.source_event_id OR NEW.target_json IS NOT OLD.target_json
  OR NEW.at IS NOT OLD.at OR (OLD.read_at IS NOT NULL AND NEW.read_at IS NOT OLD.read_at)
BEGIN SELECT RAISE(ABORT, 'immutable personal notification identity/read receipt'); END;
