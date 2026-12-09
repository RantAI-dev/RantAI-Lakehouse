//! Shared queries used by every authenticator: loading the normalized
//! [`Principal`] for an already-identified user.
//!
//! # Why this lives in `lakehouse-auth`, not `lakehouse-store`
//!
//! `lakehouse_store::identity` is a generic CRUD read model for the
//! console's Identity screens (list/create/delete users, roles, tenants) —
//! its `StoreError` mapping and access patterns exist to serve that screen,
//! not to enforce authentication-specific security policy. This crate's
//! repository functions have a different job and a different set of
//! invariants to hold: they must never let a lookup failure distinguish
//! "no such identity" from "wrong credential" (see
//! [`crate::error::AuthError`]'s doc comment), and every secret they touch
//! (a password, a session/service token, a stored hash) must stay wrapped
//! in [`crate::secret::Secret`] end to end. Bolting that policy onto
//! `lakehouse-store::identity` — a module serving four other domains with
//! no such requirement — would either weaken it there or force every
//! caller of that module to reason about auth-specific rules that don't
//! apply to it. Keeping it here colocates the policy with the types
//! ([`Principal`], [`crate::credential::Credential`],
//! [`crate::error::AuthError`]) it exists to serve.
//!
//! This module does reuse [`lakehouse_store::PgPool`] (a bare type alias
//! for `sqlx::PgPool`) rather than defining a second pool wrapper type, so
//! `AppState` (Task 3.2) can hand this crate the exact same pool
//! `lakehouse-store` uses without a wrapping/unwrapping dance.

use uuid::Uuid;

use crate::error::AuthError;
use crate::permissions::PermissionSet;
use crate::principal::{Principal, PrincipalId};
use sqlx::{Postgres, Transaction};

pub use lakehouse_store::PgPool;

