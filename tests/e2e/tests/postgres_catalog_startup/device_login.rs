use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_device_login_survives_pg_and_server_restart_and_exchanges_once() {
    use server_api::{DeviceLoginPollResponse, DeviceLoginPollStatus, DeviceLoginStartResponse};
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let product = Product::with_selector(CatalogSelector::Product);
    let config = product.config("device-login.toml", &pg_config, CATALOG_ID);
    let browser = "https://device-login.example.test";
    let mut doc: toml::Table = fs::read_to_string(&config).unwrap().parse().unwrap();
    doc.insert(
        "browser".into(),
        toml::toml! { public_urls = ["https://device-login.example.test"] }.into(),
    );
    fs::write(&config, doc.to_string()).unwrap();
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let first = product.serve(&config, true);
    let url = ready(&first, &http).await;
    let admin = product.hosting_admin(&config, "device-admin");
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let session = "synthetic-device-browser-session";
    db.execute("INSERT INTO yoi_catalog.browser_sessions VALUES ('device-session',$1,$2,'fixture','2099-01-01T00:00:00Z',NULL)", &[&token_hash(session), &admin["user"]["user_id"].as_str().unwrap()]).await.unwrap();
    let user_cookie = format!("yoi_workspace_session={session}");
    let start = async |url: &str, browser_auth: bool| -> DeviceLoginStartResponse {
        let mut request = http
            .post(format!("{url}/api/auth/device-login/start"))
            .json(&serde_json::json!({"client_name":"device migration test"}));
        if browser_auth {
            request = request
                .header(reqwest::header::COOKIE, &user_cookie)
                .header(reqwest::header::ORIGIN, browser);
        }
        let response = request.send().await.unwrap().error_for_status().unwrap();
        assert_eq!(
            response.headers()[reqwest::header::CACHE_CONTROL],
            "no-store"
        );
        response.json().await.unwrap()
    };
    let flow = start(&url, false).await;
    let expiring = start(&url, true).await;
    assert_eq!(flow.verification_uri, format!("{browser}/login/device"));
    let poll = async |url: &str, device_code: &str| -> DeviceLoginPollResponse {
        http.post(format!("{url}/api/auth/device-login/poll"))
            .json(&serde_json::json!({"device_code":device_code}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    };
    assert_eq!(
        poll(&url, &flow.device_code).await.status,
        DeviceLoginPollStatus::Pending
    );
    let approve = |url: &str, code: &str| {
        http.post(format!("{url}/api/auth/device-login/approve"))
            .json(&serde_json::json!({"user_code":code}))
    };
    let check_cookie_origin = |operation: &str, body: serde_json::Value| {
        http.post(format!("{url}/api/auth/device-login/{operation}"))
            .header(reqwest::header::COOKIE, &user_cookie)
            .json(&body)
    };
    for origin in [None, Some("https://untrusted.example.test")] {
        for (operation, body) in [
            ("start", serde_json::json!({"client_name":"rejected"})),
            ("approve", serde_json::json!({"user_code":flow.user_code})),
            // The Origin gate must run before the JSON extractor.
            ("approve", serde_json::json!({})),
            ("poll", serde_json::json!({"device_code":flow.device_code})),
        ] {
            let mut request = check_cookie_origin(operation, body);
            if let Some(origin) = origin {
                request = request.header(reqwest::header::ORIGIN, origin);
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{operation}");
            assert_eq!(
                response.headers()[reqwest::header::CACHE_CONTROL],
                "no-store"
            );
        }
    }
    // Neither an unusable bearer nor a cookie by itself can choose bearer admission.
    let poll_body = serde_json::json!({"device_code":flow.device_code});
    assert_eq!(
        check_cookie_origin("poll", poll_body.clone())
            .bearer_auth("unrecognized-fixture-bearer")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let pending = check_cookie_origin("poll", poll_body.clone())
        .bearer_auth(admin["access_token"].as_str().unwrap())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<DeviceLoginPollResponse>()
        .await
        .unwrap();
    assert_eq!(pending.status, DeviceLoginPollStatus::Pending);
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM yoi_catalog.device_authorizations",
            &[]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        2
    );
    assert_eq!(
        approve(&url, &flow.user_code)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let pending = check_cookie_origin("poll", poll_body.clone())
        .header(reqwest::header::ORIGIN, browser)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<DeviceLoginPollResponse>()
        .await
        .unwrap();
    assert_eq!(pending.status, DeviceLoginPollStatus::Pending);
    assert_eq!(
        approve(&url, &flow.user_code)
            .header(reqwest::header::ORIGIN, browser)
            .header(reqwest::header::COOKIE, &user_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // Reject a browser poll even when it could otherwise consume the approved
    // flow. The PG row and the digest-only issuance record must stay untouched.
    let response = check_cookie_origin("poll", poll_body).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM yoi_catalog.api_tokens WHERE label='device migration test'",
            &[],
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        0
    );
    let row = db.query_one("SELECT approved_user_id, consumed FROM yoi_catalog.device_authorizations WHERE device_digest=$1", &[&token_hash(&flow.device_code)]).await.unwrap();
    assert_eq!(
        Some(row.get::<_, &str>(0)),
        admin["user"]["user_id"].as_str()
    );
    assert!(!row.get::<_, bool>(1));
    db.execute("UPDATE yoi_catalog.device_authorizations SET expires_at=clock_timestamp()-interval '1 second' WHERE device_digest=$1", &[&token_hash(&expiring.device_code)]).await.unwrap();
    first.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.restart().await;

    let second = product.serve(&config, false);
    let url = ready(&second, &http).await;
    assert_eq!(
        poll(&url, &expiring.device_code).await.status,
        DeviceLoginPollStatus::Expired
    );
    // These are concurrent observations of one documented single-consume
    // resource, with no network or commit-unknown outcome in the test.
    let (a, b) = tokio::join!(poll(&url, &flow.device_code), poll(&url, &flow.device_code));
    let (issued, other) = if a.status == DeviceLoginPollStatus::Approved {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(issued.status, DeviceLoginPollStatus::Approved);
    assert_eq!(other.status, DeviceLoginPollStatus::Consumed);
    assert!(other.access_token.is_none());
    let raw_token = issued.access_token.unwrap();
    let response = http
        .get(format!("{url}{ACCESS}"))
        .bearer_auth(&raw_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(response.json::<Value>().await.unwrap()["is_admin"], true);
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let row = db.query_one("SELECT count(*), bool_and(token_hash=$1) FROM yoi_catalog.api_tokens WHERE label='device migration test'", &[&token_hash(&raw_token)]).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);
    assert!(row.get::<_, bool>(1));
    second.shutdown().unwrap();
    let third = product.serve(&config, false);
    let url = ready(&third, &http).await;
    assert_eq!(
        poll(&url, &flow.device_code).await.status,
        DeviceLoginPollStatus::Consumed
    );
    third.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
