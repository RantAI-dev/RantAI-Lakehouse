//! Per-account login throttling (SEC-2, login-protection-and-session-cleanup
//! plan). A sign-in try counts against [`key_for_account`] of the account its
//! identifier resolved to, so every alias of one account — the username, the
//! email, either one in any letter case — shares ONE lock (`SEC-94`,
//! `QA LH-ADM-11-06`); an identifier that names no account counts against
//! [`key_for`] of the text that was typed. No identifier is ever stored: both
//! forms are SHA-256 hashes.
//!
//! # Non-enumeration
//!
//! Both key functions always produce a key, whether or not the account
//! exists, and the caller resolves the identifier once and uses that one
//! answer for the key and the password check, so neither the answers nor
//! their order differ between a known and an unknown identifier. A locked
//! key never reaches password verification, so the Argon2id cost is saved on
//! a locked attempt.

use sha2::Digest as _;
use time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{AuthError, PgPool};

/// The lockout defaults from the plan: 5 failures within 900 s lock the
/// key for 300 s. Each is an env setting; zero/negative/unparseable falls
/// back to the default (enforced by [`crate::Config`] — this struct is
/// constructed from already-validated values and carries no fallback
/// logic of its own).
/// How many failed attempts are tolerated within [`Self::window`] before
/// [`Self::lockout`] is applied to the key.
#[derive(Debug, Clone)]
pub struct ThrottlePolicy {
    /// Failed attempts tolerated within [`Self::window`] before the key
    /// locks.
    pub max_failures: u32,
    /// How long a failure counts toward [`Self::max_failures`]; failures
    /// older than this stop counting (the count restarts at 1 on the next
    /// failure).
    pub window: Duration,
    /// How long a key stays locked once [`Self::max_failures`] is
    /// reached.
    pub lockout: Duration,
}

/// SHA-256 hex of the trimmed, lower-cased text — the throttle key for an
/// identifier that resolves to NO account (see [`key_for_account`] for the
/// other case). Always produces a 64-character hex string whether or not an
/// account exists, so a locked key never reveals which branch the caller is
/// on.
///
/// Does not reuse `crate::token::hash_token` — `hash_token` takes
/// `&Secret` (a wrapper with `Debug`-redaction guarantees) and is designed
/// for opaque bearer tokens, not for one-shot hashing of a caller-provided
/// plaintext string.
#[must_use]
pub fn key_for(email: &str) -> String {
    let normalized = email.trim().to_lowercase();
    let digest = sha2::Sha256::digest(normalized.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{byte:02x}"));
    }
    out
}

/// The throttle key of the ACCOUNT an identifier resolved to (`SEC-94`,
/// `QA LH-ADM-11-06`): one lock for every alias of that account.
///
/// `QA LH-ADM-11-06` found that `SEC-2`'s lock counted per typed identifier.
/// Five wrong passwords spread over the username, the email and their
/// letter-case variants never reached the limit, and the correct password
/// then signed in. Keying by the account id is what makes those five
/// attempts one count, and it is why the sign-in route resolves the
/// identifier before it touches the throttle.
///
/// The result is disjoint from every [`key_for`] result by construction: the
/// `account:` prefix sits OUTSIDE the hash, and `key_for` returns exactly 64
/// hex characters, so a typed identifier can never produce a key that starts
/// with `account:`. `public_links::lock_key` uses the same shape for the
/// same reason.
///
/// A row an older release wrote under [`key_for`] for an identifier of an
/// account that exists is not consulted any more: the hashes hold no way
/// back to the account they belonged to, so the row lapses with the lockout
/// window and the cleanup sweep instead of being migrated. That is the only
/// lock this fix drops, and it lapses by itself.
#[must_use]
pub fn key_for_account(user_id: Uuid) -> String {
    format!("account:{}", key_for(&user_id.to_string()))
}

/// `Some(t)` while `locked_until > now()`, otherwise `None` — including
/// when the key has no row at all or the lock has passed.
///
/// # Errors
///
/// Returns [`AuthError::Database`] on a storage failure.
pub async fn locked_until(pool: &PgPool, key: &str) -> Result<Option<OffsetDateTime>, AuthError> {
    let row: Option<(Option<OffsetDateTime>,)> =
        sqlx::query_as("SELECT locked_until FROM login_throttle WHERE key_hash = $1")
            .bind(key)
            .fetch_optional(pool)
            .await?;
    let Some((Some(locked),)) = row else {
        return Ok(None);
    };
    let now = OffsetDateTime::now_utc();
    if locked <= now {
        return Ok(None);
    }
    Ok(Some(locked))
}

