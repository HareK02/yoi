use std::fs;

use serde_json::{Value, json};
use server_api::{ActorAuthMethod, ExternalWorkdirConnectionClosedReason, RequestActor};

use super::*;
use crate::{
    grant_cleanup_operation::{CleanupAdmission, decode_resource_owner, encode_intent},
    worker_source::runtime_request::postgres::external_workdir::ExternalGrantInspection,
};

const NOW: &str = "2026-01-01T00:00:00Z";
const NEXT: &str = "2026-01-01T00:00:01Z";

fn cleanup_doc(grant: &str, workdir: &str, generation: i64, target: Option<Value>) -> String {
    let dispatched = target.is_some();
    json!({
        "format": "external_workdir_cleanup_v1",
        "request": {"operation_id": format!("cleanup-{grant}"), "workspace_id":"workspace", "grant_id":grant,
            "provider_instance_id":"fixture-provider", "grant_generation":generation, "working_directory_id":workdir, "target":target},
        "release_confirmed":true, "runtime_dispatched":dispatched, "runtime_status":null,
        "settled": !dispatched, "resources_absent": !dispatched, "observation_only": false, "failures":[]
    }).to_string()
}

fn external_archive(fault: &str) -> (tempfile::TempDir, PathBuf) {
    external_archive_with_link(fault, false)
}

