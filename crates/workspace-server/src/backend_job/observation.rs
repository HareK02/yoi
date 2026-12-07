//! Safe fields for the existing Job failure sinks. Never format a source error chain.
//! Cause identity comes from the existing typed decoder/projectors, not retained prose.
use super::{BackendJobFailureObservation, BackgroundJobFailureVisibility, StoredFailure};
use crate::Error;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FailureObservation {
    pub primary_kind: &'static str,
    pub cause_projection: &'static str,
    pub domain: Option<&'static str>,
    pub reason: Option<&'static str>,
    pub recording_kinds: Vec<&'static str>,
    pub truncated: bool,
}

fn kind(error: &Error) -> &'static str {
    match error {
        Error::DbCapacityExceeded => "db_capacity_exceeded",
        Error::DbExecutorUnavailable => "db_executor_unavailable",
        Error::DbOperationOutcomeUnknown => "db_outcome_unknown",
        Error::BackendJobCauseProjection(_) => "cause_projection_failed",
        Error::Sqlite(_) => "sqlite_error",
        Error::SubjektivStorage(_) => "feature_storage_error",
        Error::Io(_) => "io_error",
        Error::Store(_) => "store_error",
        Error::RepositoryConflict(_) => "repository_conflict",
        Error::WorkspacePermissionDenied(_) => "permission_denied",
        Error::RuntimeControlFailed { .. } => "runtime_control_failed",
        Error::RuntimeOperationFailed { .. } => "runtime_operation_failed",
        Error::WorkerCreateFailed { .. } => "worker_create_failed",
        Error::InvalidInput(_) => "invalid_input",
        Error::BackendJobFailure { .. } => "nested_job_failure",
        _ => "unprojected_error",
    }
}

pub(crate) fn failure(error: &Error) -> FailureObservation {
    let mut result = FailureObservation {
        primary_kind: kind(error),
        cause_projection: "missing",
        domain: None,
        reason: None,
        recording_kinds: Vec::new(),
        truncated: false,
    };
    let mut current = error;
    // A malformed/deep wrapper must not cause unbounded logging or traversal.
    for _ in 0..16 {
        let Error::BackendJobFailure {
            primary,
            failure_cause,
            recording,
        } = current
        else {
            result.primary_kind = kind(current);
            return result;
        };
        if result.cause_projection == "missing" {
            if let Some(cause) = failure_cause {
                let stored = StoredFailure::from_storage(cause.as_storage_str().to_owned());
                // Reuse the existing authorized projection, retaining only its closed,
                // static identity. Explanation/details/context never enter tracing.
                let projected = super::project_background_failure::<error_contract::Tool>(
                    Some(&stored),
                    &BackgroundJobFailureVisibility {
                        can_view_cause: true,
                    },
                );
                macro_rules! identity {
                    ($projected:expr) => {{
                        let identity = $projected.identity();
                        result.cause_projection = "known";
                        result.domain = Some(identity.domain);
                        result.reason = Some(identity.reason);
                    }};
                }
                match projected {
                    BackendJobFailureObservation::Job(p) => identity!(p),
                    BackendJobFailureObservation::Control(p) => identity!(p),
                    BackendJobFailureObservation::Session(p) => identity!(p),
                    BackendJobFailureObservation::Startup(p) => identity!(p),
                    BackendJobFailureObservation::LegacyWithoutFacts => {}
                    BackendJobFailureObservation::Unsupported => {
                        result.cause_projection = "unsupported"
                    }
                    BackendJobFailureObservation::Corrupt => result.cause_projection = "corrupt",
                    BackendJobFailureObservation::NotVisible => {
                        result.cause_projection = "unavailable"
                    }
                }
            }
        }
        for secondary in recording {
            if result.recording_kinds.len() == 16 {
                result.truncated = true;
                break;
            }
            result.recording_kinds.push(kind(secondary));
        }
        current = primary.as_ref();
    }
    result.truncated = true;
    result.primary_kind = kind(current);
    result
}

