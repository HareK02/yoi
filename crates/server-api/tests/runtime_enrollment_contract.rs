use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use server_api::{
    RuntimeEnrollment, RuntimeEnrollmentDecision, RuntimeEnrollmentDecisionRequest,
    RuntimeEnrollmentIntent, RuntimeEnrollmentListResponse, RuntimeEnrollmentState,
    RuntimePublicIdentityBundle, SignedRuntimeEnrollmentRequest, runtime_enrollment_id,
    runtime_enrollment_signing_bytes,
};

const INTENT_JSON: &str = r#"{"requested_at":"2026-09-01T12:00:00Z","workspace_id":"workspace-test","workspace_key_id":"key-test","public_bundle":{"identity_id":"runtime-test","public_key":"public-key"},"endpoint":"https://runtime.example.test","display_name":null}"#;

fn intent() -> RuntimeEnrollmentIntent {
    RuntimeEnrollmentIntent {
        requested_at: "2026-09-01T12:00:00Z".into(),
        workspace_id: "workspace-test".into(),
        workspace_key_id: "key-test".into(),
        public_bundle: RuntimePublicIdentityBundle {
            identity_id: "runtime-test".into(),
            public_key: "public-key".into(),
        },
        endpoint: "https://runtime.example.test".into(),
        display_name: None,
    }
}

#[test]
fn signing_bytes_are_domain_separated_typed_tuple_with_explicit_null() {
    let intent = intent();
    assert_eq!(serde_json::to_string(&intent).unwrap(), INTENT_JSON);
    let expected = format!("yoi.runtime.enrollment.v1\0[{INTENT_JSON},-1,9223372036854775807]");
    assert_eq!(
        runtime_enrollment_signing_bytes(&intent, -1, i64::MAX),
        expected.as_bytes()
    );
    assert_ne!(
        runtime_enrollment_signing_bytes(&intent, -1, i64::MAX),
        runtime_enrollment_signing_bytes(&intent, 0, i64::MAX)
    );
    assert_ne!(
        runtime_enrollment_signing_bytes(&intent, -1, i64::MAX),
        runtime_enrollment_signing_bytes(&intent, -1, i64::MAX - 1)
    );

    // Incoming object key order is irrelevant: canonicalization uses the typed struct.
    let reordered: RuntimeEnrollmentIntent = serde_json::from_value(json!({
        "requested_at": "2026-09-01T12:00:00Z",
        "display_name": null,
        "endpoint": "https://runtime.example.test",
        "public_bundle": {"public_key": "public-key", "identity_id": "runtime-test"},
        "workspace_key_id": "key-test",
        "workspace_id": "workspace-test"
    }))
    .unwrap();
    assert_eq!(
        runtime_enrollment_signing_bytes(&reordered, -1, i64::MAX),
        expected.as_bytes()
    );
    assert_eq!(
        runtime_enrollment_id(&intent),
        runtime_enrollment_id(&reordered)
    );

    let mut omitted_name = serde_json::to_value(&intent).unwrap();
    omitted_name.as_object_mut().unwrap().remove("display_name");
    let omitted_name: RuntimeEnrollmentIntent = serde_json::from_value(omitted_name).unwrap();
    assert_eq!(serde_json::to_string(&omitted_name).unwrap(), INTENT_JSON);
}

#[test]
fn enrollment_id_has_a_fixed_sha256_vector_and_binds_every_intent_field() {
    let original = intent();
    let id = runtime_enrollment_id(&original);
    // Independently computed SHA-256(domain || INTENT_JSON), without timestamps.
    assert_eq!(
        id,
        "b8fe48c6ccd9822c7574dbf7f374d711a28d87087714dbf60ebc8c9bcb28bc25"
    );
    let mut variants = vec![original.clone(); 7];
    variants[6].requested_at.push('2');
    variants[0].workspace_id.push('2');
    variants[1].workspace_key_id.push('2');
    variants[2].public_bundle.identity_id.push('2');
    variants[3].public_bundle.public_key.push('2');
    variants[4].endpoint.push('/');
    variants[5].display_name = Some("Runtime \"東京\"\n".into());
    for changed in variants {
        assert_ne!(runtime_enrollment_id(&changed), id);
        assert_ne!(
            runtime_enrollment_signing_bytes(&changed, 1, 2),
            runtime_enrollment_signing_bytes(&original, 1, 2)
        );
    }
}

fn assert_closed_roundtrip<T: DeserializeOwned + Serialize>(value: Value) {
    let parsed: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), value);
    let mut unknown = value;
    unknown["unexpected"] = json!(true);
    assert!(serde_json::from_value::<T>(unknown).is_err());
}

