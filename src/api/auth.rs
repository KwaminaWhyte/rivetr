use argon2::{
    password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier},
    Argon2,
};
use axum::{
    body::Body,
    extract::{FromRequestParts, State},
    http::{request::Parts, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use rand::RngExt;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use subtle::ConstantTimeEq;

use crate::db::{
    actions, resource_types, LoginRequest, LoginResponse, Session, TeamInvitation,
    TeamMemberWithUser, User, UserResponse,
};
use crate::AppState;
use serde::{Deserialize, Serialize};

use super::audit::{audit_log, ClientIp};

/// Response for setup status check
#[derive(Serialize)]
pub struct SetupStatusResponse {
    pub needs_setup: bool,
}

/// Request for initial setup
#[derive(Deserialize)]
pub struct SetupRequest {
    pub email: String,
    pub password: String,
    pub name: String,
}

/// Request to start the forgot-password flow
#[derive(Deserialize)]
pub struct ForgotPasswordRequest {
    pub email: String,
}

/// Request to complete a password reset using an emailed token
#[derive(Deserialize)]
pub struct ResetPasswordRequest {
    pub token: String,
    pub password: String,
}

/// Request to change the password while authenticated
#[derive(Deserialize)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

/// Generic message response
#[derive(Serialize)]
pub struct MessageResponse {
    pub message: String,
}

/// How long a password-reset token stays valid.
pub(crate) const RESET_TOKEN_TTL_MINUTES: i64 = 30;

/// Hash a password using Argon2
pub fn hash_password(password: &str) -> Result<String, argon2::password_hash::Error> {
    // The salt is drawn from the OS RNG inside argon2 (its default `getrandom` feature).
    let hash: PasswordHash = Argon2::default().hash_password(password.as_bytes())?;
    Ok(hash.to_string())
}

/// Verify a password against a hash
pub fn verify_password(password: &str, hash: &str) -> bool {
    let parsed_hash = match PasswordHash::new(hash) {
        Ok(h) => h,
        Err(_) => return false,
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed_hash)
        .is_ok()
}

/// Fixed Argon2id hash (default params) verified when a login email is unknown,
/// so the response time does not reveal whether the account exists (SEC-L4).
const DUMMY_PASSWORD_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$YV7nkmNRrv3h4p9AvIq39w$UKztE6Ar1ZW8jjV0Qq+gxjH8Cj03Sm121mqENNQ7wuI";

/// Generate a random token
fn generate_token() -> String {
    let mut rng = rand::rng();
    let bytes: [u8; 32] = rng.random();
    hex::encode(bytes)
}

/// Hash a token for storage
fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

/// Generate a session token and return (raw_token, token_hash)
/// Public so it can be used by OAuth login flow
pub fn generate_session_token() -> (String, String) {
    let token = generate_token();
    let hash = hash_token(&token);
    (token, hash)
}

/// Validate password strength
/// Returns None if valid, or Some(error_message) if invalid
fn validate_password_strength(password: &str) -> Option<String> {
    if password.len() < 12 {
        return Some("Password must be at least 12 characters".to_string());
    }

    let has_uppercase = password.chars().any(|c| c.is_uppercase());
    let has_lowercase = password.chars().any(|c| c.is_lowercase());
    let has_digit = password.chars().any(|c| c.is_ascii_digit());
    let has_special = password.chars().any(|c| !c.is_alphanumeric());

    if !has_uppercase {
        return Some("Password must contain at least one uppercase letter".to_string());
    }
    if !has_lowercase {
        return Some("Password must contain at least one lowercase letter".to_string());
    }
    if !has_digit {
        return Some("Password must contain at least one digit".to_string());
    }
    if !has_special {
        return Some("Password must contain at least one special character".to_string());
    }

    // Check for common weak passwords
    let common_passwords = [
        "password123!",
        "Password123!",
        "Admin123!@#",
        "Welcome123!",
        "Qwerty123!@#",
        "Changeme123!",
        "Letmein123!@",
        "123456789Ab!",
    ];
    let lower = password.to_lowercase();
    for common in common_passwords {
        if lower.contains(&common.to_lowercase()) {
            return Some("Password is too common. Please choose a stronger password.".to_string());
        }
    }

    None
}

/// Login endpoint
pub async fn login(
    State(state): State<Arc<AppState>>,
    client_ip: ClientIp,
    Json(request): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, (StatusCode, String)> {
    // SEC-H3: per-account throttle, checked before any password work
    let throttle_key = crate::api::login_throttle::LoginThrottle::key(&request.email);
    if let Err(retry_after) = state.rate_limiter.login_throttle().check(&throttle_key) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "Too many failed login attempts. Try again in {} seconds.",
                retry_after
            ),
        ));
    }

    // Find user by email
    let user: Option<User> = sqlx::query_as("SELECT * FROM users WHERE email = ?")
        .bind(&request.email)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // SEC-L4: always run one Argon2 verify so unknown emails take as long as bad passwords
    let password_ok = match &user {
        Some(user) => verify_password(&request.password, &user.password_hash),
        None => {
            let _ = verify_password(&request.password, DUMMY_PASSWORD_HASH);
            false
        }
    };

    let user = match user {
        Some(user) if password_ok => user,
        _ => {
            state
                .rate_limiter
                .login_throttle()
                .record_failure(&throttle_key);
            return Err((StatusCode::UNAUTHORIZED, "Invalid credentials".to_string()));
        }
    };

    // Password is correct. For 2FA users the counter is cleared only after the second
    // factor succeeds, so a stolen password cannot reset the 2FA throttle.
    if !user.totp_enabled {
        state
            .rate_limiter
            .login_throttle()
            .record_success(&throttle_key);
    }

    // Check if 2FA is enabled for this user
    if user.totp_enabled {
        // Create a short-lived temporary session (5 minutes) for 2FA validation
        let temp_token = generate_token();
        let temp_token_hash = hash_token(&temp_token);
        let temp_expires_at = chrono::Utc::now()
            .checked_add_signed(chrono::Duration::minutes(5))
            .unwrap()
            .to_rfc3339();

        let temp_session_id = uuid::Uuid::new_v4().to_string();
        // SEC-C2: flag this as a pending-2FA session. The auth middleware rejects
        // is_pending_2fa=1 sessions, so this token only works against /2fa/validate.
        sqlx::query(
            "INSERT INTO sessions (id, user_id, token_hash, expires_at, is_pending_2fa) VALUES (?, ?, ?, ?, 1)",
        )
        .bind(&temp_session_id)
        .bind(&user.id)
        .bind(&temp_token_hash)
        .bind(&temp_expires_at)
        .execute(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        return Ok(Json(LoginResponse {
            token: temp_token,
            user: UserResponse::from(user),
            requires_2fa: Some(true),
        }));
    }

    // Generate token
    let token = generate_token();
    let token_hash = hash_token(&token);

    // Calculate expiration (7 days from now)
    let expires_at = chrono::Utc::now()
        .checked_add_signed(chrono::Duration::days(7))
        .unwrap()
        .to_rfc3339();

    // Create session
    let session_id = uuid::Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO sessions (id, user_id, token_hash, expires_at) VALUES (?, ?, ?, ?)")
        .bind(&session_id)
        .bind(&user.id)
        .bind(&token_hash)
        .bind(&expires_at)
        .execute(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Log audit event
    audit_log(
        &state,
        actions::AUTH_LOGIN,
        resource_types::USER,
        Some(&user.id),
        Some(&user.email),
        Some(&user.id),
        client_ip.as_deref(),
        None,
    )
    .await;

    Ok(Json(LoginResponse {
        token,
        user: UserResponse::from(user),
        requires_2fa: None,
    }))
}

/// Create a single-use password-reset token for a user and return the raw token
/// with its expiry (RFC 3339). Only the hash is stored, and any earlier
/// outstanding token of the user stops working.
pub(crate) async fn issue_password_reset_token(
    db: &sqlx::SqlitePool,
    user_id: &str,
) -> Result<(String, String), sqlx::Error> {
    let token = generate_token();
    let expires_at =
        (chrono::Utc::now() + chrono::Duration::minutes(RESET_TOKEN_TTL_MINUTES)).to_rfc3339();

    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM password_reset_tokens WHERE user_id = ?")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO password_reset_tokens (id, token_hash, user_id, expires_at) VALUES (?, ?, ?, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(hash_token(&token))
    .bind(user_id)
    .bind(&expires_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok((token, expires_at))
}

/// Look up an unused, unexpired reset token. Returns `(token_id, user_id)`.
///
/// `expires_at` is RFC 3339, so it goes through `datetime()` first: compared as
/// text, its `T` sorts after the space in `datetime('now')` and the token would
/// stay valid until the end of the UTC day.
async fn find_valid_reset_token(
    db: &sqlx::SqlitePool,
    token_hash: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, user_id FROM password_reset_tokens \
         WHERE token_hash = ? AND used_at IS NULL AND datetime(expires_at) > datetime('now')",
    )
    .bind(token_hash)
    .fetch_optional(db)
    .await
}

/// Forgot-password endpoint — POST /api/auth/forgot-password
///
/// Public. Always returns 200 with the same message regardless of whether the
/// email exists, to avoid user enumeration. If the account exists and SMTP is
/// configured, a single-use reset link is emailed.
pub async fn forgot_password(
    State(state): State<Arc<AppState>>,
    client_ip: ClientIp,
    Json(request): Json<ForgotPasswordRequest>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    let generic = MessageResponse {
        message: "If an account with that email exists, a password reset link has been sent."
            .to_string(),
    };

    let email = request.email.trim().to_lowercase();
    if email.is_empty() {
        return Ok(Json(generic));
    }

    // Look up the user (do not reveal whether it exists).
    let user: Option<User> = sqlx::query_as("SELECT * FROM users WHERE email = ?")
        .bind(&email)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let Some(user) = user else {
        return Ok(Json(generic));
    };

    // OIDC-only users have no local password to reset.
    if user.password_hash.is_empty() {
        return Ok(Json(generic));
    }

    let (token, _) = issue_password_reset_token(&state.db, &user.id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    audit_log(
        &state,
        actions::AUTH_PASSWORD_RESET_REQUEST,
        resource_types::USER,
        Some(&user.id),
        Some(&user.email),
        Some(&user.id),
        client_ip.as_deref(),
        None,
    )
    .await;

    // Deliver the reset link via email (best-effort, never blocks the response).
    // Uses Settings > Email, then toml SMTP, then an enabled Sendry channel.
    let email_service = crate::notifications::SystemEmailService::from_state(&state);
    if email_service.is_available().await {
        let base_url = state.config.dashboard_base_url();
        let reset_url = format!("{}/reset-password?token={}", base_url, token);
        match email_service
            .send_password_reset_email(&user.email, &user.name, &reset_url, RESET_TOKEN_TTL_MINUTES)
            .await
        {
            Ok(()) => tracing::info!(to = %user.email, "Password reset email sent"),
            Err(e) => {
                tracing::error!(to = %user.email, error = %e, "Failed to send password reset email")
            }
        }
    } else {
        tracing::warn!(
            to = %user.email,
            "Password reset requested but email is not configured; no reset link delivered. \
             Use `rivetr reset-password <email>` on the server to reset offline."
        );
    }

    Ok(Json(generic))
}

/// Reset-password endpoint — POST /api/auth/reset-password
///
/// Public. Consumes a single-use token, sets a new password, and invalidates
/// all existing sessions for the user.
pub async fn reset_password(
    State(state): State<Arc<AppState>>,
    client_ip: ClientIp,
    Json(request): Json<ResetPasswordRequest>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    if let Some(err) = validate_password_strength(&request.password) {
        return Err((StatusCode::BAD_REQUEST, err));
    }

    let token_hash = hash_token(&request.token);

    let row = find_valid_reset_token(&state.db, &token_hash)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let Some((token_id, user_id)) = row else {
        return Err((
            StatusCode::BAD_REQUEST,
            "This reset link is invalid or has expired. Please request a new one.".to_string(),
        ));
    };

    let new_hash = hash_password(&request.password)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Update password, consume the token, and revoke all sessions atomically.
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    sqlx::query("UPDATE users SET password_hash = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(&new_hash)
        .bind(&user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    sqlx::query("UPDATE password_reset_tokens SET used_at = datetime('now') WHERE id = ?")
        .bind(&token_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Revoke every active session — a reset implies the account may be compromised.
    sqlx::query("DELETE FROM sessions WHERE user_id = ?")
        .bind(&user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    audit_log(
        &state,
        actions::AUTH_PASSWORD_RESET,
        resource_types::USER,
        Some(&user_id),
        None,
        Some(&user_id),
        client_ip.as_deref(),
        None,
    )
    .await;

    Ok(Json(MessageResponse {
        message: "Your password has been reset. You can now log in.".to_string(),
    }))
}

/// Change-password endpoint — POST /api/auth/change-password
///
/// Authenticated. Verifies the current password, sets a new one, and revokes
/// all OTHER sessions (the caller's current session stays valid).
pub async fn change_password(
    State(state): State<Arc<AppState>>,
    client_ip: ClientIp,
    headers: axum::http::HeaderMap,
    Json(request): Json<ChangePasswordRequest>,
) -> Result<Json<MessageResponse>, (StatusCode, String)> {
    let token = extract_token(&headers)
        .ok_or((StatusCode::UNAUTHORIZED, "Not authenticated".to_string()))?;

    let user = get_current_user(&state.db, &state.config, &token)
        .await
        .map_err(|s| (s, "Not authenticated".to_string()))?;

    if user.password_hash.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "This account has no password set (managed via SSO).".to_string(),
        ));
    }

    if !verify_password(&request.current_password, &user.password_hash) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Current password is incorrect.".to_string(),
        ));
    }

    if let Some(err) = validate_password_strength(&request.new_password) {
        return Err((StatusCode::BAD_REQUEST, err));
    }

    let new_hash = hash_password(&request.new_password)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    sqlx::query("UPDATE users SET password_hash = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(&new_hash)
        .bind(&user.id)
        .execute(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Revoke all sessions except the caller's current one.
    let current_hash = hash_token(&token);
    let _ = sqlx::query("DELETE FROM sessions WHERE user_id = ? AND token_hash != ?")
        .bind(&user.id)
        .bind(&current_hash)
        .execute(&state.db)
        .await;

    audit_log(
        &state,
        actions::AUTH_PASSWORD_CHANGE,
        resource_types::USER,
        Some(&user.id),
        Some(&user.email),
        Some(&user.id),
        client_ip.as_deref(),
        None,
    )
    .await;

    Ok(Json(MessageResponse {
        message: "Your password has been changed.".to_string(),
    }))
}

/// Logout endpoint — invalidates the current session token
pub async fn logout(
    State(state): State<Arc<AppState>>,
    request: Request<Body>,
) -> impl IntoResponse {
    let auth_header = request
        .headers()
        .get("Authorization")
        .and_then(|h| h.to_str().ok());

    if let Some(header) = auth_header {
        let token = header.strip_prefix("Bearer ").unwrap_or(header);

        // Delete the session from the database
        let token_hash = hash_token(token);
        let _ = sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
            .bind(&token_hash)
            .execute(&state.db)
            .await;
    }

    StatusCode::OK
}

/// Validate token endpoint
pub async fn validate(
    State(state): State<Arc<AppState>>,
    request: Request<Body>,
) -> impl IntoResponse {
    let auth_header = request
        .headers()
        .get("Authorization")
        .and_then(|h| h.to_str().ok());

    let token = match auth_header {
        Some(header) if header.starts_with("Bearer ") => &header[7..],
        _ => return StatusCode::UNAUTHORIZED,
    };

    // First check if it matches the admin token from config (constant-time comparison)
    let admin_token = state.config.auth.admin_token.as_bytes();
    let provided_token = token.as_bytes();
    if admin_token.len() == provided_token.len() && admin_token.ct_eq(provided_token).into() {
        return StatusCode::OK;
    }

    let token_hash = hash_token(token);

    // Check if session exists and is not expired (SEC-C2: exclude pending-2FA tokens)
    let session: Option<Session> = sqlx::query_as(
        "SELECT * FROM sessions WHERE token_hash = ? AND expires_at > datetime('now') AND is_pending_2fa = 0",
    )
    .bind(&token_hash)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten();

    match session {
        Some(_) => StatusCode::OK,
        None => StatusCode::UNAUTHORIZED,
    }
}

/// Get current authenticated user details
pub async fn me(State(state): State<Arc<AppState>>, request: Request<Body>) -> impl IntoResponse {
    let auth_header = request
        .headers()
        .get("Authorization")
        .and_then(|h| h.to_str().ok());

    let token = match auth_header {
        Some(header) if header.starts_with("Bearer ") => header[7..].to_string(),
        _ => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "Unauthorized"})),
            )
                .into_response()
        }
    };

    match get_current_user(&state.db, &state.config, &token).await {
        Ok(user) => Json(UserResponse::from(user)).into_response(),
        Err(status) => status.into_response(),
    }
}

