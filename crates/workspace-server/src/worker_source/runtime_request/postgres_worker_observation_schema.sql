-- SQLite's last Worker observation, not the live Worker or its grant/link.
CREATE TABLE worker_registry_observations (
    workspace_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    availability TEXT NOT NULL CHECK (availability IN ('observed', 'unavailable')),
    worker_json TEXT,
    observed_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, runtime_id, worker_id),
    FOREIGN KEY (workspace_id, runtime_id, worker_id)
        REFERENCES worker_registry(workspace_id, runtime_id, worker_id) ON DELETE CASCADE
);
