CREATE TABLE "worker_control_grants" (
            grant_id TEXT NOT NULL,
            workspace_id TEXT NOT NULL,
            controller_runtime_id TEXT NOT NULL,
            controller_worker_id TEXT NOT NULL,
            subject_runtime_id TEXT NOT NULL,
            subject_worker_id TEXT NOT NULL,
            relation TEXT NOT NULL,
            origin TEXT NOT NULL,
            permissions_json TEXT NOT NULL,
            operation_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            revoked_at TEXT,
            PRIMARY KEY (workspace_id, grant_id),
            UNIQUE (workspace_id, controller_runtime_id, controller_worker_id, operation_id),
            FOREIGN KEY (workspace_id, controller_runtime_id, controller_worker_id)
                REFERENCES "worker_registry"(workspace_id, runtime_id, worker_id) ON DELETE CASCADE,
            FOREIGN KEY (workspace_id, subject_runtime_id, subject_worker_id)
                REFERENCES "worker_registry"(workspace_id, runtime_id, worker_id) ON DELETE CASCADE
        );
CREATE INDEX worker_control_grants_controller
            ON worker_control_grants(
                workspace_id, controller_runtime_id, controller_worker_id, revoked_at
            );
CREATE INDEX worker_control_grants_subject
            ON worker_control_grants(
                workspace_id, subject_runtime_id, subject_worker_id, revoked_at
            );