/// Auth middleware that validates tokens
pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    mut request: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let auth_header = request
        .headers()
        .get("Authorization")
        .and_then(|h| h.to_str().ok());

    // First try Authorization header
    let token = if let Some(header) = auth_header {
        if let Some(stripped) = header.strip_prefix("Bearer ") {
            stripped.to_string()
        } else {
            header.to_string()
        }
    } else if let Some(api_key) = request
        .headers()
        .get("X-API-Key")
        .and_then(|h| h.to_str().ok())
    {
        // Try X-API-Key header
        api_key.to_string()
    } else {
        // Try query parameter (for SSE/EventSource which doesn't support custom headers)
        request
            .uri()
            .query()
            .and_then(|q| {
                // Simple query string parsing: find token=value
                q.split('&').find_map(|pair| {
                    let (key, value) = pair.split_once('=')?;

                    if key == "token" {
                        Some(value.to_string())
                    } else {
                        None
                    }
                })
            })
            .ok_or(StatusCode::UNAUTHORIZED)?
    };

    let token = token.as_str();

    // First check if it matches the admin token from config
    // Use constant-time comparison to prevent timing attacks
    let admin_token = state.config.auth.admin_token.as_bytes();
    let provided_token = token.as_bytes();

    // Only compare if lengths match (constant-time check)
    if admin_token.len() == provided_token.len() && admin_token.ct_eq(provided_token).into() {
        if let Some(denied) = api_access_denied(&state, &request) {
            return Ok(denied);
        }
        return Ok(next.run(request).await);
    }

    let token_hash = hash_token(token);

    // Check user-created API tokens (rvt_ prefix): validity, pause, expiry and
    // roll grace are decided by `resolve_api_token`; scopes and restrictions are
    // enforced per route by `scopes::token_scope_middleware`.
    if token.starts_with("rvt_") {
        let ctx = super::api_tokens::resolve_api_token(&state.db, token)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let Some(ctx) = ctx else {
            return Err(StatusCode::UNAUTHORIZED);
        };
        if let Some(denied) = api_access_denied(&state, &request) {
            return Ok(denied);
        }
        let peer = request
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|axum::extract::ConnectInfo(addr)| *addr);
        let ip = peer.map(|_| {
            state
                .rate_limiter
                .client_ip(request.headers(), peer)
                .to_string()
        });
        super::api_tokens::record_token_use(&state.db, &ctx.token_id, ip);
        request.extensions_mut().insert(ctx);
        return Ok(next.run(request).await);
    }

    // Otherwise, check for a valid session.
    // SEC-C2: is_pending_2fa sessions are pre-2FA tokens and must NOT authorize
    // any protected route — only /2fa/validate consults them.
    let session: Option<Session> = sqlx::query_as(
        "SELECT * FROM sessions WHERE token_hash = ? AND expires_at > datetime('now') AND is_pending_2fa = 0",
    )
    .bind(&token_hash)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    match session {
        Some(_) => Ok(next.run(request).await),
        None => Err(StatusCode::UNAUTHORIZED),
    }
}

