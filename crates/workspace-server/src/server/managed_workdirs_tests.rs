use super::*;
use crate::hosts::{
    RuntimeAttachmentOperationResponse, RuntimeOperationResponse, RuntimeOperationStatus,
};
use server_api::worker_workdirs::{ManagedWorkerWorkdirDesired, ManagedWorkerWorkdirTarget};

fn mutation() -> Mutation {
    Mutation {
        operation_id: "operation".into(),
        target: ManagedWorkerWorkdirTarget {
            runtime_id: "runtime".into(),
            worker_id: "00000000-0000-7000-8000-000000000001".into(),
        },
        alias: "source".into(),
        expected_connection: None,
        desired: Some(ManagedWorkerWorkdirDesired {
            working_directory_id: "workdir".into(),
            capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
        }),
    }
}

fn child(request: &Mutation) -> RuntimeRequest {
    RuntimeRequest {
        request_id: child_operation_id("workspace", "host-source", &request.operation_id),
        expected_generation: "generation-1".into(),
        logical_workdir_attachments: request
            .desired
            .as_ref()
            .map(|desired| runtime_api::LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new(request.alias.clone()).unwrap(),
                working_directory_id: desired.working_directory_id.clone(),
                capabilities: desired.capabilities,
            })
            .into_iter()
            .collect(),
    }
}

fn connection() -> Connection {
    Connection {
        connection_id: "connection-1".into(),
        working_directory_id: "workdir".into(),
        capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
    }
}

#[test]
fn host_child_identity_is_stable_and_scoped_without_tuple_delimiter_collisions() {
    let id = child_operation_id("workspace", "host-source", "operation");
    assert_eq!(
        id,
        child_operation_id("workspace", "host-source", "operation")
    );
    assert_ne!(
        id,
        child_operation_id("workspace", "other-source", "operation")
    );
    assert_ne!(
        id,
        child_operation_id("other-workspace", "host-source", "operation")
    );
    assert_ne!(
        child_operation_id("a:b", "c", "d"),
        child_operation_id("a", "b:c", "d")
    );
    assert!(id.len() < 128);
    let a = WorkerOperationContext::WorkerControl {
        controller: RuntimeWorkerRef::new("a:b", "c"),
    };
    let b = WorkerOperationContext::WorkerControl {
        controller: RuntimeWorkerRef::new("a", "b:c"),
    };
    assert_ne!(source_namespace(&a), source_namespace(&b));
}

#[test]
fn management_receipt_namespace_follows_authenticated_subject_not_body_incarnation() {
    // Namespace construction only; the caller obtains the Subject from the live
    // singleton authority and reauthorizes target control before using it.
    let first = WorkerOperationContext::WorkerControl {
        controller: RuntimeWorkerRef::new("runtime-a", "body-a"),
    };
    let replacement = WorkerOperationContext::WorkerControl {
        controller: RuntimeWorkerRef::new("runtime-b", "body-b"),
    };
    let namespace = operation_namespace("workspace", &first, Some("subject"));
    assert_eq!(
        namespace,
        operation_namespace("workspace", &replacement, Some("subject"))
    );
    assert_ne!(
        namespace,
        operation_namespace("workspace", &replacement, Some("other-subject"))
    );
    assert_ne!(
        namespace,
        operation_namespace("other-workspace", &replacement, Some("subject"))
    );
    assert_ne!(
        namespace,
        operation_namespace("workspace", &replacement, None)
    );
    assert_ne!(
        operation_namespace("workspace", &first, None),
        operation_namespace("workspace", &replacement, None)
    );
    assert_eq!(
        child_operation_id("workspace", &namespace, "operation"),
        child_operation_id(
            "workspace",
            &operation_namespace("workspace", &replacement, Some("subject")),
            "operation"
        ),
    );
}

#[test]
fn compare_connection_requires_full_observation_and_detects_same_alias_aba() {
    let mut request = mutation();
    assert!(check_expected_connection(&request, None).is_ok());
    let mut link = WorkerWorkdirLinkRecord {
        workspace_id: "workspace".into(),
        worker: RuntimeWorkerRef::new(&request.target.runtime_id, &request.target.worker_id),
        alias: request.alias.clone(),
        connection_id: "connection-1".into(),
        workdir_id: "workdir".into(),
        capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
        linked_at: "now".into(),
        unlinked_at: None,
    };
    assert!(check_expected_connection(&request, Some(&link)).is_err());
    request.expected_connection = Some(connection());
    assert!(check_expected_connection(&request, Some(&link)).is_ok());
    assert!(check_expected_connection(&request, None).is_err());
    link.connection_id = "connection-2".into();
    assert!(check_expected_connection(&request, Some(&link)).is_err());
    link.connection_id = "connection-1".into();
    link.capabilities = workdir::WorkdirSessionCapabilities::ALL;
    assert!(check_expected_connection(&request, Some(&link)).is_err());
    link.capabilities = workdir::WorkdirSessionCapabilities::READ_ONLY;
    link.workdir_id = "other-workdir".into();
    assert!(check_expected_connection(&request, Some(&link)).is_err());
}

