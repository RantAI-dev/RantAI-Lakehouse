//! Compile-time entries for the `connectors_uploads` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const CONNECTORS_UPLOADS_ENTRIES: [(&str, &str, Policy); 57] = [
    // ── Connectors: seeded Data Engineer permission `connector:manage`. ──
    ("GET",  "/api/connectors",             Policy::RequiresPermission("connector:manage")),
    // `ingest:read` (`0033_connector_ingest_spec.sql`'s grant) is a
    // STRICTLY NARROWER read-only permission than `connector:manage` --
    // the whole reason this is a separate route rather than a query param
    // on `/api/connectors` above (see `routes::mod::connectors_router`'s
    // comment). An `ingest:read`-only caller (the Dagster ingest service
    // identity, `dagster/dispar_orchestrate/ingest_factory.py`) must
    // never be able to call the base `/api/connectors` route.
    // SEC-16: who sees which rows is decided in the handler, not here: a
    // service identity and a `*:*` principal see every tenant's connectors,
    // anyone else only the active tenant's (none, if in no tenant).
    ("GET",  "/api/connectors/ingestible",  Policy::RequiresPermission("ingest:read")),
    // Gap fix (WS3 item 33): the creation wizard's connector-type list --
    // a small reference table feeding directly into `POST
    // /api/connectors` immediately below, which is `connector:manage`-
    // gated, not the narrower `ingest:read` scope minted only for the
    // Dagster ingest service identity.
    ("GET",  "/api/connectors/types",       Policy::RequiresPermission("connector:manage")),
    // SRC-12 part B: what the credential form may offer (the installation's
    // secret manager, and whether typing a value is allowed). Names no
    // address, sign-in or secret; read by whoever can set a credential.
    ("GET",  "/api/connectors/credential-settings", Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/connectors",             Policy::RequiresPermission("connector:manage")),
    ("GET",  "/api/connectors/{id}",        Policy::RequiresPermission("connector:manage")),
    // Was missing entirely while `routes::mod` registered `.delete(...)` on
    // this pattern, so `auth_gate` classified every DELETE as unclassified and
    // returned a hard 500 — the deny-by-default branch doing exactly its job,
    // on a route that was simply never added here. See
    // `tests/route_auth.rs::every_registered_route_has_a_policy_entry`.
    ("DELETE", "/api/connectors/{id}",      Policy::RequiresPermission("connector:manage")),
    // The console's edit page: name/direction/environment/residency/host.
    // Type, tenant, credential and dial each keep their own route.
    ("PATCH", "/api/connectors/{id}",       Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/connectors/{id}/test",   Policy::RequiresPermission("connector:manage")),
    // Same tier as `GET /api/connectors/{id}`: probe history is read-only
    // and carries nothing more sensitive than the `/test` route's own
    // result message already returns to this same permission.
    ("GET",  "/api/connectors/{id}/probe-history", Policy::RequiresPermission("connector:manage")),
    // Rewrites which credential reference the connector dials with next
    // (probe-first — see `routes::connectors::rotate_secret`'s doc
    // comment) — a MUTATING action over the same credential-adjacent
    // surface `/test` and `/discovery/{kind}` already gate on `connector:manage`,
    // not a new, narrower permission.
    ("PUT",  "/api/connectors/{id}/secret", Policy::RequiresPermission("connector:manage")),
    // ADR 0002 Addendum 4: the user-supplied credential write path — same
    // permission as every other connector mutation (probe-first too, see
    // `routes::connectors::set_credential`'s doc comment).
    ("PUT",  "/api/connectors/{id}/credential", Policy::RequiresPermission("connector:manage")),
    // `SRC-13` (D11): list and preview a source's tables, files, endpoints, topics
    // and collections, the same audience as the connection test. It replaced
    // `POST /api/connectors/{id}/discover` (WS3 item 14), which read a SQL
    // source's live schema with the same sensitivity as `/test` (a real,
    // credentialed connection to the connector's own target) and so gated on the
    // same permission; the console moved to these routes and that route is gone.
    // The tenant gate is the route layer.
    ("POST", "/api/connectors/{id}/discovery/{kind}", Policy::RequiresPermission("connector:manage")),
    ("GET",  "/api/connectors/{id}/discovery/{kind}", Policy::RequiresPermission("connector:manage")),
    // `ingest-spec` GET/PUT deliberately carry DIFFERENT permissions, unlike
    // every other connector route above: `connector:manage` is a broad
    // write-capable grant, and a read-only caller (Phase G's ingest
    // service identity, minted with only `ingest:read` — see
    // `0033_connector_ingest_spec.sql`) must never be handed it just to
    // read a `dial`. `PermissionSet::has` (`lakehouse-auth/src/
    // permissions.rs`) matches resource+action exactly, so `ingest:read`
    // and `connector:manage` are two independent grants — the seeded Data
    // Engineer role holds both (`0033`'s `UPDATE`), an ingest-only caller
    // holds only the first. See `tests/route_auth.rs` for the three-way
    // assertion this split requires.
    ("GET",  "/api/connectors/{id}/ingest-spec", Policy::RequiresPermission("ingest:read")),
    ("PUT",  "/api/connectors/{id}/ingest-spec", Policy::RequiresPermission("connector:manage")),
    // Launches a real Dagster run (or, for a cdc connector, only reports
    // why it can't) -- a MUTATING action, so `connector:manage`, not
    // `ingest:read`. The ingest:read-scoped Dagster ingest-schedule-
    // factory service identity (`main::bootstrap_ingest_run_service`) is
    // a READER of `/ingestible`/`ingest-spec`, it never calls this route
    // itself (WS3 item 29).
    ("POST", "/api/connectors/{id}/ingest/run", Policy::RequiresPermission("connector:manage")),
    // The connector's own ingest runs, read from Dagster: the same
    // audience as the per-table results (`/api/governance/ingest-runs`)
    // and the probe history above.
    // `SRC-8`: the orchestrator reports a source table's columns before it
    // loads the table and obeys the answer. `ingest:read` is the one
    // permission its ingest identity holds (`main::bootstrap_ingest_run_service`,
    // scoped to `ingest:read` ONLY); a user can hold it too (Data Engineer), so
    // the handler adds the `run_failed_event` check: a service identity or an
    // unrestricted administrator only. No new permission was invented.
    ("POST", "/api/connectors/{id}/schema-observations", Policy::RequiresPermission("ingest:read")),
    // `SRC-8` decision D2: the orchestrator reports tables that appeared in a
    // schema the connector loads from (policy `apply_all` only). Same gate and
    // the same handler-side service check as the route above.
    ("POST", "/api/connectors/{id}/schema-observations/tables", Policy::RequiresPermission("ingest:read")),
    // `SRC-11`: the run history, a run's log (JSON or a text download) and
    // Resume, for a person (decision D8); the tenant gate is the route layer.
    // Resume lifts only the pause an auto-disable set.
    ("GET",  "/api/connectors/{id}/runs", Policy::RequiresPermission("connector:manage")),
    ("GET",  "/api/connectors/{id}/runs/{runId}/log", Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/connectors/{id}/resume", Policy::RequiresPermission("connector:manage")),
    // `SRC-4` slice 2: a person's pause (resume above lifts it), and a change-capture
    // connector's state in Kafka Connect; same permission and tenant gate.
    ("POST", "/api/connectors/{id}/pause", Policy::RequiresPermission("connector:manage")),
    ("GET",  "/api/connectors/{id}/change-capture", Policy::RequiresPermission("connector:manage")),
    // `SRC-55`: start a failed capture again; same permission and tenant gate.
    ("POST", "/api/connectors/{id}/change-capture/restart", Policy::RequiresPermission("connector:manage")),
    // `SRC-4` slice 4: a person sets the lag a change-capture connector may have
    // before it alerts; the orchestrator posts each table's backlog and last
    // applied change. `ingest:read` is the one permission its service identity
    // holds and a user can hold it too (Data Engineer), so the handler adds
    // `schema_changes::require_orchestrator`, as the run reports do.
    ("PUT",  "/api/connectors/{id}/lag-limit", Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/connectors/{id}/capture/observations", Policy::RequiresPermission("ingest:read")),
    // `SRC-11`: the orchestrator reports a run's start, each attempt, a line of
    // the closed log list, and the run's end. `ingest:read`, the one
    // permission its service identity holds; a user can hold it too (Data
    // Engineer), so each handler adds `schema_changes::require_orchestrator`
    // (a service identity or an unrestricted administrator only), as the two
    // `schema-observations` routes above do.
    ("POST", "/api/connectors/{id}/run-reports", Policy::RequiresPermission("ingest:read")),
    ("POST", "/api/connectors/{id}/run-reports/{runId}/attempts", Policy::RequiresPermission("ingest:read")),
    ("POST", "/api/connectors/{id}/run-reports/{runId}/log", Policy::RequiresPermission("ingest:read")),
    ("POST", "/api/connectors/{id}/run-reports/{runId}/end", Policy::RequiresPermission("ingest:read")),
    // `SRC-13`: the orchestrator posts the answer to a discovery request it was
    // launched for. `ingest:read` is the one permission its service identity
    // holds; a user can hold it too (Data Engineer), so the handler adds
    // `schema_changes::require_orchestrator`, as the run reports above do.
    ("POST", "/api/connectors/{id}/discovery-results", Policy::RequiresPermission("ingest:read")),
    // `SRC-12` part C: signing a REST connector in with `OAuth2`. A person
    // reads the sign-in status, starts a sign-in and signs out; the tenant gate
    // is the route layer.
    ("GET",  "/api/connectors/{id}/oauth", Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/connectors/{id}/oauth/start", Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/connectors/{id}/oauth/sign-out", Policy::RequiresPermission("connector:manage")),
    // The provider's redirect carries the person's session cookie and nothing
    // else, so it needs a signed-in user and no more here: it names no connector.
    // The handler consumes the one-time `state`, then requires that user to be
    // the one who started the sign-in, to belong to the connector's tenant and to
    // hold `connector:manage` (tests/connector_oauth_flow.rs).
    ("GET",  "/api/connectors/oauth/callback", Policy::RequiresAuth),
    // The orchestrator reports a refresh token the provider rotated.
    // `ingest:read` is the one permission its service identity holds; a user can
    // hold it too (Data Engineer), so the handler adds
    // `schema_changes::require_orchestrator`, as the run reports do.
    ("POST", "/api/connectors/{id}/oauth/refresh-token", Policy::RequiresPermission("ingest:read")),
    // A person reads what changed at the source and approves what waits
    // (`SRC-8` decision D6). The tenant gate is the route layer.
    ("GET",  "/api/connectors/{id}/schema-changes", Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/connectors/{id}/schema-changes/approve", Policy::RequiresPermission("connector:manage")),
    // The tenant-assignment route. `identity:
    // write`, not `connector:manage` — this is a governance decision about
    // WHO may see the row, the same permission every other tenant-
    // membership write already requires (`POST /api/identity/tenants`
    // above), not the broader "operate this connector" grant. Held today
    // only by Platform Admin's `*:*` (`0002_seed_identity.sql`).
    ("PUT", "/api/connectors/{id}/tenant", Policy::RequiresPermission("identity:write")),

    // ── Uploaded files (ADR 0014, decision 6): the existing
    //    `connector:manage`, no new permission and no role grant — bringing a
    //    file in is the same authority as defining a source. Every
    //    `/api/uploads/{id}*` route additionally answers 404 for an upload
    //    outside the caller's tenants (`routes::uploads::
    //    require_upload_in_tenants`, mounted in `routes::uploads_router`), so
    //    this permission alone never reaches another tenant's files. ───────
    ("GET",  "/api/uploads",                 Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/uploads",                 Policy::RequiresPermission("connector:manage")),
    ("GET",  "/api/uploads/{id}",            Policy::RequiresPermission("connector:manage")),
    ("DELETE", "/api/uploads/{id}",          Policy::RequiresPermission("connector:manage")),
    ("GET",  "/api/uploads/{id}/preview",    Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/uploads/{id}/ingest",     Policy::RequiresPermission("connector:manage")),
    // DATA-18: the values of the sample that do not fit a column list.
    ("POST", "/api/uploads/{id}/check",      Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/uploads/{id}/compare",    Policy::RequiresPermission("connector:manage")),
    // DATA-17: chunked upload. The session route belongs to no upload yet;
    // the three `{id}` routes also answer 404 outside the caller's tenants.
    ("POST", "/api/uploads/sessions",        Policy::RequiresPermission("connector:manage")),
    ("PUT",  "/api/uploads/{id}/parts/{n}",  Policy::RequiresPermission("connector:manage")),
    ("GET",  "/api/uploads/{id}/parts",      Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/uploads/{id}/complete",   Policy::RequiresPermission("connector:manage")),
    // DATA-35 decision 4: folders for uploaded files, the same permission as the
    // uploads they group. Tenant scope is the store's (`upload_folders`, SEC-16).
    ("GET",  "/api/uploads/folders",         Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/uploads/folders",         Policy::RequiresPermission("connector:manage")),
    ("PATCH", "/api/uploads/folders/{id}",   Policy::RequiresPermission("connector:manage")),
    ("DELETE", "/api/uploads/folders/{id}",  Policy::RequiresPermission("connector:manage")),
    ("POST", "/api/uploads/move",            Policy::RequiresPermission("connector:manage")),
];
