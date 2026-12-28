use super::*;
use tokio_postgres::error::SqlState;

const SECOND_USER: &str =
    "INSERT INTO accounts VALUES ('other-account','user','other','Other','t0','t0');
    INSERT INTO users VALUES ('other-user','other-account','other','Other','t0','t0');";
const CREDENTIAL: &str = "INSERT INTO passkey_credentials
    SELECT 'saved-key',user_id,'fixture-cose',NULL,31,'t0','t1' FROM users WHERE handle='rehearsal-admin';
    UPDATE passkey_metadata SET key_reference='saved-reference', normal_login_verified_at='t1';";

#[test]
fn passkey_receipt_with_another_users_credential_is_rejected_in_preflight() {
    let (_dir, path) = archive(&format!(
        "{SECOND_USER}{CREDENTIAL}
         INSERT INTO passkey_addition_receipts VALUES ('saved','saved-key','other-user','original-reference');"
    ));
    let original = std::fs::read(&path).unwrap();
    let error = Snapshot::read(&path)
        .err()
        .expect("must reject mismatched ownership");
    assert!(
        error
            .to_string()
            .contains("passkey addition receipt lacks its credential owner")
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn passkey_state_reconciles_without_new_credentials_or_authentication() {
    let (_dir, path) = archive(&format!(
        "{SECOND_USER}{CREDENTIAL}
         INSERT INTO auth_challenges VALUES
             ('pending','passkey_login','login-value',NULL,'example.test','https://example.test',NULL,
              '2999-01-01T00:00:00Z','2026-01-01T00:00:00Z',NULL);
         INSERT INTO auth_challenges
             SELECT 'consumed','passkey_registration','registration-value',user_id,
                 'example.test','https://example.test','{{  \"target\" : \"対照\" }}',
                 '2026-01-01T00:00:00Z','2025-01-01T00:00:00Z','2025-01-01T00:01:00Z'
             FROM users WHERE handle='rehearsal-admin';
         INSERT INTO passkey_addition_codes VALUES
             ('other-user','locked-issuance','fixture-expired-hash','https://old.example.test','old.example.test',
              '2020-01-01T00:00:00Z',5);
         INSERT INTO passkey_addition_codes
             SELECT user_id,'pending-issuance','fixture-pending-hash','https://example.test','example.test',
                    '2999-01-01T00:00:00Z',2 FROM users WHERE handle='rehearsal-admin';
         INSERT INTO passkey_addition_receipts
             SELECT 'absent-challenge',credential_id,user_id,'original-reference' FROM passkey_credentials;"
    ));
    let original = std::fs::read(&path).unwrap();
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    PostgresCatalog::import_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    let (db, connection) = config.connect(NoTls).await.unwrap();
    let _connection = tokio::spawn(connection);
    db.batch_execute("SET search_path=yoi_catalog,pg_temp")
        .await
        .unwrap();
    let row = db
        .query_one(
            "SELECT r.authentication_reference,m.key_reference,c.sign_count,
                (SELECT count(*) FROM passkey_credentials), (SELECT count(*) FROM browser_sessions)
           FROM passkey_addition_receipts r
           JOIN passkey_credentials c USING (credential_id,user_id)
           JOIN passkey_metadata m USING (credential_id)
          WHERE r.challenge_id='absent-challenge'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, &str>(0), "original-reference");
    assert_eq!(row.get::<_, &str>(1), "saved-reference");
    assert_eq!(row.get::<_, i64>(2), 31);
    assert_eq!(row.get::<_, i64>(3), 1);
    assert_eq!(row.get::<_, i64>(4), 0);
    let mismatch = db
        .execute(
            "UPDATE passkey_addition_receipts SET user_id='other-user'",
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(mismatch.code(), Some(&SqlState::FOREIGN_KEY_VIOLATION));

    // Independent verification must catch a change to consumed state, not
    // merely compare row counts or treat expired challenges as discardable.
    db.execute(
        "UPDATE auth_challenges SET consumed_at=NULL WHERE challenge_id='consumed'",
        &[],
    )
    .await
    .unwrap();
    let difference = PostgresCatalog::verify_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap_err();
    assert!(
        difference
            .to_string()
            .contains("comparison mismatch in auth_challenges")
    );
    db.execute(
        "DELETE FROM passkey_credentials WHERE credential_id='saved-key'",
        &[],
    )
    .await
    .unwrap();
    let dependent_rows = db.query_one(
        "SELECT (SELECT count(*) FROM passkey_metadata) + (SELECT count(*) FROM passkey_addition_receipts)",
        &[],
    ).await.unwrap().get::<_, i64>(0);
    assert_eq!(dependent_rows, 0);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    fixture.stop();
}
