//! Compile-time entries for the `dashboards_bi` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const DASHBOARDS_BI_ENTRIES: [(&str, &str, Policy); 96] = [
    // ── Dashboard: seeded Dashboard Viewer permission `dashboard:read`.
    //    `dashboard:write` is the natural write counterpart — see module
    //    doc comment for why it's grounded despite no role being granted
    //    it in the seed (Platform Admin's `*:*` still satisfies it).
    //
    //    BI-19 part B1 (plan D8): the READ routes a person needs to see a
    //    dashboard are `RequiresAuth` with a handler guard ("auth-only router
    //    gate, stricter handler guard", as `/api/alerts/run`). Somebody can be
    //    given one dashboard without holding `dashboard:read`, so the router
    //    cannot ask for it; every handler below calls
    //    `routes::dashboard_access::viewer_for` (or `require_entitled` for the
    //    catalog reads that need no dashboard), which refuses a caller who
    //    holds neither `dashboard:read` nor a rule naming them or one of their
    //    roles with the same 403 as before, and otherwise shows only what the
    //    rules give. Each moved row is asserted both ways in
    //    `tests/route_auth.rs` (no rule: 403; a rule: past the guard).
    //
    //    BI-19 part B2 (plan D8): the WRITE routes below are `RequiresAuth`
    //    too. A person can edit or manage one dashboard through a rule without
    //    holding `dashboard:write`, so the router cannot ask for it; each
    //    handler calls `routes::dashboard_access::scope_for_write` and checks
    //    the caller's resolved LEVEL on the dashboard or folder it touches:
    //    `edit` for changing it, `manage` for sharing, the public link, embed,
    //    moving and deleting it. 404 for what the caller cannot see, 403 for
    //    what they see and may not do; a caller with neither a starting point
    //    nor a rule gets the 403 they got. The catalog writes (calculated
    //    fields, hierarchies, parameters, metrics, SQL sources) belong to no
    //    dashboard and keep their own global permission. ──────────────────
    ("GET",    "/api/dashboard",              Policy::RequiresAuth),
    ("GET",    "/api/dashboard/specs",        Policy::RequiresAuth),
    // BI-19 B1 review R2/R9: a drill goes through the resolved viewer; any other
    // preview needs the right to author a chart (`SEC-104` / `LH-BI-58-04`),
    // checked in the handler.
    ("POST",   "/api/dashboard/specs/preview", Policy::RequiresAuth),
    ("POST",   "/api/dashboard/specs",        Policy::RequiresAuth),
    ("PUT",    "/api/dashboard/specs",        Policy::RequiresAuth),
    ("DELETE", "/api/dashboard/specs",        Policy::RequiresAuth),
    ("GET",    "/api/dashboard/boards",       Policy::RequiresAuth),
    ("POST",   "/api/dashboard/boards",       Policy::RequiresAuth),
    ("PUT",    "/api/dashboard/boards",       Policy::RequiresAuth),
    ("DELETE", "/api/dashboard/boards",       Policy::RequiresAuth),
    // Dashboard folders (plan §4): filing dashboards is editing them (`edit` on the
    // folder; moving or deleting one is `manage`, in the handler).
    ("GET",    "/api/dashboard/folders",      Policy::RequiresAuth),
    ("POST",   "/api/dashboard/folders",      Policy::RequiresAuth),
    ("PUT",    "/api/dashboard/folders",      Policy::RequiresAuth),
    ("DELETE", "/api/dashboard/folders",      Policy::RequiresAuth),
    // BI-18 part C, part 2: the personal space is created on first use (writing
    // is what makes a dashboard to put in it); history and the trash are read
    // with the dashboard, and going back or restoring edit it, so they need the
    // permission that edits and deletes. Favourites and recent items are the
    // caller's own preferences, never an edit of a dashboard: `dashboard:read`.
    ("POST",   "/api/dashboard/personal",        Policy::RequiresPermission("dashboard:write")),
    ("GET",    "/api/dashboard/versions",        Policy::RequiresAuth),
    ("POST",   "/api/dashboard/versions/revert", Policy::RequiresAuth),
    // BI-19 B1 review R9: the handler resolves the viewer (403 for a caller with
    // neither `dashboard:read` nor a rule), so a rule-only person can open Trash.
    ("GET",    "/api/dashboard/trash",           Policy::RequiresAuth),
    ("POST",   "/api/dashboard/trash/restore",   Policy::RequiresAuth),
    ("GET",    "/api/dashboard/shortcuts",       Policy::RequiresAuth),
    ("PUT",    "/api/dashboard/favourites",      Policy::RequiresAuth),
    ("POST",   "/api/dashboard/recent",          Policy::RequiresAuth),
    ("GET",    "/api/dashboard/search",          Policy::RequiresAuth),
    // Dashboard SQL sources: listing is a read; authoring and previewing
    // arbitrary SQL is its own permission, separate from dashboard:write
    // (plan §1, the Metabase "native query" split).
    ("GET",    "/api/dashboard/sources",      Policy::RequiresAuth),
    ("POST",   "/api/dashboard/sources",      Policy::RequiresPermission("dashboard:sql")),
    ("PUT",    "/api/dashboard/sources",      Policy::RequiresPermission("dashboard:sql")),
    ("DELETE", "/api/dashboard/sources",      Policy::RequiresPermission("dashboard:sql")),
    ("POST",   "/api/dashboard/sources/preview", Policy::RequiresPermission("dashboard:sql")),
    // BI-8: calculated fields. Validate and the function catalog only read
    // (a source's column list, a fixed table); saving needs the same
    // permission as saving a chart.
    ("GET",    "/api/dashboard/calc-fields",          Policy::RequiresAuth),
    ("POST",   "/api/dashboard/calc-fields",          Policy::RequiresPermission("dashboard:write")),
    ("PUT",    "/api/dashboard/calc-fields",          Policy::RequiresPermission("dashboard:write")),
    ("DELETE", "/api/dashboard/calc-fields",          Policy::RequiresPermission("dashboard:write")),
    ("POST",   "/api/dashboard/calc-fields/validate", Policy::RequiresPermission("dashboard:read")),
    ("GET",    "/api/dashboard/calc-fields/functions", Policy::RequiresPermission("dashboard:read")),
    // BI-2: metrics and segments. Using one needs only the dashboard; defining
    // or changing one is its own permission, `metric:write` (see the module doc).
    ("GET",    "/api/dashboard/metrics",              Policy::RequiresAuth),
    ("POST",   "/api/dashboard/metrics",              Policy::RequiresPermission("metric:write")),
    ("PUT",    "/api/dashboard/metrics",              Policy::RequiresPermission("metric:write")),
    ("DELETE", "/api/dashboard/metrics",              Policy::RequiresPermission("metric:write")),
    ("POST",   "/api/dashboard/metrics/validate",     Policy::RequiresPermission("dashboard:read")),
    ("GET",    "/api/dashboard/metrics/{id}/usage",   Policy::RequiresPermission("dashboard:read")),
    ("GET",    "/api/dashboard/segments",             Policy::RequiresAuth),
    ("POST",   "/api/dashboard/segments",             Policy::RequiresPermission("metric:write")),
    ("PUT",    "/api/dashboard/segments",             Policy::RequiresPermission("metric:write")),
    ("DELETE", "/api/dashboard/segments",             Policy::RequiresPermission("metric:write")),
    ("GET",    "/api/dashboard/fields",       Policy::RequiresAuth),
    // BI-7: join suggestions read column metadata only, like `fields`.
    ("GET",    "/api/dashboard/join-suggestions", Policy::RequiresAuth),
    ("GET",    "/api/dashboard/hierarchies",      Policy::RequiresAuth),
    ("POST",   "/api/dashboard/hierarchies",      Policy::RequiresPermission("dashboard:write")),
    ("PUT",    "/api/dashboard/hierarchies",      Policy::RequiresPermission("dashboard:write")),
    ("DELETE", "/api/dashboard/hierarchies",      Policy::RequiresPermission("dashboard:write")),
    // BI-11: parameters are read with the dashboard and defined, changed and
    // deleted with `dashboard:write`; a viewer's value is a request parameter,
    // not a write.
    ("GET",    "/api/dashboard/params",           Policy::RequiresAuth),
    ("POST",   "/api/dashboard/params",           Policy::RequiresPermission("dashboard:write")),
    ("PUT",    "/api/dashboard/params",           Policy::RequiresPermission("dashboard:write")),
    ("DELETE", "/api/dashboard/params",           Policy::RequiresPermission("dashboard:write")),
    ("GET",    "/api/dashboard/records",      Policy::RequiresAuth),
    ("GET",    "/api/dashboard/values",       Policy::RequiresAuth),
    ("GET",    "/api/dashboard/export",       Policy::RequiresAuth),
    // BI-19 part D (plan D14): the floor is "signed in"; each handler asks for
    // `edit` somewhere and `edit` on the folder the dashboard is filed in, as
    // `POST /api/dashboard/boards` does (route_auth asserts both ways).
    ("POST",   "/api/dashboard/import/preview", Policy::RequiresAuth),
    ("POST",   "/api/dashboard/import",       Policy::RequiresAuth),
    // BI-16 part A (T8): the whole result of a raw table as CSV. Same
    // permission as seeing the tile; every export is audited.
    ("GET",    "/api/dashboard/table-export", Policy::RequiresAuth),
    // BI-1 (D6): any chart's data as Excel or CSV. Same permission as seeing
    // the tile, narrowed by the roles an administrator switched off from
    // downloading (checked in the handler, D7); every download is audited.
    ("GET",    "/api/dashboard/chart-export", Policy::RequiresAuth),
    // BI-72 (D3): whether a web-page card's site refuses to be framed. Answers
    // only for an address on the content sites; `dashboard:read`.
    ("GET",    "/api/dashboard/frame-check",  Policy::RequiresPermission("dashboard:read")),
    // BI-1 (D5): a dashboard as a PDF. `dashboard:read`, narrowed by the roles
    // switched off from downloading (D7), audited before the file is sent.
    ("GET",    "/api/dashboard/export/pdf",   Policy::RequiresAuth),
    // BI-18 part D (T1, feature R2): reports live in dashboard folders. Reading
    // is "signed in" at the router and `dashboard:read` or a rule in the handler
    // (`viewer_for`), like a dashboard; writing needs `dashboard:write` here
    // (`BI-18D-AC8`) and `edit` on the folder in the handler (`manage` to move
    // one out or delete it).
    ("GET",    "/api/dashboard/reports",      Policy::RequiresAuth),
    ("POST",   "/api/dashboard/reports",      Policy::RequiresPermission("dashboard:write")),
    ("GET",    "/api/dashboard/reports/{id}", Policy::RequiresAuth),
    ("PUT",    "/api/dashboard/reports/{id}", Policy::RequiresPermission("dashboard:write")),
    ("DELETE", "/api/dashboard/reports/{id}", Policy::RequiresPermission("dashboard:write")),
    // BI-18 part D (T2, R3): a report as a PDF, like `GET /api/dashboard/export/pdf`:
    // read access and the download switch, checked in the handler, audited.
    ("GET",    "/api/dashboard/reports/{id}/pdf", Policy::RequiresAuth),
    // BI-18 part D (T3, feature T4): saving a template, listing them, starting a
    // dashboard from one and deleting one all need `dashboard:write`; starting
    // also needs `edit` on the folder, in the handler.
    ("GET",    "/api/dashboard/templates",          Policy::RequiresPermission("dashboard:write")),
    ("POST",   "/api/dashboard/templates",          Policy::RequiresPermission("dashboard:write")),
    ("DELETE", "/api/dashboard/templates/{id}",     Policy::RequiresPermission("dashboard:write")),
    ("POST",   "/api/dashboard/templates/{id}/use", Policy::RequiresPermission("dashboard:write")),
    // BI-19 B2: the Share dialog's embed state and sample token: `manage` on the
    // dashboard, in the handler.
    ("GET",    "/api/dashboard/embed-info",   Policy::RequiresAuth),
    // RPT-1 (D7): scheduled reports. `dashboard:read` gets past the gate; the
    // handlers then require the download right to create, and the owner or an
    // administrator (`settings:write`) to read, change, pause, send or delete.
    ("GET",    "/api/reports/subscriptions",  Policy::RequiresPermission("dashboard:read")),
    ("POST",   "/api/reports/subscriptions",  Policy::RequiresPermission("dashboard:read")),
    ("GET",    "/api/reports/subscriptions/{id}", Policy::RequiresPermission("dashboard:read")),
    ("PUT",    "/api/reports/subscriptions/{id}", Policy::RequiresPermission("dashboard:read")),
    ("DELETE", "/api/reports/subscriptions/{id}", Policy::RequiresPermission("dashboard:read")),
    ("POST",   "/api/reports/subscriptions/{id}/send", Policy::RequiresPermission("dashboard:read")),
    ("GET",    "/api/reports/subscriptions/{id}/deliveries", Policy::RequiresPermission("dashboard:read")),
    // BI-19 B2 (D10): also the People panel's picker (`roles=1`), for somebody who
    // manages a dashboard through a rule alone; the handler asks `dashboard:read`
    // and the download right for the report picker, as the router did.
    ("GET",    "/api/reports/recipients",     Policy::RequiresAuth),
    // SEC-12: withdrawing a token changes who can read the dashboard, so it
    // is a `manage` write, like the embed toggle on `PUT /api/dashboard/boards`.
    ("POST",   "/api/dashboard/embed-revoke", Policy::RequiresAuth),
    // BI-26 (D8): which filters an embed viewer sees, changes or never sees is
    // what a viewer may do, so it is a write (`manage` on the dashboard, checked
    // in the handler since `BI-19` part B2, feature decision 11).
    ("PUT",    "/api/dashboard/embed-settings", Policy::RequiresAuth),
    // BI-19 part B1 (D10): the permissions of a dashboard or folder. "Signed in"
    // at the router and "manage on the item" in the handler
    // (`dashboard_access::managed_subject`), because a person can manage one
    // dashboard by a rule without holding `dashboard:write`; somebody with
    // neither `dashboard:read` nor a rule gets 403 there.
    ("GET",    "/api/dashboard/access",       Policy::RequiresAuth),
    ("PUT",    "/api/dashboard/access",       Policy::RequiresAuth),
    // The move dialog's "who gains and who loses access" (feature B7): manage
    // on the dashboard, in the handler, like the access routes.
    ("GET",    "/api/dashboard/access-preview", Policy::RequiresAuth),
    // BI-19 part A (D5), B2: making, changing and ending a dashboard's public link
    // changes who can read it, so all three need `manage` on the dashboard (reading
    // its state too: the response carries the link's token), checked in the
    // handler (`public_links::managed_board`).
    ("GET",    "/api/dashboard/public-link",  Policy::RequiresAuth),
    ("PUT",    "/api/dashboard/public-link",  Policy::RequiresAuth),
    ("DELETE", "/api/dashboard/public-link",  Policy::RequiresAuth),
    // BI-19 part E (D15): comments are as visible as their dashboard. The floor is
    // "signed in" because a person who holds only a rule on one dashboard (no
    // `dashboard:read`) may comment on it; `view` (and author or `manage` for a
    // delete) is checked in the handler (`dashboard_comments::target_for`).
    ("GET",    "/api/dashboard/comments",              Policy::RequiresAuth),
    ("POST",   "/api/dashboard/comments",              Policy::RequiresAuth),
    ("GET",    "/api/dashboard/comments/people",       Policy::RequiresAuth),
    ("POST",   "/api/dashboard/comments/mentions/read", Policy::RequiresAuth),
    ("PUT",    "/api/dashboard/comments/{id}",         Policy::RequiresAuth),
    ("DELETE", "/api/dashboard/comments/{id}",         Policy::RequiresAuth),
];
