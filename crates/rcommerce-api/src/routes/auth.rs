use axum::{
    extract::State,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::IpAddr;
use uuid::Uuid;

use crate::middleware::{ClientIp, JwtAuth};
use crate::state::AppState;
use rcommerce_core::{
    models::CreateCustomerRequest,
    models::Customer,
    notification::{Notification, NotificationChannel, NotificationPriority},
    services::auth_session::{self, RevokeReason, Rotation},
    services::{JwtClaims, SignedIn, TokenType},
    Error,
};

/// Login request
#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
    #[serde(default)]
    pub remember_me: bool,
}

/// Login response
#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub token_type: String,
    pub expires_in: i64,
    pub customer: CustomerInfo,
    /// The token to send in `X-Device-Token` at the next sign-in from this device
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_token: Option<String>,
}

/// Customer info in auth responses
#[derive(Debug, Serialize)]
pub struct CustomerInfo {
    pub id: Uuid,
    pub email: String,
    pub first_name: String,
    pub last_name: String,
}

/// Email verification required response
#[derive(Debug, Serialize)]
pub struct EmailVerificationRequiredResponse {
    pub message: String,
    pub requires_email_verification: bool,
}

impl IntoResponse for EmailVerificationRequiredResponse {
    fn into_response(self) -> Response {
        let body = json!({
            "error": {
                "code": "email_verification_required",
                "message": self.message,
                "requires_email_verification": self.requires_email_verification,
            }
        });
        (StatusCode::FORBIDDEN, Json(body)).into_response()
    }
}

/// Imported account login response
#[derive(Debug, Serialize)]
pub struct ImportedAccountResponse {
    pub message: String,
    pub requires_password_reset: bool,
}

impl IntoResponse for ImportedAccountResponse {
    fn into_response(self) -> Response {
        let body = json!({
            "error": {
                "code": "account_requires_password_reset",
                "message": self.message,
                "requires_password_reset": self.requires_password_reset,
            }
        });
        (StatusCode::FORBIDDEN, Json(body)).into_response()
    }
}

/// Register request
#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub email: String,
    pub password: String,
    pub first_name: String,
    pub last_name: String,
    pub phone: Option<String>,
    /// Preferred language (`fr`, `nl-BE`) of the customer's e-mails; default:
    /// the request's `Accept-Language`
    #[serde(default)]
    pub locale: Option<String>,
    /// Accepts commercial e-mails: an unticked box the customer ticked (recorded
    /// with `marketing_wording`, the version of the text shown)
    #[serde(default)]
    pub accepts_marketing: bool,
    #[serde(default)]
    pub marketing_wording: Option<String>,
}

impl RegisterRequest {
    /// Checked before hashing: hashing cost grows with the password length,
    /// and the other fields must fit the `customers` columns (email 255,
    /// names 100, phone 50) or the insert fails with a database error.
    fn validate(&self) -> Result<(), Error> {
        if self
            .marketing_wording
            .as_deref()
            .is_some_and(|w| w.chars().count() > 32)
        {
            return Err(Error::validation(
                "marketing_wording: at most 32 characters",
            ));
        }
        if self.accepts_marketing && self.marketing_wording.is_none() {
            return Err(Error::validation(
                "marketing_wording: the version of the text shown is needed with a yes",
            ));
        }
        if self.password.len() < 8 {
            return Err(Error::validation("Password must be at least 8 characters"));
        }
        if self.password.len() > 128 {
            return Err(Error::validation("Password must be at most 128 characters"));
        }
        if self.email.chars().count() > 255 {
            return Err(Error::validation("Email must be at most 255 characters"));
        }
        if self.first_name.chars().count() > 100 || self.last_name.chars().count() > 100 {
            return Err(Error::validation("Names must be at most 100 characters"));
        }
        if self
            .phone
            .as_deref()
            .is_some_and(|p| p.chars().count() > 50)
        {
            return Err(Error::validation("Phone must be at most 50 characters"));
        }
        Ok(())
    }
}

/// Register response
#[derive(Debug, Serialize)]
pub struct RegisterResponse {
    pub customer: CustomerInfo,
    pub message: String,
}

/// Refresh token request
#[derive(Debug, Deserialize)]
pub struct RefreshTokenRequest {
    pub refresh_token: String,
}

