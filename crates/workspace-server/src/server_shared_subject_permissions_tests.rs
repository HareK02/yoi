// Production Subject creation/connection, ordinary Ticket mention, notification
// delivery authorization, Runtime admission and subsequent reads. Only the Runtime
// Controller/model is substituted by the recording backend; acceptance is not work.
use super::*;

#[tokio::test]
async fn shared_subject_set_allows_ticket_reads_and_mentions_without_id_enrollment() {
    use server_api::authorization::{
        OperationAuthorizationRequest, PermissionResource, SubjectPolicySource,
    };
    use session_store::WorkerMetadataStore;
    let dir = tempfile::tempdir().unwrap();
    init_clean_git_workspace(dir.path());
    let (mut api, execution) = subject_test_api_with_recording_backend(dir.path()).await;
    configure_runtime_request_auth(
        &mut api,
        &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
        EMBEDDED_WORKER_RUNTIME_ID,
    );
    let subjects = open_subjektiv_store(&api).unwrap();
    let (_, Json(created)) = scoped_create_subjektiv_subject(
        State(api.clone()),
        AxumPath(ScopedWorkspacePath {
            workspace_id: TEST_WORKSPACE_ID.into(),
        }),
        Extension(test_owner_actor()),
        Json(server_api::SubjektivSubjectCreateRequest {
            operation_id: "create-shared-set-recipient".into(),
            role: "shared-set-recipient".into(),
            behavior_md: "Read the Ticket when mentioned.".into(),
        }),
    )
    .await
    .unwrap();
    let subject = subjects.subject(&created.id).unwrap().unwrap();
    let policy = match subjects
        .subject_policy_source(&subject.id)
        .unwrap()
        .unwrap()
    {
        SubjectPolicySource::Feature(policy) => policy,
        _ => panic!("new Subjects must save the shared policy, not a fixed scoped copy"),
    };
    assert_eq!(
        policy.execution,
        server_api::authorization::subject_default_permission_assignment()
    );
    assert_eq!(
        policy.delegation,
        server_api::authorization::subject_default_delegation_assignment()
    );
    assert!(policy.legacy_constraints.is_none());
    let body = create_test_subject_body(&api, EMBEDDED_WORKER_RUNTIME_ID, &subject.id).await;

    // The recording Runtime substitutes Controller startup; attach real canonical
    // pending Session metadata and writer identity without altering policy.
    let name = format!("worker-runtime-{}", body.worker_id);
    let aggregate = session_store::worker_metadata::WorkerAggregateStore::new(
        api.config
            .embedded_runtime_store_root
            .join("workers")
            .join(&body.worker_id),
        &name,
    )
    .unwrap();
    let mut metadata = aggregate
        .read_read_only()
        .unwrap()
        .unwrap_or_else(|| session_store::WorkerMetadata::new(&name, None));
    let session = metadata
        .active
        .as_ref()
        .map(|active| active.session_id)
        .unwrap_or_else(session_store::new_session_id);
    metadata.active = Some(session_store::WorkerActiveSegmentRef::pending_segment(
        session,
    ));
    aggregate
        .write(&metadata.with_workspace_id(api.workspace_id()))
        .unwrap();
    subjektiv_journal::bind_host_session(
        &api,
        crate::subjektiv::SubjectSessionAttribution::new(
            &subject.id,
            &body.runtime_id,
            &body.worker_id,
            session.to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    for operation in ["chat.read", "chat.send"] {
        subject_authorization::authorize(
            &api,
            &body,
            &OperationAuthorizationRequest {
                operation: operation.into(),
                resource: PermissionResource::Subject {
                    workspace_id: api.workspace_id().into(),
                    subject_id: subject.id.clone(),
                },
            },
        )
        .unwrap();
    }
    let ticket = browser_ticket_backend(&api)
        .unwrap()
        .create(ticket::NewTicket::new(
            "Created after Subject permission enrollment",
        ))
        .unwrap();
    let read = |workspace_id: &str| {
        subject_authorization::authorize(
            &api,
            &body,
            &OperationAuthorizationRequest {
                operation: "ticket.read".into(),
                resource: PermissionResource::Ticket {
                    workspace_id: workspace_id.into(),
                    ticket_id: ticket.id.clone(),
                },
            },
        )
    };
    // Reading a new Ticket does not require a mention. Conversely, shared
    // permissions never authorize the same ID in another Workspace.
    read(api.workspace_id()).unwrap();
    assert!(matches!(
        read("other-workspace").unwrap_err().error,
        Error::WorkspacePermissionDenied(_)
    ));

    let app = build_router(api.clone());
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{}", ticket.id);
    let token = seed_test_owner_api_token(&api, "shared-set-owner");
    let post = request_json_authenticated(
        app.clone(),
        "POST",
        &format!("{path}/conversation-comments"),
        Some(json!({
            "operation_key": "shared-set-mention",
            "body": "Please read the new Ticket.",
            "mentions": [{"kind":"subject", "subject_id":subject.id}],
            "reply_to": null
        })),
        &token,
        StatusCode::OK,
    )
    .await;
    let event_ref = post["event_ref"].as_str().unwrap();
    let inputs = execution.take_inputs();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].0.worker_id.to_string(), body.worker_id);
    assert!(inputs[0].1.contains(event_ref));

    let request = runtime_source_request(
        &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
        Some(&body.worker_id),
        "POST",
        &format!("{path}/show"),
        b"{}".to_vec(),
    );
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let detail: server_api::TicketDetail = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(detail.id, ticket.id);
    assert!(
        detail
            .events
            .iter()
            .any(|event| event.event_ref == event_ref)
    );
    assert_eq!(
        subjects.subject_policy_source(&subject.id).unwrap(),
        Some(SubjectPolicySource::Feature(policy))
    );
    assert_eq!(
        browser_ticket_backend(&api)
            .unwrap()
            .show(TicketIdOrSlug::Id(ticket.id))
            .unwrap()
            .meta
            .workflow_state,
        TicketState::Open
    );
}
