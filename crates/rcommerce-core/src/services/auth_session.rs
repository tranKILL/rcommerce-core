// Copyright (C) 2026 PDG Global Limited (Hong Kong)
// SPDX-License-Identifier: AGPL-3.0-or-later
//
// This file is part of rCommerce.
//
// rCommerce is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published
// by the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// rCommerce is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with rCommerce.  If not, see <https://www.gnu.org/licenses/>.

//! Refresh-token sessions.
//!
//! Every login opens a session row. A refresh token names its session (`sid`) and the
//! id of the one token the session currently accepts (`jti`). Each refresh swaps that
//! id for a new one, so a refresh token works once. Presenting an older token of a live
//! session means a token was copied: the session is revoked, which also ends the
//! copy's access to it.
//!
//! Access tokens name their session too (`sid`): a request with one is refused once
//! the session has ended (sign-out, password change, reset, refresh reuse). Whether a
//! session is live is cached for 30 seconds per process, and ending a session here
//! clears its entry at once.
//!
//! Ended and expired rows are deleted at the customer's next sign-in, with a bounded
//! sweep of other customers' rows; refresh tokens issued before sessions existed are
//! exchanged exactly once (`legacy_refresh_used`).

use chrono::{DateTime, Duration, Utc};
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use uuid::Uuid;

use crate::Result;

/// How long a liveness answer is trusted without asking the database again
const LIVE_FOR: std::time::Duration = std::time::Duration::from_secs(30);
/// Entries kept at most (the cache is emptied beyond)
const LIVE_MAX: usize = 100_000;

/// Cached liveness answers, and a counter every revocation bumps: an answer read
/// from the database before a revocation is not cached after it
#[derive(Default)]
struct LiveCache {
    /// session id -> (live, owner, checked at)
    answers: HashMap<Uuid, (bool, Uuid, Instant)>,
    generation: u64,
}

static LIVE: OnceLock<Mutex<LiveCache>> = OnceLock::new();

fn live_cache() -> &'static Mutex<LiveCache> {
    LIVE.get_or_init(Mutex::default)
}

/// Forget cached answers for one session, or for every session of an account
fn forget(session_id: Option<Uuid>, customer_id: Uuid) {
    if let Ok(mut cache) = live_cache().lock() {
        cache.generation += 1;
        match session_id {
            Some(id) => {
                cache.answers.remove(&id);
            }
            None => cache
                .answers
                .retain(|_, (_, owner, _)| *owner != customer_id),
        }
    }
}

/// Whether session `session_id` of `customer_id` is live: not ended, not expired
pub async fn is_live(pool: &PgPool, customer_id: Uuid, session_id: Uuid) -> Result<bool> {
    let mut generation = None;
    if let Ok(cache) = live_cache().lock() {
        if let Some((answer, owner, at)) = cache.answers.get(&session_id) {
            if *owner == customer_id && at.elapsed() < LIVE_FOR {
                return Ok(*answer);
            }
        }
        generation = Some(cache.generation);
    }
    let answer: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM auth_sessions WHERE id = $1 AND customer_id = $2 \
           AND revoked_at IS NULL AND expires_at > NOW())",
    )
    .bind(session_id)
    .bind(customer_id)
    .fetch_one(pool)
    .await?;
    if let Ok(mut cache) = live_cache().lock() {
        if Some(cache.generation) == generation {
            if cache.answers.len() >= LIVE_MAX {
                cache.answers.clear();
            }
            let entry = (answer, customer_id, Instant::now());
            cache.answers.insert(session_id, entry);
        }
    }
    Ok(answer)
}

/// The token a session currently accepts, and when the session ends
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionToken {
    /// Session id (`sid` claim)
    pub session_id: Uuid,
    /// Id of the refresh token the session accepts next (`jti` claim)
    pub token_id: Uuid,
    /// Absolute end of the session; rotation does not extend it
    pub expires_at: DateTime<Utc>,
    /// The sign-in used a second factor (or a passkey): refreshed tokens keep it
    pub mfa: bool,
}