/// Load the normalized [`Principal`] for `user_id`, tagging it with
/// `provider` (the authenticator that identified this user — `"local"`,
/// `"session"`, or a future `"oidc:*"`) and `must_change_password`.
///
/// `must_change_password` is taken as a parameter rather than queried
/// here: the caller (a `local` password verification, a session lookup,
/// an OIDC resolution) either already has this value from a query it ran
/// anyway (a `local` `auth_identity` row it just joined against), or
/// knows by construction that it must be `false` (a non-`local` login has
/// no `auth_identity.must_change_password` to be flagged on). Querying it
/// again in here would add a database round trip to the hottest path in
/// this crate — session validation, run on every authenticated request —
/// for a value the caller can supply for free.
///
/// Merges `role.permissions` across every role the user holds (see
/// [`crate::permissions`] for the parsing/merge semantics), folds in every
/// still-active `access_grant` (WS7 item E4 — see this function's own
/// "Access grants" section below), and collects every tenant the user
/// belongs to.
///
/// # An inactive account has no access, on every path (ADM-4 D4)
///
/// `app_user.status` is `'active'` or `'inactive'`, and an inactive
/// account is refused HERE — the one place every human principal is
/// built. A local password sign-in, a browser session, and an OIDC
/// sign-in all end in this function, so refusing here refuses all three
/// at once, and no later path can forget to check.
///
/// The refusal is [`AuthError::NotFound`], the same answer an account
/// that does not exist gets: "this account cannot act" and "there is no
/// such account" must not be distinguishable, or the status column
/// becomes an enumeration oracle (see [`crate::error`]'s non-enumeration
/// rule).
///
/// The question "does this ACCOUNT hold the unrestricted grant?" is a
/// different one — it is asked about accounts that may not act at all,
/// and it is answered by [`user_holds_unrestricted`], which has no status
/// check.
///
/// # Access grants (WS7 item E4) widen `permissions`, never `role_names`
///
/// An approved [`lakehouse_store::agents::AccessGrant`] (WS7 item E3) adds
/// ONE permission token to this call's returned [`Principal::permissions`]
/// — through the exact same [`PermissionSet::merge`] the role permissions
/// already go through, so a granted permission is indistinguishable from a
/// role-held one at every `principal.has(...)` check site. This is
/// deliberately the ONLY thing an access grant widens: [`Principal::role_names`]
/// stays exactly the user's real role memberships — an access grant never
/// fabricates a role the user was not actually assigned, matching
/// [`Principal::role_names`]'s own doc comment (WS7 item A1). Only a grant
/// with `revoked_at IS NULL AND expires_at > now()` is folded in — an
/// EXPIRED-but-not-yet-swept grant already stops applying here immediately
/// (the periodic revocation sweep, WS7 item E3 Step 4, is cleanup, not the
/// enforcement point), and a REVOKED grant never applies again.
///
/// This is one extra query on the hottest auth path (session validation,
/// run on every authenticated request) — justified the same way
/// `tenant_ids`'s own extra query already is: this file's existing pattern
/// of "one query per real-time-varying fact", rather than folding grants
/// into the role-permissions query and losing the ability to reason about
/// each source independently.
///
/// # Last activity (ADM-23, QA `LH-EXTRA-04`)
///
/// A principal that loads successfully is a principal that just proved who
/// it is: this is the one point every sign-in path (password, OIDC) and
/// every session request passes through, so it is also where
/// `app_user.last_activity_at` is moved. See [`record_last_activity`] for
/// why that write is throttled and why a failure is swallowed.
///
/// # Errors
///
/// Returns [`AuthError::NotFound`] if `user_id` does not name an
/// `app_user` row, or [`AuthError::Database`] on any other failure.
pub async fn load_principal_for_user(
    pool: &PgPool,
    user_id: Uuid,
    provider: String,
    must_change_password: bool,
) -> Result<Principal, AuthError> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT name, status FROM app_user WHERE id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    let Some((display_name, status)) = row else {
        return Err(AuthError::NotFound);
    };

    // ADM-4 D4: an inactive account has NO access, on EVERY path. This
    // is the one place every authenticated principal is built — a local
    // password login, a browser session, an OIDC sign-in — so refusing
    // here refuses all of them at once, and no later path can forget to
    // check.
    //
    // The refusal is `NotFound`, the same answer an account that does not
    // exist gets: "this account cannot act" and "there is no such
    // account" must not be distinguishable, or the status column becomes
    // an enumeration oracle (see [`crate::error`]'s non-enumeration
    // rule).
    if status != "active" {
        return Err(AuthError::NotFound);
    }

    let (permissions, role_names) = load_user_permissions(pool, user_id).await?;

    // The lowest `tenant_id` first, whatever order the memberships were
    // written in: a principal's FIRST tenant is who acts when a request
    // carries no `X-Tenant` header — the chat, the saved-query tools and the
    // catalog sample and profile fall back to it (SEC-20) — and an unordered
    // read lets that choice follow the heap instead, so the same user could
    // act as two different tenants on two requests.
    let tenant_ids: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT tenant_id FROM app_user_tenant WHERE user_id = $1 ORDER BY tenant_id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    // ADM-23 / QA LH-EXTRA-04: an account that may act is an account that
    // is active now — locally from a sign-in, remotely from a request that
    // carries its session. Both go through here, so both record it, and
    // only a principal that actually built records anything.
    record_last_activity(pool, user_id).await;

    Ok(Principal {
        id: PrincipalId::User(user_id),
        tenant_ids: tenant_ids.into_iter().map(|(id,)| id).collect(),
        display_name,
        permissions,
        provider,
        must_change_password,
        role_names,
    })
}

/// How stale `app_user.last_activity_at` must be before a request moves it.
///
/// ADM-23 / QA `LH-EXTRA-04`: this function is called on the hottest auth
/// path — every authenticated request, not only a sign-in — so the column
/// must not cost a row update per request. One update per user per window
/// still tells the Users list "this person was here a moment ago", which is
/// all a relative "Last activity" label needs.
const LAST_ACTIVITY_WRITE_INTERVAL: &str = "5 minutes";

