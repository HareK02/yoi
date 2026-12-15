use serde_json::json;
use server_api::{
    SubjektivSubjectDeleteRequest, SubjektivSubjectDeleteResponse, SubjektivSubjectState,
};

#[test]
fn subject_delete_api_replaces_retire_and_requires_operation_identity() {
    let document: serde_json::Value = serde_json::from_str(
        &server_api::canonical_openapi_document()
            .unwrap()
            .to_json()
            .unwrap(),
    )
    .unwrap();
    let paths = &document["paths"];
    assert!(
        paths
            .get("/api/w/{workspace_id}/subjektiv/subjects/{subject_id}/retire")
            .is_none()
    );
    let operation = &paths["/api/w/{workspace_id}/subjektiv/subjects/{subject_id}"]["delete"];
    assert_eq!(operation["operationId"], "subjektiv_subject_delete");
    assert_eq!(operation["requestBody"]["required"], true);
    assert!(serde_json::from_value::<SubjektivSubjectDeleteRequest>(json!({})).is_err());
    assert!(
        serde_json::from_value::<SubjektivSubjectDeleteRequest>(
            json!({"operation_id":"op", "force":true})
        )
        .is_err()
    );
    for completed in [false, true] {
        let response = SubjektivSubjectDeleteResponse {
            subject_id: "subject".into(),
            operation_id: "op".into(),
            completed,
            removal_lookup: None,
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            json!({"subject_id":"subject", "operation_id":"op", "completed":completed})
        );
    }
}

#[test]
fn old_subject_state_is_explicit_saved_compatibility_not_a_new_operation() {
    let state: SubjektivSubjectState = serde_json::from_value(json!("retired")).unwrap();
    assert_eq!(state, SubjektivSubjectState::LegacyRetired);
    assert_eq!(serde_json::to_value(state).unwrap(), json!("retired"));
}

#[test]
fn pending_subject_delete_response_preserves_lookup_without_child_identity() {
    use protocol::control_failure::RuntimeControlCause;
    use server_api::SubjectRemovalLookup;

    let reference = "019b0012-9cab-7fff-9d33-9a33bd103abb";
    let response = SubjektivSubjectDeleteResponse {
        subject_id: "subject".into(),
        operation_id: "op".into(),
        completed: false,
        removal_lookup: Some(SubjectRemovalLookup::TargetLookup {
            cause: RuntimeControlCause::InvalidResponse,
            correlation: reference.into(),
        }),
    };
    let wire = json!({"subject_id":"subject", "operation_id":"op", "completed":false,
        "removal_lookup":{"stage":"target_lookup","cause":"invalid_response","correlation":reference}});
    assert_eq!(serde_json::to_value(&response).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<SubjektivSubjectDeleteResponse>(wire).unwrap(),
        response
    );
}