/// Why a session was ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeReason {
    /// The customer signed out
    Logout,
    /// An already-used refresh token was presented again
    Reuse,
    /// The password was changed or reset
    PasswordChange,
    /// An admin removed the account's second factors
    FactorsReset,
    /// Staff must sign in with a second factor; this session had none
    SecondFactorRequired,
    /// The account added a second factor: sessions opened without one end
    SecondFactorAdded,
    /// The owner said a sign-in was not theirs ("This wasn't me")
    SignInDisowned,
    /// The owner signed out everywhere else, from another session
    SignedOutElsewhere,
    /// A refresh looked too risky (a stolen refresh token used from far away)
    RiskyRefresh,
}

impl RevokeReason {
    /// Value stored in `auth_sessions.revoked_reason`
    pub fn as_str(self) -> &'static str {
        match self {
            RevokeReason::Logout => "logout",
            RevokeReason::Reuse => "reuse",
            RevokeReason::PasswordChange => "password_change",
            RevokeReason::FactorsReset => "factors_reset",
            RevokeReason::SecondFactorRequired => "second_factor_required",
            RevokeReason::SecondFactorAdded => "second_factor_added",
            RevokeReason::SignInDisowned => "sign_in_disowned",
            RevokeReason::SignedOutElsewhere => "signed_out_elsewhere",
            RevokeReason::RiskyRefresh => "risky_refresh",
        }
    }
}

/// Result of presenting a refresh token
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    /// The token was the current one; here is its successor
    Rotated(SessionToken),
    /// The token was used before: the session is now revoked
    Reused,
    /// The session is unknown, expired or already revoked
    Ended,
}

/// Open a session for `customer_id` that lasts `lifetime`; `mfa`: the sign-in used a
/// second factor
pub async fn start(
    pool: &PgPool,
    customer_id: Uuid,
    lifetime: Duration,
    mfa: bool,
) -> Result<SessionToken> {
    // Housekeeping: the customer's expired and ended rows go, so sessions do not
    // accumulate. A deleted row can no longer be rotated or checked live, the same
    // refusal as an ended session.
    sqlx::query(
        "DELETE FROM auth_sessions \
         WHERE customer_id = $1 AND (expires_at < NOW() OR revoked_at IS NOT NULL)",
    )
    .bind(customer_id)
    .execute(pool)
    .await?;
    let mut conn = pool.acquire().await?;
    insert_session(&mut conn, customer_id, lifetime, mfa).await
}

/// Insert a new session row and return its first token
async fn insert_session(
    conn: &mut PgConnection,
    customer_id: Uuid,
    lifetime: Duration,
    mfa: bool,
) -> Result<SessionToken> {
    let token = SessionToken {
        session_id: Uuid::new_v4(),
        token_id: Uuid::new_v4(),
        expires_at: Utc::now() + lifetime,
        mfa,
    };
    sqlx::query(
        "INSERT INTO auth_sessions (id, customer_id, current_token_id, expires_at, mfa) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(token.session_id)
    .bind(customer_id)
    .bind(token.token_id)
    .bind(token.expires_at)
    .bind(token.mfa)
    .execute(conn)
    .await?;
    Ok(token)
}

/// Result of exchanging a pre-upgrade (no-session) refresh token
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyExchange {
    /// First use: here is the session it opened
    Exchanged(SessionToken),
    /// This token was exchanged before; it is refused
    AlreadyUsed,
}

/// Exchange a pre-upgrade refresh token exactly once, for a session lasting what
/// remains of the token's own lifetime (without a second factor).
///
/// The token's hash is recorded in `legacy_refresh_used` in the SAME transaction
/// as the session it opens. A conflict means the token was already exchanged:
/// nothing of this attempt commits, and the session the first exchange opened is
/// left alone, so that device keeps working. Two concurrent exchanges of one token
/// therefore have exactly one winner.
pub async fn exchange_legacy(
    pool: &PgPool,
    customer_id: Uuid,
    lifetime: Duration,
    token_hash: &str,
) -> Result<LegacyExchange> {
    let mut tx = pool.begin().await?;
    let claimed = sqlx::query(
        "INSERT INTO legacy_refresh_used (token_hash, customer_id, used_at) \
         VALUES ($1, $2, $3) ON CONFLICT (token_hash) DO NOTHING",
    )
    .bind(token_hash)
    .bind(customer_id)
    .bind(Utc::now())
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        tx.rollback().await?;
        return Ok(LegacyExchange::AlreadyUsed);
    }
    let token = insert_session(&mut tx, customer_id, lifetime, false).await?;
    tx.commit().await?;
    Ok(LegacyExchange::Exchanged(token))
}

