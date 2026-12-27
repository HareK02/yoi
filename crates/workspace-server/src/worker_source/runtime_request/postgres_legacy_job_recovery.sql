-- Offline SQLite evidence only. The native Job graph owns execution,
-- settlement and receipts; these tables do not drive any of those paths.
CREATE TABLE yoi_catalog.legacy_backend_job_reconciliation (
    workspace_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    cause TEXT NOT NULL CHECK (octet_length(cause) BETWEEN 1 AND 128),
    detail TEXT NOT NULL CHECK (octet_length(detail) <= 1024),
    next_action TEXT NOT NULL CHECK (octet_length(next_action) BETWEEN 1 AND 512),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, job_id, attempt_id),
    FOREIGN KEY (workspace_id, job_id, attempt_id)
        REFERENCES yoi_catalog.backend_job_attempts (workspace_id, job_id, attempt_id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, job_id)
        REFERENCES yoi_catalog.legacy_backend_job_history (workspace_id, job_id) ON DELETE CASCADE
);

-- A successful SQLite compare-and-write probe was not a fence, a retry
-- budget, an allocator or proof that execution ended. Keep the exact count.
CREATE TABLE yoi_catalog.legacy_backend_job_recovery_probes (
    workspace_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    successful_writes BIGINT NOT NULL CHECK (successful_writes > 0),
    PRIMARY KEY (workspace_id, job_id, attempt_id),
    FOREIGN KEY (workspace_id, job_id, attempt_id)
        REFERENCES yoi_catalog.backend_job_attempts (workspace_id, job_id, attempt_id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, job_id)
        REFERENCES yoi_catalog.legacy_backend_job_history (workspace_id, job_id) ON DELETE CASCADE
);

-- The old migration owned a separate Subject Feature DB effect. NULL means
-- not pinned, not absent or completed. A pinned identity is still only evidence;
-- the Feature transaction may already have committed before the catalog ack.
-- Retain the independent source keys: the target is not a live Workspace or
-- Feature FK, and the captured Job IDs are for rows already removed in SQLite.
CREATE TABLE yoi_catalog.legacy_backend_job_reference_migration_targets (
    workspace_id TEXT PRIMARY KEY,
    physical_identity TEXT CHECK (length(physical_identity) > 0)
);

CREATE TABLE yoi_catalog.legacy_backend_job_reference_migration_jobs (
    workspace_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    PRIMARY KEY (workspace_id, job_id),
    FOREIGN KEY (workspace_id)
        REFERENCES yoi_catalog.legacy_backend_job_reference_migration_targets (workspace_id) ON DELETE RESTRICT
);

-- No repinning, incrementing, or replacing the imported diagnosis in place.
-- Do not block the attempt/Job deletion cascade for Workspace erasure.
CREATE TRIGGER legacy_backend_job_reconciliation_immutable
    BEFORE UPDATE ON yoi_catalog.legacy_backend_job_reconciliation
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.backend_job_reject_identity_update();
CREATE TRIGGER legacy_backend_job_recovery_probes_immutable
    BEFORE UPDATE ON yoi_catalog.legacy_backend_job_recovery_probes
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.backend_job_reject_identity_update();
CREATE TRIGGER legacy_backend_job_reference_migration_targets_immutable
    BEFORE UPDATE ON yoi_catalog.legacy_backend_job_reference_migration_targets
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.backend_job_reject_identity_update();
CREATE TRIGGER legacy_backend_job_reference_migration_jobs_immutable
    BEFORE UPDATE ON yoi_catalog.legacy_backend_job_reference_migration_jobs
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.backend_job_reject_identity_update();
