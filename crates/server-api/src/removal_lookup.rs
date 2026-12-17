//! Target lookup precedes planning and carries only a request correlation.
//! A managed Workdir conflict instead identifies an already saved removal plan.
use api_macros::http::ApiBoundary;
use error_contract::{
    Browser, Budget, DecodeFailure, FailureFacts, ReceivedFailure, project_failure,
};
use protocol::control_failure::RuntimeControlCause;
pub use protocol::control_failure::{RemovalAttempt, RemovalConflictStage, RemovalLookup};
use runtime_api::control_failure::ControlBoundary;

pub(super) fn status(cause: RuntimeControlCause) -> u16 {
    ControlBoundary.classify(&cause).status.code()
}

pub fn problem(lookup: RemovalLookup) -> api_macros::HttpErrorResponse {
    let facts = FailureFacts::new(lookup).expect("closed removal lookup");
    let projected = project_failure::<Browser, _>(&facts, &()).expect("bounded lookup context");
    api_macros::http::problem_response(&projected, &ControlBoundary, "", Budget::new(16384, 16384))
        .expect("closed removal lookup fits control budget")
        .into()
}

pub fn attempt_problem(conflict: RemovalAttempt) -> api_macros::HttpErrorResponse {
    let budget = Budget::new(16384, 16384);
    FailureFacts::new(conflict)
        .and_then(|facts| project_failure::<Browser, _>(&facts, &()))
        .and_then(|projected| {
            api_macros::http::problem_response(&projected, &ControlBoundary, "", budget)
        })
        .or_else(|_| error_contract::problem::problem_fallback(budget))
        .expect("static fallback fits control budget")
        .into()
}

fn decode_control(
    body: &[u8],
    status: u16,
    media: &str,
) -> Option<ReceivedFailure<RuntimeControlCause>> {
    let DecodeFailure::Known(received) =
        error_contract::problem::decode_problem_details::<RuntimeControlCause>(
            body,
            status,
            media,
            &ControlBoundary,
            Budget::new(16384, 16384),
        )
    else {
        return None;
    };
    Some(received)
}

pub fn decode(body: &[u8], status: u16, media: &str) -> Option<RemovalLookup> {
    let received = decode_control(body, status, media)?;
    if matches!(
        received.facts().cause(),
        RuntimeControlCause::RemovalManagedWorkdirConflict
            | RuntimeControlCause::RemovalStoreUnavailable
    ) {
        return None;
    }
    RemovalLookup::from_received(received.facts())
}

pub(super) fn has_attempt_context(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .is_ok_and(|wire| wire["yoi_failure"]["context"]["operations"] != serde_json::json!([]))
}