/// Refresh token response. The presented refresh token is used up: the client keeps
/// `refresh_token` for the next refresh, and `device_token` (the device token it
/// sent, renewed for another 180 days) in place of its old one.
#[derive(Debug, Serialize)]
pub struct RefreshTokenResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub token_type: String,
    pub expires_in: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_token: Option<String>,
}

/// Change password request (signed-in customer)
#[derive(Debug, Deserialize)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

/// Password reset request
#[derive(Debug, Deserialize)]
pub struct PasswordResetRequest {
    pub email: String,
    /// Language of the e-mail; default: `Accept-Language`, then the customer's
    #[serde(default)]
    pub locale: Option<String>,
}

/// Password reset confirm request
#[derive(Debug, Deserialize)]
pub struct PasswordResetConfirmRequest {
    pub token: String,
    pub password: String,
}

/// Password reset response
#[derive(Debug, Serialize)]
pub struct PasswordResetResponse {
    pub message: String,
    pub token: Option<String>, // Only for demo/testing
}

/// Resend verification request
#[derive(Debug, Deserialize)]
pub struct ResendVerificationRequest {
    pub email: String,
    /// Language of the e-mail; default: `Accept-Language`, then the customer's
    #[serde(default)]
    pub locale: Option<String>,
}

/// Resend verification response
#[derive(Debug, Serialize)]
pub struct ResendVerificationResponse {
    pub message: String,
}

/// The only answer a failed login ever gives: unknown e-mail, wrong
/// password, imported account without a local password, and missing password
/// are indistinguishable (including in response time — see
/// [`verify_against_dummy`]).
pub(crate) fn unauthorized() -> Response {
    Error::unauthorized("Invalid email or password").into_response()
}

