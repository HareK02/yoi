//! Isolated PostgreSQL storage tests. The Subject ID is synthetic; callers,
//! not this store, are responsible for native Subject lifecycle admission.

use std::sync::Arc;

use feature_permissions::{
    FeatureIdentity, NamespaceDeclaration, NamespaceId, NamespacePermissions, PermissionAssignment,
    PermissionDefinition, PermissionHost, PermissionKey, PermissionReference, PermissionSetId,
    SetContribution, WorkspaceId,
};
use server_api::WorkspaceCreateRequest;
use tokio_postgres::config::Host;
use uuid::Uuid;

use super::{
    CurrentSubjectPolicy, Error, Result, SubjectPermissionPolicyAction,
    SubjectPermissionPolicyMutation, SubjectPermissionPolicyMutationResponse, continuous_policies,
    mutate, view,
};
use crate::{
    worker_source::runtime_request::{
        postgres::{
            PgSession,
            catalog::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
        },
        postgres_tests::pg_fixture::PgFixture,
    },
    workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore,
};

const OWNER: &str = "policy-owner";
const MEMBER: &str = "policy-member";
const SUBJECT: &str = "synthetic-subject";

struct PolicyStore {
    catalog: PostgresCatalog,
    workspace: String,
    host: PermissionHost,
}

impl PolicyStore {
    async fn bootstrap(pg: &PgFixture) -> (Self, PgSession) {
        let config = pg.config();
        let [Host::Unix(socket_dir)] = config.get_hosts() else {
            panic!("fixture requires a private local socket");
        };
        let catalog = PostgresCatalog::open(
            CatalogEndpoint {
                socket_dir,
                port: config.get_ports()[0],
                database: config.get_dbname().unwrap(),
                user: config.get_user().unwrap(),
                catalog_id: Uuid::from_u128(1),
            },
            OpenCatalog::InitializeEmpty,
        )
        .await
        .unwrap();
        let db = PgSession::connect(&config).await.unwrap();
        db.client
            .batch_execute(
                "SET search_path = yoi_catalog;
                 INSERT INTO accounts VALUES
                    ('policy-owner', 'user', 'policy-owner', 'Owner', '1', '1'),
                    ('policy-member', 'user', 'policy-member', 'Member', '1', '1');
                 INSERT INTO users VALUES
                    ('fixture-owner-user', 'policy-owner', 'policy-owner', 'Owner', '1', '1'),
                    ('fixture-member-user', 'policy-member', 'policy-member', 'Member', '1', '1');",
            )
            .await
            .unwrap();
        // Use the real bootstrap for a valid materialized configuration. No
        // Repository or Subject is created, and the signing store is in memory.
        let workspace = catalog
            .create_workspace(
                WorkspaceCreateRequest {
                    display_name: "Subject policy fixture".into(),
                    operation_key: "create-policy-workspace".into(),
                    repository: None,
                },
                OWNER.into(),
                Arc::new(InMemoryWorkspaceSigningMaterialStore::default()),
            )
            .await
            .unwrap()
            .workspace
            .workspace_id;
        let host = permission_host(&workspace);
        (
            Self {
                catalog,
                workspace,
                host,
            },
            db,
        )
    }

    async fn mutate(
        &self,
        account: &str,
        request: &SubjectPermissionPolicyMutation,
    ) -> Result<SubjectPermissionPolicyMutationResponse> {
        self.catalog
            .pool()
            .transact(async |tx| {
                mutate(tx, &self.workspace, account, SUBJECT, request, &self.host)
                    .await
                    .map(|(response, _)| response)
            })
            .await
    }

    async fn assert_state(&self, expected: &SubjectPermissionPolicyMutationResponse) {
        let (change, policy, _) = self
            .catalog
            .pool()
            .transact(async |tx| view(tx, &self.workspace, SUBJECT, &self.host).await)
            .await
            .unwrap();
        assert_eq!(change, expected.change_id);
        assert_eq!(policy, expected.policy);
    }

    async fn continuous_since(&self, issuance_change: &str) -> Result<Vec<CurrentSubjectPolicy>> {
        self.catalog
            .pool()
            .transact(async |tx| {
                continuous_policies(tx, &self.workspace, SUBJECT, issuance_change).await
            })
            .await
    }
}

fn permission_host(workspace: &str) -> PermissionHost {
    let mut host = PermissionHost::new(WorkspaceId::parse(workspace).unwrap());
    let feature = host
        .register_feature(FeatureIdentity::parse("builtin:ticket").unwrap())
        .unwrap();
    let namespace = NamespaceId::parse("ticket").unwrap();
    let binding = host.bind_namespace(&feature, namespace.clone()).unwrap();
    let key = PermissionKey::parse("ticket.read").unwrap();
    host.declare(
        &binding,
        NamespaceDeclaration {
            permissions: vec![PermissionDefinition {
                key: key.clone(),
                description: String::new(),
                children: vec![],
            }],
            // The default Workspace configuration selects this Set.
            sets: vec![SetContribution {
                set: PermissionSetId::parse("implementer").unwrap(),
                children: vec![PermissionReference::Namespace(NamespacePermissions {
                    namespace,
                    keys: vec![key],
                })],
            }],
        },
    )
    .unwrap();
    host
}

