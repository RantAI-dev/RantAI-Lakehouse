//! Compile-time entries for the `usage_ops` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const USAGE_OPS_ENTRIES: [(&str, &str, Policy); 14] = [
    // ── Overview / alerts: the Home read surfaces have no single seeded
    //    resource and stay auth-only / any-of, but the three state-change
    //    routes below mutate a live alert and take the same `alert:write`
    //    the rule CRUD routes do (SEC-67). ────────────────────────────────
    ("GET",  "/api/overview",                                Policy::RequiresAuth),
    ("POST", "/api/overview",                                Policy::RequiresAuth),
    // ADM-13 (D10.3), ADM-13 review round 1, B3: Home alerts list takes the same any-of as GET /api/alerts,
    // so an `alert:read`-only viewer can see alerts without being able to change their state (SEC-67).
    ("GET",  "/api/overview/alerts",                          Policy::RequiresAnyPermission(&["alert:read", "alert:write"])),
    // SEC-67: acknowledging, resolving and silencing a live alert are state
    // changes, not reads. A viewer holding only `alert:read` can see the list
    // above but must be refused (403) here; same `alert:write` as `/api/alerts`.
    ("POST", "/api/overview/alerts/{id}/acknowledge",         Policy::RequiresPermission("alert:write")),
    ("POST", "/api/overview/alerts/{id}/resolve",             Policy::RequiresPermission("alert:write")),
    ("POST", "/api/overview/alerts/{id}/silence",             Policy::RequiresPermission("alert:write")),

    // ── Ops: `{kind}` fans out to several logical resources with no single
    //    seeded permission — auth only (see module doc comment). Cancelling
    //    a workload (kills a real ClickHouse query) requires the seeded
    //    Data Engineer permission `workload:cancel` (0020). `/api/ops/logs`
    //    (WS5 item G1) is registered ahead of the `{kind}` wildcard, same
    //    literal-before-parameter precedent as `/api/governance/lineage`
    //    below — router-level floor is `RequiresPermission("ops:read")` (ADM-13 D5);
    //    the ClickHouse branch's stricter `"ops:logs"` check (only Platform Admin's
    //    `*:*` satisfies it — `system.text_log` carries every query's SQL
    //    text verbatim) lives inside the handler, matching
    //    `routes/alerts.rs::check_run_token`'s "auth-only router gate,
    //    stricter handler guard" pattern for `/api/alerts/run`. ─────────
    ("GET",  "/api/ops/logs",                      Policy::RequiresPermission("ops:read")),
    ("GET",  "/api/ops/{kind}",                    Policy::RequiresPermission("ops:read")),
    ("POST", "/api/ops/workloads/{id}/cancel",     Policy::RequiresPermission("workload:cancel")),

    // ── Usage (OPS-8 part B): the sums of recorded runs, their CSV file and
    //    the rates behind the estimate. `usage:read` opens every read;
    //    entering a rate changes what every estimate says, so it is a
    //    settings change (`settings:write`), like the reporting settings. ──
    ("GET",  "/api/usage/queries",                 Policy::RequiresPermission("usage:read")),
    ("GET",  "/api/usage/queries/export",          Policy::RequiresPermission("usage:read")),
    ("GET",  "/api/usage/rates",                   Policy::RequiresPermission("usage:read")),
    ("POST", "/api/usage/rates",                   Policy::RequiresPermission("settings:write")),
    // OPS-8 part C: the size of every layer. `usage:read` opens the route;
    // the `*:*` check is in the handler, because the refusal there is about
    // the data (a layer holds every tenant's tables), not about a
    // permission the console could ask for.
    ("GET",  "/api/usage/storage",                 Policy::RequiresPermission("usage:read")),
];