/// Delete used-token records older than the longest refresh lifetime: after that
/// no token they could refuse is still valid. Called at sign-in, next to the
/// session cleanup in `start`.
pub async fn cleanup_legacy_used(pool: &PgPool, max_refresh_lifetime: Duration) -> Result<u64> {
    let cutoff = Utc::now() - max_refresh_lifetime;
    let removed = sqlx::query("DELETE FROM legacy_refresh_used WHERE used_at < $1")
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(removed.rows_affected())
}

/// Accept refresh token `token_id` of session `session_id` once and name its successor.
///
/// The swap is a single conditional update, so two concurrent refreshes with the same
/// token cannot both succeed: the second one counts as reuse.
pub async fn rotate(
    pool: &PgPool,
    customer_id: Uuid,
    session_id: Uuid,
    token_id: Uuid,
) -> Result<Rotation> {
    let next = Uuid::new_v4();
    let rotated: Option<(DateTime<Utc>, bool)> = sqlx::query_as(
        "UPDATE auth_sessions SET current_token_id = $4, last_used_at = NOW() \
         WHERE id = $1 AND customer_id = $2 AND current_token_id = $3 \
           AND revoked_at IS NULL AND expires_at > NOW() \
         RETURNING expires_at, mfa",
    )
    .bind(session_id)
    .bind(customer_id)
    .bind(token_id)
    .bind(next)
    .fetch_optional(pool)
    .await?;
    if let Some((expires_at, mfa)) = rotated {
        return Ok(Rotation::Rotated(SessionToken {
            session_id,
            token_id: next,
            expires_at,
            mfa,
        }));
    }
    let revoked = sqlx::query(
        "UPDATE auth_sessions SET revoked_at = NOW(), revoked_reason = $3 \
         WHERE id = $1 AND customer_id = $2 AND revoked_at IS NULL AND expires_at > NOW()",
    )
    .bind(session_id)
    .bind(customer_id)
    .bind(RevokeReason::Reuse.as_str())
    .execute(pool)
    .await?;
    forget(Some(session_id), customer_id);
    Ok(if revoked.rows_affected() > 0 {
        Rotation::Reused
    } else {
        Rotation::Ended
    })
}

/// End one session of `customer_id`. Ending an unknown or ended session is a no-op.
pub async fn revoke(
    pool: &PgPool,
    customer_id: Uuid,
    session_id: Uuid,
    reason: RevokeReason,
) -> Result<()> {
    // Before too: a check that reads the session meanwhile does not cache it as live
    forget(Some(session_id), customer_id);
    sqlx::query(
        "UPDATE auth_sessions SET revoked_at = NOW(), revoked_reason = $3 \
         WHERE id = $1 AND customer_id = $2 AND revoked_at IS NULL",
    )
    .bind(session_id)
    .bind(customer_id)
    .bind(reason.as_str())
    .execute(pool)
    .await?;
    forget(Some(session_id), customer_id);
    Ok(())
}

/// End the live sessions of `customer_id` opened without a second factor (a
/// password possibly known to someone else); returns how many were ended
pub async fn revoke_without_mfa(
    pool: &PgPool,
    customer_id: Uuid,
    reason: RevokeReason,
) -> Result<u64> {
    forget(None, customer_id);
    let done = sqlx::query(
        "UPDATE auth_sessions SET revoked_at = NOW(), revoked_reason = $2 \
         WHERE customer_id = $1 AND NOT mfa AND revoked_at IS NULL AND expires_at > NOW()",
    )
    .bind(customer_id)
    .bind(reason.as_str())
    .execute(pool)
    .await?;
    end_setups(pool, customer_id).await?;
    forget(None, customer_id);
    Ok(done.rows_affected())
}