/// Generic throttling response; carries Retry-After but reveals
/// nothing about which budget tripped or whether the account exists.
pub(crate) fn login_throttled(retry_after: u64) -> Response {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "error": {
                "code": "too_many_requests",
                "message": "Too many login attempts. Please try again later.",
            }
        })),
    )
        .into_response();
    if let Ok(value) = HeaderValue::from_str(&retry_after.max(1).to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// [`rcommerce_core::services::AuthService::verify_password`] on a blocking
/// thread, so other work can go on meanwhile
async fn verify_off_thread(
    state: &AppState,
    password: &str,
    hash: &str,
) -> rcommerce_core::Result<(bool, bool)> {
    let auth = state.auth_service.clone();
    let (password, hash) = (password.to_string(), hash.to_string());
    tokio::task::spawn_blocking(move || auth.verify_password(&password, &hash))
        .await
        .map_err(|e| Error::internal(format!("Password check stopped: {e}")))?
}

/// Verify the offered password against the eagerly-created dummy hash so
/// unknown e-mails cost the same Argon2 work as real ones. The result is
/// discarded; this exists purely to even out timing.
fn verify_against_dummy(state: &AppState, password: &str) {
    if state.dummy_password_hash.is_empty() {
        return;
    }
    let _ = state
        .auth_service
        .verify_password(password, &state.dummy_password_hash);
}

/// Login input bounds. Argon2 hashing cost grows with the password length,
/// and e-mails must fit the `customers` column.
const MAX_LOGIN_EMAIL_CHARS: usize = 255;
const MAX_LOGIN_PASSWORD_BYTES: usize = 128;

fn credentials_within_bounds(email: &str, password: &str) -> bool {
    !email.is_empty()
        && email.chars().count() <= MAX_LOGIN_EMAIL_CHARS
        && !password.is_empty()
        && password.len() <= MAX_LOGIN_PASSWORD_BYTES
}

/// Login endpoint
pub async fn login(
    State(state): State<AppState>,
    client_ip: Option<axum::Extension<ClientIp>>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<LoginRequest>,
) -> Result<Response, Response> {
    // The client IP was resolved (trusted-proxy aware) by client_ip
    // middleware. Hand-constructed routers without it share the unspecified
    // address; throttling then still applies (fail closed), it just cannot
    // distinguish clients.
    let ip = client_ip
        .map(|ext| ext.0.ip())
        .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));

    // Reserve both budgets before password verification so concurrent attempts
    // cannot race past either limit. Successful authentication clears the pair.
    if let Err(retry_after) = state.login_throttle.check_attempt(ip, &payload.email) {
        tracing::warn!("Login throttled for IP {}", ip);
        return Err(login_throttled(retry_after));
    }

    if !credentials_within_bounds(&payload.email, &payload.password) {
        verify_against_dummy(&state, &payload.password);
        return Err(unauthorized());
    }

    // Find customer by email
    let customer = state
        .customer_service
        .find_by_email(&payload.email)
        .await
        .map_err(|e| e.into_response())?;

    let Some(customer) = customer else {
        // Same cost, same answer as a wrong password: nothing here confirms
        // whether the e-mail is registered.
        verify_against_dummy(&state, &payload.password);
        return Err(unauthorized());
    };

    // Imported accounts without a local password get the same generic 401 as
    // unknown e-mails (again after dummy verification, so timing does not
    // single them out). The password-reset flow is how they set a password
    // and log in.
    let password_hash = match &customer.password_hash {
        Some(hash) => hash.clone(),
        None => {
            verify_against_dummy(&state, &payload.password);
            return Err(unauthorized());
        }
    };

    // Verify the password before revealing anything else about the account
    // (verification status, imported status, existence). The sign-in is judged
    // meanwhile, whatever the password: its queries hide under the hash check, so
    // the time taken tells neither a right password nor a refusal.
    let client = crate::routes::sign_in_watch::Client::of(ip, &headers);
    let (checked, judgement) = tokio::join!(
        verify_off_thread(&state, &payload.password, &password_hash),
        crate::routes::two_factor::judge_password_sign_in(&state, &customer, &client),
    );
    let (valid, needs_rehash) = checked.map_err(|e| e.into_response())?;
    if !valid {
        let outcome = rcommerce_core::services::sign_in_log::Outcome::WrongPassword;
        let assessment = judgement.assessment.clone();
        crate::routes::sign_in_watch::failed(&state, &customer, &client, outcome, assessment);
        return Err(unauthorized());
    }

    // A high-risk staff sign-in ends here, answered as a wrong password (before
    // anything else would show the password was right)
    let assessment = crate::routes::two_factor::refuse_risky_staff_password(
        &state, &customer, &client, judgement,
    )?;

    // The pair's failures are cleared once the sign-in is complete (after the second
    // step when there is one: see `two_factor::after_password`), so a right password
    // does not reset the budget of second-step guesses.

    // Email must be verified before logging in; this is only revealed to
    // someone who proved they hold the password.
    if !customer.email_verified {
        return Err(EmailVerificationRequiredResponse {
            message: "Please verify your email before logging in.".to_string(),
            requires_email_verification: true,
        }
        .into_response());
    }

    // Rehash password if it was using legacy format (PHPass or bcrypt)
    if needs_rehash {
        let new_hash = state
            .auth_service
            .hash_password(&payload.password)
            .map_err(|e| e.into_response())?;
        if let Err(e) = state
            .customer_service
            .update_password_hash(customer.id, &new_hash)
            .await
        {
            tracing::warn!(
                "Failed to rehash password for customer {}: {}",
                customer.id,
                e
            );
        } else {
            tracing::info!(
                "Password rehashed with Argon2id for customer {}",
                customer.id
            );
        }
    }

    // Tokens, or the second step (accounts with a second factor, staff without one)
    crate::routes::two_factor::after_password(
        &state,
        customer,
        payload.remember_me,
        client,
        assessment,
    )
    .await
}

/// Open a session and give the tokens of a successful sign-in; `how` records the
/// methods used (`amr`) and when (`auth_time`)
pub(crate) async fn sign_in(
    state: &AppState,
    customer: &Customer,
    remember_me: bool,
    how: &SignedIn,
) -> Result<LoginResponse, Error> {
    let (session, refresh_token) =
        start_session(state, customer.id, remember_me, how.mfa()).await?;
    let how = how.clone().in_session(Some(session.session_id));
    let access_token = state.auth_service.issue_access_token(
        customer.id,
        &customer.email,
        &customer.role,
        &how,
    )?;
    Ok(LoginResponse {
        access_token,
        refresh_token,
        token_type: "Bearer".to_string(),
        expires_in: state.auth_service.access_token_lifetime_secs(),
        customer: CustomerInfo {
            id: customer.id,
            email: customer.email.clone(),
            first_name: customer.first_name.clone(),
            last_name: customer.last_name.clone(),
        },
        device_token: None,
    })
}

