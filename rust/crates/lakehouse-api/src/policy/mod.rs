//! Task 3.2: the route authorization policy, expressed as data.
//!
//! # Why data, and why deny-by-default
//!
//! [`POLICY_TABLE`] is the single source of truth for which of the
//! service's routes are public, which merely require *some* authenticated
//! [`lakehouse_auth::Principal`], and which require a specific permission.
//! [`auth_gate`] — the one middleware layered onto the whole router in
//! `routes::router` — looks up every request's `(method, matched route
//! pattern)` in this table before the handler ever runs.
//!
//! Critically, a `(method, path)` pair that is NOT in [`POLICY_TABLE`] is
//! never treated as public. [`policy_for`] returns `None`, and
//! [`auth_gate`] turns that into a 500 (`route_policy_unclassified`) rather
//! than letting the request through — see `route_policy_completeness`
//! (`tests/route_policy.rs`) for the regression test that proves this: a
//! route registered in `routes::router` without a matching entry here
//! fails loudly (both the test and, in production, every real request to
//! it) instead of silently defaulting to open. This is a deliberately
//! stronger guarantee than a router literally *built from* this table
//! would need — it holds regardless of how a future route gets added to
//! `routes::router`.
//!
//! # Where each permission string comes from
//!
//! Every [`Policy::RequiresPermission`] value below is one of the real
//! seeded `resource:action` tokens documented on
//! `lakehouse_auth::permissions` (sourced from `0002_seed_identity.sql`) —
//! `catalog:read`, `lineage:read`, `policy:*`-shaped (`policy:read`/
//! `policy:write`, satisfied by Governance Admin's literal `policy:*`),
//! `query:read`, `pipeline:*`-shaped (`pipeline:read`/`pipeline:write`,
//! satisfied by Data Engineer's literal `pipeline:*`), `connector:manage`,
//! `dashboard:read` — plus `dashboard:write`, the natural write-side
//! counterpart to the seeded `dashboard:read` (no seeded role is granted
//! it; only Platform Admin's `*:*` satisfies it today, which is the
//! intended, deliberately narrow default for dashboard mutation). No
//! permission string here names a resource the seed data doesn't already
//! use. Routes with no such grounding require only *some* authenticated
//! principal ([`Policy::RequiresAuth`]) rather than a guessed permission —
//! see this task's final report for the explicit list of which routes that
//! applies to and why.
//!
//! `identity:read`/`identity:write` are the one pair of permission strings
//! in this table that are NOT copied from `0002_seed_identity.sql` — no
//! seeded role grants either token by name. They exist to close a real
//! privilege-escalation hole: before this change, every `/api/identity/*`
//! route (create users, mint roles with arbitrary permission strings
//! including `*:*`, attach roles to users, register service identities)
//! was merely `Policy::RequiresAuth`, so any authenticated principal —
//! including a low-privilege Analyst — could create a `*:*` role and
//! attach it to itself. Introducing `identity:read`/`identity:write`
//! requires no seed-data migration: Platform Admin's existing `"*:*"`
//! already satisfies both by the resource-wildcard rule in
//! `lakehouse_auth::permissions`, and no other seeded role's tokens
//! (`policy:*`, `residency:*`, `audit:read`, `pipeline:*`, `catalog:write`,
//! `connector:manage`, `query:read`, `catalog:read`, `lineage:read`,
//! `agent:approve`, `dashboard:read`) match `identity:*` under those
//! semantics — see `identity_permissions_require_no_seed_change` below.
//!
//! # `settings:write`
//!
//! Introduced for `PUT /api/settings/reporting` (`BI-9`) by the same rules as
//! `identity:*` and `storage:restore`: the string is listed in the table
//! below, no seeded role is granted it (so no migration touches the role
//! rows), and Platform Admin's `*:*` satisfies it by the resource-wildcard
//! rule. Reading the settings stays `RequiresAuth`.
//!
//! # `metric:write`
//!
//! Introduced for defining, changing and deleting reusable metrics and
//! segments (`BI-2`, `/api/dashboard/metrics` and `/api/dashboard/segments`) by
//! the same rules as `settings:write`: the string is listed in the table below,
//! no seeded role is granted it (so no migration touches the role rows), and
//! Platform Admin's `*:*` satisfies it by the resource-wildcard rule. A metric
//! is shared by every dashboard and by the assistant, so changing one is not
//! the same act as editing a chart (`dashboard:write`, which is not enough).
//! Listing, validating and the usage of a metric need `dashboard:read` only.
//!
//! # `gold:read` / `agent:read` (SEC-66)
//!
//! The read side of Gold exports and of agent runs was `RequiresAuth`, so a
//! signed-in Dashboard Viewer could open `/gold-exports` and
//! `/agents/runs/[runId]` by address. These two read-only strings close that
//! hole; `migrations/0153_sec66_read_permissions.sql` grants them on upgrade
//! to every built-in role except the two people whose remit is dashboards
//! and the assistant (Dashboard Viewer, Assistant only). Platform Admin's
//! `*:*` already satisfies both. Gold's GETs keep `gold:export` as a second
//! accepted grant so a principal that could publish before the upgrade can
//! still read, and the shared-token/service-identity path is preserved by
//! seeding `gold:read` on the `gold-export-scheduler` identity. WEB-4
//! retired the runs-LIST route (`GET /api/agents/runs`); the only agent-run
//! read left is `GET /api/agents/runs/{id}`, and it carries `agent:read`.
//!
//! # `agent:manage` / `workload:cancel` / `storage:restore` / `alert:write`
//!
//! Four more route groups had the identical problem: any authenticated
//! principal, including a read-only Analyst, could suspend/resume/revoke a
//! digital employee, cancel a running `ClickHouse` workload, restore storage
//! from a snapshot, or mutate alert rules that fire real webhooks and
//! emails. `migrations/0020_extend_role_grants.sql` extends the seed data
//! alongside these table entries rather than gating them behind a token
//! nothing can hold:
//!
//! * `agent:manage` — same `agent` resource family as Approver's seeded
//!   `agent:approve`, but a different action: lifecycle control of the
//!   employee identity itself (a kill switch), not approving one action it
//!   proposed. Deliberately gets NO seed grant: Approver's remit is narrow
//!   per-decision approval, not blanket administration of the employees
//!   themselves, and no other seeded role plausibly owns "agent
//!   operations" — reachable only via Platform Admin's `*:*`, same as
//!   `identity:write`. WEB-4 retired the policy-gated create/suspend/resume/
//!   revoke routes; the permission is kept because `routes::agents::
//!   check_employee_run_auth` still uses it to let a person trigger a
//!   headless run manually.
//! * `workload:cancel` (`/api/ops/workloads/{id}/cancel`) — granted to
//!   Data Engineer (`0020`) alongside its existing `pipeline:*`: Data
//!   Engineer is the role that operates pipelines end-to-end and is the
//!   one that would need to kill a runaway query a pipeline it owns
//!   launched.
//! * `storage:restore` (`/api/storage/restore`) — deliberately gets NO
//!   seed grant. It is destructive/irreversible and no seeded role
//!   represents storage/backup operations at all (Data Engineer's
//!   `pipeline:*`/`catalog:write`/`connector:manage` stop short of
//!   storage); reachable only via Platform Admin's `*:*`.
//! * `alert:write` (`/api/alerts` `POST`/`PUT`/`DELETE`, and since `SEC-67`
//!   the three `/api/overview/alerts/{id}/{acknowledge,resolve,silence}`
//!   state-change routes) — granted to Data Engineer (`0020`): alert rules
//!   are operational tooling over the same pipelines/connectors Data
//!   Engineer already manages, and it is the natural owner of "define a
//!   threshold alert on a data pipeline" and act on the ones that fire.
//!   `SEC-67` moved the overview state changes off `RequiresAuth` so a
//!   viewer who may read the list (`alert:read`) cannot silently change it;
//!   the list itself keeps the ADM-13 any-of.
//!
//! See `migrations/0020_extend_role_grants.sql` for the exact `UPDATE`
//! statements and `agent_workload_storage_alert_permissions_seed_alignment`
//! below for the corresponding grant assertions.