pub fn decode_attempt(body: &[u8], status: u16, media: &str) -> Option<RemovalAttempt> {
    let received = decode_control(body, status, media)?;
    let conflict = RemovalAttempt::from_received(received.facts())?;
    // The common reader tolerates optional extensions. This evidence has a closed
    // shape: do not silently discard extra fields on an operation or its context.
    let problem: serde_json::Value = serde_json::from_slice(body).ok()?;
    let envelope = &problem["yoi_failure"];
    if envelope["details"] != conflict.cause.reason()
        || envelope["context"] != serde_json::to_value(received.facts().context()).ok()?
    {
        return None;
    }
    Some(conflict)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RepositoryApiError, WorkerRemoveApiError};
    use api_macros::HttpError;
    use serde_json::{Value, json};

    fn conflict(stage: RemovalConflictStage) -> RemovalAttempt {
        RemovalAttempt {
            cause: RuntimeControlCause::RemovalManagedWorkdirConflict,
            stage,
            operation_id: "wro_0123456789abcdef0123456789abcdef".into(),
            worker_id: "01968f08-2122-7000-8000-000000000001".parse().unwrap(),
            correlation: Some("01968f08-2122-7000-8000-000000000002".parse().unwrap()),
        }
    }

    #[test]
    fn removal_conflict_roundtrips_stage_and_references_through_both_error_adapters() {
        use RemovalConflictStage::*;
        for (stage, name, evidence) in [
            (Prepare, "prepare", "before retention execution"),
            (Detach, "detach", "Sessions may"),
            (
                MetadataCommit,
                "metadata_commit",
                "metadata commit is not confirmed",
            ),
        ] {
            for correlation in [None, conflict(stage).correlation] {
                let expected = RemovalAttempt {
                    correlation,
                    ..conflict(stage)
                };
                let response = WorkerRemoveApiError::from_removal_attempt(expected.clone())
                    .custom_response()
                    .unwrap();
                assert_eq!(response.status, 409);
                let wire: Value = serde_json::from_slice(&response.body).unwrap();
                let failure = &wire["yoi_failure"];
                assert_eq!(failure["details"], "removal_managed_workdir_conflict");
                assert_eq!(failure["category"], "conflict");
                assert_eq!(
                    failure["context"]["operations"],
                    json!([
                        {"operation":"worker_remove", "stage":name, "operation_ref":expected.operation_id},
                        {"operation":"worker_target", "stage":"identified", "operation_ref":expected.worker_id}
                    ])
                );
                assert_eq!(
                    failure["context"]["correlation"],
                    json!(expected.correlation)
                );
                let detail = wire["detail"].as_str().unwrap();
                for fragment in [
                    evidence,
                    "WorkerWorkdirStatus",
                    "removal_operation_id",
                    &expected.operation_id,
                    &expected.worker_id.to_string(),
                ] {
                    assert!(detail.contains(fragment), "missing {fragment}");
                }
                assert_eq!(detail.contains("Support reference:"), correlation.is_some());
                assert!(decode(&response.body, response.status, response.content_type).is_none());
                let received =
                    decode_attempt(&response.body, response.status, response.content_type).unwrap();
                let cleanup = RepositoryApiError::from_removal_attempt(received)
                    .custom_response()
                    .unwrap();
                assert_eq!(
                    decode_attempt(&cleanup.body, cleanup.status, cleanup.content_type),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn detach_storage_failure_retains_only_the_verified_stage() {
        let mut attempt = conflict(RemovalConflictStage::Detach);
        attempt.cause = RuntimeControlCause::RemovalStoreUnavailable;
        let response = WorkerRemoveApiError::from_removal_attempt(attempt.clone())
            .custom_response()
            .unwrap();
        assert_eq!(response.status, 503);
        let received = decode_attempt(&response.body, 503, response.content_type).unwrap();
        assert_eq!(received, attempt);
        let cleanup = RepositoryApiError::from_removal_attempt(received)
            .custom_response()
            .unwrap();
        assert_eq!(cleanup.body, response.body);
        let mut wire: Value = serde_json::from_slice(&response.body).unwrap();
        wire["yoi_failure"]["context"]["operations"][0]["stage"] = json!("prepare");
        assert!(
            decode_attempt(
                &serde_json::to_vec(&wire).unwrap(),
                503,
                response.content_type
            )
            .is_none()
        );
    }

    #[test]
    fn lookup_store_and_simple_rejections_are_not_staged_conflicts() {
        use RuntimeControlCause as C;
        let lookup = RemovalLookup::new(C::ExecutionRejected);
        let response = problem(lookup);
        assert_eq!(
            decode(&response.body, response.status, response.content_type),
            Some(lookup)
        );
        assert!(decode_attempt(&response.body, response.status, response.content_type).is_none());

        for (cause, status) in [
            (C::RemovalHeld, 409),
            (C::RemovalStoreUnavailable, 503),
            (C::RemovalManagedWorkdirConflict, 409),
        ] {
            let response = runtime_api::control_failure::control_problem(cause).unwrap();
            assert_eq!(response.status, status);
            assert!(decode(&response.body, status, response.content_type).is_none());
            assert!(decode_attempt(&response.body, status, response.content_type).is_none());
            if cause == C::RemovalStoreUnavailable {
                let wire: Value = serde_json::from_slice(&response.body).unwrap();
                assert_eq!(wire["yoi_failure"]["details"], "removal_store_unavailable");
                assert_eq!(wire["yoi_failure"]["category"], "dependency");
                assert_eq!(wire["yoi_failure"]["context"]["operations"], json!([]));
            }
        }
    }

    #[test]
    fn conflict_context_and_prose_cannot_replace_the_owner_cause() {
        let response = attempt_problem(conflict(RemovalConflictStage::Prepare));
        let mut wire: Value = serde_json::from_slice(&response.body).unwrap();
        let failure = &mut wire["yoi_failure"];
        failure["reason"] = json!("removal_held");
        failure["details"] = json!("removal_held");
        let body = serde_json::to_vec(&wire).unwrap();
        assert!(decode_attempt(&body, 409, response.content_type).is_none());
    }

    #[test]
    fn removal_conflict_rejects_inconsistent_or_noncanonical_evidence() {
        let response = attempt_problem(conflict(RemovalConflictStage::Detach));
        assert!(decode_attempt(&response.body, 503, response.content_type).is_none());
        assert!(decode_attempt(&response.body, 409, "application/json").is_none());
        let wire: Value = serde_json::from_slice(&response.body).unwrap();
        for (path, invalid) in [
            ("operations/0/operation", json!("worker_target")),
            ("operations/0/stage", json!("target_lookup")),
            (
                "operations/0/operation_ref",
                json!("wro_0123456789abcdef0123456789abcdeF"),
            ),
            ("operations/0/operation_ref", json!("wro_0123")),
            ("operations/1/stage", json!("prepare")),
            (
                "operations/1/operation_ref",
                json!("01968f08-2122-4000-8000-000000000001"),
            ),
            (
                "operations/1/operation_ref",
                json!("01968F08-2122-7000-8000-000000000001"),
            ),
            ("correlation", json!("01968f08-2122-7000-0000-000000000002")),
            (
                "diagnostics",
                json!([{"code":"extra", "explanation":"private"}]),
            ),
            ("supplementary_omitted", json!(true)),
        ] {
            let mut altered = wire.clone();
            *altered["yoi_failure"]["context"]
                .pointer_mut(&format!("/{path}"))
                .unwrap() = invalid;
            assert!(
                decode_attempt(
                    &serde_json::to_vec(&altered).unwrap(),
                    409,
                    response.content_type
                )
                .is_none(),
                "accepted {path}"
            );
        }
        let mut altered = wire;
        altered["yoi_failure"]["context"]["operations"][1]["binding"] = json!("private");
        assert!(
            decode_attempt(
                &serde_json::to_vec(&altered).unwrap(),
                409,
                response.content_type
            )
            .is_none()
        );
    }

    #[test]
    fn invalid_local_removal_identifier_is_not_disclosed() {
        let mut invalid = conflict(RemovalConflictStage::Prepare);
        invalid.operation_id = "private/path".to_owned();
        let response = attempt_problem(invalid);
        assert_eq!(response.status, 500);
        assert!(
            !std::str::from_utf8(&response.body)
                .unwrap()
                .contains("private/path")
        );
    }
}
