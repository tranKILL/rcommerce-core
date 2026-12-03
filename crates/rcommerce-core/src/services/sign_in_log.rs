//! The sign-in log: every attempt on a known account, with its place and risk score
//! (see [`sign_in_risk`](super::sign_in_risk)), for the checks and the "recent
//! sign-ins" lists. Also the signed device tokens that tell devices apart.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use serde::Serialize;
use serde_json::Value;
use sha2::Sha256;
use sqlx::{PgPool, Row};
use std::net::{IpAddr, Ipv4Addr};
use uuid::Uuid;

use crate::services::sign_in_risk::{
    canonical_ip, unfamiliar, Assessment, Attempt, Place, FAILURE_WINDOW_MINUTES,
};
use crate::Result;

/// Attempts are kept this many days: the checks compare with this much history
pub const KEPT_DAYS: i32 = 90;

/// After this many days an attempt's address is shortened to its network
pub const SHORTEN_AFTER_DAYS: i32 = 30;

/// At most this many successful sign-ins are read for the checks
const HISTORY_ROWS: i64 = 500;

/// At most this many recent failed attempts are read for the checks, from the
/// sign-in's network or device, and as many again from elsewhere
const RECENT_FAILURES: i64 = 100;

/// An attempt from the network (`$5`) or the device (`$4`) of the one assessed;
/// never NULL, so that `NOT` picks every other attempt
const NEARBY: &str = "(COALESCE(device_id = $4, false) OR COALESCE(ip::inet <<= $5::cidr, false))";

/// The columns of an [`Attempt`]
const ATTEMPT_COLUMNS: &str =
    "at, ip, device_id, country, city, latitude, longitude, result, recovery_code";

/// How an attempt ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    WrongPassword,
    WrongSecondStep,
    /// Refused for its risk
    Refused,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::WrongPassword => "wrong_password",
            Self::WrongSecondStep => "wrong_second_step",
            Self::Refused => "refused",
        }
    }
}

/// An attempt to record
pub struct Entry<'a> {
    pub customer_id: Uuid,
    pub attempt: &'a Attempt,
    pub user_agent: Option<&'a str>,
    /// The methods used (`pwd+otp`), when the sign-in ended
    pub method: Option<&'a str>,
    pub outcome: Outcome,
    pub assessment: &'a Assessment,
    pub staff: bool,
}

/// What the checks compare an attempt with, newest first: the account's successful
/// sign-ins of the last [`KEPT_DAYS`] days, but none disowned ("This wasn't me") nor
/// any from a disowned sign-in's device, and its failed attempts of the last
/// [`FAILURE_WINDOW_MINUTES`] (read apart, so many failures never push the sign-ins
/// out), only those from `near`'s network or device unless `near` is [`unfamiliar`]
/// (then they all count, in `failures_elsewhere`).
/// An account older than a day without a sign-in on record (dormant, or from before
/// the log) gets one earlier sign-in of which nothing is known, so it is not taken
/// for a first sign-in.
pub async fn history(pool: &PgPool, customer_id: Uuid, near: &Attempt) -> Result<Vec<Attempt>> {
    let sql = format!(
        "SELECT {ATTEMPT_COLUMNS} FROM sign_in_attempts \
         WHERE customer_id = $1 AND result = 'succeeded' AND disowned_at IS NULL \
           AND at > NOW() - make_interval(days => $2) \
           AND (device_id IS NULL OR device_id NOT IN ( \
                SELECT device_id FROM sign_in_attempts \
                WHERE customer_id = $1 AND disowned_at IS NOT NULL AND device_id IS NOT NULL)) \
         ORDER BY at DESC LIMIT $3"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(customer_id)
        .bind(KEPT_DAYS)
        .bind(HISTORY_ROWS)
        .fetch_all(pool)
        .await?;
    let mut history: Vec<Attempt> = rows.iter().map(attempt_of).collect();
    if history.is_empty() {
        history.extend(forgotten_sign_in(pool, customer_id).await?);
    }
    // the failures of `near`'s network or device count, and those from anywhere
    // else when it is unfamiliar ($6): each read with its own limit, so many
    // failures from elsewhere can't push the nearby ones out of the rows read
    let sql = format!(
        "(SELECT {ATTEMPT_COLUMNS} FROM sign_in_attempts \
           WHERE customer_id = $1 AND result <> 'succeeded' \
             AND at > NOW() - make_interval(mins => $2) AND {NEARBY} \
           ORDER BY at DESC LIMIT $3) \
         UNION ALL \
         (SELECT {ATTEMPT_COLUMNS} FROM sign_in_attempts \
           WHERE $6 AND customer_id = $1 AND result <> 'succeeded' \
             AND at > NOW() - make_interval(mins => $2) AND NOT {NEARBY} \
           ORDER BY at DESC LIMIT $3)"
    );
    let failures = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(customer_id)
        .bind(FAILURE_WINDOW_MINUTES as i32)
        .bind(RECENT_FAILURES)
        .bind(near.device)
        .bind(network_cidr(near.ip))
        .bind(unfamiliar(&history, near))
        .fetch_all(pool)
        .await?;
    history.extend(failures.iter().map(attempt_of));
    history.sort_by_key(|a| std::cmp::Reverse(a.at));
    Ok(history)
}

/// An earlier sign-in known only by its time, for an account older than a day
async fn forgotten_sign_in(pool: &PgPool, customer_id: Uuid) -> Result<Option<Attempt>> {
    let created: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT created_at FROM customers \
         WHERE id = $1 AND created_at < NOW() - interval '1 day'",
    )
    .bind(customer_id)
    .fetch_optional(pool)
    .await?;
    Ok(created.map(|at| Attempt {
        at,
        ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        device: None,
        place: None,
        succeeded: true,
        recovery_code: false,
    }))
}