#[test]
fn enrollment_dtos_roundtrip_and_reject_unknown_fields() {
    let intent = serde_json::to_value(intent()).unwrap();
    assert_closed_roundtrip::<RuntimeEnrollmentIntent>(intent.clone());
    let signed = json!({
        "intent": intent,
        "issued_at_unix": 0,
        "expires_at_unix": 9_007_199_254_740_991_i64,
        "signature": "signature"
    });
    assert_closed_roundtrip::<SignedRuntimeEnrollmentRequest>(signed.clone());
    let pending = json!({
        "enrollment_id": "enrollment",
        "intent": intent,
        "state": "pending",
        "binding_id": null,
        "binding_current": false,
        "connection_test": null
    });
    assert_closed_roundtrip::<RuntimeEnrollment>(pending.clone());
    assert_closed_roundtrip::<RuntimeEnrollmentListResponse>(json!({"items": [pending]}));
    assert_closed_roundtrip::<RuntimeEnrollmentListResponse>(json!({"items": []}));
    assert_closed_roundtrip::<RuntimeEnrollmentDecisionRequest>(json!({"decision": "approve"}));
    assert_closed_roundtrip::<RuntimeEnrollmentDecisionRequest>(json!({"decision": "reject"}));

    let mut nested_unknown = signed.clone();
    nested_unknown["intent"]["unexpected"] = json!(true);
    assert!(serde_json::from_value::<SignedRuntimeEnrollmentRequest>(nested_unknown).is_err());
    let mut nested_unknown = signed;
    nested_unknown["intent"]["public_bundle"]["private_key"] = json!("forbidden");
    assert!(serde_json::from_value::<SignedRuntimeEnrollmentRequest>(nested_unknown).is_err());
}

#[test]
fn enrollment_wire_timestamps_reject_unsafe_or_negative_integers() {
    for field in ["issued_at_unix", "expires_at_unix"] {
        for invalid in [-1, i64::MAX] {
            let mut value = json!({"intent": intent(), "issued_at_unix": 1, "expires_at_unix": 2, "signature": "proof"});
            value[field] = json!(invalid);
            assert!(serde_json::from_value::<SignedRuntimeEnrollmentRequest>(value).is_err());
        }
    }
    let invalid = SignedRuntimeEnrollmentRequest {
        intent: intent(),
        issued_at_unix: -1,
        expires_at_unix: 1,
        signature: "proof".into(),
    };
    assert!(serde_json::to_value(invalid).is_err());
}

#[test]
fn enrollment_retains_binding_and_connection_test_observation() {
    let approved = json!({
        "enrollment_id": "enrollment",
        "intent": intent(),
        "state": "approved",
        "binding_id": "binding",
        "binding_current": true,
        "connection_test": {
            "workspace_id": "workspace-test",
            "runtime_id": "runtime-test",
            "binding_id": "binding",
            "checked_at": "2026-09-01T12:00:00Z",
            "status": "compatible",
            "failure_kind": null,
            "expected_protocol_version": 1,
            "actual_protocol_version": 1,
            "diagnostics": []
        }
    });
    assert_closed_roundtrip::<RuntimeEnrollment>(approved.clone());
    let mut partial = approved.clone();
    partial["connection_test"] = json!(null);
    partial["follow_up"] = json!("binding_observation_unavailable");
    assert_closed_roundtrip::<RuntimeEnrollment>(partial.clone());
    partial["follow_up"] = json!("unspecified_follow_up");
    assert!(serde_json::from_value::<RuntimeEnrollment>(partial).is_err());
    let mut unknown = approved;
    unknown["connection_test"]["unexpected"] = json!(true);
    assert!(serde_json::from_value::<RuntimeEnrollment>(unknown).is_err());
}

#[test]
fn enrollment_enums_use_only_the_requested_snake_case_values() {
    for (state, wire) in [
        (RuntimeEnrollmentState::Expired, "expired"),
        (RuntimeEnrollmentState::Pending, "pending"),
        (RuntimeEnrollmentState::Approved, "approved"),
        (RuntimeEnrollmentState::Rejected, "rejected"),
    ] {
        assert_eq!(serde_json::to_value(state).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<RuntimeEnrollmentState>(json!(wire)).unwrap(),
            state
        );
    }
    for (decision, wire) in [
        (RuntimeEnrollmentDecision::Approve, "approve"),
        (RuntimeEnrollmentDecision::Reject, "reject"),
    ] {
        assert_eq!(serde_json::to_value(decision).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<RuntimeEnrollmentDecision>(json!(wire)).unwrap(),
            decision
        );
    }
    for invalid in ["Pending", "Approve", "approved", "unknown"] {
        assert!(serde_json::from_value::<RuntimeEnrollmentDecision>(json!(invalid)).is_err());
    }
    for invalid in ["Pending", "approve", "unknown"] {
        assert!(serde_json::from_value::<RuntimeEnrollmentState>(json!(invalid)).is_err());
    }
    assert!(serde_json::from_value::<RuntimeEnrollmentDecisionRequest>(json!({})).is_err());
}