fn replacement(
    operation_id: &str,
    expected_change_id: Option<String>,
    grant_execution: bool,
) -> SubjectPermissionPolicyMutation {
    let granted = PermissionAssignment {
        grants: vec![PermissionReference::Set(
            PermissionSetId::parse("implementer").unwrap(),
        )],
        ..Default::default()
    };
    let empty = PermissionAssignment::default();
    let (execution, delegation) = if grant_execution {
        (granted, empty)
    } else {
        (empty, granted)
    };
    SubjectPermissionPolicyMutation {
        operation_id: operation_id.into(),
        expected_change_id,
        action: SubjectPermissionPolicyAction::Replace {
            execution,
            delegation,
        },
    }
}

fn assert_replacement(
    response: &SubjectPermissionPolicyMutationResponse,
    request: &SubjectPermissionPolicyMutation,
) {
    let SubjectPermissionPolicyAction::Replace {
        execution,
        delegation,
    } = &request.action
    else {
        panic!("expected a replacement request");
    };
    let policy = response
        .policy
        .as_ref()
        .expect("replacement must save a policy");
    assert_eq!(
        response.change_id.as_deref(),
        Some(policy.change_id.as_str())
    );
    assert_eq!(&policy.execution, execution);
    assert_eq!(&policy.delegation, delegation);
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn policy_cas_and_historical_replay_survive_removal_and_regrant() {
    let mut pg = PgFixture::start().await;
    let (store, _db) = PolicyStore::bootstrap(&pg).await;
    store
        .assert_state(&SubjectPermissionPolicyMutationResponse {
            change_id: None,
            policy: None,
        })
        .await;

    let grant = replacement("grant", None, true);
    let granted = store.mutate(OWNER, &grant).await.unwrap();
    assert_replacement(&granted, &grant);
    store.assert_state(&granted).await;
    let issuance = granted.change_id.as_deref().unwrap();

    let replace = replacement("replace", granted.change_id.clone(), false);
    let replaced = store.mutate(OWNER, &replace).await.unwrap();
    assert_replacement(&replaced, &replace);
    assert_ne!(replaced.change_id, granted.change_id);
    let stale = replacement("stale", granted.change_id.clone(), true);
    assert!(matches!(
        store.mutate(OWNER, &stale).await,
        Err(Error::WorkspaceConfigConflict(_))
    ));
    // A current CAS does not allow an already-used operation ID with changed input.
    let changed_grant = replacement("grant", replaced.change_id.clone(), true);
    assert!(matches!(
        store.mutate(OWNER, &changed_grant).await,
        Err(Error::WorkspaceConfigConflict(_))
    ));
    assert_eq!(store.mutate(OWNER, &grant).await.unwrap(), granted);
    store.assert_state(&replaced).await;
    assert_eq!(
        store.continuous_since(issuance).await.unwrap(),
        vec![replaced.policy.clone().unwrap()]
    );

    let remove = SubjectPermissionPolicyMutation {
        operation_id: "remove".into(),
        expected_change_id: replaced.change_id.clone(),
        action: SubjectPermissionPolicyAction::Remove,
    };
    let removed = store.mutate(OWNER, &remove).await.unwrap();
    assert!(removed.change_id.is_some());
    assert_ne!(removed.change_id, replaced.change_id);
    assert_eq!(removed.policy, None);
    assert_eq!(store.mutate(OWNER, &grant).await.unwrap(), granted);
    store.assert_state(&removed).await;
    assert!(matches!(
        store.continuous_since(issuance).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));

    // Absence after removal is not the original, never-configured CAS state.
    let blind_regrant = replacement("regrant", None, true);
    assert!(matches!(
        store.mutate(OWNER, &blind_regrant).await,
        Err(Error::WorkspaceConfigConflict(_))
    ));
    let regrant = replacement("regrant", removed.change_id.clone(), true);
    let regranted = store.mutate(OWNER, &regrant).await.unwrap();
    assert_replacement(&regranted, &regrant);
    assert_ne!(regranted.change_id, removed.change_id);
    assert_ne!(regranted.change_id, granted.change_id);
    assert_eq!(store.mutate(OWNER, &remove).await.unwrap(), removed);
    store.assert_state(&regranted).await;
    // Restoring the same assignment cannot reconnect the old issuance chain.
    assert!(matches!(
        store.continuous_since(issuance).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert_eq!(
        store
            .continuous_since(regranted.change_id.as_deref().unwrap())
            .await
            .unwrap(),
        vec![regranted.policy.unwrap()]
    );
    pg.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn member_cannot_mutate_or_replay_and_receipts_are_immutable() {
    let mut pg = PgFixture::start().await;
    let (store, db) = PolicyStore::bootstrap(&pg).await;
    db.client
        .execute(
            "INSERT INTO workspace_members (workspace_id, account_id, membership_key)
             VALUES ($1, $2, 'fixture-membership')",
            &[&store.workspace, &MEMBER],
        )
        .await
        .unwrap();
    let grant = replacement("grant", None, true);
    assert!(matches!(
        store.mutate(MEMBER, &grant).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    let granted = store.mutate(OWNER, &grant).await.unwrap();
    assert!(matches!(
        store.mutate(MEMBER, &grant).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));

    for sql in [
        "UPDATE subject_permission_operations SET result_json = '{}' WHERE workspace_id=$1 AND operation_id=$2",
        "DELETE FROM subject_permission_operations WHERE workspace_id=$1 AND operation_id=$2",
    ] {
        let err = db
            .client
            .execute(sql, &[&store.workspace, &grant.operation_id])
            .await
            .expect_err("a stored receipt must reject updates and deletes");
        assert_eq!(
            err.as_db_error()
                .expect("expected trigger rejection")
                .message(),
            "Subject permission evidence is immutable"
        );
    }
    assert_eq!(store.mutate(OWNER, &grant).await.unwrap(), granted);
    store.assert_state(&granted).await;
    pg.stop();
}