pub(crate) fn observe(job_id: &str, attempt_id: &str, stage: &'static str, error: &Error) {
    let failure = failure(error);
    macro_rules! emit {
        ($level:expr) => {
            tracing::event!(
                $level,
                event = "backend_job_operation_failed", job_id, attempt_id, stage,
                primary_kind = failure.primary_kind,
                cause_projection = failure.cause_projection,
                domain = failure.domain, reason = failure.reason,
                recording_error_count = failure.recording_kinds.len(),
                recording_error_kinds = ?failure.recording_kinds,
                observation_truncated = failure.truncated,
                "Backend Job operation failed; execution/input/resource fences remain retained"
            );
        };
    }
    if stage == "recovery" {
        emit!(tracing::Level::ERROR);
    } else {
        emit!(tracing::Level::WARN);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_job::{BackgroundJobCause, record_operation_failure};

    const SECRET: &str = "TEST_ONLY_SECRET /private/source https://example.invalid/?token=hidden";

    #[test]
    fn primary_only_keeps_typed_identity_without_source_text() {
        let error = record_operation_failure::<()>(
            Error::RepositoryConflict(SECRET.into()),
            BackgroundJobCause::CleanupFailed.storage(),
            |_| Ok(()),
        );
        let fields = failure(&error);
        assert_eq!(fields.primary_kind, "repository_conflict");
        assert_eq!(fields.domain, Some("backend_job"));
        assert_eq!(fields.reason, Some("cleanup_failed"));
        assert!(fields.recording_kinds.is_empty());
        assert_eq!(
            error.to_string(),
            "Backend Job operation failed; recording evidence is separate"
        );
        assert!(!format!("{fields:?}").contains(SECRET));
    }

    #[test]
    fn recording_error_alone_is_not_an_invented_primary_cause() {
        let fields = failure(&Error::BackendJobCauseProjection(
            error_contract::ContractError::ProjectionUnavailable,
        ));
        assert_eq!(fields.primary_kind, "cause_projection_failed");
        assert_eq!(fields.cause_projection, "missing");
        assert_eq!(fields.reason, None);
        assert!(fields.recording_kinds.is_empty());
    }

    #[test]
    fn primary_and_recording_failures_remain_distinct_and_safe() {
        let error = record_operation_failure::<()>(
            Error::InvalidInput(SECRET.into()),
            Err(error_contract::ContractError::ProjectionUnavailable),
            |_| Err(Error::DbOperationOutcomeUnknown),
        );
        let fields = failure(&error);
        assert_eq!(fields.primary_kind, "invalid_input");
        assert_eq!(fields.cause_projection, "missing");
        assert_eq!(
            fields.recording_kinds,
            ["cause_projection_failed", "db_outcome_unknown"]
        );
        assert_eq!(fields.reason, None);
        let rendered = format!("{fields:?}");
        for forbidden in ["TEST_ONLY_SECRET", "/private/source", "token=", "https://"] {
            assert!(!rendered.contains(forbidden));
            assert!(!error.to_string().contains(forbidden));
        }
    }

    #[derive(Clone, Default)]
    struct LogBytes(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBytes {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // Exercise the production sink and formatter, not only the safe-fields helper.
    #[test]
    fn sink_distinguishes_failure_recording_and_both_without_secret_text() {
        let bytes = LogBytes::default();
        let writer = bytes.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let primary = record_operation_failure::<()>(
            Error::RepositoryConflict(SECRET.into()),
            BackgroundJobCause::CleanupFailed.storage(),
            |_| Ok(()),
        );
        // A persistence failure without a wrapped operation has no invented cause.
        let recording_only = Error::Store(SECRET.into());
        let both = record_operation_failure::<()>(
            Error::InvalidInput(SECRET.into()),
            BackgroundJobCause::CleanupFailed.storage(),
            |_| Err(Error::Store(SECRET.into())),
        );
        tracing::subscriber::with_default(subscriber, || {
            observe("fixture-job", "attempt-primary", "cleanup", &primary);
            observe(
                "fixture-job",
                "attempt-recording",
                "cleanup_settlement",
                &recording_only,
            );
            observe("fixture-job", "attempt-both", "recovery", &both);
        });
        let rendered = String::from_utf8(bytes.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<_> = rendered.lines().collect();
        assert_eq!(lines.len(), 3, "{rendered}");
        for (line, attempt, stage, kind, projection, count) in [
            (
                lines[0],
                "attempt-primary",
                "cleanup",
                "repository_conflict",
                "known",
                0,
            ),
            (
                lines[1],
                "attempt-recording",
                "cleanup_settlement",
                "store_error",
                "missing",
                0,
            ),
            (
                lines[2],
                "attempt-both",
                "recovery",
                "invalid_input",
                "known",
                1,
            ),
        ] {
            for field in [
                "backend_job_operation_failed".to_owned(),
                "job_id=\"fixture-job\"".to_owned(),
                format!("attempt_id=\"{attempt}\""),
                format!("stage=\"{stage}\""),
                format!("primary_kind=\"{kind}\""),
                format!("cause_projection=\"{projection}\""),
                format!("recording_error_count={count}"),
            ] {
                assert!(line.contains(&field), "missing {field}: {line}");
            }
        }
        assert!(lines[0].contains("cleanup_failed"));
        assert!(!lines[1].contains("cleanup_failed"));
        assert!(lines[2].contains("recording_error_kinds=[\"store_error\"]"));
        for forbidden in ["TEST_ONLY_SECRET", "/private/source", "token=", "https://"] {
            assert!(!rendered.contains(forbidden), "leaked {forbidden}");
        }
    }

    #[test]
    fn recording_source_text_is_never_formatted() {
        let error = record_operation_failure::<()>(
            Error::RepositoryConflict(SECRET.into()),
            BackgroundJobCause::CleanupFailed.storage(),
            |_| Err(Error::Store(SECRET.into())),
        );
        let fields = failure(&error);
        assert_eq!(fields.recording_kinds, ["store_error"]);
        assert!(!format!("{fields:?}").contains("TEST_ONLY_SECRET"));
    }
}
