//! Compile-time entries for the `storage_alerts` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const STORAGE_ALERTS_ENTRIES: [(&str, &str, Policy); 14] = [
    // ── Storage: no seeded resource — auth only. Restore (destructive)
    //    requires `storage:restore`, deliberately Platform-Admin-only —
    //    see module doc comment. ───────────────────────────────────────
    ("GET",  "/api/storage",             Policy::RequiresAuth),
    ("GET",  "/api/storage/policies",    Policy::RequiresAuth),
    ("POST", "/api/storage/policies",    Policy::RequiresAuth),
    ("GET",  "/api/storage/operations",  Policy::RequiresAuth),
    ("POST", "/api/storage/restore",     Policy::RequiresPermission("storage:restore")),

    // ── Alerts (CRUD + run trigger): reads have no seeded resource — auth
    //    only. Rule CRUD (fires real webhooks/emails) requires the seeded
    //    Data Engineer permission `alert:write` (0020). Note
    //    `/api/alerts/run` ALSO still runs its own, stricter
    //    `routes::alerts::check_run_token` guard inside the handler (D4):
    //    with `ALERTS_RUN_TOKEN` set, a matching token is required as
    //    before; with it unset, only a `PrincipalId::Service` principal is
    //    allowed through, not merely `RequiresAuth`'s "any authenticated
    //    principal" — this table entry is a floor, not the whole guard. ──
    // ADM-13 (D5): GET /api/alerts and other alert GETs require alert:read or alert:write.
    ("GET",    "/api/alerts",      Policy::RequiresAnyPermission(&["alert:read", "alert:write"])),
    // `BI-19` part C (C3): signed in is the floor. Anybody who can view a chart
    // may save an alert on it for themselves (and remove their own), so the
    // handler decides: `alert:write` for every other rule or target, the
    // owner's own address for a chart alert without it
    // (`routes::chart_alerts::authorise_save`, `may_manage`). Asserted both
    // ways in `tests/route_auth.rs`.
    ("POST",   "/api/alerts",      Policy::RequiresAuth),
    ("PUT",    "/api/alerts",      Policy::RequiresAuth),
    ("DELETE", "/api/alerts",      Policy::RequiresAuth),
    // `SRC-7` D9, ADM-13 D5: whether run reports can arrive; alert:read or alert:write.
    ("GET",    "/api/alerts/status", Policy::RequiresAnyPermission(&["alert:read", "alert:write"])),
    // `BI-43` D1: signed in is the floor; the handler lists only rules the
    // caller owns, so no permission is needed to see (and, through
    // `DELETE /api/alerts`, remove) one's own chart alerts.
    ("GET",    "/api/alerts/mine",  Policy::RequiresAuth),
    // `BI-40` D1/D2: a signed-in person tests one rule they may manage. The
    // handler decides (the same shape as `POST /api/alerts`): 404 for a rule
    // they cannot see, 403 without `alert:write` on a rule that is not their
    // own chart alert. `/api/alerts/run` below is the scheduler's door and is
    // unchanged — `check_run_token` still guards it (D4 not weakened).
    ("POST",   "/api/alerts/test",  Policy::RequiresAuth),
    // ADM-13 review round 1, S3: GET /api/alerts/run is the scheduler's door
    // (the same handler as POST /api/alerts/run, guarded by check_run_token),
    // not a list; route policy is RequiresAuth as the floor.
    ("GET",    "/api/alerts/run",   Policy::RequiresAuth),
    ("POST",   "/api/alerts/run",  Policy::RequiresAuth),
];
