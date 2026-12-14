// Exercise the installed Tool through the signed Ticket router fixture above.
// No existing participant, assignment or model execution is needed for discovery.
use super::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_search_pages_namesakes_and_passes_exact_identities_to_comments() {
    let dir = tempfile::tempdir().unwrap();
    let (api, _, identity, source, ticket) = tracking_fixture(dir.path()).await;
    let subject = current_assignment_subject_source(&api, &source).unwrap();
    set_test_subject_policy_as_owner(
        &api,
        &subject,
        server_api::authorization::subject_default_permission_assignment(),
        Default::default(),
    );
    for suffix in ["directory-a", "directory-b", "outside"] {
        seed_test_api_token(api.store.as_ref(), suffix);
        if suffix != "outside" {
            seed_test_workspace_member(&api, suffix).await;
        }
    }
    let store = open_subjektiv_store(&api).unwrap();
    // A prefiltered first page must not masquerade as the whole directory.
    let mut preceding = Vec::new();
    for _ in 0..201 {
        preceding.push(
            store
                .create_subject(crate::subjektiv::SubjectRole::new("unrelated").unwrap())
                .unwrap()
                .id,
        );
    }
    let other = store
        .create_subject_with_behavior(
            crate::subjektiv::SubjectRole::new("Test User").unwrap(),
            "private-behavior".into(),
        )
        .unwrap();
    assert!(preceding.iter().all(|id| id < &other.id));
    set_test_subject_policy_as_owner(
        &api,
        &other.id,
        server_api::authorization::subject_default_permission_assignment(),
        Default::default(),
    );
    let backend = browser_ticket_backend(&api).unwrap();
    let before = backend.show(ticket.clone().into()).unwrap();
    assert!(ticket::ticket_conversation_members(&before).is_empty());
    let client = ticket_client(&api, identity, &source);
    let surface = TicketSurface::new(dir.path(), client.clone(), false).await;
    let search = |input| surface.call("WorkspaceIdentitySearch", input, context("search"));
    let mut cursor = Value::Null;
    let mut identities = Vec::new();
    for _ in 0..6 {
        let page = search(json!({"query":"test USER","limit":1,"cursor":cursor}))
            .await
            .unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        let row = &page["items"][0];
        assert_eq!(row["display_name"], "Test User");
        assert_eq!(row.as_object().unwrap().len(), 2);
        identities.push(row["identity"].clone());
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
        assert!(
            search(json!({"cursor":cursor,"query":"other"}))
                .await
                .is_err()
        );
    }
    assert!(cursor.is_null());
    let user = json!({"kind":"user","account_id":"account-directory-b"});
    let recipient = json!({"kind":"subject","subject_id":other.id});
    for id in [
        &user,
        &recipient,
        &json!({"kind":"user","account_id":"account-directory-a"}),
    ] {
        assert_eq!(identities.iter().filter(|item| *item == id).count(), 1);
    }
    for query in [
        json!({"query":"account-outside"}),
        json!({"query":"private-behavior"}),
        json!({"query":other.id,"kind":"user"}),
    ] {
        assert_eq!(
            search(query).await.unwrap(),
            json!({"items":[],"next_cursor":null})
        );
    }
    let by_id = search(json!({"query":other.id,"kind":"subject"}))
        .await
        .unwrap();
    assert_eq!(by_id["items"][0]["identity"], recipient);
    assert_eq!(backend.show(ticket.clone().into()).unwrap(), before);
    let mentions: Vec<_> = identities
        .into_iter()
        .filter(|id| id == &user || id == &recipient)
        .collect();
    let posted = surface.call("TicketComment",json!({"ticket":ticket,"operation_key":"mention-search-result","body":"Hello","mentions":mentions}),context("mention")).await.unwrap();
    assert_eq!(posted["receipt"]["mentions"], json!(mentions));
    let saved = backend.show(ticket.clone().into()).unwrap();
    assert_eq!(
        json!(ticket::ticket_comment_mentions(
            saved.events.last().unwrap()
        )),
        json!(mentions)
    );
    for wrong in [
        json!({"kind":"subject","subject_id":"account-directory-b"}),
        json!({"kind":"user","account_id":"account-outside"}),
    ] {
        assert!(surface.call("TicketComment",json!({"ticket":ticket,"operation_key":"invalid-recipient","body":"Hello","mentions":[wrong]}),context("invalid")).await.is_err());
    }
    assert_eq!(backend.show(ticket.into()).unwrap(), saved);

    let wip = TicketSurface::new(dir.path(), client.clone(), true).await;
    let entry = execute_tool(
        wip.tools["Inspect"].clone(),
        json!({"path":"/tickets"}),
        context("inspect"),
    )
    .await
    .unwrap();
    let native = execute_tool(wip.tools["Invoke"].clone(),json!({"path":"/tickets","interface":entry["interfaces"][0]["reference"],"operation":"identity_search","arguments":{"query":other.id,"kind":"subject","page":{"limit":1}}}),context("invoke")).await.unwrap();
    assert_eq!(native, by_id);

    set_test_subject_policy_as_owner(&api, &subject, Default::default(), Default::default());
    let denied = search(json!({})).await.unwrap_err();
    assert!(
        matches!(&denied, ToolError::StructuredConflict{code,..} if code=="host_authorization_denied"),
        "{denied}"
    );
    // Direct Backend use must not rely on the Tool preflight.
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/identities/search");
    let response = tokio::task::spawn_blocking(move || {
        client.execute(WorkspaceRequest::json(
            WorkspaceRequestMethod::Post,
            path,
            "{}",
        ))
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status, 403);
    assert!(!response.body.contains("directory-b"));
}