/// Settings > Advanced API access policy for token-authenticated requests
/// (API tokens and the admin token). Dashboard sessions never reach this, so
/// the policy can not lock an admin out of the dashboard. Returns the 403
/// response to send when the request is refused.
fn api_access_denied(state: &AppState, request: &Request<Body>) -> Option<Response> {
    use crate::settings::advanced::{check_api_access, current, ApiAccessDenied};

    let cached = current();
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(addr)| *addr);
    let client_ip = peer.map(|_| state.rate_limiter.client_ip(request.headers(), peer));

    let reason = check_api_access(&cached, client_ip).err()?;
    let message = match reason {
        ApiAccessDenied::Disabled => "API access is disabled on this instance",
        ApiAccessDenied::IpNotAllowed => "API access is not allowed from this IP address",
    };
    tracing::warn!(ip = ?client_ip, reason = ?reason, "Refused token-authenticated API request");
    Some(
        (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": { "code": "api_access_denied", "message": message }
            })),
        )
            .into_response(),
    )
}

/// Public sign up options shown on the login page.
#[derive(Serialize)]
pub struct RegistrationStatusResponse {
    /// Whether a new account can be created with email + password.
    pub password_registration: bool,
    /// Whether first-time OAuth / SSO logins create accounts.
    pub external_registration: bool,
}