fn attempt_of(row: &sqlx::postgres::PgRow) -> Attempt {
    let ip: String = row.get("ip");
    let country: Option<String> = row.get("country");
    let latitude: Option<f64> = row.get("latitude");
    let longitude: Option<f64> = row.get("longitude");
    let place = match (country, latitude, longitude) {
        (Some(country), Some(latitude), Some(longitude)) => Some(Place {
            country: country.trim().to_string(),
            city: row.get("city"),
            latitude,
            longitude,
        }),
        _ => None,
    };
    let result: String = row.get("result");
    Attempt {
        at: row.get("at"),
        ip: ip.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        device: row.get("device_id"),
        place,
        succeeded: result == Outcome::Succeeded.as_str(),
        recovery_code: row.get("recovery_code"),
    }
}

/// Record an attempt; returns its id
pub async fn record(pool: &PgPool, entry: &Entry<'_>) -> Result<Uuid> {
    let attempt = entry.attempt;
    let place = attempt.place.as_ref();
    let level = serde_json::to_value(entry.assessment.level)?;
    let flags = serde_json::to_value(&entry.assessment.flags)?;
    let user_agent = entry
        .user_agent
        .map(|ua| ua.chars().take(256).collect::<String>());
    let id = sqlx::query_scalar(
        "INSERT INTO sign_in_attempts (customer_id, at, ip, device_id, user_agent, country, \
         city, latitude, longitude, method, result, recovery_code, risk, level, flags, staff) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16) \
         RETURNING id",
    )
    .bind(entry.customer_id)
    .bind(attempt.at)
    .bind(attempt.ip.to_string())
    .bind(attempt.device)
    .bind(user_agent)
    .bind(place.map(|p| p.country.clone()))
    .bind(place.and_then(|p| {
        p.city
            .as_ref()
            .map(|c| c.chars().take(100).collect::<String>())
    }))
    .bind(place.map(|p| p.latitude))
    .bind(place.map(|p| p.longitude))
    .bind(entry.method)
    .bind(entry.outcome.as_str())
    .bind(attempt.recovery_code)
    .bind(entry.assessment.score as i32)
    .bind(level.as_str().unwrap_or("low"))
    .bind(flags)
    .bind(entry.staff)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// The daily tidy-up: the addresses of attempts older than [`SHORTEN_AFTER_DAYS`]
/// are shortened to their /24 (IPv4) or /48 (IPv6) network, and attempts older than
/// [`KEPT_DAYS`] are deleted. Returns (deleted, shortened).
pub async fn tidy(pool: &PgPool) -> Result<(u64, u64)> {
    let deleted =
        sqlx::query("DELETE FROM sign_in_attempts WHERE at < NOW() - make_interval(days => $1)")
            .bind(KEPT_DAYS)
            .execute(pool)
            .await?
            .rows_affected();
    let shortened = sqlx::query(
        "UPDATE sign_in_attempts \
         SET ip = host(network(set_masklen(ip::inet, \
                  CASE WHEN family(ip::inet) = 4 THEN 24 ELSE 48 END))), \
             ip_shortened = true \
         WHERE NOT ip_shortened AND at < NOW() - make_interval(days => $1)",
    )
    .bind(SHORTEN_AFTER_DAYS)
    .execute(pool)
    .await?
    .rows_affected();
    Ok((deleted, shortened))
}

/// One attempt in a "recent sign-ins" list
#[derive(Debug, Clone, Serialize)]
pub struct SignIn {
    pub id: Uuid,
    pub at: DateTime<Utc>,
    /// succeeded, wrong_password, wrong_second_step or refused
    pub result: String,
    /// Shortened to its network after 30 days (`ip_shortened`)
    pub ip: String,
    pub ip_shortened: bool,
    pub country: Option<String>,
    pub city: Option<String>,
    pub user_agent: Option<String>,
    pub method: Option<String>,
    pub risk: i32,
    /// low, medium or high
    pub level: String,
    /// The checks that fired
    pub flags: Value,
    #[serde(skip)]
    pub device_id: Option<Uuid>,
}

/// The columns of a [`SignIn`]
const SIGN_IN_COLUMNS: &str =
    "a.id, a.at, a.result, a.ip, a.ip_shortened, TRIM(a.country) AS country, \
     a.city, a.user_agent, a.method, a.risk, a.level, a.flags, a.device_id";

fn sign_in_of(row: &sqlx::postgres::PgRow) -> SignIn {
    SignIn {
        id: row.get("id"),
        at: row.get("at"),
        result: row.get("result"),
        ip: row.get("ip"),
        ip_shortened: row.get("ip_shortened"),
        country: row.get("country"),
        city: row.get("city"),
        user_agent: row.get("user_agent"),
        method: row.get("method"),
        risk: row.get("risk"),
        level: row.get("level"),
        flags: row.get("flags"),
        device_id: row.get("device_id"),
    }
}

/// The network of an address, as the account's owner sees it: the /24 of an IPv4
/// address, the /48 of an IPv6 one (the text as given when it is no address)
pub fn network_of(ip: &str) -> String {
    match ip.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            let [a, b, c, _] = v4.octets();
            Ipv4Addr::new(a, b, c, 0).to_string()
        }
        Ok(IpAddr::V6(v6)) => {
            let s = v6.segments();
            std::net::Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 0).to_string()
        }
        Err(_) => ip.to_string(),
    }
}

