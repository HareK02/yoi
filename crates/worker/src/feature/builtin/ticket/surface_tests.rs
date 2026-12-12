//! Component coverage for configured regular Tools and native WIP. Profile resolution,
//! Feature registration and native dispatch are real; only the Workspace HTTP client is replaced.
//! Host identity, persistence and revocation are covered by the Server's signed assignment tests.
use super::*;
use crate::feature::FeatureRegistryBuilder;
use crate::hook::HookRegistryBuilder;
use assignment_tracking::authorization_tests::AuthorizedClient;

const COORDINATION_READS: &[&str] = &[
    "TicketAssignmentTrackingQuery",
    "TicketAssignmentTrackingHistory",
    "TicketAssignmentsQuery",
    "TicketAssignmentDiagnostics",
    "NotificationDiagnostics",
];

#[tokio::test]
async fn configured_profiles_separate_coordination_reads_on_tools_and_native_wip() {
    let dir = tempfile::tempdir().unwrap();
    for profile in ["coder", "reviewer", "orchestrator", "companion"] {
        let resolved = manifest::ProfileResolver::new()
            .with_workspace_base(dir.path())
            .resolve(
                &manifest::ProfileSelector::parse_cli(&format!("builtin:{profile}")),
                manifest::ProfileResolveOptions::with_worker_name("surface-fixture"),
            )
            .unwrap();
        let config = resolved.manifest.feature.ticket;
        assert!(config.enabled, "{profile}");
        let access = TicketFeatureAccess {
            authoring: config.authoring,
            thread: config.thread,
            intake: config.intake,
            workflow: config.workflow,
            coordination_read: config.coordination_read,
        };
        let coordinates = matches!(profile, "orchestrator" | "companion");
        if !coordinates {
            assert!(
                !config.authoring && !config.workflow && !config.coordination_read,
                "{profile}"
            );
        }
        assert_configured_surface(access, coordinates).await;
    }
    // An explicit read-only investigator uses configuration, never a role/parent identity.
    let config: manifest::TicketFeatureConfig = serde_json::from_value(json!({
        "enabled": true, "coordination_read": true
    }))
    .unwrap();
    assert!(!config.workflow && !config.authoring && !config.thread);
    let access = TicketFeatureAccess {
        coordination_read: config.coordination_read,
        ..Default::default()
    };
    assert_configured_surface(access, true).await;
}

async fn assert_configured_surface(access: TicketFeatureAccess, reads_coordination: bool) {
    let client = AuthorizedClient::new(json!([]));
    let mut normal = Vec::new();
    let mut hooks = HookRegistryBuilder::default();
    let report = FeatureRegistryBuilder::new()
        .with_module(TicketFeature::new(client.clone(), access))
        .install_into_pending(&mut normal, &mut hooks);
    assert!(!report.has_errors(), "{}", report.error_message());
    let names: BTreeSet<_> = normal
        .iter()
        .map(|definition| definition().0.name)
        .collect();
    let native = native_ticket_tools(client.clone(), access).unwrap();
    assert_eq!(
        names,
        native.iter().map(|tool| tool.name.to_string()).collect()
    );
    for name in COORDINATION_READS {
        assert_eq!(
            names.contains(*name),
            reads_coordination,
            "{access:?}: {name}"
        );
    }
    assert!(names.contains("ShowTicket"));
    assert_eq!(
        names.contains("TicketImplementationResult"),
        access.thread || access.authoring || access.workflow
    );
    assert_eq!(
        names.contains("TicketAssignmentTrackingUpdate"),
        access.workflow
    );
    assert_eq!(
        names.contains("TicketAssignmentAnswer"),
        access.authoring || access.workflow
    );

    let handler = TicketItemWipHandler {
        tools: operation_map(
            native
                .into_iter()
                .filter(|tool| tool.projection.surface == NativeTicketSurface::Item)
                .collect(),
        ),
        ticket_reference: "T-1".into(),
        collection_route: "/tickets".into(),
        merge_request_route: "/merge-requests".into(),
        observations: Arc::new(Mutex::new(TicketObservationState::default())),
    };
    let call = || WipCallContext {
        result_namespaces: Default::default(),
        execution: ToolExecutionContext::direct(),
        security_context: Default::default(),
    };
    // Without surface configuration the native operation is unavailable, not a bypass.
    assert!(
        handler
            .call("assignment_tracking_query", &BTreeMap::new(), call())
            .await
            .is_err()
    );
    if reads_coordination {
        assert_eq!(client.authorizations.lock().unwrap().len(), 1);
        let (_, tool) = normal
            .iter()
            .find(|definition| definition().0.name == "TicketAssignmentTrackingQuery")
            .unwrap()();
        assert!(
            tool.execute("{\"ticket\":\"T-1\"}", ToolExecutionContext::direct())
                .await
                .is_err()
        );
        assert_eq!(client.authorizations.lock().unwrap().len(), 2);
    } else {
        assert!(client.authorizations.lock().unwrap().is_empty());
    }
    assert!(
        client.requests.lock().unwrap().is_empty(),
        "configuration must not grant protected reads"
    );
}