/// Move `app_user.last_activity_at` to now, at most once per
/// [`LAST_ACTIVITY_WRITE_INTERVAL`] per user (ADM-23, QA `LH-EXTRA-04`).
///
/// The throttle is in the `WHERE`, not in this process's memory: the
/// statement is atomic and identical on every API instance, so two
/// instances cannot both move the column inside one window (an in-memory
/// clock would let each instance write once, which is the same "a write
/// per request" the throttle exists to avoid), and it needs no state
/// table or background sweep. When the predicate is false the row is not
/// touched, so nothing is written and no WAL record is produced.
///
/// A failure is logged and swallowed: the caller has already proved who it
/// is and must not be refused because a timestamp could not be written.
/// The honest consequence is that the column stays stale until the next
/// successful write — never that it claims a time nobody wrote.
async fn record_last_activity(pool: &PgPool, user_id: Uuid) {
    let result = sqlx::query(
        "UPDATE app_user SET last_activity_at = now() \
         WHERE id = $1 \
           AND (last_activity_at IS NULL \
                OR last_activity_at < now() - $2::text::interval)",
    )
    .bind(user_id)
    .bind(LAST_ACTIVITY_WRITE_INTERVAL)
    .execute(pool)
    .await;
    if let Err(err) = result {
        tracing::warn!(%err, "failed to record the user's last activity");
    }
}

/// The effective permissions of `user_id` — every role it holds, merged
/// with every live access grant — together with the NAMES of the roles it
/// holds.
///
/// This is the one place that reads a user's grants, and it is shared by
/// [`load_principal_for_user`] (which turns the permissions into a
/// [`Principal`]) and [`user_holds_unrestricted`] (which asks the same
/// question of an account that may not act at all). Two readers of the same
/// table would be free to disagree about what a user holds — and a
/// disagreement there is a privilege-escalation hole, not a cosmetic
/// difference.
///
/// The role names are returned separately from the permissions because
/// they answer a different question: `permissions` is what the user MAY do,
/// `role_names` is what the user IS (see [`crate::Principal::role_names`]).
///
/// # Errors
///
/// Returns [`AuthError::Database`] on any storage failure.
async fn load_user_permissions(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<(PermissionSet, Vec<String>), AuthError> {
    let role_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT r.name, r.permissions FROM app_user_role ur \
         JOIN role r ON r.id = ur.role_id WHERE ur.user_id = $1",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let role_names: Vec<String> = role_rows.iter().map(|(name, _)| name.clone()).collect();

    // WS7 item E4: every still-active access_grant permission, each
    // treated as its own single-token PermissionSet (mirroring how a
    // role's own free-text `permissions` column parses into one) so it
    // merges through the SAME PermissionSet::merge call every role's
    // permissions already go through — never a second, parallel grant
    // mechanism (see this function's own doc comment).
    let grant_rows: Vec<(String,)> = sqlx::query_as(
        "SELECT permission FROM access_grant \
         WHERE user_id = $1 AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    let permissions = PermissionSet::merge(
        role_rows
            .iter()
            .map(|(_, raw)| PermissionSet::parse(raw))
            .chain(grant_rows.iter().map(|(perm,)| PermissionSet::parse(perm))),
    );
    Ok((permissions, role_names))
}

/// Whether `user_id` holds the unrestricted `"*:*"` grant — the same
/// computation [`load_principal_for_user`] performs on a principal's
/// merged permissions, but WITHOUT asking whether the account may act at
/// all.
///
/// ADM-4 D5 needs to ask "does this ACCOUNT hold the unrestricted grant?"
/// about accounts that are not allowed to act: a deactivated one, for
/// instance. Whether an account holds a grant is a fact about the
/// account; whether it may sign in right now is a different question, and
/// conflating the two would let a caller demote an account it is not
/// allowed to demote.
///
/// # SSO-mapped grants (`SEC-93`, QA `LH-ADM-12-01`)
///
/// An OIDC login maps the provider's groups onto local role NAMES and
/// merges those roles' permissions into the principal at runtime
/// (`session::validate_session` re-resolves them on every request, and
/// [`crate::oidc::OidcAuthenticator`] merges them at sign-in). Nothing is
/// written to `app_user_role`, so a read of the local roles alone misses
/// an administrator who holds `*:*` only through SSO — and that is
/// exactly the account this check failed to protect from a delegated
/// identity manager.
///
/// This check therefore also reads the role names recorded on the
/// account's sessions (`session.oidc_mapped_roles`), the only record
/// this database has of those mappings. Every session row counts, not
/// only a live one: the server cannot know the provider's CURRENT group
/// membership, and a role that applied at an earlier sign-in can apply
/// again at the next one.
///
/// Fail closed only when the mapping is UNKNOWN (`PR #825 review 1`): an
/// account that can sign in through a non-`local` provider is protected
/// when it has NO session row to read a mapping from, because its
/// `IdP`-derived grants cannot be determined from this database at all.
/// Once a session exists, `session.oidc_mapped_roles` is the record we
/// have — `'{}'` (`0045_session_oidc_mapped_roles.sql` makes it `NOT NULL
/// DEFAULT '{}'`) when the sign-in mapped no group. A recorded mapping
/// that grants no `*:*` is a KNOWN answer, so an SSO Analyst stays
/// manageable by a delegated identity manager; protecting every external
/// account regardless of its mapping would take every SSO user away from
/// them for no security gain.
///
/// # Errors
///
/// Returns [`AuthError::Database`] on any storage failure. An id that
/// names no `app_user` row is not an error here: such an account holds no
/// grant, which is the answer.
pub async fn user_holds_unrestricted(pool: &PgPool, user_id: Uuid) -> Result<bool, AuthError> {
    let (permissions, _role_names) = load_user_permissions(pool, user_id).await?;
    if permissions.grants_unrestricted() {
        return Ok(true);
    }

    // SEC-93 / QA LH-ADM-12-01: the `OIDC_ROLE_MAP` role names are recorded
    // on the session row (0045_session_oidc_mapped_roles.sql), never on
    // `app_user_role`. Resolve them through the same `role.permissions`
    // text and the same `PermissionSet` parser every other grant uses.
    let mapped_rows: Vec<(String,)> = sqlx::query_as(
        "SELECT r.permissions FROM session s \
         CROSS JOIN LATERAL unnest(s.oidc_mapped_roles) AS mapped(name) \
         JOIN role r ON r.name = mapped.name \
         WHERE s.app_user_id = $1",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    if mapped_rows
        .iter()
        .any(|(raw,)| PermissionSet::parse(raw).grants_unrestricted())
    {
        return Ok(true);
    }

    // `PR #825 review 1`: an external account is protected only when its
    // mapping is UNKNOWN. A recorded mapping that grants no `*:*` (above)
    // is a known answer, so fail closed on the absence of a session row to
    // read, not on the account merely being external.
    let external: Option<(bool,)> = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM auth_identity \
         WHERE app_user_id = $1 AND provider <> 'local')",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    if !external.is_some_and(|(present,)| present) {
        return Ok(false);
    }
    let has_session: Option<(bool,)> =
        sqlx::query_as("SELECT EXISTS (SELECT 1 FROM session WHERE app_user_id = $1)")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(!has_session.is_some_and(|(present,)| present))
}

