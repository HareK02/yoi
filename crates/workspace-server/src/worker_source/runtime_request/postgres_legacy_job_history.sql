-- Historical jobs retain the native result and attempt states, including Reserved.
-- Those states never authorize continuation of execution across a SQLite cutover.
-- The offline importer marks the whole graph only after writing its evidence.
CREATE TABLE yoi_catalog.legacy_backend_job_history (
    workspace_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    PRIMARY KEY (workspace_id, job_id),
    FOREIGN KEY (workspace_id, job_id)
        REFERENCES yoi_catalog.backend_jobs (workspace_id, job_id) ON DELETE CASCADE
);

CREATE TRIGGER legacy_backend_job_history_immutable BEFORE UPDATE ON yoi_catalog.legacy_backend_job_history
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.backend_job_reject_identity_update();

CREATE FUNCTION yoi_catalog.is_legacy_backend_job(p_workspace TEXT, p_job TEXT)
RETURNS BOOLEAN LANGUAGE SQL STABLE AS $$
    SELECT EXISTS (
        SELECT 1 FROM yoi_catalog.legacy_backend_job_history
        WHERE workspace_id = p_workspace AND job_id = p_job
    );
$$;

CREATE FUNCTION yoi_catalog.reject_legacy_backend_job_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF yoi_catalog.is_legacy_backend_job(NEW.workspace_id, NEW.job_id) THEN
        RAISE EXCEPTION 'imported Backend Job history does not authorize execution' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;

-- Defense in depth: these are the durable writes preceding execution or
-- receipt effects. Do not block the separate, authorized workspace erasure.
CREATE TRIGGER legacy_backend_job_no_transition BEFORE UPDATE ON yoi_catalog.backend_jobs
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_backend_job_write();
CREATE TRIGGER legacy_backend_job_no_attempt_write BEFORE INSERT OR UPDATE ON yoi_catalog.backend_job_attempts
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_backend_job_write();
CREATE TRIGGER legacy_backend_job_no_fence_write BEFORE INSERT OR UPDATE ON yoi_catalog.backend_job_execution_fences
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_backend_job_write();
CREATE TRIGGER legacy_backend_job_no_handling_write BEFORE INSERT OR UPDATE ON yoi_catalog.backend_job_result_handling
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_backend_job_write();
CREATE TRIGGER legacy_backend_job_no_recording_write BEFORE INSERT OR UPDATE ON yoi_catalog.backend_job_recording_inputs
    FOR EACH ROW EXECUTE FUNCTION yoi_catalog.reject_legacy_backend_job_write();