/// Record a failed login attempt for `key`. One atomic SQL statement:
/// `INSERT … ON CONFLICT (key_hash) DO UPDATE` — two concurrent failures
/// both increment the count.
///
/// The count restarts at 1 in two cases: the row's window has passed, or
/// the row was locked and that lock has expired (review SHOULD-FIX 1,
/// 2026-10-03 — without this, one typo after a lock expires immediately
/// re-locks the key for the full lockout again). `locked_until < now`
/// covers the expired lock; `NULL` (never locked) yields `NULL`, which a
/// `CASE WHEN` treats as false.
///
/// A reset must also CLEAR the stale lock time (`locked_until = NULL`,
/// review blocker 5, 2026-10-03): an expired `locked_until` left on the
/// row satisfies `locked_until < now` on every later failure, so the
/// count would reset to 1 forever and the key could never lock again —
/// one lockout, then unlimited guessing. With the clear, the expired-lock
/// clause fires exactly once, and the fresh window alone governs until it
/// lapses or the key reaches the limit again.
///
/// Returns `Some(locked_until)` if this call just set the lock,
/// `None` otherwise.
///
/// # Errors
///
/// Returns [`AuthError::Database`] on a storage failure.
pub async fn record_failure(
    pool: &PgPool,
    key: &str,
    policy: &ThrottlePolicy,
) -> Result<Option<OffsetDateTime>, AuthError> {
    let Some((failures, locked)) = bump(pool, key, policy).await? else {
        return Ok(None);
    };
    let max: i32 = i32::try_from(policy.max_failures).unwrap_or(i32::MAX);
    if failures >= max {
        Ok(locked)
    } else {
        Ok(None)
    }
}