#[test]
fn enrollment_schema_is_closed_and_display_name_is_nullable() {
    let schema = serde_json::to_value(schemars::schema_for!(RuntimeEnrollmentIntent)).unwrap();
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(
        schema["properties"]["display_name"]["type"],
        json!(["string", "null"])
    );
    for schema in [
        serde_json::to_value(schemars::schema_for!(SignedRuntimeEnrollmentRequest)).unwrap(),
        serde_json::to_value(schemars::schema_for!(RuntimeEnrollment)).unwrap(),
        serde_json::to_value(schemars::schema_for!(RuntimeEnrollmentListResponse)).unwrap(),
        serde_json::to_value(schemars::schema_for!(RuntimeEnrollmentDecisionRequest)).unwrap(),
    ] {
        assert_eq!(schema["additionalProperties"], false);
    }
}

#[cfg(feature = "typescript")]
#[test]
fn enrollment_typescript_derives_preserve_nullable_and_enum_contracts() {
    use ts_rs::TS;

    let config = ts_rs::Config::default();
    assert!(RuntimeEnrollmentIntent::decl(&config).contains("display_name: string | null"));
    assert!(
        SignedRuntimeEnrollmentRequest::decl(&config).contains("intent: RuntimeEnrollmentIntent")
    );
    assert!(
        RuntimeEnrollment::decl(&config)
            .contains("connection_test: RuntimeConnectionTestResponse | null")
    );
    assert!(RuntimeEnrollmentListResponse::decl(&config).contains("RuntimeEnrollment"));
    assert!(
        RuntimeEnrollmentDecisionRequest::decl(&config)
            .contains("decision: RuntimeEnrollmentDecision")
    );
    assert!(
        RuntimeEnrollmentState::decl(&config)
            .contains(r#""expired" | "pending" | "approved" | "rejected""#)
    );
    assert!(RuntimeEnrollmentDecision::decl(&config).contains(r#""approve" | "reject""#));
}

#[test]
fn canonical_enrollment_operations_keep_proof_and_owner_decisions_separate() {
    let canonical = server_api::canonical_openapi_document()
        .unwrap()
        .to_json()
        .unwrap();
    let document: Value = serde_json::from_str(&canonical).unwrap();
    for (path, method, id, request, response, owner) in [
        (
            "/api/w/{workspace_id}/runtime-enrollment/identity",
            "get",
            "runtime_enrollment_identity",
            None,
            "WorkspacePublicIdentityBundle",
            false,
        ),
        (
            "/api/w/{workspace_id}/runtime-enrollment",
            "post",
            "runtime_enrollment_submit",
            Some("SignedRuntimeEnrollmentRequest"),
            "RuntimeEnrollment",
            false,
        ),
        (
            "/api/w/{workspace_id}/runtime-enrollment/status",
            "post",
            "runtime_enrollment_status",
            Some("SignedRuntimeEnrollmentRequest"),
            "RuntimeEnrollment",
            false,
        ),
        (
            "/api/w/{workspace_id}/runtime-enrollments",
            "get",
            "runtime_enrollment_list",
            None,
            "RuntimeEnrollmentListResponse",
            true,
        ),
        (
            "/api/w/{workspace_id}/runtime-enrollments/{enrollment_id}/decision",
            "post",
            "runtime_enrollment_decide",
            Some("RuntimeEnrollmentDecisionRequest"),
            "RuntimeEnrollment",
            true,
        ),
    ] {
        let operation = &document["paths"][path][method];
        assert_eq!(operation["operationId"], id);
        assert_eq!(
            operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            format!("#/components/schemas/{response}")
        );
        match request {
            Some(request) => assert_eq!(
                operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
                format!("#/components/schemas/{request}")
            ),
            None => assert!(operation.get("requestBody").is_none()),
        }
        if owner {
            assert_eq!(
                operation["security"],
                json!([{"bearerAuth": []}, {"browserSession": []}])
            );
        } else {
            assert!(operation.get("security").is_none());
        }
    }
    // The established owner-only authenticated-copy endpoint is not the discovery route.
    assert!(
        document["paths"]["/api/w/{workspace_id}/settings/signing-identity"]["get"]["security"]
            .is_array()
    );
    let generated =
        server_api::repository_openapi_typescript::generate_runtime_typescript(&canonical).unwrap();
    for exported in [
        "RuntimeEnrollment",
        "RuntimeEnrollmentIntent",
        "RuntimeEnrollmentListResponse",
        "RuntimeEnrollmentDecision",
        "RuntimeEnrollmentDecisionRequest",
    ] {
        assert!(
            generated.contains(&format!("export type {exported} =")),
            "missing generated enrollment closure: {exported}"
        );
    }
}
