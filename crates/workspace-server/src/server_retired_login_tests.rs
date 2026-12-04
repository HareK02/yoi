// Retired input and persisted-ceremony admission must fail at the real HTTP/store
// boundary, without issuing a session or rewriting a previously saved key.

impl Fixture {
    fn session_count(&self) -> i64 {
        self.api
            .config_store
            .with_conn(|conn| {
                Ok(
                    conn.query_row("SELECT COUNT(*) FROM browser_sessions", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .unwrap()
    }
}

#[tokio::test]
async fn identified_login_inputs_are_rejected_without_challenges_or_sessions() {
    let f = Fixture::new().await;
    for body in [
        serde_json::json!({"handle":"owner"}),
        serde_json::json!({"handle":""}),
        serde_json::json!({"handle":null}),
        serde_json::json!({"account_id":"owner"}),
        serde_json::json!({"user_id":"owner"}),
        serde_json::json!({"username":"owner"}),
    ] {
        let (status, headers, _) = f
            .post(
                "/api/auth/passkeys/login/options",
                None,
                Some(ORIGIN_URL),
                body,
            )
            .await;
        assert!(status.is_client_error());
        assert!(!headers.contains_key(axum::http::header::SET_COOKIE));
    }
    let challenges: i64 = f
        .api
        .config_store
        .with_conn(|conn| {
            Ok(conn.query_row("SELECT COUNT(*) FROM auth_challenges", [], |row| row.get(0))?)
        })
        .unwrap();
    assert_eq!(challenges, 0);
    assert_eq!(f.session_count(), 0);
}

#[tokio::test]
async fn saved_identified_ceremony_and_random_handle_key_cannot_issue_session_or_rewrite_owner() {
    let f = Fixture::new().await;
    let api = ServerAuthApi::from(&f.api);
    let user = allocate_new_user(&api, "old-owner", None).unwrap();
    let webauthn = webauthn_for_auth(&auth_public_config(&api.config).unwrap()).unwrap();
    let (mut options, registration) = webauthn
        .start_passkey_registration(Uuid::now_v7(), &user.handle, &user.display_name, None)
        .unwrap();
    let selection = options.public_key.authenticator_selection.as_mut().unwrap();
    selection.resident_key = Some(webauthn_rs_proto::ResidentKeyRequirement::Required);
    selection.require_resident_key = true;
    let mut key = authenticator();
    let credential = key
        .do_registration(Url::parse(ORIGIN_URL).unwrap(), options)
        .unwrap();
    let passkey = webauthn
        .finish_passkey_registration(&credential, &registration)
        .unwrap();
    let record = PasskeyCredentialRecord {
        credential_id: passkey_credential_id(&passkey).unwrap(),
        user_id: user.user_id.clone(),
        public_key_cose: serde_json::to_string(&passkey).unwrap(),
        transports_json: None,
        sign_count: 0,
        created_at: crate::auth::now_rfc3339(),
        last_used_at: None,
    };
    f.api
        .store
        .register_verified_passkey(
            &PasskeyRegistrationTarget::NewAccount { user: user.clone() },
            &record,
        )
        .unwrap();
    // This is a genuine old-style signed assertion, not an invalid verifier fake.
    let (options, verifier) = webauthn.start_passkey_authentication(&[passkey]).unwrap();
    let credential = key
        .do_authentication(Url::parse(ORIGIN_URL).unwrap(), options)
        .unwrap();
    webauthn
        .finish_passkey_authentication(&credential, &verifier)
        .unwrap();
    let challenge_id = new_id("retired-login");
    f.api
        .store
        .put_auth_challenge(&AuthChallengeRecord {
            challenge_id: challenge_id.clone(),
            ceremony: "passkey_login".into(),
            challenge: challenge_id.clone(),
            user_id: Some(user.user_id.clone()),
            rp_id: "workspace.test".into(),
            origin: ORIGIN_URL.into(),
            state_json: Some(serde_json::json!({"mode":"legacy", "verifier":verifier}).to_string()),
            expires_at: rfc3339_after(Duration::minutes(5)),
            created_at: crate::auth::now_rfc3339(),
            consumed_at: None,
        })
        .unwrap();
    let request = serde_json::to_value(PasskeyLoginCompleteRequest {
        challenge_id,
        credential,
    })
    .unwrap();
    for expected_error in [
        "webauthn_state_deserialize_failed",
        "invalid_passkey_challenge",
    ] {
        let response = f
            .post(
                "/api/auth/passkeys/login/complete",
                None,
                Some(ORIGIN_URL),
                request.clone(),
            )
            .await;
        assert!(!response.1.contains_key(axum::http::header::SET_COOKIE));
        rejected(response, StatusCode::BAD_REQUEST, expected_error);
        assert_eq!(f.session_count(), 0);
    }
    // Discoverability does not make an old random handle match the saved owner.
    let normal = f.discoverable_request(&mut key).await;
    let response = f
        .post(
            "/api/auth/passkeys/login/complete",
            None,
            Some(ORIGIN_URL),
            serde_json::to_value(normal).unwrap(),
        )
        .await;
    assert!(!response.1.contains_key(axum::http::header::SET_COOKIE));
    rejected(response, StatusCode::BAD_REQUEST, "passkey_user_mismatch");
    assert_eq!(f.session_count(), 0);
    assert_eq!(
        f.api
            .store
            .get_passkey_credential(&record.credential_id)
            .unwrap()
            .as_ref(),
        Some(&record)
    );
    assert!(
        f.api.store.list_passkey_summaries(&user.user_id).unwrap()[0]
            .normal_login_verified_at
            .is_none()
    );
}
