//! Exercise the product's signed Worker read, not Worker lifecycle dispatch.
//! The PostgreSQL lifecycle callers are not wired yet; SQL fixtures stand in
//! for their persisted observations and are staged only after product startup.

use super::*;
use server_api::authorization::{
    CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
};
use worker_runtime::auth::{
    RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
    WORKSPACE_REQUEST_PERMISSION,
};

async fn assert_status(request: RequestBuilder, expected: StatusCode, case: &str) {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), expected, "{case}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_signed_ticket_parent_requires_current_postgres_worker_authority() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let server = product.serve(&config, true);
    let audience = ready(&server, &http).await;
    let owner = product.hosting_admin(&config, "worker-proof-owner");
    let token = owner["access_token"].as_str().unwrap();
    let account_id = owner["user"]["account_id"].as_str().unwrap();
    let workspace = workspace_json(
        http.post(format!("{audience}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({"operation_key":"worker-proof", "display_name":"Worker authority"})),
        StatusCode::CREATED,
    )
    .await;
    let workspace_id = workspace["workspace"]["workspace_id"].as_str().unwrap();
    let runtime = RuntimeIdentityMaterial::generate("catalog-worker-runtime").unwrap();
    let worker_id = uuid::Uuid::now_v7().to_string();
    let path = format!("/api/w/{workspace_id}/tickets/T-2/parent");
    let endpoint = format!("{audience}{path}");
    let signer = RuntimeRequestSourceSigner::from_identity(&runtime);
    let issue = |worker: Option<&str>| {
        signer
            .issue(
                &audience,
                workspace_id,
                worker,
                WORKSPACE_REQUEST_PERMISSION,
                "GET",
                &path,
                b"",
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap()
    };
    let worker_proof = || issue(Some(&worker_id));
    let send = |proof: &str| {
        http.get(&endpoint)
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
    };
    db.batch_execute("SET statement_timeout = '5s'")
        .await
        .unwrap();

    // Seed a non-null parent observation without calling any Ticket write API.
    db.execute(
        "INSERT INTO yoi_catalog.typed_tickets
         (workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
         VALUES ($1,'fixture-parent','parent','Fixture parent','open','task','P2','open',true),
                ($1,'fixture-child','child','Fixture child','open','task','P2','open',true)",
        &[&workspace_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.workspace_resource_keys
         (workspace_id,resource_kind,resource_id,sequence,resource_key,allocated_at)
         VALUES ($1,'ticket','fixture-parent',1,'T-1','1'), ($1,'ticket','fixture-child',2,'T-2','1')",
        &[&workspace_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.typed_ticket_parent_links
         (workspace_id,ticket_id,parent_ticket_id,last_operation_key)
         VALUES ($1,'fixture-child','fixture-parent','parent-op')",
        &[&workspace_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.workspace_runtime_bindings
         (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
          binding_id,authentication_mode,created_at,updated_at)
         VALUES ($1,$2,'Fixture','https://runtime.invalid',$3,'fixture-key','generation-1',
                 'workspace_identity','1','1')",
        &[&workspace_id, &runtime.identity_id, &runtime.public_key],
    )
    .await
    .unwrap();
    assert_status(
        send(&worker_proof()),
        StatusCode::FORBIDDEN,
        "Runtime binding alone is not Worker authority",
    )
    .await;

    // Exercise the active reservation path without a worker_registry row.
    let mut grant = CoreWorkerExecutionGrant {
        grant_id: "fixture-grant".into(),
        workspace_id: workspace_id.into(),
        creation_operation_id: "fixture-allocation".into(),
        runtime_id: runtime.identity_id.clone(),
        worker_id: worker_id.clone(),
        profile: "builtin:coder".into(),
        profile_digest: "fixture-profile".into(),
        assignment: Default::default(),
        reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
        issuance_ceiling: serde_json::from_value(json!(["ticket.relation.read"])).unwrap(),
        source: CoreWorkerGrantSource::Account {
            account_id: account_id.into(),
        },
    };
    db.execute(
        "INSERT INTO yoi_catalog.worker_create_reservations
         (workspace_id,runtime_id,worker_id,allocation_key,request_fingerprint,create_fingerprint,
          state,created_at,updated_at,singleton_key,singleton_generation)
         VALUES ($1,$2,$3,$4,'request','create','reserved','1','1','fixture-singleton',1)",
        &[
            &workspace_id,
            &runtime.identity_id,
            &worker_id,
            &grant.creation_operation_id,
        ],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.worker_singleton_owners
         (workspace_id,runtime_id,worker_id,singleton_key,generation,created_at,updated_at)
         VALUES ($1,$2,$3,'fixture-singleton',1,'1','1')",
        &[&workspace_id, &runtime.identity_id, &worker_id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.core_worker_execution_grants
         (workspace_id,runtime_id,worker_id,grant_id,creation_operation_id,grant_json)
         VALUES ($1,$2,$3,$4,$5,$6)",
        &[
            &workspace_id,
            &runtime.identity_id,
            &worker_id,
            &grant.grant_id,
            &grant.creation_operation_id,
            &serde_json::to_string(&grant).unwrap(),
        ],
    )
    .await
    .unwrap();
    assert_status(
        send(&worker_proof()),
        StatusCode::FORBIDDEN,
        "live grant with relation in its ceiling but not its effective assignment",
    )
    .await;

    // Change just the assignment in the synthetic observation, not via a
    // product grant mutation. Lifecycle callers cannot rewrite a saved grant.
    grant.assignment = serde_json::from_value(json!({
        "grants":[{"kind":"namespace","value":{"namespace":"ticket","keys":["ticket.relation.read"]}}],
        "exclusions":[], "revoked":false,
    }))
    .unwrap();
    db.execute(
        "UPDATE yoi_catalog.core_worker_execution_grants SET grant_json=$3
         WHERE workspace_id=$1 AND grant_id=$2",
        &[
            &workspace_id,
            &grant.grant_id,
            &serde_json::to_string(&grant).unwrap(),
        ],
    )
    .await
    .unwrap();
    let accepted = worker_proof();
    assert_eq!(
        workspace_json(send(&accepted), StatusCode::OK).await,
        json!({
            "ticket_id":"fixture-child",
            "observation":{"parent_ticket_id":"fixture-parent","last_operation_key":"parent-op"},
            "parent":{"id":"fixture-parent","resource_key":"T-1","title":"Fixture parent",
                      "state":"open","closure_reason":null},
        }),
    );
    assert_status(send(&accepted), StatusCode::UNAUTHORIZED, "proof replay").await;
    assert_status(
        send(&issue(None)),
        StatusCode::UNAUTHORIZED,
        "Runtime-only proof",
    )
    .await;
    assert_status(
        http.get(&endpoint).bearer_auth(token),
        StatusCode::FORBIDDEN,
        "human bearer access is outside the signed Worker route",
    )
    .await;

    let set_generation = async |generation: i64| {
        assert_eq!(
            db.execute(
                "UPDATE yoi_catalog.worker_singleton_owners SET generation=$2
                 WHERE workspace_id=$1 AND singleton_key='fixture-singleton'",
                &[&workspace_id, &generation],
            )
            .await
            .unwrap(),
            1
        );
    };
    set_generation(2).await;
    assert_status(
        send(&worker_proof()),
        StatusCode::FORBIDDEN,
        "stale reservation generation",
    )
    .await;
    set_generation(1).await;

    // Break only the protected Worker grant read; binding lookup and replay
    // consumption still work. Restore the table before testing revocation.
    db.batch_execute(
        "ALTER TABLE yoi_catalog.core_worker_execution_grants RENAME TO unavailable_grants",
    )
    .await
    .unwrap();
    let unavailable = worker_proof();
    assert_status(
        send(&unavailable),
        StatusCode::SERVICE_UNAVAILABLE,
        "Worker grant query failure",
    )
    .await;
    db.batch_execute(
        "ALTER TABLE yoi_catalog.unavailable_grants RENAME TO core_worker_execution_grants",
    )
    .await
    .unwrap();
    assert_status(
        send(&unavailable),
        StatusCode::UNAUTHORIZED,
        "proof consumed before grant query failure",
    )
    .await;
    assert_status(
        send(&worker_proof()),
        StatusCode::OK,
        "fresh proof after grant table restoration",
    )
    .await;

    assert_eq!(
        db.execute(
            "UPDATE yoi_catalog.core_worker_execution_grants SET revoked=1
             WHERE workspace_id=$1 AND grant_id=$2",
            &[&workspace_id, &grant.grant_id],
        )
        .await
        .unwrap(),
        1
    );
    assert_status(
        send(&worker_proof()),
        StatusCode::FORBIDDEN,
        "revoked Worker grant",
    )
    .await;

    // Restore the test-only grant fixture so the following denial depends
    // solely on the existing product trust-revocation operation.
    db.execute(
        "UPDATE yoi_catalog.core_worker_execution_grants SET revoked=0 WHERE workspace_id=$1 AND grant_id=$2",
        &[&workspace_id, &grant.grant_id],
    ).await.unwrap();
    let other = product.hosting_admin(&config, "worker-proof-member");
    let other_token = other["access_token"].as_str().unwrap();
    workspace_json(http.post(format!("{audience}/api/w/{workspace_id}/members"))
        .bearer_auth(token).json(&json!({"operation_key":"add-worker-proof-member", "expected_membership_change_key": null,"account_handle":"worker-proof-member"})), StatusCode::OK).await;
    let trust = format!(
        "{audience}/api/w/{workspace_id}/runtimes/{}/trust-key",
        runtime.identity_id
    );
    let revoke = |token: &str, binding: &str| {
        http.delete(&trust)
            .bearer_auth(token)
            .json(&json!({"expected_binding_id": binding}))
    };
    assert_status(
        revoke(other_token, "generation-1"),
        StatusCode::FORBIDDEN,
        "Workspace member cannot revoke trust",
    )
    .await;
    assert_status(
        revoke(token, "generation-1").header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, worker_proof()),
        StatusCode::FORBIDDEN,
        "proof must not select the owner credential path",
    )
    .await;
    let conflict = workspace_json(revoke(token, "stale"), StatusCode::CONFLICT).await;
    assert_eq!(conflict["error"], "stale_binding");
    assert_eq!(conflict["current_binding_id"], "generation-1");
    assert_status(
        send(&worker_proof()),
        StatusCode::OK,
        "refused trust changes do not revoke the current binding",
    )
    .await;
    let jtis = async || {
        db.query_one("SELECT count(*) FROM yoi_catalog.worker_mutation_source_proof_jtis WHERE workspace_id=$1 AND runtime_id=$2", &[&workspace_id, &runtime.identity_id]).await.unwrap().get::<_, i64>(0)
    };
    let before = jtis().await;
    let revoked = workspace_json(revoke(token, "generation-1"), StatusCode::OK).await;
    let new_binding = revoked["trust_key"]["binding_id"].as_str().unwrap();
    assert_ne!(new_binding, "generation-1");
    assert_eq!(revoked["trust_key"]["status"], "revoked");
    assert_eq!(revoked["recent_audit"][0]["binding_id"], new_binding);
    assert_eq!(revoked["recent_audit"][0]["action"], "revoked");
    assert_eq!(revoked["recent_audit"][0]["actor_account_id"], account_id);
    assert_eq!(revoked["runtime"]["worker_creation_available"], false);
    assert_status(
        send(&worker_proof()),
        StatusCode::UNAUTHORIZED,
        "fresh Worker proof after owner revocation",
    )
    .await;
    assert_eq!(
        jtis().await,
        before,
        "revocation cannot consume or erase replay keys"
    );
    assert_eq!(
        workspace_json(revoke(token, new_binding), StatusCode::OK).await["recent_audit"],
        revoked["recent_audit"]
    );

    server.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
