//! Suspicious sign-in checks around the sign-in steps (see
//! `rcommerce_core::services::sign_in_risk`): where an attempt comes from, its score,
//! its line in the sign-in log, the device token the client keeps, and the
//! account's "recent sign-ins".

use axum::{
    extract::State,
    http::HeaderMap,
    routing::{get, post},
    Extension, Json, Router,
};
use chrono::Utc;
use serde_json::{json, Value};
use std::net::IpAddr;
use uuid::Uuid;

use crate::middleware::{ClientIp, JwtAuth};
use crate::routes::email_helpers::spawn_send;
use crate::routes::security_notice;
use crate::state::AppState;
use rcommerce_core::config::{BrandingConfig, SuspiciousLoginMode};
use rcommerce_core::models::Customer;
use rcommerce_core::notification::{i18n, EmailNotificationFactory, Notification};
use rcommerce_core::services::auth_session::{self, RevokeReason};
use rcommerce_core::services::sign_in_log::{self, CodeSlot, Entry, Outcome};
use rcommerce_core::services::sign_in_risk::{Assessment, Assessor, Attempt, Level, Place};
use rcommerce_core::services::two_factor::{
    self,
    challenge::{self, ChallengeKind},
    events::{self, Event},
};
use rcommerce_core::Error;

/// The header a client sends its device token in
pub(crate) const DEVICE_HEADER: &str = "x-device-token";

/// Who is signing in: the address, the device token sent (if any) and the browser
/// or app
#[derive(Debug, Clone)]
pub(crate) struct Client {
    pub ip: IpAddr,
    device_token: Option<String>,
    pub user_agent: Option<String>,
}

impl Client {
    /// The client of a request from `ip`
    pub(crate) fn of(ip: IpAddr, headers: &HeaderMap) -> Self {
        let header = |name| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        Self {
            ip,
            device_token: header(DEVICE_HEADER),
            user_agent: header(axum::http::header::USER_AGENT.as_str()),
        }
    }

    /// The device its token names for `customer`: none unless the token is valid,
    /// was given to that account and is not too old
    pub(crate) fn device(&self, state: &AppState, customer: Uuid) -> Option<Uuid> {
        let token = self.device_token.as_deref()?;
        sign_in_log::device_of(&device_key(state), token, customer, Utc::now())
    }

    /// Its device token for `customer` renewed from today (refreshes keep a device
    /// known while the sessions go on); none unless the token it sent is valid
    pub(crate) fn renewed_device_token(&self, state: &AppState, customer: Uuid) -> Option<String> {
        let device = self.device(state, customer)?;
        let key = device_key(state);
        Some(sign_in_log::device_token(
            &key,
            device,
            customer,
            Utc::now(),
        ))
    }
}

/// The device a request's token names for `customer` (see [`Client::device`])
fn device_in(state: &AppState, headers: &HeaderMap, customer: Uuid) -> Option<Uuid> {
    let token = headers.get(DEVICE_HEADER)?.to_str().ok()?;
    sign_in_log::device_of(&device_key(state), token, customer, Utc::now())
}

/// The key of device tokens (derived from the JWT secret)
fn device_key(state: &AppState) -> Vec<u8> {
    let secret = &state.auth_service.config().security.jwt.secret;
    sign_in_log::device_key(secret.as_bytes())
}

fn mode(state: &AppState) -> SuspiciousLoginMode {
    state.auth_service.config().security.suspicious_login.mode
}

/// The attempt of `client` on `customer`'s account as the checks see it
fn attempt_of(state: &AppState, client: &Client, customer: Uuid, recovery_code: bool) -> Attempt {
    Attempt {
        at: Utc::now(),
        ip: client.ip,
        device: client.device(state, customer),
        place: state.places.place(client.ip),
        succeeded: false,
        recovery_code,
    }
}

/// Score `attempt` against the account's history; a failure to read it scores
/// nothing (logged) rather than stopping the sign-in
async fn assess(state: &AppState, customer_id: Uuid, attempt: &Attempt) -> Assessment {
    let rules = &state.auth_service.config().security.suspicious_login.rules;
    match sign_in_log::history(state.db.pool(), customer_id, attempt).await {
        Ok(history) => Assessor::new(rules).assess(&history, attempt),
        Err(e) => {
            tracing::error!("Sign-in history of {} not read: {}", customer_id, e);
            Assessment {
                score: 0,
                level: Level::Low,
                flags: Vec::new(),
            }
        }
    }
}