use axum::extract::{FromRequestParts, MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use lakehouse_core::ApiError;

use crate::auth::AuthenticatedPrincipal;
use crate::error::ApiRejection;
use crate::state::AppState;

/// What a route requires of a caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// No authentication at all.
    Public,
    /// Any authenticated [`lakehouse_auth::Principal`], regardless of its
    /// permissions.
    RequiresAuth,
    /// An authenticated [`lakehouse_auth::Principal`] whose
    /// [`lakehouse_auth::Principal::has`] this exact string.
    RequiresPermission(&'static str),
    /// An authenticated [`lakehouse_auth::Principal`] who holds at least one
    /// of the listed permissions (`ADM-13` D4).
    RequiresAnyPermission(&'static [&'static str]),
}

/// `(HTTP method, axum route pattern, policy)`, one entry per route
/// registered by `crate::routes::router`. See the module doc comment.
///
/// The path here is the REGISTERED PATTERN (`/api/pipelines/{id}/trigger`),
/// not a concrete request path — matched against
/// [`axum::extract::MatchedPath`], which axum resolves after routing, so
/// this table never needs to know about path-parameter values.
#[rustfmt::skip]
pub const POLICY_TABLE: &[(&str, &str, Policy)] = &joined();

mod agents;
mod agents_ai;
mod auth;
mod catalog_lakehouse;
mod connectors_uploads;
mod dashboards_bi;
mod gold;
mod governance;
mod iceberg_door;
mod identity;
mod maps_knowledge;
mod pipelines;
mod public;
mod query;
mod settings_admin;
mod storage_alerts;
mod usage_ops;

use agents::AGENTS_ENTRIES;
use agents_ai::AGENTS_AI_ENTRIES;
use auth::AUTH_ENTRIES;
use catalog_lakehouse::CATALOG_LAKEHOUSE_ENTRIES;
use connectors_uploads::CONNECTORS_UPLOADS_ENTRIES;
use dashboards_bi::DASHBOARDS_BI_ENTRIES;
use gold::GOLD_ENTRIES;
use governance::GOVERNANCE_ENTRIES;
use iceberg_door::ICEBERG_DOOR_ENTRIES;
use identity::IDENTITY_ENTRIES;
use maps_knowledge::MAPS_KNOWLEDGE_ENTRIES;
use pipelines::PIPELINES_ENTRIES;
use public::PUBLIC_ENTRIES;
use query::QUERY_ENTRIES;
use settings_admin::SETTINGS_ADMIN_ENTRIES;
use storage_alerts::STORAGE_ALERTS_ENTRIES;
use usage_ops::USAGE_OPS_ENTRIES;

// The entry count is pinned here and checked by the const evaluator: a
// wrong feature length or a wrong total fails the build (`E0080`/`E0308`)
// rather than silently changing the table the auth gate reads.
const TOTAL: usize = 431;