/// The one UPSERT behind [`record_failure`] (SEC-49). Returns the row's
/// `(failures, locked_until)` after the write.
///
/// [`record_attempt`] does not share this statement, and the reason is the
/// lock: a failure is counted AFTER the password was checked, and every
/// failure past the limit pushes the lock's end further out. An attempt is
/// counted BEFORE the check, and a public link counts every guess, refused
/// or not (`BI-19` part A): there the lock a later attempt finds must be
/// kept as it is, or a visitor could hold a link locked for as long as they
/// keep guessing. The sign-in path never reaches that case — it refuses a
/// locked key before it counts — so the two statements differ only where
/// the public link can tell.
async fn bump(
    pool: &PgPool,
    key: &str,
    policy: &ThrottlePolicy,
) -> Result<Option<(i32, Option<OffsetDateTime>)>, AuthError> {
    let now = OffsetDateTime::now_utc();
    let window_interval = format!("{} seconds", policy.window.whole_seconds());
    let lockout_interval = format!("{} seconds", policy.lockout.whole_seconds());
    // One SQL statement: if the old window has passed OR the previous
    // lock has expired, start a new window at 1; otherwise increment.
    // When the resulting count >= max_failures, set locked_until =
    // now() + lockout. The reset predicate appears once per assignment
    // because ON CONFLICT DO UPDATE assignments only see the pre-update
    // row — they cannot reference each other.
    let row: Option<(i32, Option<OffsetDateTime>)> = sqlx::query_as(
        "INSERT INTO login_throttle (key_hash, failures, window_started_at, locked_until) \
         VALUES ($1, 1, $2, NULL) \
         ON CONFLICT (key_hash) DO UPDATE SET \
           failures = CASE \
             WHEN login_throttle.window_started_at < $2 - $3::interval \
               OR login_throttle.locked_until < $2 \
               THEN 1 \
             ELSE login_throttle.failures + 1 \
           END, \
           window_started_at = CASE \
             WHEN login_throttle.window_started_at < $2 - $3::interval \
               OR login_throttle.locked_until < $2 \
               THEN $2 \
             ELSE login_throttle.window_started_at \
           END, \
           locked_until = CASE \
             WHEN (CASE \
               WHEN login_throttle.window_started_at < $2 - $3::interval \
                 OR login_throttle.locked_until < $2 \
                 THEN 1 \
               ELSE login_throttle.failures + 1 \
             END) >= $4 \
               THEN $2 + $5::interval \
             WHEN login_throttle.window_started_at < $2 - $3::interval \
               OR login_throttle.locked_until < $2 \
               THEN NULL \
             ELSE login_throttle.locked_until \
           END \
         RETURNING login_throttle.failures, login_throttle.locked_until",
    )
    .bind(key)
    .bind(now)
    .bind(&window_interval)
    .bind(i32::try_from(policy.max_failures).unwrap_or(i32::MAX))
    .bind(&lockout_interval)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Give back one count taken by [`record_attempt`] when the try ended in a
/// storage error rather than a verdict on the password (SEC-49). Counting
/// before the check would otherwise let database hiccups walk a real user
/// toward a lockout (review blocker 1, 2026-10-03). A row left with no
/// count and no lock is deleted, so a storage failure leaves no row. One
/// statement; it never goes below zero.
///
/// The refund also undoes the LOCK the same try may have set (PR #236
/// review SHOULD-FIX 1): [`record_attempt`] locks the key as soon as the
/// count reaches [`ThrottlePolicy::max_failures`], so a storage error
/// after that point used to leave the row locked for the whole lockout
/// even though only `max_failures - 1` wrong passwords were ever checked
/// — before SEC-49 a storage error never locked. The lock is cleared in
/// the same statement whenever the decremented count falls below
/// `max_failures`; a count still at the limit keeps its lock.
///
/// # Errors
///
/// Returns [`AuthError::Database`] on a storage failure.
pub async fn refund_attempt(
    pool: &PgPool,
    key: &str,
    policy: &ThrottlePolicy,
) -> Result<(), AuthError> {
    let max: i32 = i32::try_from(policy.max_failures).unwrap_or(i32::MAX);
    // One statement. Both branches read the pre-update row, so the
    // "decremented count" is the same value in each: the DELETE branch
    // refunds the last count (a row left with no count and no lock is
    // removed), the UPDATE branch refunds a count above one. A lock is
    // cleared whenever that decremented count falls below `max_failures`
    // (PR #236 review SHOULD-FIX 1) — `GREATEST(.., 0)` states the
    // "never below zero" rule in the statement itself.
    sqlx::query(
        "WITH gone AS ( \
           DELETE FROM login_throttle \
           WHERE key_hash = $1 AND failures <= 1 \
             AND (locked_until IS NULL OR GREATEST(failures - 1, 0) < $2) \
           RETURNING 1 \
         ) \
         UPDATE login_throttle SET \
           failures = GREATEST(failures - 1, 0), \
           locked_until = CASE \
             WHEN GREATEST(failures - 1, 0) < $2 THEN NULL \
             ELSE locked_until \
           END \
         WHERE key_hash = $1 AND failures > 1 \
           AND NOT EXISTS (SELECT 1 FROM gone)",
    )
    .bind(key)
    .bind(max)
    .execute(pool)
    .await?;
    Ok(())
}

/// Count an attempt BEFORE it is checked, and say which attempt it is and until
/// when the key is locked, if it is (one atomic UPSERT ... RETURNING)
/// (`BI-19` part A review fix (BLOCKER) R1).
///
/// [`locked_until`] then [`record_failure`] counts only after the (slow)
/// verification, so any number of simultaneous guesses all pass the lock check
/// before the first failure is written, and each runs a full hash. This is the
/// other order: one atomic statement adds the attempt and returns the count, and
/// the caller verifies only while the count is at most
/// [`ThrottlePolicy::max_failures`]. Whatever number of requests arrive at once,
/// at most `max_failures` of them reach the verifier within a window. The same
/// statement counts the sign-in attempt (`SEC-49`), so concurrent sign-ins
/// cannot exceed the lock either: the UPSERT serialises in Postgres and each
/// call gets its own count, 20 simultaneous calls seeing 1 to 20.
///
/// The count restarts at 1 when the window has passed with no lock, or when a
/// lock has expired. The attempt that reaches `max_failures` sets the lock for
/// [`ThrottlePolicy::lockout`]; every later attempt, refused or not, keeps it
/// and is counted. The caller calls [`clear`] on success, so a person who types
/// the right password never counts toward a lock, and a storage error in the
/// check calls [`refund_attempt`] to give the count back (`SEC-49`).
///
/// Returns `(count, locked_until)`: the count after this call, and
/// `Some(locked_until)` once the count has reached [`ThrottlePolicy::max_failures`]
/// (the call that reaches the limit sets the lock), otherwise `None`.
///
/// # Errors
///
/// Returns [`AuthError::Database`] on a storage failure.
///
/// Merge of `origin/main` (PR #235: `BI-19` part A and `BI-26`) into
/// `feat/bi-phase-5` (PR #245): both sides carry a `record_attempt` — `SEC-49`
/// (PR #236) on this branch, `BI-19` part A review fix (BLOCKER) R1 on `main` —
/// and the merge kept two definitions of the same name, which do not compile.
/// This copy is the one kept: the one on `origin/main` (PR #235), which the
/// planner re-reviewed and merged. It keeps the `BI-19` decision that a
/// public link's lock is not pushed further out by a continuing guess (see
/// [`bump`]), and the sign-in path (`SEC-49`) is not affected by that
/// difference, because it refuses a locked key before it counts.
pub async fn record_attempt(
    pool: &PgPool,
    key: &str,
    policy: &ThrottlePolicy,
) -> Result<(u32, Option<OffsetDateTime>), AuthError> {
    let now = OffsetDateTime::now_utc();
    let window_interval = format!("{} seconds", policy.window.whole_seconds());
    let lockout_interval = format!("{} seconds", policy.lockout.whole_seconds());
    let max = i32::try_from(policy.max_failures).unwrap_or(i32::MAX);
    // `reset`: the window passed with no lock, or the lock has expired. It is
    // written out in each assignment because ON CONFLICT DO UPDATE assignments
    // only see the pre-update row.
    let (count, locked): (i32, Option<OffsetDateTime>) = sqlx::query_as(
        "INSERT INTO login_throttle (key_hash, failures, window_started_at, locked_until) \
         VALUES ($1, 1, $2, CASE WHEN 1 >= $4 THEN $2 + $5::interval END) \
         ON CONFLICT (key_hash) DO UPDATE SET \
           failures = CASE \
             WHEN COALESCE(login_throttle.locked_until < $2, \
                           login_throttle.window_started_at < $2 - $3::interval) \
               THEN 1 ELSE login_throttle.failures + 1 END, \
           window_started_at = CASE \
             WHEN COALESCE(login_throttle.locked_until < $2, \
                           login_throttle.window_started_at < $2 - $3::interval) \
               THEN $2 ELSE login_throttle.window_started_at END, \
           locked_until = CASE \
             WHEN COALESCE(login_throttle.locked_until < $2, \
                           login_throttle.window_started_at < $2 - $3::interval) \
               THEN CASE WHEN 1 >= $4 THEN $2 + $5::interval END \
             WHEN login_throttle.failures + 1 >= $4 \
               THEN COALESCE(login_throttle.locked_until, $2 + $5::interval) \
             ELSE login_throttle.locked_until END \
         RETURNING login_throttle.failures, login_throttle.locked_until",
    )
    .bind(key)
    .bind(now)
    .bind(&window_interval)
    .bind(max)
    .bind(&lockout_interval)
    .fetch_one(pool)
    .await?;
    Ok((u32::try_from(count).unwrap_or(u32::MAX), locked))
}

/// Clear the throttle row for `key` — called on a successful login so the
/// count resets.
///
/// # Errors
///
/// Returns [`AuthError::Database`] on a storage failure.
pub async fn clear(pool: &PgPool, key: &str) -> Result<(), AuthError> {
    sqlx::query("DELETE FROM login_throttle WHERE key_hash = $1")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn key_for_is_deterministic() {
        assert_eq!(key_for("User@Example.Com"), key_for("  user@example.com  "));
    }

    #[test]
    fn key_for_is_64_hex_characters() {
        let key = key_for("test@example.com");
        assert_eq!(key.len(), 64);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// `SEC-94` (`QA LH-ADM-11-06`): the account key is not the key of any
    /// typed identifier, so no alias and no attacker-chosen text can be
    /// counted into — or read out of — an account's lock.
    #[test]
    fn an_account_key_is_never_the_key_of_a_typed_identifier() {
        let account = Uuid::parse_str("33333333-3333-4333-8333-000000000006").unwrap();
        assert_eq!(key_for_account(account), key_for_account(account));
        // The `account:` prefix sits outside the hash, so the identifier
        // forms an attacker controls — the plain uuid, its upper case, and
        // the prefixed text itself — all hash to a different key than the
        // account's.
        let upper = "33333333-3333-4333-8333-000000000006".to_uppercase();
        for typed in [
            "33333333-3333-4333-8333-000000000006",
            upper.as_str(),
            "account:33333333-3333-4333-8333-000000000006",
        ] {
            assert_ne!(key_for(typed), key_for_account(account), "{typed}");
        }
    }

    #[test]
    fn two_accounts_have_two_keys() {
        let first = Uuid::parse_str("33333333-3333-4333-8333-000000000006").unwrap();
        let second = Uuid::parse_str("33333333-3333-4333-8333-000000000007").unwrap();
        assert_ne!(key_for_account(first), key_for_account(second));
    }

    #[test]
    fn key_for_different_emails_produce_different_keys() {
        assert_ne!(key_for("a@b.com"), key_for("c@d.com"));
    }
}
