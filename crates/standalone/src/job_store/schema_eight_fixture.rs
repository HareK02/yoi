//! Frozen schema-8 DDL shared by retained Job migration tests.
pub(super) const SCHEMA: &str = "
CREATE TABLE job_intents (
    job_id TEXT PRIMARY KEY NOT NULL,
    request_json TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    serialization_key TEXT,
    max_concurrent INTEGER NOT NULL CHECK (max_concurrent BETWEEN 1 AND 65535),
    state TEXT NOT NULL CHECK (state IN ('pending', 'completed', 'failed', 'cancelled')),
    current_attempt INTEGER NOT NULL CHECK (current_attempt BETWEEN 1 AND 255),
    input_disposition TEXT NOT NULL DEFAULT 'available'
        CHECK (input_disposition IN ('available','reclaimed','erased','invalidated')),
    acknowledged INTEGER NOT NULL DEFAULT 0 CHECK (acknowledged IN (0, 1)),
    CHECK (acknowledged = 0 OR state = 'completed'),
    FOREIGN KEY (job_id, current_attempt) REFERENCES job_attempts(job_id, number)
        DEFERRABLE INITIALLY DEFERRED
);
CREATE TABLE job_attempts (
    job_id TEXT NOT NULL REFERENCES job_intents(job_id),
    number INTEGER NOT NULL CHECK (number BETWEEN 1 AND 255),
    attempt_id TEXT NOT NULL UNIQUE,
    input_digest TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('reserved', 'dispatched', 'completed', 'failed', 'cancelled')),
    result_json TEXT,
    result_digest TEXT,
    failure TEXT,
    PRIMARY KEY (job_id, number),
    CHECK ((result_json IS NULL) = (result_digest IS NULL)),
    CHECK (state <> 'completed' OR result_json IS NOT NULL)
);
CREATE UNIQUE INDEX job_serialization_singleflight ON job_intents(serialization_key)
    WHERE serialization_key IS NOT NULL AND state = 'pending';
CREATE INDEX job_attempt_state ON job_attempts(state);
CREATE TRIGGER job_intent_immutable BEFORE UPDATE OF
    job_id, fingerprint, serialization_key, max_concurrent ON job_intents
BEGIN SELECT RAISE(ABORT, 'immutable Job intent'); END;
CREATE TRIGGER job_attempt_immutable BEFORE UPDATE OF
    job_id, number, attempt_id, input_digest ON job_attempts
BEGIN SELECT RAISE(ABORT, 'immutable Job attempt identity'); END;
CREATE TRIGGER job_result_immutable BEFORE UPDATE OF result_json, result_digest ON job_attempts
WHEN OLD.result_json IS NOT NULL AND
    (NEW.result_json IS NOT OLD.result_json OR NEW.result_digest IS NOT OLD.result_digest)
BEGIN SELECT RAISE(ABORT, 'immutable accepted Job result'); END;
CREATE TRIGGER job_input_retirement BEFORE UPDATE OF request_json, input_disposition ON job_intents
WHEN (
    ((OLD.input_disposition = 'available' AND NEW.input_disposition IN ('reclaimed','erased','invalidated'))
      OR (OLD.input_disposition IN ('reclaimed','invalidated') AND NEW.input_disposition = 'erased'))
    AND json_remove(NEW.request_json,'$.input') = json_remove(OLD.request_json,'$.input')
    AND json_type(NEW.request_json,'$.input') = 'null'
) IS NOT TRUE
BEGIN SELECT RAISE(ABORT, 'immutable Job input retirement'); END;
";

pub(super) const RECOVERY_SCHEMA: &str = "
CREATE TABLE job_version_history (
    job_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL PRIMARY KEY,
    job_state TEXT NOT NULL,
    attempt_state TEXT NOT NULL,
    failure TEXT
);
CREATE TRIGGER job_version_history_immutable BEFORE UPDATE ON job_version_history
BEGIN SELECT RAISE(ABORT,'immutable previous Job state'); END;
CREATE TRIGGER job_version_history_retained BEFORE DELETE ON job_version_history
BEGIN SELECT RAISE(ABORT,'retained previous Job state'); END;
CREATE TABLE job_version_stops (job_id TEXT NOT NULL PRIMARY KEY);
CREATE TRIGGER job_version_stop_immutable BEFORE UPDATE ON job_version_stops
BEGIN SELECT RAISE(ABORT,'immutable version stop'); END;
CREATE TRIGGER job_version_stop_retained BEFORE DELETE ON job_version_stops
BEGIN SELECT RAISE(ABORT,'retained version stop'); END;
CREATE TABLE job_execution_ownership (
    job_id TEXT NOT NULL REFERENCES job_intents(job_id),
    attempt_id TEXT NOT NULL PRIMARY KEY REFERENCES job_attempts(attempt_id),
    owner_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    writes_revoked INTEGER NOT NULL DEFAULT 0 CHECK(writes_revoked IN (0,1)),
    cleanup_receipt TEXT,
    CHECK(cleanup_receipt IS NULL OR writes_revoked=1)
);
CREATE TRIGGER job_execution_identity_immutable BEFORE UPDATE OF job_id,attempt_id,owner_id,run_id ON job_execution_ownership
BEGIN SELECT RAISE(ABORT,'immutable Job execution binding'); END;
CREATE TRIGGER job_execution_proof_monotonic BEFORE UPDATE ON job_execution_ownership
WHEN NEW.writes_revoked < OLD.writes_revoked
 OR (OLD.cleanup_receipt IS NOT NULL AND NEW.cleanup_receipt IS NOT OLD.cleanup_receipt)
BEGIN SELECT RAISE(ABORT,'immutable execution proof'); END;
CREATE TRIGGER job_execution_retained BEFORE DELETE ON job_execution_ownership
BEGIN SELECT RAISE(ABORT,'retained Job execution'); END;
";

pub(super) const START_REJECTION_SCHEMA: &str = "
CREATE TABLE job_start_rejections (
    job_id TEXT NOT NULL REFERENCES job_intents(job_id),
    attempt_id TEXT NOT NULL PRIMARY KEY REFERENCES job_attempts(attempt_id),
    owner_id TEXT NOT NULL
);
CREATE TRIGGER job_start_rejection_guard BEFORE INSERT ON job_start_rejections
WHEN NOT EXISTS(SELECT 1 FROM job_intents i JOIN job_attempts a ON a.job_id=i.job_id AND a.number=i.current_attempt
    WHERE i.job_id=NEW.job_id AND a.attempt_id=NEW.attempt_id AND i.state='pending' AND a.state='reserved'
      AND i.input_disposition='available')
 OR EXISTS(SELECT 1 FROM job_execution_ownership WHERE attempt_id=NEW.attempt_id)
 OR EXISTS(SELECT 1 FROM job_execution_ownership WHERE job_id=NEW.job_id AND (writes_revoked=0 OR cleanup_receipt IS NULL))
 OR EXISTS(SELECT 1 FROM job_version_stops WHERE job_id=NEW.job_id)
BEGIN SELECT RAISE(ABORT,'start rejection requires an available unstarted reservation and prior cleanup'); END;
CREATE TRIGGER job_start_rejection_immutable BEFORE UPDATE ON job_start_rejections
BEGIN SELECT RAISE(ABORT,'immutable Job start rejection'); END;
CREATE TRIGGER job_start_rejection_retained BEFORE DELETE ON job_start_rejections
BEGIN SELECT RAISE(ABORT,'retained Job start rejection'); END;
";