fn external_archive_with_link(
    fault: &str,
    keep_uncertain_link: bool,
) -> (tempfile::TempDir, PathBuf) {
    archive_with(|db| {
        seed_worker(db, |db| {
            let creator: String = db
                .query_row(
                    "SELECT owner_account_id FROM workspaces WHERE workspace_id='workspace'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            db.execute_batch("BEGIN").unwrap();
            for (grant, workdir, generation) in [
                ("online-history", "live-dir", 3),
                ("uncertain", "uncertain-dir", 2),
                ("awaiting", "awaiting-dir", 2),
            ] {
                db.execute("INSERT INTO workdir_registry(workspace_id,workdir_id,source_kind,external_grant_id,materialization_status,cleanliness,created_at,updated_at)
                        VALUES('workspace',?1,'external_grant',?2,'unknown','unknown',?3,?3)", rusqlite::params![workdir,grant,NOW]).unwrap();
                db.execute("INSERT INTO external_workdir_grants(grant_id,workspace_id,workdir_id,provider_instance_id,display_name,permissions,created_by,created_at,generation,status,updated_at,resource_owner)
                        VALUES(?1,'workspace',?2,'fixture-provider','Fixture Share','read_only',?3,?4,?5,'offline',?4,?6)",
                rusqlite::params![grant,workdir,creator,NOW,generation,r#"{ "state" : "never_attached" }"#]).unwrap();
            }
            db.execute_batch("COMMIT").unwrap();
            // Begin with native links so SQLite records both ownership locators.
            db.execute_batch("INSERT INTO worker_workdir_links(workspace_id,runtime_id,worker_id,workdir_id,alias,linked_at,connection_id,capabilities) VALUES
            ('workspace','external','created','uncertain-dir','former','t2','former-connection','read_only'),
            ('workspace','external','created','awaiting-dir','still-held','t2','held-connection','read_only');").unwrap();
            if !keep_uncertain_link {
                db.execute_batch("UPDATE worker_workdir_links SET unlinked_at='t3' WHERE workdir_id='uncertain-dir';").unwrap();
            }
            let dispatched = cleanup_doc(
                "uncertain",
                "uncertain-dir",
                2,
                Some(json!({
                    "worker":{"runtime_id":"external","worker_id":"created"}, "connection_id":"former-connection",
                    "alias":"former", "expected_generation":"observed", "logical_workdir_attachments":[]
                })),
            );
            let owner: String = db
                .query_row(
                    "SELECT resource_owner FROM external_workdir_grants WHERE grant_id='awaiting'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let intent = encode_intent(
                "workspace",
                "awaiting",
                "fixture-provider",
                2,
                "awaiting-dir",
                decode_resource_owner(Some(&owner)).unwrap(),
            )
            .unwrap();
            for (grant, raw) in [("uncertain", dispatched), ("awaiting", intent)] {
                db.execute("UPDATE external_workdir_grants SET status='revoked',cleanup_state='pending',cleanup_error=?2,cleanup_updated_at=?3 WHERE grant_id=?1", rusqlite::params![grant,raw,NOW]).unwrap();
            }
            let response = json!({"workspace_id":"workspace","grant_id":"old","working_directory_id":"old-dir","provider_instance_id":"fixture-provider",
            "display_name":"Former share","permissions":{"read":true,"write":false,"command":false},"generation":2,"status":"revoked","cleanup_state":"completed","cleanup_failures":[]});
            let history = json!([{"grant_generation":2,"connection_generation":2,"closed_reason":"peer_closed","failures_json":null,"observed_at":NOW}]);
            db.execute("INSERT INTO external_workdir_cleanup_receipts VALUES('workspace','old','old-dir',?1,?2,?3,?4,?5)",
            rusqlite::params![creator, cleanup_doc("old","old-dir",2,None), response.to_string(), history.to_string(), NOW]).unwrap();
            db.execute(
                "INSERT INTO external_workdir_connection_observations VALUES
            (9,'workspace','online-history','fixture-provider',1,2,'activation_failed','[ ]',?1),
            (54,'workspace','online-history','fixture-provider',3,3,'heartbeat_timeout',NULL,?1)",
                [NOW],
            )
            .unwrap();
            db.execute_batch(fault).unwrap();
        })
    })
}

#[test]
fn external_workdir_archive_rejects_retired_overlap_and_conflicting_ownership() {
    for (fault, expected) in [
        (
            "UPDATE workdir_registry SET external_grant_id='awaiting' WHERE workdir_id='live-dir'",
            "grant and registration identities disagree",
        ),
        (
            "UPDATE external_workdir_cleanup_receipts SET workdir_id='live-dir' WHERE grant_id='old'",
            "retired External Workdir identity overlaps",
        ),
        (
            "UPDATE external_workdir_grants SET resource_owner=NULL WHERE grant_id='awaiting'",
            "resource owner disagrees",
        ),
        (
            "UPDATE external_workdir_grants SET cleanup_error=json_set(cleanup_error,'$.request.grant_generation',3) WHERE grant_id='uncertain'",
            "cleanup checkpoint does not match",
        ),
        (
            "UPDATE external_workdir_grants SET cleanup_error=json_set(cleanup_error,'$.resource_snapshot.target.connection_id','different') WHERE grant_id='awaiting'",
            "cleanup checkpoint does not match",
        ),
        (
            "UPDATE external_workdir_cleanup_receipts SET response_json=json_set(response_json,'$.provider_instance_id','different')",
            "cleanup checkpoint does not match",
        ),
        (
            "INSERT INTO external_workdir_connection_observations VALUES(55,'workspace','online-history','fixture-provider',4,4,'peer_closed',NULL,'t0')",
            "connection observation does not match",
        ),
        (
            "INSERT INTO external_workdir_connection_observations VALUES(9223372036854775807,'workspace','online-history','fixture-provider',3,3,'peer_closed',NULL,'t0')",
            "observation ID space exhausted",
        ),
    ] {
        let (_dir, archive) = external_archive(fault);
        let error = Snapshot::read(&archive)
            .err()
            .expect("invalid preimage")
            .to_string();
        assert!(error.contains(expected), "{expected}: {error}");
    }
}

#[test]
fn external_workdir_archive_rejects_release_confirmed_with_live_link() {
    let (_dir, archive) = external_archive_with_link("", true);
    let error = Snapshot::read(&archive)
        .err()
        .expect("conflicting release and live link");
    assert!(
        error
            .to_string()
            .contains("cleanup confirms release while a live link remains"),
        "{error}"
    );
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn external_workdir_archive_retains_grant_and_cleanup_fences_after_postgres_restart() {
    let (dir, archive) = external_archive("");
    let db = Connection::open(&archive).unwrap();
    let owner: String = db
        .query_row(
            "SELECT owner_account_id FROM workspaces WHERE workspace_id='workspace'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let user: String = db
        .query_row(
            "SELECT user_id FROM users WHERE account_id=?1",
            [&owner],
            |r| r.get(0),
        )
        .unwrap();
    drop(db);
    let original = fs::read(&archive).unwrap();
    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let visible = "SELECT to_regnamespace('yoi_catalog') IS NOT NULL";
    let error = Snapshot::read(&archive).unwrap().import(endpoint(&config), async |tx| {
        assert!(!observer.query_one(visible,&[]).await.unwrap().get::<_,bool>(0));
        assert_eq!(tx.execute("DELETE FROM yoi_catalog.external_workdir_connection_observations WHERE observation_id=54", &[]).await.unwrap(),1);
        Ok(())
    }).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("comparison mismatch in external_workdir_connection_observations"),
        "{error}"
    );
    assert!(
        !observer
            .query_one(visible, &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    drop(observer);
    driver.await.unwrap().unwrap();
    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(fs::read(&archive).unwrap(), original);
    fs::rename(&archive, archive.with_extension("parked")).unwrap();
    fs::rename(
        dir.path().join("source.db"),
        dir.path().join("source.parked"),
    )
    .unwrap();
    pg.restart().await;
    let catalog = PostgresCatalog::open_for_serve(endpoint(&config), OpenCatalog::Existing, None)
        .await
        .unwrap();
    let actor = RequestActor {
        account_id: owner,
        user_id: user,
        handle: "rehearsal-admin".into(),
        display_name: "Test owner".into(),
        auth_method: ActorAuthMethod::ApiToken,
    };
    let ExternalGrantInspection::Live {
        grant,
        observations,
        ..
    } = catalog
        .inspect_external_workdir_grant("workspace", "online-history", &actor)
        .await
        .unwrap()
    else {
        panic!("live grant missing")
    };
    assert_eq!(grant.permissions, "read_only");
    let observations = observations.unwrap();
    assert_eq!(observations.len(), 1); // older evidence retained but not current
    assert_eq!(
        observations[0].closed_reason,
        ExternalWorkdirConnectionClosedReason::HeartbeatTimeout
    );
    let ExternalGrantInspection::Retired {
        response,
        observations,
    } = catalog
        .inspect_external_workdir_grant("workspace", "old", &actor)
        .await
        .unwrap()
    else {
        panic!("retired receipt missing")
    };
    assert_eq!(response.cleanup_state, "completed");
    assert_eq!(observations.unwrap().len(), 1);
    assert!(
        catalog
            .get_external_workdir_grant("workspace", "old")
            .await
            .unwrap()
            .is_none()
    );
    let uncertain = catalog
        .external_workdir_cleanup_operation("workspace", "uncertain")
        .await
        .unwrap()
        .unwrap();
    assert!(uncertain.operation().runtime_dispatched && !uncertain.operation().settled);
    let request = &uncertain.operation().request;
    let (a, b) = tokio::join!(
        catalog.begin_external_workdir_cleanup_operation(request, &[], NEXT),
        catalog.begin_external_workdir_cleanup_operation(request, &[], NEXT)
    );
    for reply in [a, b] {
        let CleanupAdmission::Existing(saved) = reply.unwrap() else {
            panic!("imported cleanup must not be admitted again")
        };
        assert_eq!(saved.raw(), uncertain.raw());
    }
    assert!(
        catalog
            .mark_external_workdir_cleanup_runtime_dispatched(&uncertain, NEXT)
            .await
            .is_err()
    );
    let mut changed = request.clone();
    changed.operation_id.push_str("-changed");
    assert!(
        catalog
            .begin_external_workdir_cleanup_operation(&changed, &[], NEXT)
            .await
            .is_err()
    );
    let awaiting = catalog
        .external_workdir_cleanup_intent("workspace", "awaiting")
        .await
        .unwrap()
        .expect("unreleased intent persists with its live link");
    assert_eq!(
        awaiting.resource_target().unwrap().connection_id,
        "held-connection"
    );
    assert!(
        catalog
            .record_external_workdir_connection_observation(
                &grant,
                3,
                ExternalWorkdirConnectionClosedReason::PeerClosed,
                None,
                NEXT
            )
            .await
            .unwrap()
    );
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let row = observer.query_one("SELECT (SELECT max(observation_id) FROM yoi_catalog.external_workdir_connection_observations),
        nextval('yoi_catalog.typed_ticket_service_outbox_sequence_seq'),
        (SELECT count(*) FROM yoi_catalog.worker_workdir_links WHERE workdir_id='awaiting-dir' AND unlinked_at IS NULL)", &[]).await.unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (55, 11, 1)
    );
    assert!(observer.execute("UPDATE yoi_catalog.worker_workdir_links SET capabilities='all' WHERE workdir_id='awaiting-dir'", &[]).await.is_err());
    assert!(observer.execute("INSERT INTO yoi_catalog.workdir_registry(workspace_id,workdir_id,source_kind,external_grant_id,materialization_status,cleanliness,created_at,updated_at)
        VALUES('workspace','old-dir','external_grant','old','unknown','unknown','t1','t1')", &[]).await.is_err());
    drop(observer);
    driver.await.unwrap().unwrap();
    pg.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn sqlite_audit_history_survives_restart_without_provider_ownership() {
    let (dir, archive) = external_archive(
        "UPDATE external_workdir_grants SET status='online' WHERE grant_id='online-history';
         INSERT INTO audit_events(workspace_id,audit_event_id,created_at,actor_kind,actor_key,
             actor_display,actor_source_kind,actor_source_key,action,target_kind,target_id,outcome,request_id,summary)
         SELECT workspace_id,'legacy-audit',updated_at,'account',created_by,'Former actor',
             'retained','old-source','external_workdir_provider_connected','external_workdir_grant',
             grant_id,'online',NULL,'workdir_id=live-dir generation=3 ownership=postgres_session_v1'
         FROM external_workdir_grants WHERE grant_id='online-history';",
    );
    let original = fs::read(&archive).unwrap();
    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let visible = "SELECT to_regnamespace('yoi_catalog') IS NOT NULL";
    let mismatch = Snapshot::read(&archive)
        .unwrap()
        .import(endpoint(&config), async |tx| {
            assert!(!observer.query_one(visible, &[]).await.unwrap().get::<_, bool>(0));
            assert_eq!(tx.execute("UPDATE yoi_catalog.audit_events SET sqlite_imported=FALSE WHERE audit_event_id='legacy-audit'", &[]).await.unwrap(), 1);
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(
        mismatch
            .to_string()
            .contains("comparison mismatch in audit_events"),
        "{mismatch}"
    );
    assert!(
        !observer
            .query_one(visible, &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    drop(observer);
    driver.await.unwrap().unwrap();

    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(fs::read(&archive).unwrap(), original);
    fs::rename(&archive, archive.with_extension("parked")).unwrap();
    fs::rename(
        dir.path().join("source.db"),
        dir.path().join("source.parked"),
    )
    .unwrap();
    pg.restart().await;
    let catalog = PostgresCatalog::open_for_serve(endpoint(&config), OpenCatalog::Existing, None)
        .await
        .unwrap();
    let grant = catalog
        .get_external_workdir_grant("workspace", "online-history")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(grant.status, "online");
    let recovery = catalog
        .reconcile_external_workdir_provider(&grant, NEXT)
        .await
        .unwrap();
    assert!(!recovery.recovered() && !recovery.owner_present());
    let unchanged = catalog
        .get_external_workdir_grant("workspace", "online-history")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            unchanged.status.as_str(),
            unchanged.generation,
            unchanged.updated_at.as_str()
        ),
        ("online", 3, NOW)
    );
    assert!(unchanged.reconnect_deadline_at.is_none());
    catalog
        .record_external_workdir_audit(
            "workspace",
            "account",
            &grant.created_by,
            "external_workdir_read_observed",
            &grant.grant_id,
            Some("native-request"),
            "observed",
            "operator detail",
            NEXT,
        )
        .await
        .unwrap();
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let rows = observer
        .query(
            "SELECT sqlite_imported, actor_source_key, request_id, action
        FROM yoi_catalog.audit_events ORDER BY sqlite_imported DESC",
            &[],
        )
        .await
        .unwrap();
    let read = |r: &tokio_postgres::Row| {
        (
            r.get::<_, bool>(0),
            r.get::<_, Option<String>>(1),
            r.get::<_, Option<String>>(2),
            r.get::<_, String>(3),
        )
    };
    assert_eq!(
        rows.iter().map(read).collect::<Vec<_>>(),
        vec![
            (
                true,
                Some("old-source".to_owned()),
                None,
                "external_workdir_provider_connected".to_owned()
            ),
            (
                false,
                None,
                Some("native-request".to_owned()),
                "external_workdir_read_observed".to_owned()
            ),
        ]
    );
    drop(observer);
    driver.await.unwrap().unwrap();
    drop(catalog);
    pg.stop();
}