/// Record `attempt` with its assessment in the sign-in log; a failure is logged
async fn record(
    state: &AppState,
    customer: &Customer,
    client: &Client,
    attempt: &Attempt,
    assessment: &Assessment,
    method: Option<&str>,
    outcome: Outcome,
) -> Option<Uuid> {
    let pool = state.db.pool();
    let staff = two_factor::is_staff(pool, customer.id, &customer.role)
        .await
        .unwrap_or(false);
    let entry = Entry {
        customer_id: customer.id,
        attempt,
        user_agent: client.user_agent.as_deref(),
        method,
        outcome,
        assessment,
        staff,
    };
    match sign_in_log::record(pool, &entry).await {
        Ok(id) => Some(id),
        Err(e) => {
            tracing::error!("Sign-in attempt of {} not recorded: {}", customer.id, e);
            None
        }
    }
}

/// Record a sign-in that ended with tokens; returns the device token for the client
/// to send at the account's next sign-in (a new device gets a new id; a known one a
/// new token, good for another [`sign_in_log::DEVICE_TOKEN_DAYS`] days)
pub(crate) async fn succeeded(
    state: &AppState,
    customer: &Customer,
    client: &Client,
    methods: &[&str],
) -> String {
    let user_agent = client.user_agent.clone();
    crate::routes::auth::audit_admin_sign_in(state, customer, client.ip, user_agent).await;
    let device = client
        .device(state, customer.id)
        .unwrap_or_else(Uuid::new_v4);
    let token = sign_in_log::device_token(&device_key(state), device, customer.id, Utc::now());
    if mode(state) == SuspiciousLoginMode::Off {
        return token;
    }
    let mut attempt = attempt_of(state, client, customer.id, methods.contains(&"recovery"));
    let assessment = assess(state, customer.id, &attempt).await;
    // the device is new to this sign-in, and known from now on
    attempt.device = Some(device);
    let method = methods.join("+");
    let outcome = Outcome::Succeeded;
    let id = record(
        state,
        customer,
        client,
        &attempt,
        &assessment,
        Some(&method),
        outcome,
    )
    .await;
    if let Some(id) = id.filter(|_| assessment.level >= Level::Medium) {
        if mode(state) == SuspiciousLoginMode::Act {
            tell_owner(state, customer, client, &attempt, id).await;
        }
    }
    token
}

/// What an e-mail about a sign-in says of it, in the owner's language
struct About {
    locale: String,
    name: String,
    /// `City, CC`, or "unknown place"
    place: String,
    /// The browser or app, or "unknown browser"
    device: String,
}

impl About {
    fn new(state: &AppState, customer: &Customer, client: &Client, place: Option<&Place>) -> Self {
        let locale = i18n::pick_locale([
            customer.locale.as_deref(),
            Some(state.email_locale.as_str()),
        ]);
        let text = |key: &str| i18n::text(&locale, "new_sign_in", key);
        let place = match place {
            Some(p) => match &p.city {
                Some(city) => format!("{city}, {}", p.country),
                None => p.country.clone(),
            },
            None => text("unknown_place"),
        };
        // a name read from the header, never the header itself: anyone can write
        // anything in it, and it must not speak in the owner's security e-mails
        let device = client
            .user_agent
            .as_deref()
            .and_then(sign_in_log::browser_summary)
            .unwrap_or_else(|| text("unknown_device"));
        let name =
            security_notice::greeting(&customer.first_name, &customer.last_name, &customer.email);
        Self {
            locale,
            name,
            place,
            device,
        }
    }
}

/// Whether the sign-in policy acts (`act` mode) rather than watching or sleeping
pub(crate) fn acting(state: &AppState) -> bool {
    mode(state) == SuspiciousLoginMode::Act
}

/// The assessment the sign-in policy acts on: the attempt's in `act` mode, None
/// otherwise. `recovery_code`: a recovery code was its second step.
pub(crate) async fn policy_assessment(
    state: &AppState,
    customer_id: Uuid,
    client: &Client,
    recovery_code: bool,
) -> Option<Assessment> {
    if mode(state) != SuspiciousLoginMode::Act {
        return None;
    }
    let attempt = attempt_of(state, client, customer_id, recovery_code);
    Some(assess(state, customer_id, &attempt).await)
}