/// The /24 or /48 network of an address as CIDR text (`203.0.113.0/24`); an IPv4
/// address written as IPv6 gets its IPv4 network
fn network_cidr(ip: IpAddr) -> String {
    let ip = canonical_ip(ip);
    let bits = if ip.is_ipv4() { 24 } else { 48 };
    format!("{}/{bits}", network_of(&ip.to_string()))
}

/// `Firefox · Windows` from a user agent; None when it names nothing known. E-mails
/// show this, never the header itself (anyone can write anything in it).
pub fn browser_summary(user_agent: &str) -> Option<String> {
    const BROWSERS: [(&str, &str); 6] = [
        ("Edg/", "Edge"),
        ("OPR/", "Opera"),
        ("SamsungBrowser/", "Samsung Internet"),
        ("Firefox/", "Firefox"),
        ("Chrome/", "Chrome"),
        ("Safari/", "Safari"),
    ];
    const SYSTEMS: [(&str, &str); 6] = [
        ("Android", "Android"),
        ("iPhone", "iOS"),
        ("iPad", "iPadOS"),
        ("Windows", "Windows"),
        ("Mac OS X", "macOS"),
        ("Linux", "Linux"),
    ];
    let first = |list: &[(&str, &'static str)]| {
        list.iter()
            .find(|(marker, _)| user_agent.contains(marker))
            .map(|(_, name)| *name)
    };
    match (first(&BROWSERS), first(&SYSTEMS)) {
        (Some(browser), Some(system)) => Some(format!("{browser} · {system}")),
        (Some(name), None) | (None, Some(name)) => Some(name.to_string()),
        (None, None) => None,
    }
}

/// The account's latest attempts, newest first
pub async fn recent(pool: &PgPool, customer_id: Uuid, limit: i64) -> Result<Vec<SignIn>> {
    let sql = format!(
        "SELECT {SIGN_IN_COLUMNS} FROM sign_in_attempts a \
         WHERE a.customer_id = $1 ORDER BY a.at DESC LIMIT $2"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(customer_id)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().map(sign_in_of).collect())
}

/// A high-risk attempt in the store-wide list, with its account
#[derive(Debug, Clone, Serialize)]
pub struct StoreSignIn {
    #[serde(flatten)]
    pub sign_in: SignIn,
    pub customer_id: Uuid,
    pub email: String,
    pub staff: bool,
}

/// The store's high-risk attempts, newest first, older than `before` when given
pub async fn high_risk(
    pool: &PgPool,
    limit: i64,
    before: Option<DateTime<Utc>>,
) -> Result<Vec<StoreSignIn>> {
    let sql = format!(
        "SELECT {SIGN_IN_COLUMNS}, a.customer_id, c.email, a.staff \
         FROM sign_in_attempts a JOIN customers c ON c.id = a.customer_id \
         WHERE a.level = 'high' AND ($2::timestamptz IS NULL OR a.at < $2) \
         ORDER BY a.at DESC LIMIT $1"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(limit)
        .bind(before)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .map(|row| StoreSignIn {
            sign_in: sign_in_of(row),
            customer_id: row.get("customer_id"),
            email: row.get("email"),
            staff: row.get("staff"),
        })
        .collect())
}

/// At most this many sign-in codes are e-mailed to an account in an hour
pub const CODES_PER_HOUR: i64 = 10;

/// A sign-in code e-mail's place under the hourly limit
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeSlot {
    /// Counted (the `sign_in_code_sent` event's id, to give it back with
    /// [`release_code`] when no code goes out after all)
    Reserved(Uuid),
    /// [`CODES_PER_HOUR`] were sent in the last hour: seconds until the next may be
    Full(i64),
}

/// Count a sign-in code e-mail to `customer_id` (event `sign_in_code_sent`), unless
/// [`CODES_PER_HOUR`] were sent in the last hour. One account's checks run one at a
/// time.
pub async fn reserve_code(pool: &PgPool, customer_id: Uuid, ip: IpAddr) -> Result<CodeSlot> {
    use crate::services::two_factor::events::SIGN_IN_CODE_SENT;
    let mut tx = pool.begin().await?;
    // each statement sees what the one holding the lock before committed
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('sign_in_code:' || $1::text, 0))")
        .bind(customer_id)
        .execute(&mut *tx)
        .await?;
    // the oldest of the last CODES_PER_HOUR codes of the hour, when there are as many
    let wait: Option<i64> = sqlx::query_scalar(
        "SELECT GREATEST(1, CEIL(EXTRACT(EPOCH FROM \
                (created_at + interval '1 hour' - NOW()))))::bigint \
         FROM security_events \
         WHERE customer_id = $1 AND kind = $2 AND created_at > NOW() - interval '1 hour' \
         ORDER BY created_at DESC OFFSET $3 LIMIT 1",
    )
    .bind(customer_id)
    .bind(SIGN_IN_CODE_SENT)
    .bind(CODES_PER_HOUR - 1)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(wait) = wait {
        return Ok(CodeSlot::Full(wait));
    }
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO security_events (customer_id, kind, ip) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(customer_id)
    .bind(SIGN_IN_CODE_SENT)
    .bind(ip.to_string())
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(CodeSlot::Reserved(id))
}

