//! Component coverage for configured regular Tools and native WIP. Profile resolution,
//! Feature registration and native dispatch are real; only the Workspace HTTP client is replaced.
use super::*;
use crate::feature::FeatureRegistryBuilder;
use crate::hook::HookRegistryBuilder;
use authorization_support::AuthorizedClient;

const COORDINATION_READS: &[&str] = &["NotificationDiagnostics"];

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
    if reads_coordination {
        let (_, tool) = normal
            .iter()
            .find(|definition| definition().0.name == "NotificationDiagnostics")
            .unwrap()();
        assert!(
            tool.execute("{}", ToolExecutionContext::direct())
                .await
                .is_err()
        );
        assert_eq!(client.authorizations.lock().unwrap().len(), 1);
    } else {
        assert!(client.authorizations.lock().unwrap().is_empty());
    }
    assert!(
        client.requests.lock().unwrap().is_empty(),
        "configuration must not grant protected reads"
    );
}
