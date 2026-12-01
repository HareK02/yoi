// Real-store transaction probes on independent copies of the verified fixture schema.
// Migration and persisted reopen behavior are covered by the store's startup tests.
mod addition_code_store {
    use super::*;



    #[test]
    fn addition_code_issuance_rechecks_session_and_stores_only_hash() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        let now = crate::auth::now_rfc3339();
        store.with_conn(|conn| {
            conn.execute("INSERT INTO accounts VALUES('a','user','owner','Owner',?1,?1)",[&now])?;
            conn.execute("INSERT INTO users VALUES('u','a','owner','Owner',?1,?1)",[&now])?;
            conn.execute("INSERT INTO browser_sessions(session_id,token_hash,user_id,created_at,expires_at) VALUES('s','hash','u',?1,?2)",params![now,crate::auth::rfc3339_after(chrono::Duration::days(1))])?;
            Ok(())
        }).unwrap();
        let user = store.get_user("u").unwrap().unwrap();
        let issued = store
            .issue_addition_code(&user, "hash", "https://a.test", "a.test")
            .unwrap();
        let row = store
            .with_conn(|conn| {
                Ok(
                    conn.query_row("SELECT code_hash FROM passkey_addition_codes", [], |r| {
                        r.get::<_, String>(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(row, crate::auth::token_hash(&issued.code));
        assert!(!format!("{issued:?}").contains(&issued.code));
        let expiry = chrono::DateTime::parse_from_rfc3339(&issued.expires_at).unwrap();
        assert!(
            expiry
                .signed_duration_since(chrono::Utc::now())
                .num_seconds()
                <= 900
        );
        assert!(
            expiry
                .signed_duration_since(chrono::Utc::now())
                .num_seconds()
                >= 895
        );
        store
            .with_conn(|conn| {
                conn.execute("UPDATE browser_sessions SET revoked_at=?1", [now])?;
                Ok(())
            })
            .unwrap();
        // Retain the previously read user/hash: the write must not trust those snapshots.
        assert!(
            store
                .issue_addition_code(&user, "hash", "https://a.test", "a.test")
                .is_err()
        );
        assert!(
            store
                .revoke_addition_code(&user, "hash", &issued.issuance_id)
                .is_err()
        );
        let current: String = store
            .with_conn(|conn| {
                Ok(
                    conn.query_row("SELECT issuance_id FROM passkey_addition_codes", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(current, issued.issuance_id);
    }
}