/// Give back a slot [`reserve_code`] counted, for a code that was not sent
pub async fn release_code(pool: &PgPool, slot: Uuid) -> Result<()> {
    use crate::services::two_factor::events::SIGN_IN_CODE_SENT;
    sqlx::query("DELETE FROM security_events WHERE id = $1 AND kind = $2")
        .bind(slot)
        .bind(SIGN_IN_CODE_SENT)
        .execute(pool)
        .await?;
    Ok(())
}

/// "This wasn't me" links work this many days
pub const DISOWN_DAYS: i32 = 7;

fn token_hash(token: &str) -> String {
    use sha2::Digest;
    hex::encode(Sha256::digest(token.trim().as_bytes()))
}

/// A new "This wasn't me" token for attempt `id` (only its hash is kept)
pub async fn disown_token(pool: &PgPool, id: Uuid) -> Result<String> {
    use rand::Rng;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let token = URL_SAFE_NO_PAD.encode(bytes);
    sqlx::query("UPDATE sign_in_attempts SET disown_token_hash = $2 WHERE id = $1")
        .bind(id)
        .bind(token_hash(&token))
        .execute(pool)
        .await?;
    Ok(token)
}

/// A sign-in its owner disowned
#[derive(Debug, Clone, Copy)]
pub struct Disowned {
    pub attempt_id: Uuid,
    pub customer_id: Uuid,
}

