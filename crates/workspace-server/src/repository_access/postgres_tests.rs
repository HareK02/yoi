use config_source::{EvaluatedProjection, EvaluationResult, VirtualPath};

use super::*;

fn evaluation() -> EvaluationResult {
    let project = EvaluatedProjection {
        entrypoint: VirtualPath::parse("main.dcl").unwrap(),
        data_json: serde_json::json!({"repository_access": {"synthetic-ssh": {"ssh": {
            "credential": WORKSPACE_DEFAULT_REPOSITORY_SSH_CREDENTIAL_ID,
            "host_trust": "synthetic-host", "access": "read_only"
        }}}}),
        projection_digest: "synthetic-projection".into(),
    };
    EvaluationResult {
        projections: vec![project],
        projection_digest: "synthetic-projection".into(),
    }
}

fn synthetic_source(kind: RepositorySourceKind, uri: &str) -> RepositorySource {
    RepositorySource {
        kind,
        uri: uri.into(),
    }
}

#[test]
fn repository_ssh_binding_rules_accept_only_active_matching_metadata() {
    let config = repository_access_source(&evaluation()).unwrap();
    let binding = &config.repository_access["synthetic-ssh"].ssh;
    binding.validate_ids("synthetic-ssh").unwrap();
    assert!(binding.validate_credential(None).is_err());
    assert!(binding.validate_credential(Some("revoked")).is_err());
    binding.validate_credential(Some("active")).unwrap();
    let https = synthetic_source(RepositorySourceKind::Https, "https://fixture.test/unit");
    assert!(ssh_binding_source("synthetic-ssh", Some(https)).is_err());
    let ssh = synthetic_source(
        RepositorySourceKind::Ssh,
        "ssh://git@fixture.test:2222/unit",
    );
    let ssh = ssh_binding_source("synthetic-ssh", Some(ssh)).unwrap();
    assert!(
        binding
            .validate_host_trust("synthetic-ssh", &ssh, None)
            .is_err()
    );
    assert!(
        binding
            .validate_host_trust("synthetic-ssh", &ssh, Some(("other.test", 2222)))
            .is_err()
    );
    assert!(
        binding
            .validate_host_trust("synthetic-ssh", &ssh, Some(("fixture.test", 22)))
            .is_err()
    );
    binding
        .validate_host_trust("synthetic-ssh", &ssh, Some(("fixture.test", 2222)))
        .unwrap();
}

/// Call from the existing private Unix-socket PostgreSQL catalog fixture, with
/// a migrated catalog and an existing synthetic workspace/account. The caller
/// owns transaction rollback. There are no SSH connections or real credentials.
pub(crate) async fn assert_synthetic_setup(tx: &Transaction<'_>, workspace: &str, actor: &str) {
    let protection = RepositorySecretProtection {
        master_key: Arc::new([0x42; MASTER_KEY_BYTES]),
    };
    let evaluation = evaluation();
    let origin = synthetic_source(
        RepositorySourceKind::Ssh,
        "ssh://git@fixture.test:2222/unit",
    );
    let kind = origin.kind.as_str();
    let fingerprint = repository_source_fingerprint(&origin);
    tx.execute(
        "INSERT INTO repositories (workspace_id,repository_id,repository_key,kind,uri,
        created_at,updated_at,source_kind,source_uri,source_fingerprint)
        VALUES ($1,'synthetic-ssh-id','synthetic-ssh','git',$2,'1','1',$3,$2,$4)",
        &[&workspace, &origin.uri, &kind, &fingerprint],
    )
    .await
    .unwrap();
    assert!(project_access(tx, workspace, &evaluation).await.is_err());
    assert!(
        read_credential(
            tx,
            workspace,
            WORKSPACE_DEFAULT_REPOSITORY_SSH_CREDENTIAL_ID
        )
        .await
        .unwrap()
        .is_none()
    );
    let credential = ensure_workspace_default_credential(tx, &protection, workspace)
        .await
        .unwrap();
    let public = credential_public_key(tx, &protection, workspace, &credential.credential_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        public.public_key_fingerprint,
        credential.public_key_fingerprint
    );
    assert!(project_access(tx, workspace, &evaluation).await.is_err());
    let host_key = PrivateKey::from(Ed25519Keypair::from_seed(&[0x77; 32]))
        .public_key()
        .to_openssh()
        .unwrap();
    let mut request = PutRepositorySshHostTrustRequest {
        operation_id: "synthetic-host-setup".into(),
        host_trust_id: "synthetic-host".into(),
        hostname: "FIXTURE.TEST.".into(),
        port: 2222,
        host_key,
        expected_fingerprint: None,
    };
    let trust = put_host_trust(tx, workspace, request.clone(), actor)
        .await
        .unwrap();
    assert_eq!(trust.hostname, "fixture.test");
    assert_eq!(
        put_host_trust(tx, workspace, request.clone(), actor)
            .await
            .unwrap(),
        trust
    );
    assert_eq!(
        operation_status(tx, workspace, &request.operation_id)
            .await
            .unwrap()
            .unwrap()
            .mutation_kind
            .as_deref(),
        Some("host_trust_created")
    );
    let projection = project_access(tx, workspace, &evaluation).await.unwrap();
    assert_eq!(
        projection.bindings[0].credential_id,
        credential.credential_id
    );
    assert_eq!(projection.bindings[0].host_trust_id, trust.host_trust_id);
    assert_eq!(
        list_credentials(tx, workspace, &projection).await.unwrap()[0].referenced_repositories,
        ["synthetic-ssh"]
    );
    assert_eq!(
        list_host_trusts(tx, workspace, &projection).await.unwrap()[0].referenced_repositories,
        ["synthetic-ssh"]
    );
    request.port = 22;
    assert!(
        put_host_trust(tx, workspace, request.clone(), actor)
            .await
            .is_err()
    );
    request.operation_id = "synthetic-host-rotation".into();
    request.expected_fingerprint = Some(trust.fingerprint);
    put_host_trust(tx, workspace, request, actor).await.unwrap();
    assert!(project_access(tx, workspace, &evaluation).await.is_err());
}
