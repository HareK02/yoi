// Included in store::tests. Intentionally preserves the v64/v78 physical column
// order, which differs from the latest baseline and must never be copied via '*'.
fn workspace_config_v78_fixture() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(r#"
        PRAGMA foreign_keys=ON;
        CREATE TABLE __yoi_schema_migrations(version INTEGER PRIMARY KEY,name TEXT NOT NULL);
        INSERT INTO __yoi_schema_migrations VALUES(78,'workspace schema baseline');
        CREATE TABLE workspaces(workspace_id TEXT PRIMARY KEY);
        INSERT INTO workspaces VALUES('ws');
        CREATE TABLE repositories(workspace_id TEXT,repository_id TEXT,PRIMARY KEY(workspace_id,repository_id));
        INSERT INTO repositories VALUES('ws','repo');
        CREATE TABLE external_workdir_grants(workspace_id TEXT,grant_id TEXT,PRIMARY KEY(workspace_id,grant_id));
        INSERT INTO external_workdir_grants VALUES('ws','external-grant');
        CREATE TABLE workdir_registry(
            workspace_id TEXT NOT NULL,workdir_id TEXT NOT NULL,display_name TEXT,source_kind TEXT NOT NULL,
            runtime_id TEXT,repository_id TEXT,external_grant_id TEXT,creation_selector TEXT,creation_ref TEXT,
            creation_tree TEXT,current_selector TEXT,current_ref TEXT,current_tree TEXT,observed_at_epoch_seconds INTEGER,
            materialization_status TEXT NOT NULL,cleanliness TEXT NOT NULL,created_at TEXT NOT NULL,updated_at TEXT NOT NULL,
            PRIMARY KEY(workspace_id,workdir_id));
        INSERT INTO workdir_registry VALUES('ws','repo-wd','Repository','repository','runtime','repo',NULL,'develop','a','tree-a','work','b','tree-b',123,'present','clean','created','updated');
        INSERT INTO workdir_registry VALUES('ws','external-wd','External','external_grant',NULL,NULL,'external-grant',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'present','unknown','created-e','updated-e');
        CREATE INDEX registry_display_test ON workdir_registry(display_name);
        CREATE TABLE registry_updates(value TEXT);
        CREATE TRIGGER registry_update_test AFTER UPDATE ON workdir_registry BEGIN INSERT INTO registry_updates VALUES(NEW.display_name); END;
        CREATE TABLE dependent_links(workspace_id TEXT,workdir_id TEXT,connection_id TEXT,
            FOREIGN KEY(workspace_id,workdir_id) REFERENCES workdir_registry(workspace_id,workdir_id));
        INSERT INTO dependent_links VALUES('ws','repo-wd','durable-connection');
    "#).unwrap();
    conn
}