/// End every live session of `customer_id` but `keep`, and its setup tokens; returns
/// how many sessions were ended
pub async fn revoke_others(
    pool: &PgPool,
    customer_id: Uuid,
    keep: Uuid,
    reason: RevokeReason,
) -> Result<u64> {
    forget(None, customer_id);
    let done = sqlx::query(
        "UPDATE auth_sessions SET revoked_at = NOW(), revoked_reason = $3 \
         WHERE customer_id = $1 AND id <> $2 AND revoked_at IS NULL AND expires_at > NOW()",
    )
    .bind(customer_id)
    .bind(keep)
    .bind(reason.as_str())
    .execute(pool)
    .await?;
    end_setups(pool, customer_id).await?;
    forget(None, customer_id);
    Ok(done.rows_affected())
}

/// End every live session of `customer_id`, and its setup tokens; returns how many
/// sessions were ended
pub async fn revoke_all(pool: &PgPool, customer_id: Uuid, reason: RevokeReason) -> Result<u64> {
    let mut conn = pool.acquire().await?;
    let ended = revoke_all_on(&mut conn, customer_id, reason).await?;
    forget(None, customer_id);
    Ok(ended)
}

/// Transactional form: commits with the password hash and its stamp, so a failure
/// cannot leave a changed password with live old sessions. Call
/// [`forget_customer`] once the transaction has committed.
pub async fn revoke_all_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    customer_id: Uuid,
    reason: RevokeReason,
) -> Result<u64> {
    revoke_all_on(tx, customer_id, reason).await
}

/// Forget the cached liveness answers of every session of `customer_id` (after a
/// revocation committed in a transaction)
pub fn forget_customer(customer_id: Uuid) {
    forget(None, customer_id);
}

async fn revoke_all_on(
    conn: &mut PgConnection,
    customer_id: Uuid,
    reason: RevokeReason,
) -> Result<u64> {
    forget(None, customer_id);
    let done = sqlx::query(
        "UPDATE auth_sessions SET revoked_at = NOW(), revoked_reason = $2 \
         WHERE customer_id = $1 AND revoked_at IS NULL AND expires_at > NOW()",
    )
    .bind(customer_id)
    .bind(reason.as_str())
    .execute(&mut *conn)
    .await?;
    end_setups(&mut *conn, customer_id).await?;
    // A lost or stolen phone stops getting the account's notifications too; the
    // apps register again after signing in
    if !matches!(
        reason,
        RevokeReason::SecondFactorRequired | RevokeReason::SecondFactorAdded
    ) {
        sqlx::query("DELETE FROM push_devices WHERE customer_id = $1")
            .bind(customer_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(done.rows_affected())
}

/// Delete the setup tokens of `customer_id` (staff adding a first factor): a
/// password change or reset, an admin's reset or a first factor ends them
async fn end_setups<'e, E>(executor: E, customer_id: Uuid) -> Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    use crate::services::two_factor::challenge::ChallengeKind;
    sqlx::query("DELETE FROM auth_challenges WHERE customer_id = $1 AND kind = $2")
        .bind(customer_id)
        .bind(ChallengeKind::Setup.as_str())
        .execute(executor)
        .await?;
    Ok(())
}

/// Rows deleted per sweep call. Public so the sign-in path and the test pin the
/// same number instead of drifting apart.
pub const SWEEP_LIMIT: i64 = 500;

/// Sweep up to `limit` expired or ended rows of ANY customer, so the table cannot
/// grow for ever through customers who never sign in again. Bounded per call (one
/// sign-in); the per-customer cleanup in `start` handles the rest.
pub async fn sweep_expired(pool: &PgPool, limit: i64) -> Result<u64> {
    let done = sqlx::query(
        "DELETE FROM auth_sessions WHERE id IN \
         (SELECT id FROM auth_sessions \
          WHERE expires_at < NOW() OR revoked_at IS NOT NULL LIMIT $1)",
    )
    .bind(limit)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoke_reasons_fit_their_column() {
        for reason in [
            RevokeReason::Logout,
            RevokeReason::Reuse,
            RevokeReason::PasswordChange,
            RevokeReason::FactorsReset,
            RevokeReason::SecondFactorRequired,
            RevokeReason::SecondFactorAdded,
            RevokeReason::SignInDisowned,
            RevokeReason::SignedOutElsewhere,
            RevokeReason::RiskyRefresh,
        ] {
            assert!(reason.as_str().len() <= 32);
        }
    }
}