/// The ids of every ACTIVE user who holds the unrestricted `"*:*"` grant
/// right now — through a role, or through a live access grant.
///
/// ADM-4 D5: a change that would leave the deployment with no active
/// unrestricted user is refused with a 409. The answer has to be read
/// INSIDE the same transaction as the change it guards, or two concurrent
/// changes could each see the other one still holding the grant, both be
/// allowed, and leave nobody — so this takes the caller's transaction and
/// the caller reads it AFTER applying the change (an empty answer then
/// rolls the change back).
///
/// "Active" is `app_user.status = 'active'` — a deactivated account holds
/// whatever it held, but a deactivated administrator is not an
/// administrator who can sign in, so it does not keep the deployment
/// administrable.
///
/// # Errors
///
/// Returns [`AuthError::Database`] on any storage failure.
pub async fn active_unrestricted_user_ids_in_tx(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<Vec<Uuid>, AuthError> {
    // Which roles are unrestricted is a question about the ROLE's own
    // `role.permissions` text, parsed by the same
    // [`crate::permissions::PermissionSet`] every other grant is parsed
    // by — never by a second, SQL-side token matcher that could disagree
    // about what `*:*` means.
    let role_rows: Vec<(Uuid, String)> = sqlx::query_as("SELECT id, permissions FROM role")
        .fetch_all(&mut **tx)
        .await?;
    let unrestricted_role_ids: Vec<Uuid> = role_rows
        .into_iter()
        .filter(|(_, raw)| PermissionSet::parse(raw).grants_unrestricted())
        .map(|(id, _)| id)
        .collect();

    let mut holders: Vec<Uuid> = Vec::new();
    if !unrestricted_role_ids.is_empty() {
        let role_holders: Vec<(Uuid,)> = sqlx::query_as(
            "SELECT DISTINCT u.id FROM app_user u \
             JOIN app_user_role ur ON ur.user_id = u.id \
             WHERE u.status = 'active' AND ur.role_id = ANY($1)",
        )
        .bind(&unrestricted_role_ids)
        .fetch_all(&mut **tx)
        .await?;
        holders.extend(role_holders.into_iter().map(|(id,)| id));
    }

    // An access grant is the OTHER way to hold a permission (WS7 item E4),
    // so it is counted here too — a deployment whose only unrestricted
    // holder got there through a grant is administrable, and one that does
    // not is not.
    let grant_rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT g.user_id, g.permission FROM access_grant g \
         JOIN app_user u ON u.id = g.user_id \
         WHERE g.revoked_at IS NULL AND g.expires_at > now() AND u.status = 'active'",
    )
    .fetch_all(&mut **tx)
    .await?;
    holders.extend(
        grant_rows
            .into_iter()
            .filter(|(_, permission)| PermissionSet::parse(permission).grants_unrestricted())
            .map(|(user_id, _)| user_id),
    );

    holders.sort_unstable();
    holders.dedup();
    Ok(holders)
}