#[test]
fn runtime_child_must_preserve_requested_alias_workdir_and_capabilities_exactly() {
    let request = mutation();
    let plan = child(&request);
    assert!(validate_child(&request, &plan.request_id, &plan).is_ok());
    let mut changed = plan.clone();
    changed.logical_workdir_attachments[0].capabilities = workdir::WorkdirSessionCapabilities::ALL;
    assert!(validate_child(&request, &plan.request_id, &changed).is_err());
    changed = plan.clone();
    changed
        .logical_workdir_attachments
        .push(changed.logical_workdir_attachments[0].clone());
    assert!(validate_child(&request, &plan.request_id, &changed).is_err());
    changed = plan.clone();
    changed.expected_generation.clear();
    assert!(validate_child(&request, &plan.request_id, &changed).is_err());
    changed = plan.clone();
    changed.request_id = "other-owner".into();
    assert!(validate_child(&request, &plan.request_id, &changed).is_err());
    let mut disconnect = request;
    disconnect.desired = None;
    assert!(validate_child(&disconnect, &plan.request_id, &plan).is_err());
    changed = child(&disconnect);
    assert!(validate_child(&disconnect, &changed.request_id, &changed).is_ok());
}

#[test]
fn receipt_is_exact_historical_evidence_not_set_equality() {
    let request = mutation();
    let child = child(&request);
    let worker = RuntimeWorkerRef::new(&request.target.runtime_id, &request.target.worker_id);
    let mut receipt = RuntimeReceipt {
        worker_ref: runtime_api::WorkerRef {
            worker_id: request.target.worker_id.parse().unwrap(),
        },
        request: child.clone(),
        resulting_generation: "generation-2".into(),
    };
    assert!(valid_receipt(&worker, &child, &receipt));
    receipt.request.request_id = "other-operation".into();
    assert!(!valid_receipt(&worker, &child, &receipt));
    receipt.request = child.clone();
    receipt.resulting_generation = child.expected_generation.clone();
    assert!(!valid_receipt(&worker, &child, &receipt));
}

#[test]
fn transport_accepted_without_receipt_and_unknown_are_never_applied_or_failed() {
    for status in [
        RuntimeOperationStatus::Accepted,
        RuntimeOperationStatus::Unknown,
    ] {
        let evidence = dispatch_evidence(RuntimeAttachmentOperationResponse {
            response: RuntimeOperationResponse {
                status,
                cause: None,
                worker: None,
                diagnostics: Vec::new(),
            },
            receipt: None,
        });
        assert!(matches!(evidence, RuntimeEvidence::Unconfirmed(_)));
    }
    for status in [
        RuntimeOperationStatus::Rejected,
        RuntimeOperationStatus::Unsupported,
    ] {
        let evidence = dispatch_evidence(RuntimeAttachmentOperationResponse {
            response: RuntimeOperationResponse {
                status,
                cause: None,
                worker: None,
                diagnostics: Vec::new(),
            },
            receipt: None,
        });
        assert!(matches!(evidence, RuntimeEvidence::Rejected(_)));
    }
}

#[test]
fn connection_projection_must_match_requested_widening_not_old_capability_intersection() {
    let mut request = mutation();
    request.desired.as_mut().unwrap().capabilities = workdir::WorkdirSessionCapabilities::ALL;
    assert!(!connection_matches(&request, &Some(connection())));
    let mut widened = connection();
    widened.capabilities = workdir::WorkdirSessionCapabilities::ALL;
    assert!(connection_matches(&request, &Some(widened)));
    request.desired = None;
    assert!(connection_matches(&request, &None));
    assert!(!connection_matches(&request, &Some(connection())));
}

#[test]
fn invalid_public_identity_never_reaches_operation_acceptance() {
    for id in ["", " op", "op\n", &"x".repeat(513)] {
        let mut request = mutation();
        request.operation_id = id.into();
        assert!(validate_request(&request).is_err());
    }
    let mut request = mutation();
    request.alias = "../source".into();
    assert!(validate_request(&request).is_err());
}