/// Score the refresh of session `session` like a sign-in. A high-risk one, in
/// `act` mode, ends the session (see [`end_risky_session`]): true then. Refreshes
/// are not recorded otherwise (they are no sign-ins: their addresses don't become
/// the account's known ones); `monitor` mode only logs, in the background.
pub(crate) async fn refresh_refused(
    state: &AppState,
    customer: &Customer,
    client: &Client,
    session: Uuid,
) -> bool {
    match mode(state) {
        SuspiciousLoginMode::Off => return false,
        SuspiciousLoginMode::Monitor => {
            let (state, client, id) = (state.clone(), client.clone(), customer.id);
            tokio::spawn(async move {
                let attempt = attempt_of(&state, &client, id, false);
                let assessment = assess(&state, id, &attempt).await;
                if assessment.level == Level::High {
                    tracing::warn!(
                        "High-risk refresh of {} let through: monitor mode (risk {})",
                        id,
                        assessment.score
                    );
                }
            });
            return false;
        }
        SuspiciousLoginMode::Act => {}
    }
    let attempt = attempt_of(state, client, customer.id, false);
    let assessment = assess(state, customer.id, &attempt).await;
    if assessment.level < Level::High {
        return false;
    }
    end_risky_session(state, customer, client, session, &attempt, &assessment).await;
    true
}

/// End session `session` for its high-risk refresh `attempt`: recorded as refused
/// (method `refresh`), the owner e-mailed and, for a staff member, the store's
/// admins alerted (once in a while each). The refresh used up the session's refresh
/// token and gets no new one, so even when the session can't be ended at once (a
/// database error, tried twice) it ends when its last access token expires, and
/// the notices hold.
async fn end_risky_session(
    state: &AppState,
    customer: &Customer,
    client: &Client,
    session: Uuid,
    attempt: &Attempt,
    assessment: &Assessment,
) {
    let pool = state.db.pool();
    let reason = RevokeReason::RiskyRefresh;
    let mut revoked = auth_session::revoke(pool, customer.id, session, reason).await;
    if revoked.is_err() {
        revoked = auth_session::revoke(pool, customer.id, session, reason).await;
    }
    let (method, outcome) = (Some("refresh"), Outcome::Refused);
    record(
        state, customer, client, attempt, assessment, method, outcome,
    )
    .await;
    if let Err(e) = revoked {
        tracing::error!(
            "Risky refresh of {}: session not ended at once, it ends with its access token: {}",
            customer.id,
            e
        );
    }
    tracing::warn!(
        "Session of {} ended: high-risk refresh (risk {})",
        customer.id,
        assessment.score
    );
    // assignments unreadable (database error): the role alone decided, so no
    // customer's details reach the admins by mistake
    let staff = two_factor::is_staff(pool, customer.id, &customer.role)
        .await
        .unwrap_or(false);
    if staff && security_notice::first_in_a_while(customer.id, "staff_session_ended") {
        alert_admins(
            state,
            customer,
            client,
            attempt,
            assessment,
            Refused::Refresh,
        );
    }
    tell_owner_blocked(state, customer, client, Refused::Refresh);
}

/// What was refused for its risk
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// A staff sign-in, although the password was right
    SignIn,
    /// A session's refresh: the session was ended
    Refresh,
}

/// Whether the store can e-mail a sign-in code
pub(crate) fn can_email(state: &AppState) -> bool {
    state.notification_service.is_some()
}

/// Refuse a staff sign-in for its risk: record it, alert the store's admins and
/// tell the owner (once in a while each). `recovery_code`: a recovery code was its
/// second step.
pub(crate) async fn refuse(
    state: &AppState,
    customer: &Customer,
    client: &Client,
    assessment: &Assessment,
    recovery_code: bool,
) {
    let attempt = attempt_of(state, client, customer.id, recovery_code);
    let outcome = Outcome::Refused;
    record(state, customer, client, &attempt, assessment, None, outcome).await;
    tracing::warn!(
        "Sign-in of staff member {} refused (risk {})",
        customer.id,
        assessment.score
    );
    // every refusal is recorded; the admins hear of it once in a while
    if security_notice::first_in_a_while(customer.id, "staff_sign_in_refused") {
        alert_admins(
            state,
            customer,
            client,
            &attempt,
            assessment,
            Refused::SignIn,
        );
    }
    tell_owner_blocked(state, customer, client, Refused::SignIn);
}

