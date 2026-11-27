// Production Feature composition and installer; only the Workspace transport is
// replaced. Registration must not access protected resources.
use super::*;
use crate::feature::builtin::{manage_worker, sub_worker, ticket};
use crate::spawn::{registry::SpawnedWorkerRegistry, tool::ParentNotificationTarget};
use crate::wip::WipMountRegistry;
use crate::worker::{
    WorkerWorkspaceContext, WorkspaceClient, WorkspaceClientError, WorkspaceRequest,
    WorkspaceResponse,
};
use manifest::{Scope, SharedScope, WorkerManifest};

#[derive(Debug)]
struct RegistrationClient;
impl WorkspaceClient for RegistrationClient {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn kind(&self) -> &str {
        "composition-fixture"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(&self, _: WorkspaceRequest) -> Result<WorkspaceResponse, WorkspaceClientError> {
        panic!("registration must not access protected resources or ask for Feature activation")
    }
}

fn manifest() -> WorkerManifest {
    WorkerManifest::from_toml("[worker]\nname='composition-parent'\n[model]\nscheme='anthropic'\nmodel_id='fixture'\n[engine]\n[scope]\nallow=[]").unwrap()
}
fn compose_sub_worker(registry: &mut FeatureRegistryBuilder, enabled: bool, control: bool) {
    let mut manifest = manifest();
    manifest.feature.sub_worker.enabled = enabled;
    let children = SpawnedWorkerRegistry::new_internal(
        manifest.worker.name.clone(),
        SharedScope::new(Scope::empty()),
    );
    if control {
        registry.add_module(manage_worker::sub_worker_control_feature(
            Arc::new(RegistrationClient),
            children.clone(),
        ));
    }
    let provider = sub_worker::compose(
        registry,
        manifest,
        WorkerWorkspaceContext::no_workspace(),
        ParentNotificationTarget::Durable(Arc::new(|_| Ok(()))),
        std::path::PathBuf::from("unused-runtime"),
        None,
        None,
        children,
        Arc::new(arc_swap::ArcSwap::from(
            crate::prompt::catalog::PromptCatalog::builtins_only().unwrap(),
        )),
        None,
    )
    .unwrap();
    assert_eq!(provider.is_some(), enabled);
}
fn install(
    registry: FeatureRegistryBuilder,
    pending: &mut Vec<ToolDefinition>,
    mounts: &mut WipMountRegistry,
) -> FeatureRegistryInstallReport {
    registry.install_into_pending_with_registered(
        pending,
        &mut HookRegistryBuilder::default(),
        HashMap::new(),
        Some(mounts),
    )
}

// The Ticket projection exercises generic installation/rollback guarantees without
// keeping a retired product Feature alive as test infrastructure.
struct TicketMount {
    route: crate::wip::WipNamespaceRoute,
    declare: bool,
    fail_after_mount: bool,
}
impl FeatureModule for TicketMount {
    fn descriptor(&self) -> FeatureDescriptor {
        let descriptor = FeatureDescriptor::builtin("ticket-mount-fixture", "Ticket mount fixture");
        if self.declare {
            descriptor.with_wip_mount("native")
        } else {
            descriptor
        }
    }
    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        context.wip().register("native", |mounts| {
            let mount = |mounts: &mut WipMountRegistry| {
                ticket::mount_workspace_http_ticket_wip(
                    mounts,
                    Arc::new(RegistrationClient),
                    ticket::TicketFeatureAccess::read_only(),
                    &self.route,
                )
            };
            mount(mounts)?;
            if self.fail_after_mount {
                mount(mounts)?;
            }
            Ok(())
        })
    }
}
fn compose_ticket(registry: &mut FeatureRegistryBuilder, route: crate::wip::WipNamespaceRoute) {
    registry.add_module(ticket::TicketFeature::new(
        Arc::new(RegistrationClient),
        ticket::TicketFeatureAccess::read_only(),
    ));
    registry.add_module(TicketMount {
        route,
        declare: true,
        fail_after_mount: false,
    });
}