/// Merge the permissions of the roles named in `role_names`, exactly the
/// `role.name = ANY($1)` lookup [`crate::oidc::OidcAuthenticator`]'s own
/// mapped-permissions resolution used to run inline — extracted here so
/// [`crate::session::validate_session`] can re-run the SAME lookup against
/// a session's persisted `oidc_mapped_roles`, per that column's migration
/// header ("one mapping implementation, not two").
///
/// A name in `role_names` that matches no `role` row (the role was deleted
/// or renamed since it was recorded — on a session row, or transiently
/// between an OIDC group-to-role mapping and its target role existing) is
/// silently skipped, not an error: the whole point of resolving this on
/// every read, rather than freezing a permission snapshot at login/session-
/// creation time, is that it tolerates the mapping drifting underneath a
/// still-live session without ever panicking or invalidating it.
///
/// # Errors
///
/// Returns [`AuthError::Database`] on a storage failure.
pub async fn permissions_for_role_names(
    pool: &PgPool,
    role_names: &[String],
) -> Result<PermissionSet, AuthError> {
    if role_names.is_empty() {
        return Ok(PermissionSet::default());
    }
    let rows: Vec<(String,)> = sqlx::query_as("SELECT permissions FROM role WHERE name = ANY($1)")
        .bind(role_names)
        .fetch_all(pool)
        .await?;
    Ok(PermissionSet::merge(
        rows.iter().map(|(raw,)| PermissionSet::parse(raw)),
    ))
}

/// The ids of every active account, in no particular order.
///
/// `AI-11` counts the people who could decide an approval: each
/// id is loaded with [`load_principal_for_user`], which applies the same
/// active-account and permission rules a sign-in does. A deleted or
/// deactivated account is absent here, so it is never counted.
///
/// # Errors
///
/// Returns [`AuthError::Database`] on any storage failure.
pub async fn active_user_ids(pool: &PgPool) -> Result<Vec<Uuid>, AuthError> {
    let rows: Vec<(Uuid,)> = sqlx::query_as("SELECT id FROM app_user WHERE status = 'active'")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// Pure-logic regression: multi-role permission merging happens through
    /// [`PermissionSet::merge`], already covered in `permissions.rs`; this
    /// just pins down that [`load_principal_for_user`] is the only
    /// production caller expected to feed it multiple raw strings (the
    /// integration behaviour itself needs a live Postgres — see
    /// `tests/repository.rs`).
    #[test]
    fn merge_input_shape_matches_what_the_role_permissions_query_returns() {
        let rows: Vec<(String,)> = vec![
            ("query:read, catalog:read".to_owned(),),
            ("agent:approve".to_owned(),),
        ];
        let merged = PermissionSet::merge(rows.iter().map(|(raw,)| PermissionSet::parse(raw)));
        assert!(merged.has("query:read"));
        assert!(merged.has("agent:approve"));
    }
}