/// Register endpoint
pub async fn register(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    client_ip: Option<axum::Extension<crate::middleware::ClientIp>>,
    Json(payload): Json<RegisterRequest>,
) -> Result<(StatusCode, Json<RegisterResponse>), Error> {
    payload.validate()?;
    let locale = super::email_helpers::requested_locale(payload.locale.as_deref(), &headers);

    let password_hash = state.auth_service.hash_password(&payload.password)?;

    let customer = state
        .customer_service
        .create_customer_with_password(
            CreateCustomerRequest {
                email: payload.email.clone(),
                first_name: payload.first_name.clone(),
                last_name: payload.last_name.clone(),
                phone: payload.phone,
                accepts_marketing: false,
                currency: rcommerce_core::models::Currency::USD,
            },
            password_hash,
        )
        .await?;
    let customer = remember_locale(&state, customer, locale).await;
    if payload.accepts_marketing {
        let ip = super::marketing::ip_of(client_ip);
        let wording = payload.marketing_wording.as_deref();
        let source = rcommerce_core::services::marketing_consent::Source::Register;
        let recorded = super::marketing::record_choice(
            &state,
            customer.id,
            true,
            source,
            wording,
            ip,
            &headers,
        )
        .await;
        if let Err(e) = recorded {
            tracing::error!(
                "Failed to record the marketing consent of {}: {}",
                customer.id,
                e
            );
        }
    }

    // Send welcome email with verification link
    if let Err(e) = send_verification_email(&state, &customer, None).await {
        tracing::error!("Failed to send welcome email to {}: {}", customer.email, e);
    }

    Ok((
        StatusCode::CREATED,
        Json(RegisterResponse {
            customer: CustomerInfo {
                id: customer.id,
                email: customer.email,
                first_name: customer.first_name,
                last_name: customer.last_name,
            },
            message: "Registration successful. Please check your email to verify your account."
                .to_string(),
        }),
    ))
}

/// Save the language a new customer signed up in (best effort: the account
/// exists either way)
async fn remember_locale(
    state: &AppState,
    customer: rcommerce_core::models::Customer,
    locale: Option<String>,
) -> rcommerce_core::models::Customer {
    let Some(locale) = locale else {
        return customer;
    };
    let update = rcommerce_core::models::UpdateCustomerRequest {
        email: None,
        first_name: None,
        last_name: None,
        phone: None,
        accepts_marketing: None,
        tax_exempt: None,
        locale: Some(locale),
    };
    match state
        .customer_service
        .update_customer(customer.id, update)
        .await
    {
        Ok(updated) => updated,
        Err(e) => {
            tracing::warn!("Failed to save the language of {}: {}", customer.email, e);
            customer
        }
    }
}

/// The language of a customer's e-mail: the one the request asks for, else
/// the customer's preferred one, else the store's default
fn customer_email_locale(
    state: &AppState,
    requested: Option<&str>,
    customer: &rcommerce_core::models::Customer,
) -> String {
    rcommerce_core::notification::i18n::pick_locale([
        requested,
        customer.locale.as_deref(),
        Some(state.email_locale.as_str()),
    ])
}

/// Send a verification email to a customer, in the requested language or
/// else theirs.
async fn send_verification_email(
    state: &AppState,
    customer: &rcommerce_core::models::Customer,
    requested_locale: Option<&str>,
) -> Result<(), Error> {
    let locale = customer_email_locale(state, requested_locale, customer);
    let Some(ref notification_service) = state.notification_service else {
        tracing::warn!("Notification service not configured; skipping verification email");
        return Ok(());
    };

    let verification_token = state
        .auth_service
        .generate_email_verification_token(customer.id, &customer.email)?;
    let store_url = &state.storefront_url;
    let verification_link = format!(
        "{}/account/verify-email?token={}",
        store_url, verification_token
    );

    let notification = rcommerce_core::notification::EmailNotificationFactory::verification(
        &customer.email,
        &format!("{} {}", customer.first_name, customer.last_name),
        &verification_link,
        &rcommerce_core::notification::i18n::hours(&locale, 24),
        &state.branding,
        &locale,
    )?;

    notification_service.send(&notification).await?;
    tracing::info!("Welcome/verification email sent to {}", customer.email);
    Ok(())
}

