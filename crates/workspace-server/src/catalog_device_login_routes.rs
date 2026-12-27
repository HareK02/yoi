//! Device login uses the same HTTP contract on both catalog backends.

use super::*;
use crate::worker_source::PostgresCatalog;
use api_macros::Operation;
use server_api::server_api_operations::{
    AuthDeviceLoginApprove, AuthDeviceLoginPoll, AuthDeviceLoginStart,
};

// Match the generated Auth route error envelope, including on DB failure.
struct DeviceLoginError(Error);

impl From<Error> for DeviceLoginError {
    fn from(error: Error) -> Self {
        Self(error)
    }
}

impl IntoResponse for DeviceLoginError {
    fn into_response(self) -> Response {
        let error = ApiError::from(self.0).into_repository_api_error();
        api_macros::axum::http_error_response(
            api_macros::axum::status(api_macros::HttpError::status_code(&error)),
            error,
        )
    }
}

type DeviceResult<T> = std::result::Result<Json<T>, DeviceLoginError>;

#[derive(Clone)]
struct DeviceLogin {
    catalog: Arc<PostgresCatalog>,
    browser_origins: Arc<[String]>,
}

pub(super) fn router(catalog: Arc<PostgresCatalog>, browser_origins: Arc<[String]>) -> Router {
    let state = DeviceLogin {
        catalog,
        browser_origins,
    };
    Router::new()
        .route(AuthDeviceLoginStart::METADATA.path, post(start))
        .route(AuthDeviceLoginApprove::METADATA.path, post(approve))
        .route(AuthDeviceLoginPoll::METADATA.path, post(poll))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_cookie_origin,
        ))
        .layer(middleware::from_fn(no_store))
        .with_state(state)
}

async fn enforce_cookie_origin(
    State(state): State<DeviceLogin>,
    request: Request,
    next: middleware::Next,
) -> Response {
    // Match the shared auth router's admission before the body is extracted.
    // Credential resolution (not the presence of a cookie) selects this policy:
    // a live bearer takes precedence; unauthenticated devices can start/poll.
    let headers = request.headers();
    let bearer = crate::auth::parse_bearer(headers);
    let session = parse_cookie(headers, crate::config::DEFAULT_AUTH_COOKIE_NAME);
    if !request.method().is_safe() && (bearer.is_some() || session.is_some()) {
        match state.catalog.resolve_request_actor(bearer, session).await {
            Ok(Some(actor))
                if actor.auth_method == ActorAuthMethod::BrowserSession
                    && !allowed_request_origin_from(&state.browser_origins, headers) =>
            {
                return forbidden_server_response(
                    "cookie-authenticated mutations require an allowed Browser origin",
                );
            }
            Err(error) => return DeviceLoginError(error).into_response(),
            _ => {}
        }
    }
    // Approval still rechecks live credentials and Origin in its transaction;
    // this middleware's observation is not an authorization for that write.
    next.run(request).await
}

async fn no_store(request: Request, next: middleware::Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn start(
    State(state): State<DeviceLogin>,
    Json(request): Json<DeviceLoginStartRequest>,
) -> DeviceResult<DeviceLoginStartResponse> {
    let origin = state.browser_origins.first().ok_or_else(|| {
        auth_error(
            "webauthn_origin_not_allowed",
            "browser origin is not explicitly configured",
        )
    })?;
    if request
        .client_name
        .as_deref()
        .is_some_and(|name| name.contains('\0'))
    {
        return Err(
            Error::InvalidInput("device login client name must not contain NUL".into()).into(),
        );
    }
    let verification_uri = format!("{}/login/device", origin.trim_end_matches('/'));
    for _ in 0..8 {
        let device_code = mint_secret("yoi_device");
        let user_code = new_user_code();
        if state
            .catalog
            .reserve_device_login(&device_code, &user_code, request.client_name.as_deref())
            .await?
        {
            return Ok(Json(DeviceLoginStartResponse {
                verification_uri_complete: format!("{verification_uri}?user_code={user_code}"),
                verification_uri,
                user_code,
                device_code,
                expires_in: 600,
                interval: 5,
            }));
        }
    }
    Err(auth_error(
        "device_login_code_allocation_failed",
        "could not allocate a unique device login user code",
    )
    .into())
}

async fn approve(
    State(state): State<DeviceLogin>,
    headers: HeaderMap,
    Json(request): Json<DeviceLoginApproveRequest>,
) -> Response {
    let origin_allowed = allowed_request_origin_from(&state.browser_origins, &headers);
    if headers.contains_key(ORIGIN) && !origin_allowed {
        return DeviceLoginError(Error::WorkspacePermissionDenied(
            "device login approval requires a configured Browser origin when supplied".into(),
        ))
        .into_response();
    }
    let code = request.user_code.trim().to_ascii_uppercase();
    if code.contains('\0') {
        return DeviceLoginError(auth_error(
            "unknown_device_login_code",
            "device login code does not exist",
        ))
        .into_response();
    }
    match state
        .catalog
        .approve_device_login(
            &code,
            crate::auth::parse_bearer(&headers),
            parse_cookie(&headers, crate::config::DEFAULT_AUTH_COOKIE_NAME),
            origin_allowed,
        )
        .await
    {
        Ok(Some(actor)) => Json(DeviceLoginApproveResponse {
            status: DeviceLoginApprovalStatus::Approved,
            user: actor.user(),
        })
        .into_response(),
        Ok(None) => repository_api_rejection(
            AuthDeviceLoginApprove::METADATA.path,
            StatusCode::UNAUTHORIZED,
            "request requires a browser session or Bearer API token",
        ),
        Err(error) => DeviceLoginError(error).into_response(),
    }
}

async fn poll(
    State(state): State<DeviceLogin>,
    Json(request): Json<DeviceLoginPollRequest>,
) -> DeviceResult<DeviceLoginPollResponse> {
    Ok(Json(
        state
            .catalog
            .poll_device_login(&request.device_code)
            .await?,
    ))
}