const fn joined() -> [(&'static str, &'static str, Policy); TOTAL] {
    let mut out = [("", "", Policy::Public); TOTAL];
    let mut i = 0;
    let mut j = 0;
    while j < PUBLIC_ENTRIES.len() {
        out[i] = PUBLIC_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < AUTH_ENTRIES.len() {
        out[i] = AUTH_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < CATALOG_LAKEHOUSE_ENTRIES.len() {
        out[i] = CATALOG_LAKEHOUSE_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < USAGE_OPS_ENTRIES.len() {
        out[i] = USAGE_OPS_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < GOVERNANCE_ENTRIES.len() {
        out[i] = GOVERNANCE_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < STORAGE_ALERTS_ENTRIES.len() {
        out[i] = STORAGE_ALERTS_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < GOLD_ENTRIES.len() {
        out[i] = GOLD_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < QUERY_ENTRIES.len() {
        out[i] = QUERY_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < PIPELINES_ENTRIES.len() {
        out[i] = PIPELINES_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < DASHBOARDS_BI_ENTRIES.len() {
        out[i] = DASHBOARDS_BI_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < SETTINGS_ADMIN_ENTRIES.len() {
        out[i] = SETTINGS_ADMIN_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < AGENTS_AI_ENTRIES.len() {
        out[i] = AGENTS_AI_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < IDENTITY_ENTRIES.len() {
        out[i] = IDENTITY_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < CONNECTORS_UPLOADS_ENTRIES.len() {
        out[i] = CONNECTORS_UPLOADS_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < MAPS_KNOWLEDGE_ENTRIES.len() {
        out[i] = MAPS_KNOWLEDGE_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < AGENTS_ENTRIES.len() {
        out[i] = AGENTS_ENTRIES[j];
        i += 1;
        j += 1;
    }
    j = 0;
    while j < ICEBERG_DOOR_ENTRIES.len() {
        out[i] = ICEBERG_DOOR_ENTRIES[j];
        i += 1;
        j += 1;
    }
    out
}

/// The method column's wildcard: an entry that classifies a path for
/// EVERY method.
///
/// DATA-5 (ADR 0016): the API's door for outside readers serves the read
/// side of the Iceberg REST catalog and refuses every other method or
/// path ITSELF, with the Iceberg error shape (403) — a write must never
/// reach the catalog, and a 405 is not a shape an Iceberg client reads.
/// The door's policy therefore does not depend on the method, and a
/// `*` entry says so in one line instead of nine.
///
/// This is deliberately the only wildcard in [`POLICY_TABLE`], and it
/// names only the door's own paths. Every other route must name its
/// method exactly, because an unclassified `(method, path)` pair is a
/// hard 500 (`route_policy_unclassified`) — that deny-by-default is the
/// point of this file.
pub const ANY_METHOD: &str = "*";

/// Look up `(method, path)`'s policy. `None` means "not classified" — see
/// the module doc comment for why [`auth_gate`] treats that as deny, not
/// allow.
///
/// The exact `(method, path)` pair wins; a path that has an [`ANY_METHOD`]
/// entry and no exact entry for this method falls back to it (see
/// [`ANY_METHOD`] for why the door needs one).
#[must_use]
pub fn policy_for(method: &str, path: &str) -> Option<Policy> {
    POLICY_TABLE
        .iter()
        .find(|(m, p, _)| *m == method && *p == path)
        .or_else(|| {
            POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == ANY_METHOD && *p == path)
        })
        .map(|(_, _, policy)| *policy)
}

/// `(method, registered route pattern)` pairs a
/// [`lakehouse_auth::Principal`] with `must_change_password == true` may
/// still reach. See [`auth_gate`]'s doc comment for why exactly these
/// three and no others.
const ALLOWED_WHILE_MUST_CHANGE_PASSWORD: &[(&str, &str)] = &[
    ("POST", "/api/auth/change-password"),
    ("POST", "/api/auth/logout"),
    ("GET", "/api/auth/me"),
    ("GET", "/api/auth/password-rules"),
];

/// Whether `(method, path)` stays reachable for a principal that still
/// must rotate its password. See [`auth_gate`]'s doc comment.
#[must_use]
fn allowed_while_must_change_password(method: &str, path: &str) -> bool {
    ALLOWED_WHILE_MUST_CHANGE_PASSWORD
        .iter()
        .any(|(m, p)| *m == method && *p == path)
}

/// What a principal that still has to rotate its password is told by every
/// route outside [`ALLOWED_WHILE_MUST_CHANGE_PASSWORD`] (and what its audited
/// refusal row says).
const PASSWORD_ROTATION_REQUIRED: &str =
    "password rotation required before this route is reachable";

/// The one middleware layered onto the whole router (`routes::router`).
/// Looks up [`POLICY_TABLE`] for the request's matched route and either
/// lets it through (`Policy::Public`), requires and checks a
/// [`crate::auth::AuthenticatedPrincipal`] (`Policy::RequiresAuth`/
/// `Policy::RequiresPermission`), or — if the route has no policy entry at
/// all — refuses it outright rather than defaulting to public.
///
/// # `must_change_password` enforcement
///
/// A [`lakehouse_auth::Principal`] whose `must_change_password` is `true`
/// (a bootstrapped local identity, or a session minted from one, that has
/// never rotated its credential — see
/// [`lakehouse_auth::Principal::must_change_password`]'s doc comment) is
/// refused with a 403 on every route EXCEPT the three in
/// [`ALLOWED_WHILE_MUST_CHANGE_PASSWORD`]:
/// `POST /api/auth/change-password` (the only way out of this state),
/// `POST /api/auth/logout` (a caller stuck here must still be able to sign
/// out), and `GET /api/auth/me` (the frontend `AuthProvider` calls this on
/// every page load to learn who is signed in and whether a rotation is
/// pending — refusing it would break a plain page refresh mid-rotation; it
/// only ever returns the caller's own identity and this same flag, so
/// allowing it leaks nothing a rejected request wouldn't already have
/// implied). This check runs AFTER `Policy::RequiresPermission`'s own
/// check and applies regardless of that route's permission — even a
/// Platform Admin bootstrap account cannot use `*:*` to route around its
/// own pending rotation.
///
/// # Errors
///
/// Returns a 500 `route_policy_unclassified` [`ApiRejection`] if the
/// matched route has no [`POLICY_TABLE`] entry, a 401 if
/// [`crate::auth::AuthenticatedPrincipal`] extraction fails, or a 403 if
/// the extracted principal lacks a required permission, or still has a
/// password rotation pending and this route isn't one of the three above.
pub async fn auth_gate(
    State(state): State<AppState>,
    matched_path: MatchedPath,
    req: Request,
    next: Next,
) -> Result<Response, ApiRejection> {
    let method = req.method().as_str().to_owned();
    let Some(policy) = policy_for(&method, matched_path.as_str()) else {
        tracing::error!(
            method = %method,
            path = matched_path.as_str(),
            "route has no auth policy classification; denying by default"
        );
        return Err(ApiError::Internal("route_policy_unclassified".to_owned()).into());
    };

    match policy {
        Policy::Public => Ok(next.run(req).await),
        Policy::RequiresAuth | Policy::RequiresPermission(_) | Policy::RequiresAnyPermission(_) => {
            let (mut parts, body) = req.into_parts();
            let AuthenticatedPrincipal(principal) =
                AuthenticatedPrincipal::from_request_parts(&mut parts, &state).await?;
            // `GOV-1`: a refusal below is audited before it is returned (the
            // handler never runs, so nothing else would). A 401 above is not:
            // nobody is signed in.
            let refusal = match policy {
                Policy::RequiresPermission(permission) if !principal.has(permission) => {
                    Some(permission.to_owned())
                }
                Policy::RequiresAnyPermission(permissions)
                    if !permissions.iter().any(|perm| principal.has(perm)) =>
                {
                    Some(permissions.join(", "))
                }
                _ if principal.must_change_password
                    && !allowed_while_must_change_password(&method, matched_path.as_str()) =>
                {
                    Some(PASSWORD_ROTATION_REQUIRED.to_owned())
                }
                _ => None,
            };
            if let Some(detail) = refusal {
                let params = crate::audit_coverage::path_params(&mut parts).await;
                crate::audit_coverage::record_gate_refusal(
                    &state,
                    &principal,
                    &method,
                    matched_path.as_str(),
                    &params,
                    parts.uri.query(),
                    &detail,
                )
                .await;
                return Err(ApiError::PermissionDenied(detail).into());
            }
            parts.extensions.insert(principal);
            let req = Request::from_parts(parts, body);
            Ok(next.run(req).await)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `DATA-12` D1: the certified / deprecated mark is gated by
    /// `governance:write`, not by the `catalog:write` of the details.
    #[test]
    fn the_certification_write_needs_governance_write() {
        assert_eq!(
            policy_for("PUT", "/api/catalog/{id}/certification"),
            Some(Policy::RequiresPermission("governance:write"))
        );
    }

    /// `DATA-13`: column-level lineage needs `lineage:read`, like the table
    /// graph, and the route is classified (an unclassified route is a 500).
    #[test]
    fn column_lineage_needs_lineage_read() {
        assert_eq!(
            policy_for("GET", "/api/governance/lineage/columns"),
            Some(Policy::RequiresPermission("lineage:read"))
        );
    }

    /// `DATA-15` F4: the restore status is `catalog:read`; undropping a table
    /// is `governance:write`.
    #[test]
    fn restore_status_needs_catalog_read_and_the_undrop_needs_governance_write() {
        assert_eq!(
            policy_for("GET", "/api/catalog/{id}/restore"),
            Some(Policy::RequiresPermission("catalog:read"))
        );
        assert_eq!(
            policy_for("POST", "/api/catalog/{id}/restore"),
            Some(Policy::RequiresPermission("governance:write"))
        );
    }

    /// `DATA-55` D6: whether a table may be dropped is the same authority that
    /// drops it, `governance:write`.
    #[test]
    fn the_drop_status_needs_governance_write() {
        assert_eq!(
            policy_for("GET", "/api/catalog/{id}/drop"),
            Some(Policy::RequiresPermission("governance:write"))
        );
    }

    /// `DATA-55` D6: dropping a table needs `governance:write` (proposed, not
    /// yet signed), the permission the restore already takes.
    #[test]
    fn dropping_a_table_needs_governance_write() {
        assert_eq!(
            policy_for("POST", "/api/catalog/{id}/drop"),
            Some(Policy::RequiresPermission("governance:write"))
        );
    }

    /// `DATA-55` D13: the list of dropped tables is `catalog:read`, like the
    /// restore's status read.
    #[test]
    fn the_dropped_list_needs_catalog_read() {
        assert_eq!(
            policy_for("GET", "/api/catalog/dropped/tables"),
            Some(Policy::RequiresPermission("catalog:read"))
        );
    }

    /// `DATA-15` F3: listing, making and ending a grant from an asset's page
    /// all need `access:approve`, the authority that decides a request.
    #[test]
    fn the_grant_routes_need_access_approve() {
        for (method, path) in [
            ("GET", "/api/catalog/{id}/grants"),
            ("POST", "/api/catalog/{id}/grants"),
            ("DELETE", "/api/catalog/{id}/grants/{grant_id}"),
        ] {
            assert_eq!(
                policy_for(method, path),
                Some(Policy::RequiresPermission("access:approve")),
                "{method} {path}"
            );
        }
    }

    /// `DATA-12` part 2: reading the tag-key list is `catalog:read` (editors
    /// need it to render pickers); defining, changing and removing a key is
    /// `governance:write`, and nothing under `tag-keys` is left unclassified.
    #[test]
    fn tag_key_reads_need_catalog_read_and_writes_need_governance_write() {
        assert_eq!(
            policy_for("GET", "/api/governance/tag-keys"),
            Some(Policy::RequiresPermission("catalog:read"))
        );
        for (method, path) in [
            ("POST", "/api/governance/tag-keys"),
            ("PUT", "/api/governance/tag-keys/{key}"),
            ("DELETE", "/api/governance/tag-keys/{key}"),
        ] {
            assert_eq!(
                policy_for(method, path),
                Some(Policy::RequiresPermission("governance:write")),
                "{method} {path}"
            );
        }
    }

    /// `DATA-14` (F2): listing quality incidents needs only a login, like the
    /// quality list; resolving one needs `governance:write`.
    #[test]
    fn quality_incidents_are_listed_by_any_login_and_resolved_with_governance_write() {
        assert_eq!(
            policy_for("GET", "/api/governance/quality/incidents"),
            Some(Policy::RequiresAuth)
        );
        assert_eq!(
            policy_for("POST", "/api/governance/quality/incidents/{id}/resolve"),
            Some(Policy::RequiresPermission("governance:write"))
        );
    }

    /// `DATA-14` (F3): reading schedules needs only a login; setting one needs
    /// `governance:write`.
    #[test]
    fn quality_schedules_are_read_by_any_login_and_set_with_governance_write() {
        assert_eq!(
            policy_for("GET", "/api/governance/quality/schedules"),
            Some(Policy::RequiresAuth)
        );
        assert_eq!(
            policy_for("PUT", "/api/governance/quality/schedules/{asset}"),
            Some(Policy::RequiresPermission("governance:write"))
        );
        // WEB-3 S3a-D3: resetting takes the permission setting one does.
        assert_eq!(
            policy_for("DELETE", "/api/governance/quality/schedules/{asset}"),
            Some(Policy::RequiresPermission("governance:write"))
        );
    }

    /// `DATA-14` (F7): a rule's run history is readable by any login.
    #[test]
    fn a_rules_run_history_is_readable_by_any_login() {
        assert_eq!(
            policy_for("GET", "/api/governance/quality/{id}/runs"),
            Some(Policy::RequiresAuth)
        );
    }

    /// `DATA-14` (F5): the learning state is readable by any login.
    #[test]
    fn the_learning_state_is_readable_by_any_login() {
        assert_eq!(
            policy_for("GET", "/api/governance/quality/learning/{asset}"),
            Some(Policy::RequiresAuth)
        );
    }

    #[test]
    fn health_is_public() {
        assert_eq!(policy_for("GET", "/health"), Some(Policy::Public));
    }

    #[test]
    fn embed_data_is_public() {
        assert_eq!(policy_for("POST", "/api/embed/data"), Some(Policy::Public));
    }

    #[test]
    fn public_dashboard_is_public() {
        assert_eq!(
            policy_for("GET", "/api/public/dashboard/{token}"),
            Some(Policy::Public)
        );
    }

    #[test]
    fn login_is_public() {
        assert_eq!(policy_for("POST", "/api/auth/login"), Some(Policy::Public));
    }

    #[test]
    fn exactly_nineteen_public_entries_exist() {
        // Pre-existing drift found while landing the `/api/auth/providers`
        // route: this assertion was still pinned at 4 even though the two
        // earlier OIDC public routes (`/api/auth/oidc/start`,
        // `/api/auth/oidc/callback`) had already grown POLICY_TABLE's
        // `Policy::Public` block to 6 entries (this test was failing —
        // `left: 6, right: 4` — before this commit's `/api/auth/providers`
        // addition made it `left: 7`). Fixed here rather than left broken,
        // per AGENTS.md rule 2 ("never weaken a test... if a test is
        // wrong, fix it and say why").
        let public_count = POLICY_TABLE
            .iter()
            .filter(|(_, _, policy)| *policy == Policy::Public)
            .count();
        // SEC-12 added `POST /api/embed/frame`: 7 -> 8.
        // BI-1 (D3) added `POST /api/render/data`, the PDF print view's data
        // route, authenticated by its signed render token: 8 -> 9.
        // BI-19 part A (D4) added `POST /api/public/dashboard/{token}/unlock`,
        // where a public link's password is traded for a ticket: 9 -> 10.
        // BI-26 (D5) added `POST /api/embed/values`, the dropdown of an
        // editable embed filter, authenticated by the signed token: 10 -> 11.
        // PR #246 review BLOCKER 1 added the public link's and the embed's
        // map boundary route, each authenticated by its own token: 11 -> 13.
        // REL-2 decision D7 added `GET /health/ready`, the readiness probe an
        // installer or an updater waits on: 13 -> 14.
        // ADM-11 (D4) / ADM-11 review 1 B3 added `GET /api/auth/password-rules`: 14 -> 15.
        // ADM-2 (decision 5) added `GET /api/branding` and
        // `GET /api/branding/images/{kind}`, the workspace's name and pictures
        // for the sign-in page: 15 -> 17.
        // BI-36 and BI-42 added the print view's map and image routes, each
        // authenticated by the render token: 17 -> 19.
        assert_eq!(public_count, 19);
    }

    /// SEC-23 (F1), ADM-13 (D5): adding a governance rule needs `governance:write`;
    /// listing rules needs `governance:read`.
    #[test]
    fn adding_a_governance_rule_needs_governance_write_and_listing_needs_governance_read() {
        assert_eq!(
            policy_for("POST", "/api/governance/{kind}"),
            Some(Policy::RequiresPermission("governance:write"))
        );
        assert_eq!(
            policy_for("GET", "/api/governance/{kind}"),
            Some(Policy::RequiresPermission("governance:read"))
        );
    }

    /// `GOV-10` decision `DEC-17`: running an authored rule by hand is a
    /// governance action, not a read of the table it names — QA
    /// `LH-DATA-14-04` saw a viewer run one at 200 while it took
    /// `query:read`.
    #[test]
    fn running_a_quality_rule_by_hand_needs_governance_write() {
        assert_eq!(
            policy_for("POST", "/api/governance/quality/{id}/run"),
            Some(Policy::RequiresPermission("governance:write"))
        );
    }

    #[test]
    fn an_unregistered_route_has_no_policy() {
        assert_eq!(policy_for("GET", "/api/does-not-exist"), None);
    }

    #[test]
    fn catalog_requires_the_seeded_permission() {
        assert_eq!(
            policy_for("GET", "/api/catalog"),
            Some(Policy::RequiresPermission("catalog:read"))
        );
    }

    /// D1 regression: `/api/identity/*` must be permission-gated, not
    /// merely `RequiresAuth` — see the module doc comment.
    #[test]
    fn identity_routes_require_identity_permissions() {
        assert_eq!(
            policy_for("GET", "/api/identity/permissions"),
            Some(Policy::RequiresPermission("identity:read"))
        );
        assert_eq!(
            policy_for("GET", "/api/identity/roles"),
            Some(Policy::RequiresPermission("identity:read"))
        );
        assert_eq!(
            policy_for("POST", "/api/identity/roles"),
            Some(Policy::RequiresPermission("identity:write"))
        );
        // WEB-3 S3a-D2: editing or removing a role takes the same
        // permission as minting one.
        assert_eq!(
            policy_for("PUT", "/api/identity/roles/{id}"),
            Some(Policy::RequiresPermission("identity:write"))
        );
        assert_eq!(
            policy_for("DELETE", "/api/identity/roles/{id}"),
            Some(Policy::RequiresPermission("identity:write"))
        );
        assert_eq!(
            policy_for("POST", "/api/identity/users"),
            Some(Policy::RequiresPermission("identity:write"))
        );
        assert_eq!(
            policy_for("POST", "/api/identity/service-identities"),
            Some(Policy::RequiresPermission("identity:write"))
        );
    }

    /// D1: proves the new `identity:read`/`identity:write` tokens need no
    /// seed-data migration — every currently-seeded role's grants (per
    /// `lakehouse_auth::permissions`'s module doc comment) either matches
    /// neither, or (Platform Admin's `"*:*"`) matches both.
    #[test]
    fn identity_permissions_require_no_seed_change() {
        use lakehouse_auth::PermissionSet;

        let non_admin_roles = [
            ("Analyst", "query:read, catalog:read, lineage:read"),
            ("Approver", "agent:approve, policy:review"),
            ("Governance Admin", "policy:*, residency:*, audit:read"),
            (
                "Data Engineer",
                "pipeline:*, catalog:write, connector:manage",
            ),
            ("Data Scientist", "query:read, feature:write, notebook:run"),
            ("Dashboard Viewer", "dashboard:read"),
        ];
        for (name, raw) in non_admin_roles {
            let set = PermissionSet::parse(raw);
            assert!(
                !set.has("identity:read") && !set.has("identity:write"),
                "{name} unexpectedly grants an identity permission"
            );
        }

        let platform_admin = PermissionSet::parse("*:*");
        assert!(platform_admin.has("identity:read"));
        assert!(platform_admin.has("identity:write"));
    }

    /// D1: the same 403-vs-200 distinction `auth_gate` enforces
    /// (`Principal::has` on the route's `RequiresPermission` string),
    /// exercised directly against an Analyst-shaped and a Platform-Admin-
    /// shaped permission set — an Analyst must be denied
    /// `POST /api/identity/roles` (privilege escalation: minting a `*:*`
    /// role) while a `*:*` principal is let through.
    #[test]
    fn analyst_is_denied_identity_write_platform_admin_is_allowed() {
        use lakehouse_auth::PermissionSet;

        let Some(Policy::RequiresPermission(required)) = policy_for("POST", "/api/identity/roles")
        else {
            panic!("POST /api/identity/roles must require a permission");
        };

        let analyst = PermissionSet::parse("query:read, catalog:read, lineage:read");
        assert!(
            !analyst.has(required),
            "an Analyst must be denied (403) POST /api/identity/roles"
        );

        let platform_admin = PermissionSet::parse("*:*");
        assert!(
            platform_admin.has(required),
            "a Platform Admin (*:*) must be allowed through POST /api/identity/roles"
        );
    }

    /// `BI-9`: `settings:write` follows the rules for introducing a permission
    /// string at the top of this file: it is satisfied by Platform Admin's
    /// `*:*` and by none of the seeded roles' grants, so it needs no seed
    /// migration, and the read route stays open to any signed-in caller.
    #[test]
    fn settings_write_needs_no_seed_change_and_no_seeded_role_has_it() {
        use lakehouse_auth::PermissionSet;

        let non_admin_roles = [
            ("Analyst", "query:read, catalog:read, lineage:read"),
            ("Approver", "agent:approve, policy:review"),
            ("Governance Admin", "policy:*, residency:*, audit:read"),
            (
                "Data Engineer",
                "pipeline:*, catalog:write, connector:manage",
            ),
            ("Data Scientist", "query:read, feature:write, notebook:run"),
            ("Dashboard Viewer", "dashboard:read"),
        ];
        for (name, raw) in non_admin_roles {
            assert!(
                !PermissionSet::parse(raw).has("settings:write"),
                "{name} unexpectedly grants settings:write"
            );
        }
        // Holding `dashboard:write` is not enough either.
        assert_denied_then_allowed(
            "PUT",
            "/api/settings/reporting",
            &PermissionSet::parse("dashboard:write, dashboard:read"),
            "an editor with dashboard:write",
            &PermissionSet::parse("*:*"),
            "a Platform Admin (*:*)",
        );
        assert_eq!(
            policy_for("GET", "/api/settings/reporting"),
            Some(Policy::RequiresAuth)
        );
    }

    /// `BI-2`: `metric:write` follows the same rules: no seeded role holds it,
    /// `dashboard:write` is not enough, Platform Admin's `*:*` is, and the read
    /// routes need only `dashboard:read`.
    #[test]
    fn metric_write_needs_no_seed_change_and_no_seeded_role_has_it() {
        use lakehouse_auth::PermissionSet;

        let non_admin_roles = [
            ("Analyst", "query:read, catalog:read, lineage:read"),
            ("Approver", "agent:approve, policy:review"),
            ("Governance Admin", "policy:*, residency:*, audit:read"),
            (
                "Data Engineer",
                "pipeline:*, catalog:write, connector:manage",
            ),
            ("Data Scientist", "query:read, feature:write, notebook:run"),
            ("Dashboard Viewer", "dashboard:read"),
        ];
        for (name, raw) in non_admin_roles {
            assert!(
                !PermissionSet::parse(raw).has("metric:write"),
                "{name} unexpectedly grants metric:write"
            );
        }
        for (method, path) in [
            ("POST", "/api/dashboard/metrics"),
            ("PUT", "/api/dashboard/metrics"),
            ("DELETE", "/api/dashboard/metrics"),
            ("POST", "/api/dashboard/segments"),
            ("PUT", "/api/dashboard/segments"),
            ("DELETE", "/api/dashboard/segments"),
        ] {
            assert_denied_then_allowed(
                method,
                path,
                &PermissionSet::parse("dashboard:write, dashboard:read"),
                "an editor with dashboard:write",
                &PermissionSet::parse("*:*"),
                "a Platform Admin (*:*)",
            );
        }
        for (method, path) in [
            ("POST", "/api/dashboard/metrics/validate"),
            ("GET", "/api/dashboard/metrics/{id}/usage"),
        ] {
            assert_eq!(
                policy_for(method, path),
                Some(Policy::RequiresPermission("dashboard:read")),
                "{method} {path}"
            );
        }
        // BI-19 part B1 (plan D8): listing metrics and segments moved to
        // "signed in" with an entry guard in the handler, so somebody given one
        // dashboard can still use the metrics its charts name.
        for (method, path) in [
            ("GET", "/api/dashboard/metrics"),
            ("GET", "/api/dashboard/segments"),
        ] {
            assert_eq!(
                policy_for(method, path),
                Some(Policy::RequiresAuth),
                "{method} {path}"
            );
        }
    }

    /// Shared shape for the four new-in-this-task route groups: a
    /// `PermissionSet` WITHOUT the route's required permission must be
    /// denied (this is exactly `auth_gate`'s 403 branch —
    /// `!principal.has(permission)`), and the intended role's
    /// `PermissionSet` must be allowed. Mirrors
    /// `analyst_is_denied_identity_write_platform_admin_is_allowed` above.
    fn assert_denied_then_allowed(
        method: &str,
        path: &str,
        denied: &lakehouse_auth::PermissionSet,
        denied_label: &str,
        allowed: &lakehouse_auth::PermissionSet,
        allowed_label: &str,
    ) {
        let Some(Policy::RequiresPermission(required)) = policy_for(method, path) else {
            panic!("{method} {path} must require a permission");
        };
        assert!(
            !denied.has(required),
            "{denied_label} must be denied (403) {method} {path}, required {required}"
        );
        assert!(
            allowed.has(required),
            "{allowed_label} must be allowed through {method} {path}, required {required}"
        );
    }

    // WEB-4 removed the `agent:manage`-gated lifecycle routes, so there is
    // no route left for the both-ways table check this block used to hold.
    // The permission stays: the seed-alignment test below still pins it, and
    // `routes::agents::check_employee_run_auth` uses it for a manual run.

    /// `SEC-66`: the Gold GETs are no longer open to any signed-in user.
    /// A Dashboard Viewer is refused; both the new `gold:read` grant and
    /// the pre-existing `gold:export` grant still read (no reader loses
    /// access on upgrade), and the two WRITE routes keep their old gates.
    #[test]
    fn gold_read_routes_refuse_a_dashboard_viewer_and_accept_both_gold_grants() {
        use lakehouse_auth::PermissionSet;

        const GOLD_GETS: [&str; 6] = [
            "/api/gold/export/{mart}",
            "/api/gold/exports",
            "/api/gold/export/{mart}/consumers",
            "/api/gold/publications",
            "/api/gold/export/{mart}/publication",
            "/api/gold/sync-due",
        ];
        let viewer = PermissionSet::parse("dashboard:read");
        let reader = PermissionSet::parse("gold:read");
        let exporter = PermissionSet::parse("gold:export");
        let admin = PermissionSet::parse("*:*");

        for path in GOLD_GETS {
            let Some(Policy::RequiresAnyPermission(perms)) = policy_for("GET", path) else {
                panic!("GET {path} must require a Gold read permission");
            };
            assert_eq!(perms.len(), 2, "GET {path} must name both Gold grants");
            assert_eq!(perms[0], "gold:read");
            assert_eq!(perms[1], "gold:export");
            assert!(
                !perms.iter().any(|perm| viewer.has(perm)),
                "a Dashboard Viewer must be denied GET {path}"
            );
            assert!(
                perms.iter().any(|perm| reader.has(perm)),
                "a gold:read holder must be allowed GET {path}"
            );
            assert!(
                perms.iter().any(|perm| exporter.has(perm)),
                "a gold:export holder must keep its read of GET {path}"
            );
            assert!(
                perms.iter().any(|perm| admin.has(perm)),
                "a Platform Admin (*:*) must be allowed GET {path}"
            );
        }

        assert_eq!(
            policy_for("POST", "/api/gold/export/{mart}"),
            Some(Policy::RequiresAuth),
            "the export WRITE keeps its token-guarded auth floor"
        );
        assert_eq!(
            policy_for("PUT", "/api/gold/export/{mart}/publication"),
            Some(Policy::RequiresPermission("gold:export")),
            "the publication WRITE stays gold:export-only"
        );
    }

    /// `SEC-66`: the retained agent-run detail read requires its own
    /// `agent:read` grant. A Dashboard Viewer (and a person holding only
    /// `agent:approve`, a narrower decision power) is refused; `agent:read`
    /// and `*:*` pass. WEB-4 retired the runs-LIST route (`GET
    /// /api/agents/runs`), so only the detail route is checked here.
    #[test]
    fn agent_run_read_routes_refuse_a_dashboard_viewer_and_accept_agent_read() {
        use lakehouse_auth::PermissionSet;

        assert_eq!(
            policy_for("GET", "/api/agents/runs"),
            None,
            "WEB-4 retired the runs-LIST route; the table must not classify it"
        );
        let path = "/api/agents/runs/{id}";
        assert_eq!(
            policy_for("GET", path),
            Some(Policy::RequiresPermission("agent:read")),
            "GET {path} must require agent:read"
        );
        assert_denied_then_allowed(
            "GET",
            path,
            &PermissionSet::parse("dashboard:read"),
            "a Dashboard Viewer",
            &PermissionSet::parse("agent:read"),
            "an agent:read holder",
        );
        assert_denied_then_allowed(
            "GET",
            path,
            &PermissionSet::parse("agent:approve"),
            "an Approver (agent:approve only)",
            &PermissionSet::parse("agent:read"),
            "an agent:read holder",
        );
        assert!(
            PermissionSet::parse("*:*").has("agent:read"),
            "a Platform Admin (*:*) must satisfy agent:read on {path}"
        );
    }

    /// #1: cancelling a workload (`workload:cancel`) is granted to Data
    /// Engineer (0020) — an Analyst must be denied, Data Engineer allowed.
    #[test]
    fn workload_cancel_denies_analyst_allows_data_engineer() {
        use lakehouse_auth::PermissionSet;

        assert_denied_then_allowed(
            "POST",
            "/api/ops/workloads/{id}/cancel",
            &PermissionSet::parse("query:read, catalog:read, lineage:read"),
            "an Analyst",
            &PermissionSet::parse("pipeline:*, catalog:write, connector:manage, workload:cancel"),
            "a Data Engineer",
        );
    }

    /// #2: storage restore (`storage:restore`) is deliberately
    /// Platform-Admin-only — Data Engineer, despite operating pipelines and
    /// connectors, must still be denied; only `*:*` gets through.
    #[test]
    fn storage_restore_denies_data_engineer_allows_platform_admin() {
        use lakehouse_auth::PermissionSet;

        assert_denied_then_allowed(
            "POST",
            "/api/storage/restore",
            &PermissionSet::parse("pipeline:*, catalog:write, connector:manage"),
            "a Data Engineer",
            &PermissionSet::parse("*:*"),
            "a Platform Admin (*:*)",
        );
    }

    /// #3 (changed by `BI-19` part C, C3): alert rule CRUD is "signed in" at the
    /// router, because a person who can view a chart may alert on it for
    /// themselves. `alert:write` is judged in the handler
    /// (`tests/route_auth.rs`, `the_alert_routes_are_signed_in_at_the_router_and_the_handler_asks_for_the_right`).
    #[test]
    fn alert_crud_is_signed_in_at_the_router_and_the_handler_asks_for_the_right() {
        for method in ["POST", "PUT", "DELETE"] {
            let row = POLICY_TABLE
                .iter()
                .find(|(m, p, _)| *m == method && *p == "/api/alerts")
                .map(|(_, _, policy)| *policy);
            assert_eq!(row, Some(Policy::RequiresAuth), "{method} /api/alerts");
        }
    }

    /// `SEC-67`: acknowledging, resolving and silencing an overview alert
    /// change its state, so they take `alert:write` — the same permission as
    /// the `/api/alerts` rule CRUD — rather than merely a login. A viewer
    /// holding only `alert:read` can list the alerts but must be refused on
    /// all three; the GET keeps the ADM-13 any-of so that read-only view works.
    #[test]
    fn overview_alert_state_changes_need_alert_write_not_just_a_login() {
        use lakehouse_auth::PermissionSet;

        for path in [
            "/api/overview/alerts/{id}/acknowledge",
            "/api/overview/alerts/{id}/resolve",
            "/api/overview/alerts/{id}/silence",
        ] {
            // Pin the table row itself: a regression to `RequiresAuth` fails
            // here even if the permission-set checks below still happen to
            // pass for the principals chosen.
            assert_eq!(
                policy_for("POST", path),
                Some(Policy::RequiresPermission("alert:write")),
                "POST {path}"
            );
            assert_denied_then_allowed(
                "POST",
                path,
                &PermissionSet::parse("alert:read"),
                "an alert:read-only viewer",
                &PermissionSet::parse("alert:write"),
                "an alert:write holder",
            );
        }

        // The list stays open to either permission (ADM-13 D10.3): the viewer
        // denied above can still see the alerts it can no longer change.
        assert_eq!(
            policy_for("GET", "/api/overview/alerts"),
            Some(Policy::RequiresAnyPermission(&[
                "alert:read",
                "alert:write"
            ])),
        );
    }

    /// Proves `0020_extend_role_grants.sql`'s intent at the `PermissionSet`
    /// level (mirrors `identity_permissions_require_no_seed_change` above):
    /// `agent:manage` and `storage:restore` are satisfied by NO non-admin
    /// seeded role (deliberately Platform-Admin-only), while
    /// `workload:cancel` and `alert:write` are satisfied by Data Engineer
    /// specifically (once the roles it's granted are read post-migration)
    /// and by no other non-admin role.
    #[test]
    fn agent_workload_storage_alert_permissions_seed_alignment() {
        use lakehouse_auth::PermissionSet;

        let non_admin_roles = [
            ("Analyst", "query:read, catalog:read, lineage:read"),
            ("Approver", "agent:approve, policy:review"),
            ("Governance Admin", "policy:*, residency:*, audit:read"),
            ("Data Scientist", "query:read, feature:write, notebook:run"),
            ("Dashboard Viewer", "dashboard:read"),
        ];
        for (name, raw) in non_admin_roles {
            let set = PermissionSet::parse(raw);
            assert!(
                !set.has("agent:manage"),
                "{name} unexpectedly grants agent:manage"
            );
            assert!(
                !set.has("workload:cancel"),
                "{name} unexpectedly grants workload:cancel"
            );
            assert!(
                !set.has("storage:restore"),
                "{name} unexpectedly grants storage:restore"
            );
            assert!(
                !set.has("alert:write"),
                "{name} unexpectedly grants alert:write"
            );
        }

        // Data Engineer, post-0020: gains workload:cancel and alert:write,
        // but never the two deliberately admin-only tokens.
        let data_engineer = PermissionSet::parse(
            "pipeline:*, catalog:write, connector:manage, workload:cancel, alert:write",
        );
        assert!(data_engineer.has("workload:cancel"));
        assert!(data_engineer.has("alert:write"));
        assert!(!data_engineer.has("agent:manage"));
        assert!(!data_engineer.has("storage:restore"));

        let platform_admin = PermissionSet::parse("*:*");
        assert!(platform_admin.has("agent:manage"));
        assert!(platform_admin.has("workload:cancel"));
        assert!(platform_admin.has("storage:restore"));
        assert!(platform_admin.has("alert:write"));
    }

    #[test]
    fn no_duplicate_method_path_entries() {
        let mut seen = std::collections::HashSet::new();
        for (method, path, _) in POLICY_TABLE {
            assert!(
                seen.insert((*method, *path)),
                "duplicate policy entry for {method} {path}"
            );
        }
    }
}