/// Open a refresh-token session and return it with its first refresh token; `mfa`:
/// the sign-in used a second factor
async fn start_session(
    state: &AppState,
    customer_id: Uuid,
    remember_me: bool,
    mfa: bool,
) -> Result<(auth_session::SessionToken, String), Error> {
    let lifetime = state.auth_service.refresh_lifetime(remember_me);
    let session = auth_session::start(state.db.pool(), customer_id, lifetime, mfa).await?;
    let token = state
        .auth_service
        .generate_refresh_token(customer_id, &session)?;
    Ok((session, token))
}

/// Decode a refresh token (signature, expiry, type)
fn refresh_claims(state: &AppState, token: &str) -> Result<JwtClaims, Error> {
    let claims = state.auth_service.verify_token(token)?;
    if claims.token_type != TokenType::Refresh {
        return Err(Error::unauthorized("Invalid token type"));
    }
    Ok(claims)
}

/// Use up a refresh token and return its successor, and the session (its id, and
/// whether its sign-in used a second factor).
///
/// Tokens issued before sessions existed carry no session: they are exchanged once for
/// a session lasting what remained of their own lifetime.
async fn rotate_refresh_token(
    state: &AppState,
    claims: &JwtClaims,
) -> Result<(String, auth_session::SessionToken), Error> {
    let pool = state.db.pool();
    let session = match (claims.sid, claims.jti) {
        (Some(sid), Some(jti)) => match auth_session::rotate(pool, claims.sub, sid, jti).await? {
            Rotation::Rotated(session) => session,
            Rotation::Reused => {
                tracing::warn!("Refresh token reuse; session {} revoked", sid);
                return Err(Error::unauthorized(
                    "Refresh token already used; session ended",
                ));
            }
            Rotation::Ended => return Err(Error::unauthorized("Session has ended")),
        },
        _ => {
            let left = chrono::Duration::seconds(claims.exp - chrono::Utc::now().timestamp());
            auth_session::start(pool, claims.sub, left, false).await?
        }
    };
    let token = state
        .auth_service
        .generate_refresh_token(claims.sub, &session)?;
    Ok((token, session))
}

/// Refresh access token. The refresh token is rotated: each one works once, and
/// presenting a used one ends its session.
pub async fn refresh_token(
    State(state): State<AppState>,
    client_ip: Option<axum::Extension<ClientIp>>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<RefreshTokenRequest>,
) -> Result<Json<RefreshTokenResponse>, Error> {
    let claims = refresh_claims(&state, &payload.refresh_token)?;

    // Fetch customer to get their current role
    let customer = state
        .customer_service
        .find_by_id(claims.sub)
        .await?
        .ok_or_else(|| Error::unauthorized("Customer not found"))?;

    let (refresh_token, session) = rotate_refresh_token(&state, &claims).await?;
    // Scored like a sign-in: a high-risk refresh (a stolen token used from far
    // away) ends its session
    let ip = client_ip
        .map(|ext| ext.0.ip())
        .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    let client = crate::routes::sign_in_watch::Client::of(ip, &headers);
    let session_id = session.session_id;
    if crate::routes::sign_in_watch::refresh_refused(&state, &customer, &client, session_id).await {
        return Err(Error::unauthorized("Sign in again"));
    }
    let mfa = session.mfa;
    // Staff who must use a second factor keep only sessions opened with one
    if !mfa && crate::routes::two_factor::staff_required(&state, &customer).await? {
        let pool = state.db.pool();
        let reason = RevokeReason::SecondFactorRequired;
        auth_session::revoke(pool, claims.sub, session.session_id, reason).await?;
        return Err(Error::unauthorized("Sign in again with your second factor"));
    }
    let how = SignedIn::refreshed(mfa).in_session(Some(session.session_id));
    let access_token =
        state
            .auth_service
            .issue_access_token(claims.sub, &customer.email, &customer.role, &how)?;

    let device_token = client.renewed_device_token(&state, customer.id);
    Ok(Json(RefreshTokenResponse {
        access_token,
        refresh_token,
        token_type: "Bearer".to_string(),
        expires_in: state.auth_service.access_token_lifetime_secs(),
        device_token,
    }))
}