/// Refuse a staff sign-in at the password step: the caller answers as for a wrong
/// password, so whoever tried learns nothing of the password; the refusal is
/// recorded, the admins alerted and the owner told to change the password, in the
/// background
pub(crate) fn refuse_silently(
    state: &AppState,
    customer: &Customer,
    client: &Client,
    assessment: &Assessment,
) {
    let (state, customer) = (state.clone(), customer.clone());
    let (client, assessment) = (client.clone(), assessment.clone());
    tokio::spawn(async move {
        refuse(&state, &customer, &client, &assessment, false).await;
    });
}

/// E-mail the owner, once in a while, that a staff sign-in with their password was
/// refused (if it wasn't them, the password is known and must change), or that a
/// session of theirs was ended for its risky refresh
fn tell_owner_blocked(state: &AppState, customer: &Customer, client: &Client, what: Refused) {
    let (notice, build): (_, BlockedNotice) = match what {
        Refused::SignIn => ("sign_in_blocked", EmailNotificationFactory::sign_in_blocked),
        Refused::Refresh => ("session_ended", EmailNotificationFactory::session_ended),
    };
    if state.notification_service.is_none()
        || !security_notice::first_in_a_while(customer.id, notice)
    {
        return;
    }
    let place = state.places.place(client.ip);
    let about = About::new(state, customer, client, place.as_ref());
    let now = Utc::now();
    let day = i18n::date(&about.locale, now.date_naive());
    let when = format!("{day} {} UTC", now.format("%H:%M"));
    let base = state.storefront_url.trim_end_matches('/');
    let built = build(
        &customer.email,
        &about.name,
        &when,
        &about.place,
        &client.ip.to_string(),
        &about.device,
        &format!("{base}/account/security"),
        &state.branding,
        &about.locale,
    );
    match built {
        Ok(notification) => spawn_send(state, notification, notice),
        Err(e) => tracing::warn!("{} notice not built: {}", notice, e),
    }
}

/// [`EmailNotificationFactory::sign_in_blocked`] or
/// [`EmailNotificationFactory::session_ended`]: recipient, name, when, place,
/// address, browser, security page, branding, language
type BlockedNotice = fn(
    &str,
    &str,
    &str,
    &str,
    &str,
    &str,
    &str,
    &BrandingConfig,
    &str,
) -> rcommerce_core::Result<Notification>;

/// [`EmailNotificationFactory::staff_sign_in_refused`] or
/// [`EmailNotificationFactory::staff_session_ended`]: recipient, staff name and
/// e-mail, when, place, address, browser, checks fired, branding, language
type StaffAlert = fn(
    &str,
    &str,
    &str,
    &str,
    &str,
    &str,
    &str,
    &str,
    &BrandingConfig,
    &str,
) -> rcommerce_core::Result<Notification>;

/// E-mail the store's admin address about a refused staff sign-in or a staff
/// session ended for its risky refresh
fn alert_admins(
    state: &AppState,
    customer: &Customer,
    client: &Client,
    attempt: &Attempt,
    assessment: &Assessment,
    what: Refused,
) {
    if state.notification_service.is_none() {
        return;
    }
    let (alert, build): (_, StaffAlert) = match what {
        Refused::SignIn => (
            "refused staff sign-in alert",
            EmailNotificationFactory::staff_sign_in_refused,
        ),
        Refused::Refresh => (
            "ended staff session alert",
            EmailNotificationFactory::staff_session_ended,
        ),
    };
    let about = About::new(state, customer, client, attempt.place.as_ref());
    // the admins' language is the store's
    let locale = i18n::pick_locale([Some(state.email_locale.as_str())]);
    let day = i18n::date(&locale, attempt.at.date_naive());
    let when = format!("{day} {} UTC", attempt.at.format("%H:%M"));
    let reasons: Vec<String> = assessment
        .flags
        .iter()
        .map(|f| format!("{} {}", f.check, f.score))
        .collect();
    let built = build(
        &crate::routes::email_helpers::admin_email(state),
        &about.name,
        &customer.email,
        &when,
        &about.place,
        &client.ip.to_string(),
        &about.device,
        &reasons.join(", "),
        &state.branding,
        &locale,
    );
    match built {
        Ok(notification) => spawn_send(state, notification, alert),
        Err(e) => tracing::warn!("{} not built: {}", alert, e),
    }
}