/// The second factors and recovery codes "This wasn't me" takes from the account:
/// those added since the disowned sign-in (an intruder's), each table with the
/// condition that tells them (`$2`: the sign-in's time). Older ones stay, so the
/// password reset that follows still ends at the owner's second factor.
const ADDED_FACTORS: [(&str, &str); 3] = [
    ("customer_totp", "created_at >= $2 OR confirmed_at >= $2"),
    ("customer_passkeys", "created_at >= $2"),
    ("mfa_recovery_codes", "created_at >= $2"),
];

/// Use a "This wasn't me" token, once and within [`DISOWN_DAYS`] days. In one
/// transaction the account loses its password (it must be reset), its pending
/// sign-in steps, the second factors and recovery codes added since that sign-in,
/// and every session. None for an unknown, used or expired token.
pub async fn disown(pool: &PgPool, token: &str) -> Result<Option<Disowned>> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "UPDATE sign_in_attempts SET disowned_at = NOW() \
         WHERE disown_token_hash = $1 AND disowned_at IS NULL \
           AND at > NOW() - make_interval(days => $2) \
         RETURNING id, customer_id, at",
    )
    .bind(token_hash(token))
    .bind(DISOWN_DAYS)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let found = Disowned {
        attempt_id: row.get("id"),
        customer_id: row.get("customer_id"),
    };
    sqlx::query("UPDATE customers SET password_hash = NULL, updated_at = NOW() WHERE id = $1")
        .bind(found.customer_id)
        .execute(&mut *tx)
        .await?;
    let since: DateTime<Utc> = row.get("at");
    sqlx::query("DELETE FROM auth_challenges WHERE customer_id = $1")
        .bind(found.customer_id)
        .execute(&mut *tx)
        .await?;
    for (table, added) in ADDED_FACTORS {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE customer_id = $1 AND ({added})"
        )))
        .bind(found.customer_id)
        .bind(since)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "UPDATE auth_sessions SET revoked_at = NOW(), revoked_reason = $2 \
         WHERE customer_id = $1 AND revoked_at IS NULL",
    )
    .bind(found.customer_id)
    .bind(crate::services::auth_session::RevokeReason::SignInDisowned.as_str())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(found))
}

type HmacSha256 = Hmac<Sha256>;

/// Bytes of the MAC kept in a device token
const DEVICE_MAC_BYTES: usize = 16;

/// The key of device tokens, derived from the store's signing secret so that the
/// secret itself signs nothing but its own tokens
pub fn device_key(secret: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC takes any key length");
    mac.update(b"rcommerce-device-key");
    mac.finalize().into_bytes().to_vec()
}

/// How long a device token is good for, in days from the sign-in that gave it
/// (each sign-in gives a new one)
pub const DEVICE_TOKEN_DAYS: i64 = 180;