/// GET /api/auth/registration
pub async fn registration_status(
    State(state): State<Arc<AppState>>,
) -> Json<RegistrationStatusResponse> {
    use crate::settings::advanced::{registration_allowed_now, SignupMethod};
    Json(RegistrationStatusResponse {
        password_registration: registration_allowed_now(&state.db, SignupMethod::Password).await,
        external_registration: registration_allowed_now(&state.db, SignupMethod::External).await,
    })
}

/// Request for self-service sign up
#[derive(Deserialize)]
pub struct RegisterRequest {
    pub email: String,
    pub password: String,
    pub name: String,
}

/// POST /api/auth/register
///
/// Creates a member account with its own Personal team and signs it in.
/// Only allowed while Settings > Advanced > Registration is enabled (and, when
/// an OAuth/SSO login provider is on, "Allow password registration").
pub async fn register(
    State(state): State<Arc<AppState>>,
    client_ip: ClientIp,
    Json(request): Json<RegisterRequest>,
) -> Result<Json<LoginResponse>, (StatusCode, String)> {
    use crate::settings::advanced::{registration_allowed_now, SignupMethod};

    let user_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if user_count.0 == 0 {
        // The first account is the admin and is created through /setup.
        return Err((
            StatusCode::FORBIDDEN,
            "Complete the initial setup first".to_string(),
        ));
    }
    if !registration_allowed_now(&state.db, SignupMethod::Password).await {
        return Err((
            StatusCode::FORBIDDEN,
            "Registration is disabled on this instance. Ask an admin for an invitation."
                .to_string(),
        ));
    }

    let email = request.email.trim().to_lowercase();
    let name = request.name.trim().to_string();
    if email.is_empty() || !email.contains('@') {
        return Err((StatusCode::BAD_REQUEST, "Invalid email address".to_string()));
    }
    if name.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Name is required".to_string()));
    }
    if let Some(error) = validate_password_strength(&request.password) {
        return Err((StatusCode::BAD_REQUEST, error));
    }

    let exists: Option<(String,)> = sqlx::query_as("SELECT id FROM users WHERE lower(email) = ?")
        .bind(&email)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if exists.is_some() {
        return Err((
            StatusCode::CONFLICT,
            "An account with this email already exists".to_string(),
        ));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let password_hash = hash_password(&request.password).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to hash password: {}", e),
        )
    })?;
    let now = chrono::Utc::now().to_rfc3339();
    let team_id = uuid::Uuid::new_v4().to_string();
    let team_slug = format!("personal-{}", &team_id[..8]);

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    sqlx::query("INSERT INTO users (id, email, password_hash, name, role) VALUES (?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(&email)
        .bind(&password_hash)
        .bind(&name)
        .bind("member")
        .execute(&mut *tx)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    sqlx::query(
        "INSERT INTO teams (id, name, slug, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&team_id)
    .bind("Personal")
    .bind(&team_slug)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    sqlx::query(
        "INSERT INTO team_members (id, team_id, user_id, role, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&team_id)
    .bind(&id)
    .bind("owner")
    .bind(&now)
    .execute(&mut *tx)
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let token = generate_token();
    let expires_at = (chrono::Utc::now() + chrono::Duration::days(7)).to_rfc3339();
    sqlx::query("INSERT INTO sessions (id, user_id, token_hash, expires_at) VALUES (?, ?, ?, ?)")
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&id)
        .bind(hash_token(&token))
        .bind(&expires_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    audit_log(
        &state,
        "auth.register",
        resource_types::USER,
        Some(&id),
        Some(&email),
        Some(&id),
        client_ip.as_deref(),
        None,
    )
    .await;

    Ok(Json(LoginResponse {
        token,
        user: UserResponse {
            id,
            email,
            name,
            role: "member".to_string(),
            totp_enabled: false,
        },
        requires_2fa: None,
    }))
}

/// Check if initial setup is needed (no users exist)
pub async fn setup_status(State(state): State<Arc<AppState>>) -> Json<SetupStatusResponse> {
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(&state.db)
        .await
        .unwrap_or((0,));

    Json(SetupStatusResponse {
        needs_setup: count.0 == 0,
    })
}

/// Initial setup endpoint - creates the first admin user
pub async fn setup(
    State(state): State<Arc<AppState>>,
    client_ip: ClientIp,
    Json(request): Json<SetupRequest>,
) -> Result<Json<LoginResponse>, (StatusCode, String)> {
    // Check if any user already exists
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    if count.0 > 0 {
        return Err((
            StatusCode::FORBIDDEN,
            "Setup has already been completed".to_string(),
        ));
    }

    // Validate input
    if request.email.is_empty() || !request.email.contains('@') {
        return Err((StatusCode::BAD_REQUEST, "Invalid email address".to_string()));
    }
    if let Some(error) = validate_password_strength(&request.password) {
        return Err((StatusCode::BAD_REQUEST, error));
    }
    if request.name.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Name is required".to_string()));
    }

    // Create the admin user
    let id = uuid::Uuid::new_v4().to_string();
    let password_hash = hash_password(&request.password).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to hash password: {}", e),
        )
    })?;

    sqlx::query("INSERT INTO users (id, email, password_hash, name, role) VALUES (?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(&request.email)
        .bind(&password_hash)
        .bind(&request.name)
        .bind("admin")
        .execute(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    tracing::info!("Created admin user during setup: {}", request.email);

    // Create a default "Personal" team for the user
    let team_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();

    sqlx::query(
        "INSERT INTO teams (id, name, slug, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&team_id)
    .bind("Personal")
    .bind("personal")
    .bind(&now)
    .bind(&now)
    .execute(&state.db)
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Add the user as owner of the default team
    let member_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO team_members (id, team_id, user_id, role, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&member_id)
    .bind(&team_id)
    .bind(&id)
    .bind("owner")
    .bind(&now)
    .execute(&state.db)
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    tracing::info!("Created default Personal team for user: {}", request.email);

    // Log audit event
    audit_log(
        &state,
        actions::AUTH_SETUP,
        resource_types::USER,
        Some(&id),
        Some(&request.email),
        Some(&id),
        client_ip.as_deref(),
        None,
    )
    .await;

    // Auto-login the new user
    let token = generate_token();
    let token_hash = hash_token(&token);
    let expires_at = chrono::Utc::now()
        .checked_add_signed(chrono::Duration::days(7))
        .unwrap()
        .to_rfc3339();

    let session_id = uuid::Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO sessions (id, user_id, token_hash, expires_at) VALUES (?, ?, ?, ?)")
        .bind(&session_id)
        .bind(&id)
        .bind(&token_hash)
        .bind(&expires_at)
        .execute(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(LoginResponse {
        token,
        user: UserResponse {
            id,
            email: request.email,
            name: request.name,
            role: "admin".to_string(),
            totp_enabled: false,
        },
        requires_2fa: None,
    }))
}

/// Extract the token from request headers
fn extract_token(headers: &axum::http::HeaderMap) -> Option<String> {
    // Try Authorization header first
    if let Some(auth_header) = headers.get("Authorization").and_then(|h| h.to_str().ok()) {
        if let Some(stripped) = auth_header.strip_prefix("Bearer ") {
            return Some(stripped.to_string());
        }
    }

    // Fall back to X-API-Key header
    headers
        .get("X-API-Key")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string())
}

/// Get the current user from a token
pub async fn get_current_user(
    pool: &sqlx::SqlitePool,
    config: &crate::config::Config,
    token: &str,
) -> Result<User, StatusCode> {
    // For admin token, return the first admin user from DB (or synthetic fallback)
    // SEC-M4: constant-time compare with a length guard
    let admin_token = config.auth.admin_token.as_bytes();
    let provided = token.as_bytes();
    if admin_token.len() == provided.len() && bool::from(admin_token.ct_eq(provided)) {
        if let Ok(Some(admin_user)) = sqlx::query_as::<_, User>(
            "SELECT * FROM users WHERE role = 'admin' ORDER BY created_at ASC LIMIT 1",
        )
        .fetch_optional(pool)
        .await
        {
            return Ok(admin_user);
        }
        // Fallback synthetic user if no admin in DB yet
        return Ok(User {
            id: "system".to_string(),
            email: "system@rivetr.local".to_string(),
            password_hash: String::new(),
            name: "System Admin".to_string(),
            role: "admin".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
            totp_secret: None,
            totp_enabled: false,
            recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
        });
    }

    let token_hash = hash_token(token);

    // Check DB-level API tokens first (tokens starting with "rvt_"). Last use is
    // recorded by the auth middleware, which knows the client IP.
    if token.starts_with("rvt_") {
        let ctx = super::api_tokens::resolve_api_token(pool, token)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let user: Option<User> = sqlx::query_as("SELECT * FROM users WHERE id = ?")
            .bind(&ctx.user_id)
            .fetch_optional(pool)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        return user.ok_or(StatusCode::UNAUTHORIZED);
    }

    // Look up session and user.
    // SEC-C2: exclude pending-2FA sessions so a pre-2FA token can't resolve a user.
    let session: Option<Session> = sqlx::query_as(
        "SELECT * FROM sessions WHERE token_hash = ? AND expires_at > datetime('now') AND is_pending_2fa = 0",
    )
    .bind(&token_hash)
    .fetch_optional(pool)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let session = session.ok_or(StatusCode::UNAUTHORIZED)?;

    let user: Option<User> = sqlx::query_as("SELECT * FROM users WHERE id = ?")
        .bind(&session.user_id)
        .fetch_optional(pool)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    user.ok_or(StatusCode::UNAUTHORIZED)
}

/// Register a new account using a team invitation token.
///
/// POST /api/auth/register-with-invitation
///
/// Creates a new user, logs them in, and automatically accepts the invitation —
/// all in one step. Intended for invited users who don't yet have an account.
pub async fn register_with_invitation(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RegisterWithInvitationRequest>,
) -> Result<Json<RegisterWithInvitationResponse>, (StatusCode, String)> {
    // Validate invitation token
    let invitation: TeamInvitation =
        sqlx::query_as("SELECT * FROM team_invitations WHERE token = ?")
            .bind(&req.token)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or((
                StatusCode::NOT_FOUND,
                "Invitation not found or already accepted".to_string(),
            ))?;

    if invitation.accepted_at.is_some() {
        return Err((
            StatusCode::GONE,
            "This invitation has already been accepted".to_string(),
        ));
    }
    if invitation.is_expired() {
        return Err((StatusCode::GONE, "This invitation has expired".to_string()));
    }

    // Validate inputs
    if req.name.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Name is required".to_string()));
    }
    if let Some(err) = validate_password_strength(&req.password) {
        return Err((StatusCode::BAD_REQUEST, err));
    }

    // Make sure no account with that email exists yet
    let existing: Option<(String,)> = sqlx::query_as("SELECT id FROM users WHERE email = ?")
        .bind(&invitation.email)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if existing.is_some() {
        return Err((
            StatusCode::CONFLICT,
            "An account with this email already exists. Please log in instead.".to_string(),
        ));
    }

    let now = chrono::Utc::now();
    let now_str = now.to_rfc3339();

    // Create the user
    let user_id = uuid::Uuid::new_v4().to_string();
    let password_hash = hash_password(&req.password).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to hash password: {}", e),
        )
    })?;

    sqlx::query("INSERT INTO users (id, email, password_hash, name, role) VALUES (?, ?, ?, ?, ?)")
        .bind(&user_id)
        .bind(&invitation.email)
        .bind(&password_hash)
        .bind(req.name.trim())
        .bind("member")
        .execute(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Add user to the team
    let member_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO team_members (id, team_id, user_id, role, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&member_id)
    .bind(&invitation.team_id)
    .bind(&user_id)
    .bind(&invitation.role)
    .bind(&now_str)
    .execute(&state.db)
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Mark invitation as accepted
    sqlx::query("UPDATE team_invitations SET accepted_at = ? WHERE id = ?")
        .bind(&now_str)
        .bind(&invitation.id)
        .execute(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Create a session for the new user
    let session_token = generate_token();
    let token_hash = hash_token(&session_token);
    let expires_at = now
        .checked_add_signed(chrono::Duration::days(7))
        .unwrap()
        .to_rfc3339();
    let session_id = uuid::Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO sessions (id, user_id, token_hash, expires_at) VALUES (?, ?, ?, ?)")
        .bind(&session_id)
        .bind(&user_id)
        .bind(&token_hash)
        .bind(&expires_at)
        .execute(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let user_response = UserResponse {
        id: user_id.clone(),
        email: invitation.email.clone(),
        name: req.name.trim().to_string(),
        role: "member".to_string(),
        totp_enabled: false,
    };

    let member = TeamMemberWithUser {
        id: member_id,
        team_id: invitation.team_id.clone(),
        user_id,
        role: invitation.role.clone(),
        created_at: now.to_rfc3339(),
        user_name: req.name.trim().to_string(),
        user_email: invitation.email.clone(),
    };

    tracing::info!(
        email = %invitation.email,
        team_id = %invitation.team_id,
        "New user registered via invitation"
    );

    Ok(Json(RegisterWithInvitationResponse {
        token: session_token,
        user: user_response,
        member,
    }))
}

#[derive(Debug, Deserialize)]
pub struct RegisterWithInvitationRequest {
    pub token: String,
    pub name: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct RegisterWithInvitationResponse {
    pub token: String,
    pub user: UserResponse,
    pub member: TeamMemberWithUser,
}

/// Extractor for getting the current authenticated user from a request
impl FromRequestParts<Arc<AppState>> for User {
    type Rejection = StatusCode;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let token = extract_token(&parts.headers).ok_or(StatusCode::UNAUTHORIZED)?;
        get_current_user(&state.db, &state.config, &token).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dummy_hash_is_valid_default_argon2_and_never_matches() {
        let parsed = PasswordHash::new(DUMMY_PASSWORD_HASH).expect("dummy hash must parse");
        assert_eq!(parsed.algorithm.as_str(), "argon2id");
        // Same cost parameters as hash_password, so timing is equalized
        let real = hash_password("x").unwrap();
        let real_parsed = PasswordHash::new(&real).unwrap();
        assert_eq!(
            parsed.params.to_string(),
            real_parsed.params.to_string(),
            "dummy hash params must match Argon2::default()"
        );
        assert!(!verify_password("anything", DUMMY_PASSWORD_HASH));
    }

    /// Hash produced by the independent Argon2 reference CLI (argon2id, m=19456,
    /// t=2, p=1). Guards that stored hashes keep verifying across argon2 crate upgrades.
    #[test]
    fn verifies_a_hash_from_the_reference_argon2_implementation() {
        const REFERENCE_HASH: &str =
            "$argon2id$v=19$m=19456,t=2,p=1$YzI5dFpYTmhiSFJ6YjIxbGMyRnNkQQ$14nXxqdcXRls7FKa+1k3e4H27ZNV8OptOBOG+bBHiCM";
        assert!(verify_password("legacy-check-password", REFERENCE_HASH));
        assert!(!verify_password("wrong-password", REFERENCE_HASH));
    }

    #[test]
    fn hash_then_verify_roundtrip() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password("correct horse battery staple", &hash));
        assert!(!verify_password("Correct horse battery staple", &hash));
    }

    async fn reset_token_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql("CREATE TABLE users (id TEXT PRIMARY KEY); INSERT INTO users VALUES ('u1');")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/113_password_reset_tokens.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn issuing_a_reset_token_replaces_the_previous_one() {
        let pool = reset_token_pool().await;
        let (first, _) = issue_password_reset_token(&pool, "u1").await.unwrap();
        let (second, _) = issue_password_reset_token(&pool, "u1").await.unwrap();

        let old = find_valid_reset_token(&pool, &hash_token(&first)).await;
        assert!(old.unwrap().is_none());
        let current = find_valid_reset_token(&pool, &hash_token(&second)).await;
        assert_eq!(current.unwrap().unwrap().1, "u1");
    }

    #[tokio::test]
    async fn reset_token_expires_within_the_same_day() {
        let pool = reset_token_pool().await;
        let (token, _) = issue_password_reset_token(&pool, "u1").await.unwrap();
        let past = (chrono::Utc::now() - chrono::Duration::seconds(5)).to_rfc3339();
        sqlx::query("UPDATE password_reset_tokens SET expires_at = ?")
            .bind(past)
            .execute(&pool)
            .await
            .unwrap();

        let found = find_valid_reset_token(&pool, &hash_token(&token)).await;
        assert!(found.unwrap().is_none());
    }
}