#[test]
fn sub_worker_enablement_publishes_spawn_and_instruction_without_delegation_or_workdir() {
    for enabled in [false, true] {
        let mut registry = FeatureRegistryBuilder::new();
        compose_sub_worker(&mut registry, enabled, enabled);
        let mut pending = Vec::new();
        let report = install(registry, &mut pending, &mut WipMountRegistry::new());
        assert!(!report.has_errors(), "{}", report.error_message());
        assert_eq!(
            pending
                .iter()
                .filter(|tool| tool().0.name == "SubWorkerSpawn")
                .count(),
            usize::from(enabled)
        );
        assert_eq!(
            report
                .installed_instruction_contributions()
                .iter()
                .filter(|instruction| instruction.id
                    == FeatureInstructionId::builtin("worker.orchestration"))
                .count(),
            usize::from(enabled)
        );
        if enabled {
            let feature = report
                .reports
                .iter()
                .find(|r| r.feature_id == FeatureId::builtin("sub-worker"))
                .unwrap();
            assert_eq!(feature.resolved_service_requirements.len(), 2);
            assert!(feature.installed_wip_mounts.is_empty());
        }
    }
}

#[test]
fn missing_control_dependency_prevents_ticket_and_spawn_publication() {
    let mut registry = FeatureRegistryBuilder::new();
    let mut mounts = WipMountRegistry::new();
    let route = mounts.allocate_namespace("ticket", "tickets").unwrap();
    compose_ticket(&mut registry, route);
    compose_sub_worker(&mut registry, true, false);
    let mut pending = vec![dummy_tool("Existing")];
    let report = install(registry, &mut pending, &mut mounts);
    assert!(matches!(
        report.plan_error,
        Some(FeaturePlanError::MissingServiceProvider { .. })
    ));
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]().0.name, "Existing");
    assert!(mounts.routes().next().is_none());
    assert!(report.installed_instruction_contributions().is_empty());
}

#[test]
fn late_install_failure_rolls_back_migrated_tools_instructions_services_and_wip_only() {
    let mut mounts = WipMountRegistry::new();
    let existing = mounts
        .allocate_namespace("ticket", "existing-tickets")
        .unwrap();
    ticket::mount_workspace_http_ticket_wip(
        &mut mounts,
        Arc::new(RegistrationClient),
        ticket::TicketFeatureAccess::read_only(),
        &existing,
    )
    .unwrap();
    let before = mounts.routes().map(str::to_owned).collect::<Vec<_>>();
    let mut registry = FeatureRegistryBuilder::new();
    let route = mounts.allocate_namespace("ticket", "tickets").unwrap();
    compose_ticket(&mut registry, route);
    compose_sub_worker(&mut registry, true, true);
    registry.add_module(ToolFeature {
        descriptor: FeatureDescriptor::builtin("duplicate", "Duplicate")
            .with_tool(ToolDeclaration::new("QueryTicket", "late duplicate")),
        contribution_name: "QueryTicket",
        model_visible_name: "QueryTicket",
    });
    let mut pending = vec![dummy_tool("Existing")];
    let report = install(registry, &mut pending, &mut mounts);
    assert!(report.has_errors());
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]().0.name, "Existing");
    assert_eq!(
        mounts.routes().map(str::to_owned).collect::<Vec<_>>(),
        before
    );
    assert!(report.installed_instruction_contributions().is_empty());
    assert!(!report.services.provides(&ServiceId::builtin(
        crate::feature::contracts::TICKET_SERVICE_ID
    )));
    assert!(
        !report
            .services
            .provides(&ServiceId::builtin("sub-worker.spawner"))
    );
    for report in report.reports {
        assert!(!report.installed);
        assert!(report.installed_tools.is_empty());
        assert!(report.installed_wip_mounts.is_empty());
    }
}

#[test]
fn partial_or_undeclared_wip_failure_restores_host_mounts_and_discards_successful_siblings() {
    for declare in [false, true] {
        let mut mounts = WipMountRegistry::new();
        let route = mounts
            .allocate_namespace("ticket", "partial-tickets")
            .unwrap();
        let mut registry = FeatureRegistryBuilder::new();
        compose_sub_worker(&mut registry, true, true);
        registry.add_module(TicketMount {
            route,
            declare,
            fail_after_mount: true,
        });
        let mut pending = vec![dummy_tool("Existing")];
        let report = install(registry, &mut pending, &mut mounts);
        assert!(report.has_errors());
        assert!(mounts.routes().next().is_none());
        assert_eq!(mounts.namespace_root("ticket"), Some("/partial-tickets"));
        assert_eq!(pending.len(), 1);
        assert!(report.installed_instruction_contributions().is_empty());
        assert!(
            report
                .reports
                .iter()
                .all(|report| !report.installed && report.installed_wip_mounts.is_empty())
        );
        let failure = report
            .reports
            .iter()
            .find(|report| report.feature_id == FeatureId::builtin("ticket-mount-fixture"))
            .unwrap();
        if !declare {
            assert!(
                failure
                    .skipped
                    .iter()
                    .any(|skip| skip.kind == FeatureContributionKind::WipMount)
            );
        }
    }
}
