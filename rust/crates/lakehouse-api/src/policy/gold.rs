//! Compile-time entries for the `gold` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const GOLD_ENTRIES: [(&str, &str, Policy); 9] = [
    // ── Gold export (ADR 0010, Rust/Phase-P6-only — no TypeScript route to
    //    port): the WRITE still has the "floor" shape of `/api/alerts/run`
    //    — `RequiresAuth` here, PLUS `routes::gold::check_export_token`'s
    //    own stricter D4 guard inside the handler (shared-token match, or
    //    a service-identity principal when `GOLD_EXPORT_RUN_TOKEN` is
    //    unset). The GETs are SEC-66's dedicated read grant: a signed-in
    //    user without `gold:read` must not read an export by address.
    //    `gold:export` also passes them — it is the strictly wider grant
    //    and its holders (custom roles, service identities) must not lose
    //    a read they had before the permission existed. The token and
    //    service-identity paths stay intact: `gold-export-scheduler` is
    //    seeded with `gold:read` (see `lib.rs`) and the handler's token
    //    branch is unchanged. ────────────────────────────────────────────
    ("GET",  "/api/gold/export/{mart}",  Policy::RequiresAnyPermission(&["gold:read", "gold:export"])),
    ("POST", "/api/gold/export/{mart}",  Policy::RequiresAuth),
    // DATA-66 D10: the authored pipeline's after-write ask. The same pair
    // as the export WRITE — `RequiresAuth` floor plus `check_export_token`
    // in the handler — which is what the pipeline's own credentials clear.
    ("POST", "/api/gold/export/{mart}/after-write", Policy::RequiresAuth),
    // History (WS6 item 3): the same read grant as read-back — row counts
    // and run timing, not public data.
    ("GET",  "/api/gold/exports",        Policy::RequiresAnyPermission(&["gold:read", "gold:export"])),
    // Consumers (WS6 item 4): an honest supported:false stub — no
    // ClickHouse/Iceberg/Trino data is ever returned, but the route stays
    // permission-gated (not public) to match every other gold GET.
    ("GET",  "/api/gold/export/{mart}/consumers", Policy::RequiresAnyPermission(&["gold:read", "gold:export"])),

    // DATA-1 — per-mart publish-to-Iceberg switches. `publications` is
    // what the scheduler reads (same SEC-66 read grant PLUS
    // `check_export_token` in the handler); the detail GET is read-only
    // state for the asset page (`canEdit` reports — never implies — the
    // `gold:export` permission); the PUT is the one WRITE, floored at the
    // existing `gold:export` permission so whoever may trigger an export
    // by hand is exactly who may switch automatic publishing on.
    // Switching off flips a flag only; no route under /api/gold ever
    // drops Iceberg data.
    ("GET", "/api/gold/publications",              Policy::RequiresAnyPermission(&["gold:read", "gold:export"])),
    // DATA-66 D10: the watcher's due list. The same SEC-66 read grant as
    // `publications` PLUS `check_export_token` in the handler, which is
    // what admits the scheduler's service identity and shared token.
    ("GET", "/api/gold/sync-due",                  Policy::RequiresAnyPermission(&["gold:read", "gold:export"])),
    ("GET",  "/api/gold/export/{mart}/publication", Policy::RequiresAnyPermission(&["gold:read", "gold:export"])),
    ("PUT",  "/api/gold/export/{mart}/publication", Policy::RequiresPermission("gold:export")),
];