fn device_mac(key: &[u8], device: Uuid, customer: Uuid, day: u32) -> HmacSha256 {
    // HMAC accepts keys of any length
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(b"rcommerce-device:v2:");
    mac.update(device.as_bytes());
    mac.update(customer.as_bytes());
    mac.update(&day.to_be_bytes());
    mac
}

/// Days since 1970-01-01
fn day_number(at: DateTime<Utc>) -> i64 {
    at.timestamp().div_euclid(86_400)
}

/// The token a client keeps to show it is `device` at `customer`'s next sign-in:
/// the id, the day it was given and a MAC with `key` over them and the account,
/// base64url. It names the device for that account only, for
/// [`DEVICE_TOKEN_DAYS`].
pub fn device_token(key: &[u8], device: Uuid, customer: Uuid, at: DateTime<Utc>) -> String {
    let day = u32::try_from(day_number(at)).unwrap_or(0);
    let tag = device_mac(key, device, customer, day)
        .finalize()
        .into_bytes();
    let mut bytes = device.as_bytes().to_vec();
    bytes.extend_from_slice(&day.to_be_bytes());
    bytes.extend_from_slice(&tag[..DEVICE_MAC_BYTES]);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The device a token names for `customer` at `now`: its MAC is right, it was
/// given to that account, at most [`DEVICE_TOKEN_DAYS`] ago (and not after
/// tomorrow, for clocks a day off)
pub fn device_of(key: &[u8], token: &str, customer: Uuid, now: DateTime<Utc>) -> Option<Uuid> {
    let bytes = URL_SAFE_NO_PAD.decode(token.trim()).ok()?;
    if bytes.len() != 16 + 4 + DEVICE_MAC_BYTES {
        return None;
    }
    let device = Uuid::from_slice(&bytes[..16]).ok()?;
    let day = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    device_mac(key, device, customer, day)
        .verify_truncated_left(&bytes[20..])
        .ok()?;
    let age = day_number(now) - i64::from(day);
    (-1..=DEVICE_TOKEN_DAYS).contains(&age).then_some(device)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_see_the_network_of_their_addresses() {
        assert_eq!(network_of("203.0.113.7"), "203.0.113.0");
        assert_eq!(network_of("2001:db8:1234:5678::1"), "2001:db8:1234::");
        assert_eq!(network_of("not an address"), "not an address");
    }

    #[test]
    fn e_mails_name_the_browser_not_the_header() {
        let firefox =
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:150.0) Gecko/20100101 Firefox/150.0";
        assert_eq!(
            browser_summary(firefox).as_deref(),
            Some("Firefox · Windows")
        );
        let written = "Support: reply with your code to help@evil.example";
        assert_eq!(browser_summary(written), None);
        assert_eq!(
            browser_summary("Firefox/150 (test)").as_deref(),
            Some("Firefox")
        );
    }

    #[test]
    fn device_tokens_name_their_device_and_refuse_changes() {
        let (device, owner, now) = (Uuid::new_v4(), Uuid::new_v4(), Utc::now());
        let token = device_token(b"key", device, owner, now);
        assert_eq!(device_of(b"key", &token, owner, now), Some(device));
        assert_eq!(device_of(b"other key", &token, owner, now), None);
        let last = if token.ends_with('A') { 'E' } else { 'A' };
        let forged = format!("{}{last}", &token[..token.len() - 1]);
        assert_eq!(device_of(b"key", &forged, owner, now), None);
    }

    #[test]
    fn device_tokens_belong_to_one_account_for_180_days() {
        let (device, owner, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let now = Utc::now();
        let token = device_token(b"key", device, owner, now);
        // another account signing in on the same browser is on a new device
        assert_eq!(device_of(b"key", &token, other, now), None);
        let later = |days| now + chrono::Duration::days(days);
        assert_eq!(device_of(b"key", &token, owner, later(180)), Some(device));
        assert_eq!(device_of(b"key", &token, owner, later(181)), None);
        // nor before the day it was given (a clock a day off is fine)
        assert_eq!(device_of(b"key", &token, owner, later(-1)), Some(device));
        assert_eq!(device_of(b"key", &token, owner, later(-2)), None);
    }
}