fn code_hash(salt: &str, code: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(format!("{salt}:{code}").as_bytes()))
}

/// How the e-mailed code step started
pub(crate) enum CodeStep {
    /// The code is on its way; the challenge to answer with it
    Sent(Uuid),
    /// The account had its codes for the hour: seconds until the next may be sent
    Limited(i64),
}

/// Start the e-mailed code step of a high-risk sign-in: a challenge holding the
/// code's salted hash, and the code e-mailed to the account; at most
/// [`sign_in_log::CODES_PER_HOUR`] codes an hour per account, whoever asks.
pub(crate) async fn start_email_code(
    state: &AppState,
    customer: &Customer,
    client: &Client,
    remember_me: bool,
) -> Result<CodeStep, Error> {
    let pool = state.db.pool();
    let slot = match sign_in_log::reserve_code(pool, customer.id, client.ip).await? {
        CodeSlot::Reserved(slot) => slot,
        CodeSlot::Full(wait) => {
            tracing::warn!("Sign-in code of {} not sent: hourly limit", customer.id);
            return Ok(CodeStep::Limited(wait));
        }
    };
    match code_challenge(pool, customer.id, remember_me).await {
        Ok((id, code)) => {
            send_code(state, customer, client, &code);
            Ok(CodeStep::Sent(id))
        }
        Err(e) => {
            // no code went out: it does not count toward the limit
            if let Err(release) = sign_in_log::release_code(pool, slot).await {
                tracing::warn!("Sign-in code slot of {} kept: {}", customer.id, release);
            }
            Err(e)
        }
    }
}

/// A new e-mailed code challenge of `customer_id`, replacing the earlier ones: its
/// id and the code
async fn code_challenge(
    pool: &sqlx::PgPool,
    customer_id: Uuid,
    remember_me: bool,
) -> Result<(Uuid, String), Error> {
    let (code, salt) = {
        use rand::RngExt;
        let mut rng = rand::rng();
        let code = format!("{:06}", rng.random_range(0..1_000_000u32));
        (code, hex::encode(rng.random::<[u8; 16]>()))
    };
    let data = json!({
        "remember_me": remember_me,
        "salt": salt,
        "code_hash": code_hash(&salt, &code),
    });
    let kind = ChallengeKind::EmailCode;
    // a new code replaces the account's earlier ones: one live code at a time
    challenge::drop_all(pool, customer_id, kind).await?;
    let id = challenge::create(pool, kind, Some(customer_id), data).await?;
    Ok((id, code))
}

/// Whether `code` is the one of an e-mailed code challenge (its `data`), compared
/// in constant time
pub(crate) fn code_matches(data: &Value, code: &str) -> bool {
    match (data["salt"].as_str(), data["code_hash"].as_str()) {
        (Some(salt), Some(hash)) => {
            let given = code_hash(salt, code.trim());
            given.len() == hash.len()
                && given
                    .bytes()
                    .zip(hash.bytes())
                    .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                    == 0
        }
        _ => false,
    }
}

/// E-mail the sign-in code to the account (nothing without an e-mail service)
fn send_code(state: &AppState, customer: &Customer, client: &Client, code: &str) {
    if state.notification_service.is_none() {
        tracing::warn!(
            "Sign-in code of {} not sent: no e-mail is configured",
            customer.id
        );
        return;
    }
    let about = About::new(
        state,
        customer,
        client,
        state.places.place(client.ip).as_ref(),
    );
    let built = EmailNotificationFactory::sign_in_code(
        &customer.email,
        &about.name,
        code,
        &about.place,
        &client.ip.to_string(),
        &about.device,
        &state.branding,
        &about.locale,
    );
    match built {
        Ok(notification) => spawn_send(state, notification, "sign-in code"),
        Err(e) => tracing::warn!("Sign-in code e-mail not built: {}", e),
    }
}

