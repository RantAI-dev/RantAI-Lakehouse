//! Compile-time entries for the `catalog_lakehouse` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const CATALOG_LAKEHOUSE_ENTRIES: [(&str, &str, Policy); 30] = [
    // ── Catalog: seeded Analyst permission `catalog:read`. ───────────────
    ("GET", "/api/catalog",       Policy::RequiresPermission("catalog:read")),
    ("GET", "/api/catalog/query", Policy::RequiresPermission("catalog:read")),
    // The handler admits `catalog:read`, or a person's `query:read` grant made
    // from exactly this asset (the grant opens that table and nothing else),
    // and refuses everyone else with the same 403 the gate used to answer
    // (`catalog::ensure_may_open_asset`; `GOV-11`, `DEC-20`). The table cannot
    // express "this permission, or a grant on this id": `RequiresAnyPermission`
    // with both would be untrue, because `query:read` alone is not enough
    // (`tests/route_auth.rs` asserts each permission of such a row passes
    // alone). `RequiresAuth` with the level resolved in the handler is the
    // pattern the dashboard read routes already use.
    ("GET", "/api/catalog/{id}",  Policy::RequiresAuth),
    // Column profile: aggregates over the asset's rows (a `max` IS a value),
    // so it needs the same `query:read` as running that SELECT yourself —
    // and goes through the same policy rewrite (`routes::catalog_profile`).
    ("GET", "/api/catalog/{id}/profile", Policy::RequiresPermission("query:read")),
    // More sample rows than the detail body carries: rows are data.
    ("GET", "/api/catalog/{id}/sample", Policy::RequiresPermission("query:read")),

    // ── Catalog annotations (WS2 §13): console-only owner/steward/tags/
    //    description. PUT reuses the already-seeded `catalog:write`
    //    permission (Data Engineer role, 0002_seed_identity.sql) — no new
    //    permission string, no grant migration (WS2 plan review W8). ─────
    ("GET", "/api/catalog/{id}/annotation", Policy::RequiresPermission("catalog:read")),
    ("PUT", "/api/catalog/{id}/annotation", Policy::RequiresPermission("catalog:write")),
    // DATA-12 D1: the certified / deprecated mark is its own write, behind
    // `governance:write`, so a `catalog:write` holder who edits the details
    // cannot vouch for a table.
    ("PUT", "/api/catalog/{id}/certification", Policy::RequiresPermission("governance:write")),

    // ── Semantic layer (AI-16): plain-words descriptions of tables and
    //    columns, read by the Copilot's DATA MAP. The same two permissions
    //    as the annotations above. ───────────────────────────────────────
    ("GET", "/api/semantic", Policy::RequiresPermission("catalog:read")),
    ("GET", "/api/semantic/{asset}", Policy::RequiresPermission("catalog:read")),
    ("PUT", "/api/semantic/{asset}", Policy::RequiresPermission("catalog:write")),

    // ── Access requests (WS7 item E2/E3): anyone who can see a catalog
    //    entry may request more access to it; `access:approve` (minted by
    //    migration 0040, held only by Governance Admin) is a distinct
    //    governance authority from `agent:approve` that decides it. ───────
    ("POST", "/api/catalog/{id}/access-request",         Policy::RequiresPermission("catalog:read")),
    ("POST", "/api/catalog/access-requests/{id}/decide", Policy::RequiresPermission("access:approve")),
    // DATA-15 F3: grant and revoke from the asset's page. The same
    // authority as deciding a request, and no weaker: listing shows who
    // holds what, so it is not `catalog:read`.
    ("GET", "/api/catalog/{id}/grants",                  Policy::RequiresPermission("access:approve")),
    ("POST", "/api/catalog/{id}/grants",                 Policy::RequiresPermission("access:approve")),
    ("DELETE", "/api/catalog/{id}/grants/{grant_id}",    Policy::RequiresPermission("access:approve")),

    // DATA-15 F4: whether a dropped table can come back (anyone who can see
    // the asset), and bringing it back (a governance decision, like the
    // certification mark and unlike an edit of the details).
    ("GET", "/api/catalog/{id}/restore",                 Policy::RequiresPermission("catalog:read")),
    ("POST", "/api/catalog/{id}/restore",                Policy::RequiresPermission("governance:write")),

    // DATA-55 (QA `LH-DATA-15-06`, `TC-1731`): dropping a table a file upload
    // made. The permission is `governance:write` *(proposed, not yet signed,
    // D6)*: it is the one the signed decision gives the restore, so whoever is
    // offered Drop table is also offered Restore on the same page.
    ("GET", "/api/catalog/{id}/drop",                    Policy::RequiresPermission("governance:write")),
    ("POST", "/api/catalog/{id}/drop",                   Policy::RequiresPermission("governance:write")),
    // The list of dropped tables is `catalog:read`, like the restore's status
    // read: it shows what can be restored, and restoring needs more.
    ("GET", "/api/catalog/dropped/tables",               Policy::RequiresPermission("catalog:read")),

    // ── Lakehouse (WS2 §4): the read-only Iceberg warehouse/namespace/
    //    table surface, gated by the same seeded `catalog:read` permission
    //    as the dataset registry above. ────────────────────────────────────
    ("GET", "/api/lakehouse/warehouses",                      Policy::RequiresPermission("catalog:read")),
    ("GET", "/api/lakehouse/namespaces",                      Policy::RequiresPermission("catalog:read")),
    ("GET", "/api/lakehouse/tables",                          Policy::RequiresPermission("catalog:read")),
    ("GET", "/api/lakehouse/tables/{ns}/{table}",             Policy::RequiresPermission("catalog:read")),
    ("GET", "/api/lakehouse/tables/{ns}/{table}/maintenance", Policy::RequiresPermission("catalog:read")),
    ("POST", "/api/lakehouse/tables/{ns}/{table}/maintenance", Policy::RequiresPermission("governance:write")),
    ("GET", "/api/lakehouse/capacity",                        Policy::RequiresPermission("catalog:read")),
    // OPS-21: measured small-file counts feed a warning on the table page
    // and on System status. The list is scoped to the caller's tenant/roles
    // in the handler, so the same `catalog:read` floor as the table listing
    // applies here too.
    ("GET", "/api/lakehouse/compaction-status",               Policy::RequiresPermission("catalog:read")),
    ("GET", "/api/lakehouse/maintenance-policies",            Policy::RequiresAuth),
];