/// Sign out: end the session of the given refresh token, and with it the access
/// tokens issued in it
pub async fn logout(
    State(state): State<AppState>,
    Json(payload): Json<RefreshTokenRequest>,
) -> Result<StatusCode, Error> {
    let claims = refresh_claims(&state, &payload.refresh_token)?;
    if let Some(sid) = claims.sid {
        auth_session::revoke(state.db.pool(), claims.sub, sid, RevokeReason::Logout).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Check the signed-in customer's current password under the login throttle, so a
/// stolen access token cannot be used to guess it
async fn check_current_password(
    state: &AppState,
    ip: IpAddr,
    customer: &rcommerce_core::models::Customer,
    password: &str,
) -> Result<(), Response> {
    if let Err(retry_after) = state.login_throttle.check_attempt(ip, &customer.email) {
        return Err(login_throttled(retry_after));
    }
    let Some(hash) = customer.password_hash.as_deref() else {
        let error = Error::validation("No password is set; use password reset");
        return Err(error.into_response());
    };
    let valid = password.len() <= MAX_LOGIN_PASSWORD_BYTES
        && state
            .auth_service
            .verify_password(password, hash)
            .map_err(|e| e.into_response())?
            .0;
    if !valid {
        return Err(Error::validation("Current password is incorrect").into_response());
    }
    state.login_throttle.clear_pair(ip, &customer.email);
    Ok(())
}

/// Change the signed-in customer's password. Every session ends; the response carries
/// fresh tokens for the caller.
pub async fn change_password(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    client_ip: Option<Extension<ClientIp>>,
    Json(payload): Json<ChangePasswordRequest>,
) -> Result<Json<RefreshTokenResponse>, Response> {
    let ip = client_ip
        .map(|ext| ext.0.ip())
        .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    let length = payload.new_password.chars().count();
    if !(8..=128).contains(&length) {
        let error = Error::validation("Password must be 8 to 128 characters");
        return Err(error.into_response());
    }
    let customer = state
        .customer_service
        .find_by_id(auth.customer_id)
        .await
        .map_err(|e| e.into_response())?
        .ok_or_else(|| Error::unauthorized("Customer not found").into_response())?;
    check_current_password(&state, ip, &customer, &payload.current_password).await?;
    // the new session keeps the second factor only while the account still has one
    let factors = rcommerce_core::services::two_factor::factors(state.db.pool(), customer.id)
        .await
        .map_err(|e| e.into_response())?;
    let mfa = auth.mfa && factors.any();
    replace_password(&state, &customer, &payload.new_password, mfa)
        .await
        .map(Json)
        .map_err(|e| e.into_response())
}

/// Store the new password, end every session and sign the caller in again (`mfa`:
/// the caller's sign-in used a second factor, which the new session keeps)
async fn replace_password(
    state: &AppState,
    customer: &rcommerce_core::models::Customer,
    password: &str,
    mfa: bool,
) -> Result<RefreshTokenResponse, Error> {
    let hash = state.auth_service.hash_password(password)?;
    state
        .customer_service
        .update_password_hash(customer.id, &hash)
        .await?;
    let pool = state.db.pool();
    auth_session::revoke_all(pool, customer.id, RevokeReason::PasswordChange).await?;
    password_changed(state, customer, "change").await;
    let (session, refresh_token) = start_session(state, customer.id, false, mfa).await?;
    // Not a proof of identity for sensitive changes: those need `/auth/reauth` (a
    // second factor when the account has one), not the password alone
    let how = SignedIn::refreshed(mfa).in_session(Some(session.session_id));
    let access_token = state.auth_service.issue_access_token(
        customer.id,
        &customer.email,
        &customer.role,
        &how,
    )?;
    Ok(RefreshTokenResponse {
        access_token,
        refresh_token,
        token_type: "Bearer".to_string(),
        expires_in: state.auth_service.access_token_lifetime_secs(),
        device_token: None,
    })
}

/// Log a password change or reset (`how`) and tell the account's owner
async fn password_changed(
    state: &AppState,
    customer: &rcommerce_core::models::Customer,
    how: &str,
) {
    use rcommerce_core::services::two_factor::events::{Event, PASSWORD_CHANGED};
    let detail = serde_json::json!({ "how": how });
    let event = Event::own(customer.id, PASSWORD_CHANGED, None, detail);
    super::security_notice::record(state, customer, event).await;
}

/// Request password reset
/// Generates a reset token and sends it via email
///
/// Security note: the token is never returned in the response in production.
pub async fn request_password_reset(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<PasswordResetRequest>,
) -> Result<Json<PasswordResetResponse>, Error> {
    let requested = super::email_helpers::requested_locale(payload.locale.as_deref(), &headers);
    // Find customer by email
    let customer = state.customer_service.find_by_email(&payload.email).await?;

    // Always return success even if email not found (security)
    if customer.is_none() {
        tracing::info!(
            "Password reset requested for non-existent email: {}",
            payload.email
        );
        return Ok(Json(PasswordResetResponse {
            message: "If the email exists, a reset link has been sent".to_string(),
            token: None,
        }));
    }

    let customer = customer.unwrap();

    // Generate reset token (short-lived JWT)
    let reset_token = state.auth_service.generate_password_reset_token(
        customer.id,
        &customer.email,
        customer.password_hash.as_deref(),
    )?;

    // Send reset email via SMTP if configured
    let store_url = &state.storefront_url;
    let reset_link = format!("{}/account/reset-password?token={}", store_url, reset_token);

    if let Some(ref notification_service) = state.notification_service {
        let locale = customer_email_locale(&state, requested.as_deref(), &customer);
        let notification = rcommerce_core::notification::EmailNotificationFactory::password_reset(
            &customer.email,
            &format!("{} {}", customer.first_name, customer.last_name),
            &reset_token,
            &reset_link,
            &rcommerce_core::notification::i18n::hours(&locale, 1),
            &state.branding,
            &locale,
        )?;

        if let Err(e) = notification_service.send(&notification).await {
            tracing::error!(
                "Failed to send password reset email to {}: {}",
                customer.email,
                e
            );
            // Still return success to avoid email enumeration, but log the failure
        } else {
            tracing::info!("Password reset email sent to {}", customer.email);
        }
    } else {
        tracing::warn!(
            "SMTP not configured; cannot send password reset email to {}",
            customer.email
        );
    }

    // Only return token in development mode for testing
    let token = if cfg!(debug_assertions) {
        tracing::debug!("Development mode: returning reset token in response");
        Some(reset_token)
    } else {
        None
    };

    Ok(Json(PasswordResetResponse {
        message: "If the email exists, a reset link has been sent".to_string(),
        token,
    }))
}

/// Confirm password reset
/// Validates token and updates password
pub async fn confirm_password_reset(
    State(state): State<AppState>,
    Json(payload): Json<PasswordResetConfirmRequest>,
) -> Result<Json<PasswordResetResponse>, Error> {
    // Validate password strength
    if payload.password.len() < 8 {
        return Err(Error::validation("Password must be at least 8 characters"));
    }

    // Verify reset token
    let claims = state
        .auth_service
        .verify_password_reset_token(&payload.token)?;
    // A link works once: after it (or any password change) the password it names is gone
    let customer = state
        .customer_service
        .find_by_id(claims.sub)
        .await?
        .ok_or_else(|| Error::unauthorized("Invalid reset link"))?;
    let current = customer.password_hash.as_deref();
    if !rcommerce_core::services::AuthService::reset_token_is_current(&claims, current) {
        return Err(Error::unauthorized(
            "This reset link was already used or is out of date",
        ));
    }

    // Hash new password
    let password_hash = state.auth_service.hash_password(&payload.password)?;

    // Update customer password
    state
        .customer_service
        .update_password_hash(claims.sub, &password_hash)
        .await?;

    // A reset means the old password may be known to someone else: end every session.
    let pool = state.db.pool();
    auth_session::revoke_all(pool, claims.sub, RevokeReason::PasswordChange).await?;
    password_changed(&state, &customer, "reset").await;

    // Imported customers proving email access via password reset are marked verified.
    state
        .customer_service
        .update_email_verified(claims.sub, true)
        .await?;

    tracing::info!("Password reset successful for customer {}", claims.sub);

    Ok(Json(PasswordResetResponse {
        message: "Password reset successful. Please log in with your new password.".to_string(),
        token: None,
    }))
}

/// Verify email request
#[derive(Debug, Deserialize)]
pub struct VerifyEmailRequest {
    pub token: String,
}

/// Verify email endpoint
pub async fn verify_email(
    State(state): State<AppState>,
    Json(payload): Json<VerifyEmailRequest>,
) -> Result<Json<PasswordResetResponse>, Error> {
    let claims = state
        .auth_service
        .verify_email_verification_token(&payload.token)?;

    state
        .customer_service
        .update_email_verified(claims.sub, true)
        .await?;

    tracing::info!("Email verified for customer {}", claims.sub);

    Ok(Json(PasswordResetResponse {
        message: "Email verified successfully. You can now log in.".to_string(),
        token: None,
    }))
}

/// Resend verification email endpoint
pub async fn resend_verification_email(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<ResendVerificationRequest>,
) -> Result<Json<ResendVerificationResponse>, Error> {
    let requested = super::email_helpers::requested_locale(payload.locale.as_deref(), &headers);
    let customer = match state.customer_service.find_by_email(&payload.email).await? {
        Some(c) => c,
        None => {
            return Ok(Json(ResendVerificationResponse {
                message:
                    "If an account with that email exists, a verification email has been sent."
                        .to_string(),
            }));
        }
    };

    if customer.email_verified {
        return Ok(Json(ResendVerificationResponse {
            message: "Email is already verified.".to_string(),
        }));
    }

    send_verification_email(&state, &customer, requested.as_deref()).await?;

    Ok(Json(ResendVerificationResponse {
        message: "If an account with that email exists, a verification email has been sent."
            .to_string(),
    }))
}

/// Public auth routes (no API key required)
pub fn public_router() -> Router<AppState> {
    Router::new()
        .route("/auth/login", post(login))
        .route("/auth/register", post(register))
        .route("/auth/refresh", post(refresh_token))
        .route("/auth/logout", post(logout))
        .route("/auth/password-reset", post(request_password_reset))
        .route("/auth/password-reset/confirm", post(confirm_password_reset))
        .route("/auth/verify-email", post(verify_email))
        .route("/auth/resend-verification", post(resend_verification_email))
}

/// Protected auth routes (signed-in customer)
pub fn protected_router() -> Router<AppState> {
    Router::new().route("/customers/me/password", post(change_password))
}

#[cfg(test)]
mod tests {
    use super::RegisterRequest;
    use super::*;

    fn request() -> RegisterRequest {
        RegisterRequest {
            email: "jane@example.com".to_string(),
            password: "correct-horse-battery".to_string(),
            first_name: "Jane".to_string(),
            last_name: "Doe".to_string(),
            phone: Some("+32 2 000 00 00".to_string()),
            locale: None,
            accepts_marketing: false,
            marketing_wording: None,
        }
    }

    #[test]
    fn accepts_a_normal_registration() {
        assert!(request().validate().is_ok());
    }

    #[test]
    fn password_length_is_bounded() {
        let mut r = request();
        r.password = "short".to_string();
        assert!(r.validate().is_err());
        r.password = "x".repeat(129);
        assert!(r.validate().is_err());
        r.password = "x".repeat(128);
        assert!(r.validate().is_ok());
    }

    #[test]
    fn fields_must_fit_their_columns() {
        let mut r = request();
        r.first_name = "A".repeat(101);
        assert!(r.validate().is_err());

        let mut r = request();
        r.last_name = "é".repeat(100); // limits count characters, not bytes
        assert!(r.validate().is_ok());

        let mut r = request();
        r.email = format!("{}@example.com", "a".repeat(250));
        assert!(r.validate().is_err());

        let mut r = request();
        r.phone = Some("1".repeat(51));
        assert!(r.validate().is_err());
    }

    #[test]
    fn login_credentials_are_bounded() {
        assert!(credentials_within_bounds("a@example.com", "secret123"));
        assert!(!credentials_within_bounds("", "secret123"));
        assert!(!credentials_within_bounds("a@example.com", ""));
        assert!(!credentials_within_bounds(
            &format!("{}@x.com", "a".repeat(250)),
            "secret123"
        ));
        assert!(!credentials_within_bounds(
            "a@example.com",
            &"x".repeat(129)
        ));
        assert!(credentials_within_bounds("a@example.com", &"x".repeat(128)));
    }

    #[test]
    fn throttled_response_carries_retry_after_only() {
        let response = login_throttled(42);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "42");
        // No body fields distinguishing account state — generic shape only.
        let body = response.into_body();
        let bytes = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async { axum::body::to_bytes(body, usize::MAX).await.unwrap() });
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["error"]["code"].as_str().unwrap().contains("too_many"));
        assert!(json["error"].get("email").is_none());
    }
}