/// E-mail the owner about a sign-in unlike their earlier ones, with a "This wasn't
/// me" link; one e-mail per account and address every 10 minutes (so the owner's
/// own new sign-in does not hide an intruder's from elsewhere)
async fn tell_owner(
    state: &AppState,
    customer: &Customer,
    client: &Client,
    attempt: &Attempt,
    id: Uuid,
) {
    let kind = format!("new_sign_in {}", client.ip);
    if state.notification_service.is_none()
        || !security_notice::first_in_a_while(customer.id, &kind)
    {
        return;
    }
    let token = match sign_in_log::disown_token(state.db.pool(), id).await {
        Ok(token) => token,
        Err(e) => {
            tracing::error!("No \"This wasn't me\" link for {}: {}", customer.id, e);
            return;
        }
    };
    let about = About::new(state, customer, client, attempt.place.as_ref());
    let day = i18n::date(&about.locale, attempt.at.date_naive());
    let when = format!("{day} {} UTC", attempt.at.format("%H:%M"));
    let base = state.storefront_url.trim_end_matches('/');
    let built = EmailNotificationFactory::new_sign_in(
        &customer.email,
        &about.name,
        &when,
        &about.place,
        &client.ip.to_string(),
        &about.device,
        // after `#`: browsers never send it to a server, so it stays out of access
        // logs and Referer headers
        &format!("{base}/account/not-me#token={token}"),
        &format!("{base}/account/security"),
        &state.branding,
        &about.locale,
    );
    match built {
        Ok(notification) => spawn_send(state, notification, "new sign-in notice"),
        Err(e) => tracing::warn!("New sign-in notice not built: {}", e),
    }
}

/// Record a failed attempt on a known account, scored like a sign-in (`assessed`:
/// already, while the password was checked): the failures count against the next
/// sign-in, and attacks show in the lists. Done in the background, so a known
/// account's wrong password answers as fast as an unknown e-mail's.
pub(crate) fn failed(
    state: &AppState,
    customer: &Customer,
    client: &Client,
    outcome: Outcome,
    assessed: Option<Assessment>,
) {
    if mode(state) == SuspiciousLoginMode::Off {
        return;
    }
    let (state, customer, client) = (state.clone(), customer.clone(), client.clone());
    tokio::spawn(async move {
        let attempt = attempt_of(&state, &client, customer.id, false);
        let assessment = match assessed {
            Some(assessment) => assessment,
            None => assess(&state, customer.id, &attempt).await,
        };
        record(
            &state,
            &customer,
            &client,
            &attempt,
            &assessment,
            None,
            outcome,
        )
        .await;
    });
}

/// `GET /customers/me/security/sign-ins`: the account's latest attempts, newest
/// first; `this_device` marks those of the device asking. Addresses show as their
/// network: whoever holds a session learns no more of the owner's whereabouts.
async fn mine(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    headers: HeaderMap,
) -> Result<Json<Value>, Error> {
    let list = sign_in_log::recent(state.db.pool(), auth.customer_id, 30).await?;
    let device = device_in(&state, &headers, auth.customer_id);
    let sign_ins: Vec<Value> = list
        .into_iter()
        .map(|s| {
            let this_device = device.is_some() && s.device_id == device;
            let mut item = json!(s);
            item["this_device"] = json!(this_device);
            item["ip"] = json!(sign_in_log::network_of(&s.ip));
            item["ip_shortened"] = json!(true);
            item
        })
        .collect();
    Ok(Json(json!({ "sign_ins": sign_ins })))
}

/// The "This wasn't me" link's token
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisownRequest {
    pub token: String,
}

/// `POST /auth/sign-in/disown`: the owner says a risky sign-in was not theirs.
/// Every session and second factor of the account ends and its password must be
/// reset (the link works once, for 7 days).
async fn disown(
    State(state): State<AppState>,
    client_ip: Option<Extension<ClientIp>>,
    Json(body): Json<DisownRequest>,
) -> Result<Json<Value>, Error> {
    let pool = state.db.pool();
    let found = sign_in_log::disown(pool, &body.token)
        .await?
        .ok_or_else(|| Error::not_found("This link was already used or has expired"))?;
    // the sessions ended with the rest; this forgets what is kept beside them
    // (cached sessions, setup tokens, the account's push devices)
    if let Err(e) =
        auth_session::revoke_all(pool, found.customer_id, RevokeReason::SignInDisowned).await
    {
        tracing::error!("After \"This wasn't me\" for {}: {}", found.customer_id, e);
    }
    let ip = client_ip.map(|ext| ext.0.ip());
    let detail = json!({ "attempt": found.attempt_id });
    let event = Event::own(found.customer_id, events::SIGN_IN_DISOWNED, ip, detail);
    events::record_quietly(pool, event).await;
    Ok(Json(json!({ "password_reset_required": true })))
}

/// Public routes: the "This wasn't me" link
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/auth/sign-in/disown", post(disown))
        .layer(axum::middleware::map_response(
            crate::routes::two_factor::no_store,
        ))
}

/// `POST /customers/me/security/sign-out-others`: end every other session of the
/// account (the one asking goes on); `{"ended": n}`. Needs a recent proof of
/// identity (403 `reauth_required`): whoever took over a session can't lock the
/// owner's devices out with it.
async fn sign_out_others(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let claims = match crate::routes::two_factor::bearer(&state, &headers, false).await {
        Ok(claims) => claims,
        Err(refused) => return refused,
    };
    if let Err(refused) = crate::routes::two_factor::fresh(&claims) {
        return refused;
    }
    let Some(session) = claims.sid else {
        return Error::unauthorized("Sign in again").into_response();
    };
    let reason = RevokeReason::SignedOutElsewhere;
    match auth_session::revoke_others(state.db.pool(), claims.sub, session, reason).await {
        Ok(ended) => Json(json!({ "ended": ended })).into_response(),
        Err(e) => e.into_response(),
    }
}

/// The paging of the store-wide list
#[derive(Debug, serde::Deserialize)]
pub struct HighRiskQuery {
    /// At most this many (default 50, at most 200)
    pub limit: Option<i64>,
    /// Older than this (the `at` of the last one seen)
    pub before: Option<chrono::DateTime<Utc>>,
}

/// `GET /admin/staff/:id/sign-ins`: an account's e-mail address and latest 100
/// attempts, with their risk and reasons (admins; each look is logged, event
/// `sign_ins_viewed`)
async fn of_account(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    client_ip: Option<Extension<ClientIp>>,
    axum::extract::Path(id): axum::extract::Path<Uuid>,
) -> Result<Json<Value>, Error> {
    let pool = state.db.pool();
    let email: String = sqlx::query_scalar("SELECT email FROM customers WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::not_found("No such account"))?;
    let list = sign_in_log::recent(pool, id, 100).await?;
    let event = Event {
        customer_id: id,
        actor_id: Some(auth.customer_id),
        kind: events::SIGN_INS_VIEWED,
        ip: client_ip.map(|ext| ext.0.ip()),
        detail: json!({}),
    };
    events::record_quietly(pool, event).await;
    Ok(Json(json!({ "email": email, "sign_ins": list })))
}

/// `GET /admin/security/sign-ins`: the store's high-risk attempts, newest first
/// (admins; each look is logged, event `risky_sign_ins_viewed`)
async fn high_risk(
    State(state): State<AppState>,
    Extension(auth): Extension<JwtAuth>,
    client_ip: Option<Extension<ClientIp>>,
    axum::extract::Query(query): axum::extract::Query<HighRiskQuery>,
) -> Result<Json<Value>, Error> {
    let pool = state.db.pool();
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let list = sign_in_log::high_risk(pool, limit, query.before).await?;
    let event = Event {
        customer_id: auth.customer_id,
        actor_id: Some(auth.customer_id),
        kind: events::RISKY_SIGN_INS_VIEWED,
        ip: client_ip.map(|ext| ext.0.ip()),
        detail: json!({ "limit": limit, "before": query.before }),
    };
    events::record_quietly(pool, event).await;
    Ok(Json(json!({ "sign_ins": list })))
}

/// Admin routes (outside the staff areas, so admins only)
pub fn admin_router() -> Router<AppState> {
    Router::new()
        .route("/admin/staff/{id}/sign-ins", get(of_account))
        .route("/admin/security/sign-ins", get(high_risk))
}

/// Customer routes (JWT)
pub fn protected_router() -> Router<AppState> {
    Router::new()
        .route("/customers/me/security/sign-ins", get(mine))
        .route(
            "/customers/me/security/sign-out-others",
            post(sign_out_others),
        )
        .layer(axum::middleware::map_response(
            crate::routes::two_factor::no_store,
        ))
}
