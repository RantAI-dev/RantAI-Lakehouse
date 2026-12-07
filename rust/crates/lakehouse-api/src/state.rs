//! Shared application state, threaded into every axum handler via
//! [`axum::extract::State`].

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use lakehouse_auth::openfga::LakekeeperAdminClient;
use lakehouse_auth::throttle::ThrottlePolicy;
use lakehouse_auth::{
    LocalPasswordAuthenticator, Secret, ServiceTokenAuthenticator, SessionAuthenticator,
};
use lakehouse_clickhouse::ChClient;
use lakehouse_core::secret::{
    AllowlistedSecretResolver, DynSecretResolver, EnvSecretResolver, FileSecretResolver,
    SecretError, SecretFailure, SecretResolver, SecretValue,
};
use lakehouse_dagster::DgClient;
use lakehouse_iceberg::IcebergClient;
use lakehouse_store::PgPool;
use lakehouse_trino::{TrinoClient, TrinoConfig};
use tokio::sync::RwLock;

use crate::bronze_stats_cache::BronzeStatsCache;
use crate::catalog_search_cache::SearchSnapshotCache;
use crate::config::Config;
use crate::connector_secret_store::{ConnectorSecretStore, SharedKeyring};
use crate::gold_lock::MartLocks;
use crate::routes::ai::data_map::DataMapCache;
use crate::secret_crypto::{CryptoError, Keyring, MANAGED_FILE_PREFIX};
use crate::secret_manager::{ManagerResolver, SecretManagerKind, SecretManagerSettings};
use crate::upload_convert::ConversionRunner;
use crate::upload_limits::ReceiveLimiter;

/// The three [`lakehouse_auth::Authenticator`]s this service configures,
/// bundled together so [`AppState::auth`] can stay a single `Option` field
/// mirroring [`AppState::pg`]'s "no Postgres, no Phase 2" pattern — auth
/// cannot function without Postgres either, since every identity, session,
/// and service-credential row lives there.
///
/// Task 3.5 added exactly what this doc comment always said it would: one
/// more field ([`Self::oidc`]) and one more branch in
/// `crate::auth::AuthenticatedPrincipal`'s bearer-token loop — no change to
/// [`AppState`] itself, [`crate::auth`]'s [`AuthenticatedPrincipal`] type,
/// or any handler. See this task's final report for the complete
/// "what actually had to change" accounting.
#[derive(Clone)]
pub struct AuthState {
    /// Verifies `{ email, password }` against `auth_identity` — used only
    /// by `POST /api/auth/login`.
    pub local: Arc<LocalPasswordAuthenticator>,
    /// Verifies the opaque session cookie.
    pub session: Arc<SessionAuthenticator>,
    /// Verifies the opaque `Authorization: Bearer` service token.
    pub service: Arc<ServiceTokenAuthenticator>,
}

/// What a process has learned about its application database since it
/// started (`OPS-4`, `GOV-1`).
///
/// One struct behind one `Arc`, not one field per fact: a new field in
/// [`AppState`] grows every future that holds a copy of the state, and
/// `routes::ai::chat` and its streaming twin already sit at clippy's
/// 16384-byte limit for a future (`large_futures`, in the unit-test build,
/// whose [`AppState`] also carries the two test seams), so one more pointer
/// there is a lint failure in a file the assistant's team owns.
#[derive(Debug, Default)]
pub struct DatabaseStatus {
    /// Whether the start-up step has confirmed the application database is
    /// usable at this build's schema version (`OPS-4`, `main::
    /// bring_database_up`). Starts `false`: nothing has proven the schema
    /// yet, so `GET /health` reports the database as unavailable until
    /// migrations applied or a later retry succeeded (fail closed,
    /// AGENTS.md principle 3).
    ///
    /// Not a live probe: this is the last answer the start-up step or its
    /// retry loop gave, so a database lost AFTER boot keeps answering
    /// `ok` here until the process restarts. A per-request probe would
    /// have to be a bounded `SELECT 1` on its own short timeout — `GET
    /// /health` is polled by the ops gates, and a probe that waits on a
    /// dead database's default 30 s acquire timeout would stall them.
    /// `docs/OPERATIONS.md` records that limit.
    pub ready: AtomicBool,
    /// How many audit rows could not be written since this process started
    /// (`GOV-1`, feature page Decision 4): the change they record stood, the
    /// row did not. Counted by [`crate::audit_coverage::record_best_effort`];
    /// it starts at zero on every start and says nothing about earlier runs.
    pub audit_write_failures: AtomicU64,
}

/// State shared across all route handlers.
///
/// Cheap to clone: every field is behind an [`Arc`]. `lakehouse-clickhouse`
/// doesn't derive `Clone` on [`ChClient`] itself (it holds a pooled
/// `reqwest::Client` but isn't `Clone` at the type level), so it's wrapped
/// here rather than modifying that crate. Later tasks add more clients here
/// (LLM, ...); keep every addition similarly cheap to clone.
#[derive(Clone)]
pub struct AppState {
    /// Resolved application configuration. Read by the `/api/alerts/run`
    /// handler (`ALERTS_RUN_TOKEN`, `SMTP_*`).
    pub config: Arc<Config>,
    /// `ClickHouse` HTTP client.
    pub clickhouse: Arc<ChClient>,
    /// `Dagster` `GraphQL` client.
    pub dagster: Arc<DgClient>,
    /// Single-flight, debounced `Dagster` code-location reloader (`BLD-23`,
    /// `LH-EXTRA-16`). Every pipeline write and background drift reconciler
    /// routes reloads through here rather than calling
    /// [`DgClient::reload_location`] directly.
    pub orchestrator_reloader: crate::orchestrator_reloader::OrchestratorReloader,
    /// `OpenAI`-compatible chat-completions client.
    ///
    /// Swappable (`ADM-9`): the resolver in `crate::runtime_settings`
    /// rebuilds it when the effective provider settings change, so a save in
    /// the console takes effect on the next message with no restart. A
    /// `RwLock` over an `Arc`, so a reader takes the client out and never
    /// holds the lock across a model call.
    pub llm: Arc<RwLock<Arc<crate::runtime_settings::AssistantClient>>>,
    /// Swappable `OIDC` authenticator (`ADM-12` plan D4): a save in the console
    /// takes effect on the next sign-in with no restart. Cached beside its
    /// effective settings and cleared on save.
    pub oidc: Arc<RwLock<Option<crate::runtime_settings::SwappableOidc>>>,
    /// Phase 2 OLTP pool (`lakehouse-store`).
    ///
    /// `Option`, not a bare `Arc<PgPool>`: `lakehouse_store::connect_lazy`
    /// only ever fails on a malformed `DATABASE_URL` (never on Postgres
    /// being unreachable — see its doc comment), and that one failure mode
    /// must not stop `lakehouse-api` from booting and serving the Phase 1
    /// routes, none of which touch Postgres. When this is `None`, a Phase 2
    /// handler must reply with `lakehouse_store::StoreError::Unavailable`
    /// (-> `ApiError::Unavailable`, 503) rather than panic on `.unwrap()` —
    /// see `routes::identity::pool`, the first (and so far only) reader of
    /// this field.
    pub pg: Option<Arc<PgPool>>,
    /// What this process knows about its application database since it
    /// started: whether the start-up step confirmed the schema
    /// ([`DatabaseStatus::ready`]) and how many audit rows could not be
    /// written ([`DatabaseStatus::audit_write_failures`]). Shared across
    /// clones.
    pub db_status: Arc<DatabaseStatus>,
    /// Resolves a connector's `secretRef` to an actual credential value —
    /// [`crate::connector_probe`]'s only source of one, per ADR 0002 (see
    /// its "Restricting connector secretRefs" addendum). **Deliberately
    /// NOT the general-purpose [`EnvSecretResolver`]** the rest of this
    /// process would use: `connector_probe` dials a `host` the SAME
    /// caller who supplies `secretRef` also controls, so handing it an
    /// unrestricted resolver would let a `connector:manage` principal name
    /// any process secret (`env:DATABASE_URL`, `env:CH_PASSWORD`, ...) and
    /// exfiltrate it to infrastructure they own. Always an
    /// [`AllowlistedSecretResolver`] wrapping a scheme-dispatching
    /// `env:`/`file:` resolver, scoped to exactly
    /// [`CONNECTOR_ALLOWED_SECRET_REF_PATTERNS`] — the credential-suffix
    /// `secretRef` shapes this deployment's OWN seeded connectors use
    /// (`rust/migrations/0022_prune_connector_seed.sql`), nothing else.
    /// `Arc<dyn DynSecretResolver>`, not a concrete type, so a later
    /// external-provider implementation swaps in (still allowlisted)
    /// without changing this field's type or any reader of it.
    pub connector_secret_resolver: Arc<dyn DynSecretResolver>,
    /// Writes the credential files behind `managed` connector refs (ADR
    /// 0002 Addendum 4) — see [`crate::connector_secret_store`]. Rooted at
    /// [`CONNECTOR_SECRETS_DIR`], the same directory
    /// [`Self::connector_secret_resolver`]'s `file:` half reads, so a value
    /// written here is the value the next probe or ingest resolves.
    pub connector_secret_store: Arc<ConnectorSecretStore>,
    /// The configured authenticators, or `None` under the exact same
    /// condition as [`Self::pg`] being `None` (no Postgres pool). When
    /// `None`, `crate::auth::AuthenticatedPrincipal` and every protected
    /// route reply 503 rather than panic — see
    /// `crate::auth::authenticators`.
    pub auth: Option<AuthState>,
    /// The proxies whose `X-Forwarded-For` the API reads (`SEC-75`
    /// decision B) — see [`crate::client_source::TrustedProxies`].
    ///
    /// An `RwLock`, not a plain value: the compose service names in the
    /// list are resolved again every few minutes, because a compose
    /// network's addresses are not fixed and a container that is
    /// recreated comes back with another one.
    pub trusted_proxies: Arc<RwLock<crate::client_source::TrustedProxies>>,
    /// Per-mart single-flight guard for `POST /api/gold/export/{mart}` —
    /// see [`crate::gold_lock`]'s module doc comment for the duplicate-row
    /// defect this closes. Always populated (unlike [`Self::pg`]/
    /// [`Self::auth`]): it needs no external dependency, just an
    /// in-process map.
    pub gold_export_locks: MartLocks,
    /// The shared, lazily-connected Lakekeeper Iceberg REST client used by
    /// `routes::lakehouse` (WS2 §4). Starts empty (`None` inside): the
    /// first `/api/lakehouse/*` request connects it, a failed connect is
    /// never cached, and a stale cached client is dropped and reconnected
    /// once on a `RestError::Catalog` — see `crate::lakehouse_catalog`'s
    /// module doc comment. An `RwLock`, not a plain `Mutex`, because most
    /// requests only need to read the cached client; only a (re)connect
    /// needs exclusive access.
    pub iceberg: Arc<RwLock<Option<Arc<IcebergClient>>>>,
    /// The 60 s TTL cache `routes::catalog::list` uses to enrich Bronze
    /// rows with `sizeBytes`/`freshnessLagSeconds` without a Lakekeeper
    /// round trip on every warm request — see
    /// [`crate::bronze_stats_cache`]'s module doc comment. Always
    /// populated (same pattern as [`Self::gold_export_locks`]): it needs
    /// no external dependency, just an in-process map.
    pub bronze_stats_cache: Arc<BronzeStatsCache>,
    /// The copy of the assembled catalog that `GET /api/catalog?q=` and
    /// `GET /api/catalog/query?search=` read instead of rebuilding it per
    /// search (`DATA-11` D2) — see [`crate::catalog_search_cache`]. Always
    /// populated, like [`Self::bronze_stats_cache`]; holds nothing per
    /// caller.
    pub catalog_search_cache: Arc<SearchSnapshotCache>,
    /// The copilot's DATA MAP cache (OPS-36). Held here, not in a process-wide
    /// `static`, so each app — and each deployment instance — builds and
    /// reuses its own map: a chat in one test app can no longer read the map
    /// another app's `ClickHouse` mock built and change the system prompt.
    pub(crate) data_map_cache: Arc<DataMapCache>,
    /// `Trino` `/v1/statement` client for `routes::query::run`'s
    /// `engine: "trino"` path (WS2 §4). Always present, like
    /// [`Self::clickhouse`], never `Option` — the `trino` compose profile
    /// is optional, so an unreachable `Trino` is a per-request 503 (see
    /// `lakehouse_trino::TrinoError`'s mapping in `routes::query`), not a
    /// missing field this process has to branch on before every use.
    pub trino: Arc<TrinoClient>,
    /// 15 s cache for `health::probe_all` (WS5, grand plan §7) — never
    /// serves a result older than its own `checked_at` plus the window; a
    /// `services` tile or `/api/ops/services` read past the window always
    /// re-probes. `None` until the first read.
    pub health_cache: crate::health::HealthCache,
    /// 2 s cache for `readiness::ready_body` — the PUBLIC
    /// `GET /health/ready` route reuses one probe for every caller inside
    /// the window, so a loop of anonymous requests cannot turn into a
    /// Postgres query, a `ClickHouse` query and a Lakekeeper call each.
    /// `None` until the first read. See [`crate::readiness`]'s module doc
    /// comment for why the window is this short.
    ///
    /// (REL-2 S1 review SHOULD-FIX 1.)
    pub readiness_cache: crate::readiness::ReadyCache,
    /// The allowlist [`crate::pipeline_source::build_allowlist`] walked
    /// ONCE at startup from `PIPELINE_SOURCE_DIR` (default
    /// `/opt/pipeline-src/dispar_orchestrate` — `rust/Dockerfile`'s `COPY
    /// --from=pipeline_src`, WS4 item C2) — empty (never a panic) when
    /// that directory doesn't exist, e.g. a dev environment without the
    /// baked tree, in which case every `GET /api/pipelines/{id}/source`
    /// request 404s honestly rather than the process failing to boot.
    /// `Arc`, not rebuilt per request: the code location tree this image
    /// ships is fixed for the image's lifetime.
    pub pipeline_source_allowlist: Arc<crate::pipeline_source::SourceAllowlist>,
    /// Ring buffer of the last [`POLICY_DECISION_LATENCY_CAP`]
    /// `sql_rewrite::enforce` prefetch+rewrite durations (WS7 item C2) —
    /// `routes::query::run` records one sample per call, refused or not.
    /// `GET /api/ops/observability` used to compute a real p95 from it;
    /// WEB-4 retired that view (no caller), so the buffer is written but
    /// read only by its own tests until another consumer needs it. It is
    /// kept, not dropped, because it costs no external dependency (same
    /// pattern as [`Self::gold_export_locks`]/[`Self::bronze_stats_cache`]).
    pub policy_decision_latencies: PolicyDecisionLatencies,
    /// Client for Lakekeeper's `management/v1/*` API, used by `POST
    /// /api/identity/tenants` to provision a tenant's
    /// warehouse and grant this stack's machine principals onto it — see
    /// `lakehouse_auth::openfga::LakekeeperAdminClient`'s module doc
    /// comment. `None` when
    /// `Config::lakekeeper_admin_token_file` is unreadable at startup
    /// (not provisioned on this deployment, wrong path, permissions):
    /// same degrade-honestly posture `bootstrap_agent_run_service`
    /// (`main.rs`) uses for its own missing-token case — a caller sees
    /// tenant provisioning as unavailable rather than the whole process
    /// panicking at boot or silently dialing Lakekeeper with an
    /// empty-string token that would only surface as a confusing 401
    /// later, deep inside a provisioning call.
    ///
    /// First (and, so far, only) read by
    /// `routes::identity::create_tenant` — the `#[allow(dead_code)]` this
    /// field carried while nothing read it yet is removed now that a
    /// reader exists.
    pub lakekeeper_admin: Option<Arc<LakekeeperAdminClient>>,
    /// Counts the files being received by `POST /api/uploads` (`SEC-17`),
    /// per user and in total. Shared across clones; always populated.
    pub upload_receive: ReceiveLimiter,
    /// Starts the child process that reads an uploaded workbook or a
    /// Parquet file (`SEC-22` D3). The API never parses such a file in its
    /// own process: a file that asks for more memory than the machine has
    /// would end the API for every tenant, and `catch_unwind` cannot catch
    /// that. Shared across clones; always populated.
    pub conversion_runner: ConversionRunner,
    /// At most [`PDF_AT_ONCE`] PDFs are made at once per process (`BI-1` D5,
    /// feature decision 5); a third request waits for a slot. Shared across
    /// clones.
    pub pdf_slots: Arc<tokio::sync::Semaphore>,
    /// At most [`EXPORT_AT_ONCE`] dashboard downloads run at once per process
    /// (`BI-34`, plan D3); a further one is refused with a 429, it does not
    /// wait. Scheduled reports do not take these slots. Shared across clones.
    pub export_slots: Arc<tokio::sync::Semaphore>,
    /// At most `TILE_CONCURRENCY_MAX` (default 24) dashboard tiles are
    /// computed at once per process, across every request (`BI-4` part A,
    /// plan D2); a request also caps itself at 6. Shared across clones.
    pub tile_slots: Arc<tokio::sync::Semaphore>,
    /// Remembered dashboard results (`BI-4` part B), at most
    /// `RESULT_CACHE_MAX_MB` (default 256) per process; 0 remembers nothing.
    /// Read once, when the state is built. Shared across clones.
    pub result_cache: Arc<crate::result_cache::ResultCache>,
    /// The 30-second memo of the query limits (`BI-5` plan D2), so a
    /// dashboard does not read Postgres per tile. Shared across clones.
    pub query_limits: crate::query_limits::QueryLimitsMemo,
    /// The five 30-second memos of the console's saved settings rows —
    /// email (`ADM-7` plan D3), sign-in limits (`ADM-8` plan D3), the
    /// workspace name and pictures (`ADM-2` decision 6), the assistant's
    /// provider (`ADM-9` plan D3) and SSO (`ADM-12` plan D1/D3) — so a
    /// send, a sign-in, a branding visit, a message or a check does not
    /// read Postgres each time. The matching `PUT` clears its row's cache
    /// on this process; another process sees the change within the TTL.
    /// Shared across clones.
    ///
    /// One field, not one per row: a new field in [`AppState`] grows every
    /// future that holds a copy of the state, and `routes/ai/mod.rs`'s chat
    /// handler and its streaming twin already sit at clippy's 16384-byte
    /// limit for a future (`clippy::large_future`), so one more pointer
    /// there is a lint failure in a file the assistant's team owns. See
    /// [`crate::runtime_settings::SettingsCaches`].
    pub settings_caches: Arc<crate::runtime_settings::SettingsCaches>,
    /// How often each caller may ask for a test email (`ADM-7` plan D10).
    /// Shared across clones.
    pub email_test_limiter: Arc<crate::runtime_settings::TestEmailLimiter>,
    /// Test seam for the alert webhook sender (merge of `SEC-10` into the
    /// `SRC-17` delivery tests): those tests deliver to a `wiremock`
    /// listener on loopback, which the real address policy refuses by
    /// design and no setting can open. Compiled only for this crate's tests,
    /// so a service build has no way to swap the policy.
    #[cfg(test)]
    pub webhook_sender_override: Option<lakehouse_notify::WebhookSender>,
    /// Test seam for the console-set SSO connection's HTTP client
    /// (`ADM-12` review round 1, B1): a sign-in test has to reach a mock
    /// provider at an `https://` address, and nothing in a deployment can
    /// tell `reqwest` to trust a certificate minted for one test (the
    /// `rustls` client trusts `webpki` roots only). The test supplies a
    /// client that trusts its own CA; the `https://` and `resolve_checked`
    /// address checks still run on every URL, and the pins are the only
    /// thing this replaces. Compiled only for this crate's tests, so a
    /// service build has no way to set it.
    #[cfg(test)]
    pub sso_http_override: Option<reqwest::Client>,
}

/// PDFs made at once per API process (`BI-1` D5). Chromium is heavy, and the
/// Gotenberg container has 1 GiB; a third request waits its turn.
pub const PDF_AT_ONCE: usize = 2;

/// Dashboard downloads at once per API process (`BI-34`, plan D3): the same
/// number as the PDF's, because a download holds a statement on the engine
/// ([`crate::export::EXPORT_MEMORY_BYTES`] each) and a file in the temporary
/// directory ([`crate::export::EXPORT_BYTE_CAP`] at most) for as long as it runs.
pub const EXPORT_AT_ONCE: usize = 2;

/// Build the admin-scoped [`LakekeeperAdminClient`] from the token file at
/// `token_path`, or `None` when this deployment has no usable admin token.
///
/// An EMPTY (or whitespace-only) file counts as "no token", not as a token
/// that happens to be the empty string: `read_to_string` succeeds on an
/// empty file, so without this check the process would build a client that
/// sends `Authorization: Bearer ` on every provisioning call and fail at
/// Lakekeeper with a 401 that names nothing — the exact confusing failure
/// the degrade-to-`None` path exists to avoid. A missing or unreadable file
/// degrades the same way.
fn lakekeeper_admin_client(token_path: &str, base_url: &str) -> Option<LakekeeperAdminClient> {
    match std::fs::read_to_string(token_path) {
        Ok(raw) if !raw.trim().is_empty() => Some(LakekeeperAdminClient::new(
            base_url.to_owned(),
            Secret::new(raw.trim().to_owned()),
        )),
        Ok(_) => {
            tracing::warn!(
                path = %token_path,
                "Lakekeeper admin token file is present but empty; tenant provisioning (POST /api/identity/tenants) will report itself unavailable"
            );
            None
        }
        Err(err) => {
            tracing::warn!(
                %err,
                path = %token_path,
                "Lakekeeper admin token file is unreadable; tenant provisioning (POST /api/identity/tenants) will report itself unavailable"
            );
            None
        }
    }
}

/// The cap [`PolicyDecisionLatencies`] keeps — old samples are evicted
/// oldest-first once the buffer is full, so the reported p95 always
/// reflects recent behavior rather than growing unbounded for the life of
/// the process.
const POLICY_DECISION_LATENCY_CAP: usize = 1000;

/// Thread-safe ring buffer of policy-decision durations, shared (via
/// [`Arc`]) across every clone of [`AppState`] so every request records
/// into the SAME buffer.
///
/// A plain `Mutex<VecDeque<Duration>>`, not a lock-free structure: this is
/// written once per `routes::query::run` call. WEB-4 removed the
/// `/api/ops/observability` reader, so there is no request-time read today
/// (only the type's own unit tests) — nowhere near a contention hot path
/// (WS7 item C2 Step 2's own "implementer's choice, documented").
#[derive(Clone, Default)]
pub struct PolicyDecisionLatencies(
    Arc<std::sync::Mutex<std::collections::VecDeque<std::time::Duration>>>,
);

impl PolicyDecisionLatencies {
    /// Records one duration, evicting the oldest sample once the buffer
    /// holds [`POLICY_DECISION_LATENCY_CAP`] entries. A poisoned lock (a
    /// prior panic while holding it, unreachable in practice — nothing in
    /// this module panics) still recovers its inner guard rather than
    /// panicking here too, since losing one latency sample is far less
    /// harmful than crashing every future request that records one.
    pub fn record(&self, elapsed: std::time::Duration) {
        let mut buf = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if buf.len() >= POLICY_DECISION_LATENCY_CAP {
            buf.pop_front();
        }
        buf.push_back(elapsed);
    }

    /// The real p95, in milliseconds, over every sample recorded so far.
    /// `None` when no query has run yet — "no data" is not "0ms", which
    /// would read as a real, excellent measurement rather than "not
    /// measured" (the same honesty rule every other `None`-capable metric
    /// in `routes::ops` already follows).
    #[must_use]
    pub fn p95_ms(&self) -> Option<f64> {
        let buf = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if buf.is_empty() {
            return None;
        }
        let mut millis: Vec<f64> = buf
            .iter()
            .map(std::time::Duration::as_secs_f64)
            .map(|s| s * 1000.0)
            .collect();
        millis.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "millis.len() is bounded by POLICY_DECISION_LATENCY_CAP (1000), \
                      nowhere near usize/f64 precision limits"
        )]
        let idx = ((millis.len() as f64) * 0.95).ceil() as usize;
        let idx = idx.saturating_sub(1).min(millis.len() - 1);
        Some(millis[idx])
    }
}

/// The fixed Docker/Compose secrets mount connector credentials live
/// under: read by the `file:` resolver, written by
/// [`crate::connector_secret_store`] for `managed` refs. `docker-compose.yml`
/// mounts the `connector_secrets` volume here (writable for this service,
/// read-only for `dagster-code-location`).
pub const CONNECTOR_SECRETS_DIR: &str = "/run/secrets";

/// The credential-suffix `secretRef` PATTERNS (see
/// [`lakehouse_core::secret::pattern_matches`])
/// [`AppState::connector_secret_resolver`] may resolve — see that field's
/// doc comment and ADR 0002's addendum. This is deliberately a fixed,
/// hardcoded list, not derived from configuration: widening it is a code
/// change to make and review, not something a request or an environment
/// variable can do — a `connector:manage` principal must never be able to
/// expand their own reach.
///
/// PATTERNS, not exact strings (WS3 plan review X1): the prior list was
/// three exact `env:CONNECTOR_*` names, and a bare `env:CONNECTOR_*` prefix
/// check (considered and rejected — see [`lakehouse_core::secret::pattern_matches`]'s
/// doc comment) would have admitted `env:CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS`,
/// a real [`Config`] flag, not a credential. Every pattern here ends in a
/// credential-shaped suffix (`_PASSWORD`, `_SECRET_KEY`, `_ACCESS_KEY`,
/// `_API_KEY`, `_TOKEN`), or is the single `file:` pattern below, so a
/// non-credential `CONNECTOR_*` config variable can never match no matter
/// what gets added under that prefix later.
///
/// These are CONNECTOR-DEDICATED variables, deliberately NOT the API's own
/// secrets. The earlier list named `env:POSTGRES_PASSWORD` (the console's
/// own database password) and `env:RUSTFS_ACCESS_KEY`/`env:RUSTFS_SECRET_KEY`
/// (the object store's root keys). Allowlisting those made the guard far
/// weaker than it read: `POST /api/connectors` takes a caller-chosen `host`,
/// and `connector_probe`'s SSRF guard blocks only internal ranges, so a
/// `connector:manage` principal could point a connector at infrastructure
/// they own and have the API authenticate to it with the console's real
/// database password. The allowlist stopped arbitrary refs; it did not stop
/// the refs that mattered most.
///
/// A deployment MAY set these equal to the real credentials — that is its
/// choice to make explicitly, in its own environment — but the API's own
/// secrets are no longer reachable through a connector by name. As of ADR
/// 0002 Addendum 3, a USER-created connector cannot name a ref at all — it
/// only chooses a source/kind, and the server derives the actual name from
/// the connector's own generated id
/// (`lakehouse_store::connectors::derive_secret_ref`), which always begins
/// `CONNECTOR_CONN_`/`connector_conn_` and so can never match one of these
/// reserved, seeded patterns. That makes this narrower than the runtime
/// check it replaced: naming a reserved ref is now structurally
/// impossible for a user-created connector, not merely refused at write
/// time.
pub(crate) const CONNECTOR_ALLOWED_SECRET_REF_PATTERNS: [&str; 7] = [
    "env:CONNECTOR_*_PASSWORD",
    "env:CONNECTOR_*_SECRET_KEY",
    "env:CONNECTOR_*_ACCESS_KEY",
    "env:CONNECTOR_*_API_KEY",
    "env:CONNECTOR_*_TOKEN",
    // `sftp`'s `SftpAuth::PublicKey` auth kind derives this suffix
    // (`CredentialKind::PrivateKey`, `lakehouse_store::connectors`) — keep
    // this list and `dagster/dispar_orchestrate/secret_resolver.py`'s
    // identical, same discipline as that module's own header comment.
    "env:CONNECTOR_*_PRIVATE_KEY",
    "file:/run/secrets/connector_*",
];

/// Dispatches a `secretRef` to [`EnvSecretResolver`] (`env:` scheme) or
/// [`FileSecretResolver`] (`file:` scheme) by its prefix, so
/// [`AppState::connector_secret_resolver`] can be a single
/// [`AllowlistedSecretResolver`] covering both schemes instead of the caller
/// having to pick a resolver before the allowlist check ever runs.
///
/// An unrecognized scheme is [`SecretError::UnsupportedRef`] here, at the
/// combining layer, rather than falling through silently — the same
/// fail-closed shape [`EnvSecretResolver`] and [`FileSecretResolver`] each
/// use for their own scheme mismatch.
#[derive(Debug)]
struct ConnectorSecretResolver {
    env: EnvSecretResolver,
    file: FileSecretResolver,
    /// Where `file:/run/secrets/...` refs are read from
    /// (`Config::connector_secrets_dir`).
    dir: std::path::PathBuf,
    /// Opens the managed files (`SRC-12` decision 4); operator `file:`s and
    /// `env:` values are not sealed and never go through it.
    keyring: SharedKeyring,
    /// The installation's secret manager, when `SECRET_MANAGER` names one
    /// (`SRC-12` part B). A manager scheme with none configured is
    /// unsupported here; the allowlist already refuses it before this point.
    manager: Option<ManagerResolver>,
}

impl ConnectorSecretResolver {
    fn new(
        env: EnvSecretResolver,
        dir: &std::path::Path,
        keyring: SharedKeyring,
        manager: Option<ManagerResolver>,
    ) -> Self {
        Self {
            manager,
            env,
            // A fixed base directory, never caller-supplied — see
            // `FileSecretResolver`'s doc comment for why that matters.
            file: FileSecretResolver::new(dir),
            dir: dir.to_path_buf(),
            keyring,
        }
    }

    /// A `managed` credential: read through the same confined file reader,
    /// then opened with the key. The seal is bound to the file NAME the ref
    /// gives, not to whatever a symlink resolves to.
    ///
    /// Fails closed: no key, a wrong key, a file that is not a seal (a
    /// plain file the start-up pass has not sealed yet) all resolve to
    /// nothing, with a fixed log line (decision 12) naming the ref, never a
    /// key or a byte of the file.
    fn resolve_managed(
        &self,
        secret_ref: &str,
        file_name: &str,
    ) -> Result<SecretValue, SecretError> {
        let failed = |failure: SecretFailure| SecretError::Failed {
            secret_ref: secret_ref.to_owned(),
            failure,
        };
        let bytes = self.file.read_confined(&self.located(secret_ref))?;
        let keyring: &Keyring = self.keyring.as_deref().map_err(|err| {
            tracing::warn!(secret_ref, "{err}");
            failed(SecretFailure::KeyUnavailable)
        })?;
        let opened = keyring.open(file_name, &bytes).map_err(|err| {
            tracing::warn!(secret_ref, "{err}");
            // `SRC-12 review 1 SHOULD-FIX 1`: say which of the three it is
            // instead of "resolved to nothing".
            failed(match err {
                CryptoError::WrongKey => SecretFailure::WrongKey,
                CryptoError::KeyMissing | CryptoError::KeyInvalid => SecretFailure::KeyUnavailable,
                CryptoError::Unreadable | CryptoError::SealFailed => SecretFailure::UnreadableFile,
            })
        })?;
        let text = String::from_utf8(opened.plaintext)
            .map_err(|_| failed(SecretFailure::UnreadableFile))?;
        Ok(SecretValue::new(text.trim().to_owned()))
    }

    /// `secret_ref` with its `/run/secrets/` path moved to [`Self::dir`]
    /// when the two differ. Refs name `/run/secrets` because that is where
    /// Dagster reads them; the API may keep the same files elsewhere.
    fn located(&self, secret_ref: &str) -> String {
        let logical = format!(
            "{}{CONNECTOR_SECRETS_DIR}/",
            lakehouse_core::secret::FILE_SECRET_REF_PREFIX
        );
        match secret_ref.strip_prefix(&logical) {
            Some(name) if self.dir != std::path::Path::new(CONNECTOR_SECRETS_DIR) => format!(
                "{}{}",
                lakehouse_core::secret::FILE_SECRET_REF_PREFIX,
                self.dir.join(name).display()
            ),
            _ => secret_ref.to_owned(),
        }
    }
}

impl SecretResolver for ConnectorSecretResolver {
    async fn resolve(&self, secret_ref: &str) -> Result<SecretValue, SecretError> {
        if secret_ref.starts_with(lakehouse_core::secret::ENV_SECRET_REF_PREFIX) {
            self.env.resolve(secret_ref).await
        } else if secret_ref.starts_with(lakehouse_core::secret::FILE_SECRET_REF_PREFIX) {
            match secret_ref.rsplit('/').next() {
                Some(name) if name.starts_with(MANAGED_FILE_PREFIX) => {
                    self.resolve_managed(secret_ref, name)
                }
                _ => self.file.resolve(&self.located(secret_ref)).await,
            }
        } else if SecretManagerKind::of_ref(secret_ref).is_some() {
            match &self.manager {
                Some(manager) => manager.resolve(secret_ref).await,
                None => Err(SecretError::UnsupportedRef {
                    secret_ref: secret_ref.to_owned(),
                    resolver: "secret-manager",
                }),
            }
        } else {
            Err(SecretError::UnsupportedRef {
                secret_ref: secret_ref.to_owned(),
                resolver: "connector-scheme",
            })
        }
    }
}

/// The allowlisted connector secret resolver [`AppState::new`] installs,
/// over `env` (the real process environment in production) and the
/// connector secrets directory `dir`.
///
/// A function of its own so the allowlist test can pass an explicit, empty
/// environment: `sqlx::test`'s harness calls `dotenvy::var`, which loads
/// the nearest `.env` into the process environment, so on a developer
/// machine whose `.env` sets `CONNECTOR_*` the real environment made that
/// test fail whenever a database test had run first in the same process.
fn connector_secret_resolver(
    env: EnvSecretResolver,
    dir: &std::path::Path,
    keyring: SharedKeyring,
    settings: &SecretManagerSettings,
) -> Arc<dyn DynSecretResolver> {
    Arc::new(AllowlistedSecretResolver::new(
        ConnectorSecretResolver::new(env, dir, keyring, ManagerResolver::from_settings(settings)),
        connector_allowed_patterns(settings.kind),
        "connector-allowlist",
    ))
}

/// `SRC-12` decision 4: one keyring for the store (seals) and the resolver
/// (opens), built once by [`AppState::new`]. A missing or malformed key is
/// kept as its error, not dropped: `main` refuses to start on it, and any
/// credential read or write names the setting.
fn connector_secrets_keyring(config: &Config) -> SharedKeyring {
    Keyring::from_values(
        config.connector_secrets_key.as_deref(),
        config.connector_secrets_key_previous.as_deref(),
    )
    .map(Arc::new)
}

/// `SRC-12 review B1 BLOCKER 1`: with a secret manager set and no allowed
/// prefix, no reference is accepted (fail closed); say so once at start-up.
fn warn_if_no_reference_prefixes(settings: &SecretManagerSettings) {
    if settings.kind.is_some() && settings.allowed_prefixes.is_empty() {
        tracing::warn!(
            "SECRET_MANAGER is set but SECRET_MANAGER_ALLOWED_PREFIXES is empty: this \
             installation allows no secret-manager references until the operator sets it"
        );
    }
}

/// The allowlist for an installation whose secret manager is `manager`
/// (`SRC-12` part B, decision 1): the fixed credential-suffix patterns
/// above, plus the one scheme of the configured manager — and none when
/// `SECRET_MANAGER` is unset, so a `vault:` reference cannot even be named
/// where Vault is not set up. Which strings under that scheme are real
/// references is [`crate::secret_manager::refs`]'s grammar, checked when
/// the reference is read and when it is saved.
///
/// `dagster/dispar_orchestrate/secret_manager.py`'s `allowed_patterns` is
/// the twin; `tests/fixtures/secret_manager_refs.json` is the list both
/// test suites check.
#[must_use]
pub(crate) fn connector_allowed_patterns(manager: Option<SecretManagerKind>) -> Vec<String> {
    CONNECTOR_ALLOWED_SECRET_REF_PATTERNS
        .iter()
        .map(|pattern| (*pattern).to_owned())
        .chain(manager.map(SecretManagerKind::allowed_pattern))
        .collect()
}

/// Translate [`Config`]'s flat `oidc_*` env-derived fields into
/// [`lakehouse_auth::OidcConfig`], or `None` if `OIDC` is not configured.
#[cfg(test)]
pub(crate) fn oidc_config(config: &Config) -> Option<lakehouse_auth::OidcConfig> {
    let sso = crate::runtime_settings::resolve_sso(config, None, None);
    sso.is_configured().then(|| sso.to_oidc_config())
}

/// The Phase 2 Postgres pool, or `None` when there is nothing to connect to.
///
/// `SEC-37`: [`Config::database_url`] has no default, so unset (empty) means
/// "no Postgres pool" outright — never a made-up localhost DSN holding a
/// credential written in the repository. `main` logs its own warning for the
/// `None` case and every Phase 2 route answers 503. `connect_lazy` performs
/// no I/O, so this never blocks on Postgres being down; a malformed URL is
/// logged and degrades the same way.
fn postgres_pool(config: &Config) -> Option<Arc<PgPool>> {
    if config.database_url.is_empty() {
        return None;
    }
    match lakehouse_store::connect_lazy(&config.database_url) {
        Ok(pool) => Some(Arc::new(pool)),
        Err(err) => {
            tracing::warn!(%err, "DATABASE_URL is not a valid Postgres connection string; Phase 2 routes will report the database as unavailable");
            None
        }
    }
}

impl AppState {
    /// The login-throttle policy in effect (`SEC-5`): the environment's
    /// numbers, else the console's saved ones, else the code defaults
    /// (`ADM-8` plan D12).
    ///
    /// A method, not a field: the numbers may now come from the console,
    /// and a save there must reach the next sign-in without a restart. The
    /// resolver reads the saved row through its 30-second cache, so this
    /// costs a lock, not a query, on the common path.
    pub async fn throttle_policy(&self) -> ThrottlePolicy {
        crate::runtime_settings::sign_in(self)
            .await
            .throttle_policy()
    }

    /// A state with no database at all: for the unit tests that run a
    /// statement against a mock `ClickHouse` and ask the unrestricted
    /// tenant gate (`SEC-50` slice 2 T1).
    ///
    /// The gate that reaches everything without a database is the
    /// unrestricted one (`routes::query::StatementGate::unrestricted`), so
    /// a test that is about the runner and not about the gate needs no
    /// deployment.
    #[cfg(test)]
    #[must_use]
    #[allow(
        clippy::expect_used,
        reason = "an empty environment has no failure mode: every setting of \
                  `Config` has a default, so `from_map` cannot fail here"
    )]
    pub(crate) fn without_a_database() -> Self {
        AppState::new(
            Config::from_map(&std::collections::HashMap::new()).expect("a config with no pool"),
        )
    }

    /// Build application state from a resolved [`Config`].
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "one struct literal naming every shared handle, a line per \
                  field; `tile_slots` (BI-4 part A), `result_cache` (part B), `query_limits` (BI-5), \
                  `readiness_cache` (REL-2 S1 review SHOULD-FIX 1) and `data_map_cache` (OPS-36) \
                  are the later lines that grew it past 100"
    )]
    pub fn new(config: Config) -> Self {
        let clickhouse = Arc::new(ChClient::new(
            config.ch_url.clone(),
            config.ch_user.clone(),
            config.ch_password.clone(),
        ));
        let dagster = DgClient::with_repository(
            config.dagster_url.clone(),
            config.dagster_repo.clone(),
            config.dagster_location.clone(),
        );
        // `connect_lazy` performs no I/O, so this never blocks on, or fails
        // because of, Postgres being down — see the field doc comment and
        // `lakehouse_store::connect_lazy`'s; a malformed URL is logged and
        // degrades to `None` rather than aborting startup. See
        // [`postgres_pool`] for the `SEC-37` "unset means no pool" rule.
        let pg = postgres_pool(&config);
        let auth = pg.as_ref().map(|pool| AuthState {
            local: Arc::new(LocalPasswordAuthenticator::new((**pool).clone())),
            session: Arc::new(SessionAuthenticator::new((**pool).clone())),
            service: Arc::new(ServiceTokenAuthenticator::new((**pool).clone())),
        });
        // `TrinoConfig::new` supplies the documented `max_rows`/`paging_cap`
        // defaults; only `base_url` and `max_rows` are overridden from
        // [`Config`] here — `paging_cap` has no env-derived override yet.
        let trino = TrinoClient::new(TrinoConfig {
            max_rows: config.trino_max_rows,
            ..TrinoConfig::new(config.trino_url.clone())
        });
        // `PIPELINE_SOURCE_DIR` — default `/opt/pipeline-src/dispar_orchestrate`,
        // `rust/Dockerfile`'s `COPY --from=pipeline_src`, WS4 item C2. Its
        // FINAL COMPONENT is the code location's Python package name, and
        // `build_allowlist` keys every file under it (a deployment baking
        // a differently-named code location points this at that package's
        // directory; see `pipeline_source::build_allowlist`). A dev
        // environment without the baked tree degrades to an empty
        // allowlist (every `/source` request then 404s, honestly, rather
        // than the process failing to boot at all).
        let pipeline_source_base = std::env::var("PIPELINE_SOURCE_DIR").map_or_else(
            |_| PathBuf::from("/opt/pipeline-src/dispar_orchestrate"),
            PathBuf::from,
        );
        let pipeline_source_allowlist = match crate::pipeline_source::build_allowlist(
            &pipeline_source_base,
        ) {
            Ok(allowlist) => allowlist,
            Err(err) => {
                tracing::warn!(
                    ?err,
                    path = %pipeline_source_base.display(),
                    "pipeline source tree not found or unreadable; GET /api/pipelines/{{id}}/source will 404 for every op"
                );
                crate::pipeline_source::SourceAllowlist::new()
            }
        };
        // Read the admin-scoped Lakekeeper bearer token
        // synchronously (`std::fs::read_to_string`, not
        // `crate::lakekeeper_token::read_token_file`): that helper is
        // `async` (it targets per-request reads, e.g. `routes::gold`'s
        // token read), while `AppState::new` is a plain sync fn called
        // from `main.rs` without an executor available yet — making it
        // `async` would ripple `.await` into every `AppState::new` call
        // site in `main.rs`/`tests/*.rs`, files this task does not own.
        // A missing/unreadable file degrades to `None`, never a panic or
        // an empty-string token — same posture `bootstrap_agent_run_service`
        // (`main.rs`) uses when its own token is unset.
        let lakekeeper_admin = lakekeeper_admin_client(
            &config.lakekeeper_admin_token_file,
            &config.lakekeeper_base_url,
        )
        .map(Arc::new);
        let secrets_dir = config.connector_secrets_dir.clone();
        let secret_manager = config.secret_manager.clone();
        warn_if_no_reference_prefixes(&secret_manager);
        let secrets_keyring = connector_secrets_keyring(&config);
        // `ADM-9`: the secret store is built before the assistant client,
        // because the store's keyring opens the console's saved key.
        let connector_secret_store = Arc::new(ConnectorSecretStore::new(
            secrets_dir.clone(),
            secrets_keyring.clone(),
        ));
        // The assistant client is swappable, and the resolver rebuilds it
        // when the effective provider settings change. The client this
        // process starts with is built from the environment's values (there
        // is no saved row at start-up).
        let llm = crate::runtime_settings::initial_assistant_client(
            &config,
            connector_secret_store.keyring().ok(),
        );
        // `ADM-12` D4/D10: the SSO runtime is built on the first request
        // that needs it, by `runtime_settings::sso_runtime`, because the
        // checks it makes (the issuer's address, the provider's discovery
        // document) need the resolved config and the pool this constructor
        // is still assembling.
        let initial_oidc: Option<crate::runtime_settings::SwappableOidc> = None;
        let upload_receive = ReceiveLimiter::new(
            config.upload_max_concurrent_per_user,
            config.upload_max_concurrent,
        );
        // `SEC-22` D3: the child is this binary, started again as
        // `inspect-upload`. `current_exe` is where it is in a deployment; a
        // build that cannot say where it is has no child, and every
        // conversion answers "the file could not be converted" with the
        // reason in the log.
        let conversion_runner = ConversionRunner::new(
            std::env::current_exe().unwrap_or_else(|err| {
                tracing::warn!(
                    %err,
                    "the API cannot say where its own binary is; an uploaded workbook or Parquet file cannot be read"
                );
                PathBuf::new()
            }),
            config.upload_max_conversions as usize,
            u64::from(config.upload_convert_memory_mb),
        );
        // `SEC-75` decision B: the proxies whose `X-Forwarded-For` the API
        // reads. Built before the struct literal, because the literal
        // moves `config` into its `Arc`.
        let trusted_proxies = crate::client_source::TrustedProxies::new(
            config.trusted_proxy_cidrs.clone(),
            config.trusted_proxy_names.clone(),
        );
        let dagster = Arc::new(dagster);
        let orchestrator_reloader =
            crate::orchestrator_reloader::OrchestratorReloader::new(Arc::clone(&dagster));
        Self {
            config: Arc::new(config),
            clickhouse,
            dagster,
            orchestrator_reloader,
            llm: Arc::new(RwLock::new(llm)),
            oidc: Arc::new(RwLock::new(initial_oidc)),
            pg,
            db_status: Arc::new(DatabaseStatus::default()),
            connector_secret_resolver: connector_secret_resolver(
                EnvSecretResolver::new(),
                &secrets_dir,
                secrets_keyring,
                &secret_manager,
            ),
            connector_secret_store,
            auth,
            trusted_proxies: Arc::new(RwLock::new(trusted_proxies)),
            gold_export_locks: MartLocks::default(),
            iceberg: Arc::new(RwLock::new(None)),
            bronze_stats_cache: Arc::new(BronzeStatsCache::new()),
            catalog_search_cache: Arc::new(SearchSnapshotCache::new()),
            data_map_cache: Arc::new(DataMapCache::default()),
            trino: Arc::new(trino),
            health_cache: Arc::new(tokio::sync::Mutex::new(None)),
            readiness_cache: Arc::new(tokio::sync::Mutex::new(None)),
            pipeline_source_allowlist: Arc::new(pipeline_source_allowlist),
            policy_decision_latencies: PolicyDecisionLatencies::default(),
            lakekeeper_admin,
            upload_receive,
            conversion_runner,
            pdf_slots: Arc::new(tokio::sync::Semaphore::new(PDF_AT_ONCE)),
            export_slots: Arc::new(tokio::sync::Semaphore::new(EXPORT_AT_ONCE)),
            tile_slots: Arc::new(crate::tile_pool::slots_from_env()),
            result_cache: Arc::new(crate::result_cache::ResultCache::new(
                crate::result_cache::max_mb_from(
                    std::env::var("RESULT_CACHE_MAX_MB").ok().as_deref(),
                ),
            )),
            query_limits: crate::query_limits::QueryLimitsMemo::default(),
            settings_caches: crate::runtime_settings::settings_caches(),
            email_test_limiter: Arc::new(crate::runtime_settings::TestEmailLimiter::new()),
            #[cfg(test)]
            webhook_sender_override: None,
            #[cfg(test)]
            sso_http_override: None,
        }
    }

    /// The webhook sender for alert deliveries that have no request of their
    /// own to take a policy from: [`crate::webhook_guard::sender`] over this
    /// state's config (`SEC-10`), or the test override.
    #[must_use]
    pub fn webhook_sender(&self) -> lakehouse_notify::WebhookSender {
        #[cfg(test)]
        if let Some(sender) = &self.webhook_sender_override {
            return sender.clone();
        }
        crate::webhook_guard::sender(&self.config)
    }

    /// The HTTP client a console-set SSO connection dials through
    /// (`ADM-12` review round 1, B1): the test override when one is set, else
    /// `None`, and the runtime builds its own pinned client. Compiled out
    /// of every non-test build with the field it reads.
    #[must_use]
    pub fn sso_http_client(&self) -> Option<reqwest::Client> {
        #[cfg(test)]
        if let Some(client) = &self.sso_http_override {
            return Some(client.clone());
        }
        #[cfg(not(test))]
        let _ = self;
        None
    }

    /// The audit rows that could not be written since this process started
    /// (`GOV-1`, see [`DatabaseStatus::audit_write_failures`]).
    #[must_use]
    pub fn audit_write_failure_count(&self) -> u64 {
        self.db_status.audit_write_failures.load(Ordering::Relaxed)
    }

    /// Counts one audit row that could not be written
    /// ([`crate::audit_coverage::record_best_effort`] is the caller).
    pub(crate) fn count_audit_write_failure(&self) {
        self.db_status
            .audit_write_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Whether `GET /health` should report the application database as
    /// usable (`OPS-4`): no pool is never ready, and a pool is ready only
    /// after [`Self::mark_database_ready`].
    #[must_use]
    pub fn database_ready(&self) -> bool {
        self.pg.is_some() && self.db_status.ready.load(Ordering::Relaxed)
    }

    /// Records that the start-up step confirmed the application database's
    /// schema is at this build's version (`OPS-4`). Set once, from `main::
    /// bring_database_up` or its retry loop; nothing clears it, since the
    /// only way to lose the database after that is a per-request failure
    /// this flag deliberately does not track (see [`DatabaseStatus::ready`]).
    pub fn mark_database_ready(&self) {
        self.db_status.ready.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;
    use std::time::Duration;

    use super::*;

    /// A valid 32-byte key for these tests; not a secret.
    fn test_keyring() -> SharedKeyring {
        use base64::Engine as _;
        let key = base64::engine::general_purpose::STANDARD.encode([4_u8; 32]);
        Keyring::from_values(Some(&key), None).map(Arc::new)
    }

    /// `CONNECTOR_SECRETS_DIR`: a `file:/run/secrets/...` ref is read from
    /// wherever the API keeps the files, while the ref itself (what Dagster
    /// reads, inside its container) keeps naming `/run/secrets`.
    #[tokio::test]
    async fn connector_secrets_are_read_from_the_configured_directory() {
        let dir = tempfile::tempdir().unwrap();
        // An operator's file (`connector_conn_…`), plain by design (D10).
        std::fs::write(dir.path().join("connector_conn_x_password"), "pw\n").unwrap();
        let resolver = ConnectorSecretResolver::new(
            EnvSecretResolver::new(),
            dir.path(),
            test_keyring(),
            None,
        );
        let value = resolver
            .resolve("file:/run/secrets/connector_conn_x_password")
            .await
            .unwrap();
        assert_eq!(value.expose_secret(), "pw");
    }

    /// `SRC-12` decision 4: a managed file is read as a seal. The same file
    /// under the wrong key, with no key, or copied to another name resolves
    /// to nothing (fail closed), and a plain file under a managed name is
    /// refused rather than read as text.
    #[tokio::test]
    async fn a_managed_credential_is_opened_and_every_other_reading_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let name = "connector_managed_conn_x_password";
        let sealed = test_keyring().unwrap().seal(name, b"pw").unwrap();
        std::fs::write(dir.path().join(name), &sealed).unwrap();
        std::fs::write(
            dir.path().join("connector_managed_conn_y_password"),
            &sealed,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("connector_managed_conn_z_password"),
            "plain",
        )
        .unwrap();

        let resolver = ConnectorSecretResolver::new(
            EnvSecretResolver::new(),
            dir.path(),
            test_keyring(),
            None,
        );
        let value = resolver
            .resolve("file:/run/secrets/connector_managed_conn_x_password")
            .await
            .unwrap();
        assert_eq!(value.expose_secret(), "pw");
        // `SRC-12 review 1 SHOULD-FIX 1`: each refusal says why.
        for (refused, expected) in [
            (
                "file:/run/secrets/connector_managed_conn_y_password",
                SecretFailure::WrongKey,
            ),
            (
                "file:/run/secrets/connector_managed_conn_z_password",
                SecretFailure::UnreadableFile,
            ),
        ] {
            match resolver.resolve(refused).await {
                Err(SecretError::Failed { failure, .. }) => {
                    assert_eq!(failure, expected, "{refused}");
                }
                other => panic!("{refused}: {other:?}"),
            }
        }

        for (keyring, expected) in [
            (
                Err(crate::secret_crypto::CryptoError::KeyMissing),
                SecretFailure::KeyUnavailable,
            ),
            (
                Keyring::from_values(
                    Some(&{
                        use base64::Engine as _;
                        base64::engine::general_purpose::STANDARD.encode([8_u8; 32])
                    }),
                    None,
                )
                .map(Arc::new),
                SecretFailure::WrongKey,
            ),
        ] {
            let resolver =
                ConnectorSecretResolver::new(EnvSecretResolver::new(), dir.path(), keyring, None);
            let err = resolver
                .resolve("file:/run/secrets/connector_managed_conn_x_password")
                .await
                .unwrap_err();
            // The user-facing text is the fixed one, with no ref in it.
            assert_eq!(err.to_string(), expected.to_string());
        }
    }

    /// The default directory leaves every ref exactly as written.
    #[test]
    fn the_default_secrets_directory_leaves_refs_unchanged() {
        let resolver = ConnectorSecretResolver::new(
            EnvSecretResolver::new(),
            std::path::Path::new(CONNECTOR_SECRETS_DIR),
            test_keyring(),
            None,
        );
        let secret_ref = "file:/run/secrets/connector_managed_conn_x_password";
        assert_eq!(resolver.located(secret_ref), secret_ref);
    }

    // ── WS7 item C2: `policyDecisionP95Ms` is a real measurement ────────

    #[test]
    fn policy_decision_latencies_reports_none_when_empty() {
        let latencies = PolicyDecisionLatencies::default();
        assert_eq!(latencies.p95_ms(), None);
    }

    #[test]
    fn policy_decision_latencies_computes_a_real_p95_from_recorded_samples() {
        let latencies = PolicyDecisionLatencies::default();
        for ms in [10, 20, 30, 40, 100] {
            latencies.record(Duration::from_millis(ms));
        }
        // Sorted: [10, 20, 30, 40, 100]; p95 index = ceil(5 * 0.95) - 1 = 4
        // -> the largest sample.
        assert_eq!(latencies.p95_ms(), Some(100.0));
    }

    #[test]
    fn policy_decision_latencies_evicts_the_oldest_sample_once_full() {
        let latencies = PolicyDecisionLatencies::default();
        // Fill past the cap with a huge outlier, then push it out with
        // small samples — the outlier must be evicted, not retained
        // forever.
        latencies.record(Duration::from_secs(3600));
        for _ in 0..POLICY_DECISION_LATENCY_CAP {
            latencies.record(Duration::from_millis(1));
        }
        assert_eq!(latencies.p95_ms(), Some(1.0));
    }

    /// The `SEC-37` boot guarantee: an unset `DATABASE_URL` means "no
    /// Postgres pool", not a made-up localhost DSN built from a credential
    /// written in the repository. `AppState::new` must return synchronously
    /// with `pg: None` — the same state the malformed-URL case below
    /// reaches — and `main` turns that into its "no Postgres pool
    /// configured" warning.
    ///
    /// `#[tokio::test]` (not plain `#[test]`), matching the malformed-URL
    /// test below and the only way `main` ever calls `AppState::new` (from
    /// inside `#[tokio::main]`).
    #[tokio::test]
    async fn app_state_has_no_pool_when_database_url_is_unset() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.database_url, "");
        let state = AppState::new(cfg);
        assert!(state.pg.is_none());
    }

    /// The one failure mode `connect_lazy` actually has: a `DATABASE_URL`
    /// that isn't a parseable Postgres URL at all. `AppState::new` must
    /// still return (not panic), just with `pg: None`.
    #[tokio::test]
    async fn app_state_degrades_to_no_pool_on_malformed_database_url() {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        let cfg = Config::from_map(&env).unwrap();
        let state = AppState::new(cfg);
        assert!(state.pg.is_none());
    }

    /// The regression guard for WS3 plan review X1: a credential-suffixed
    /// `secretRef` — including one Phase E's new adapters need
    /// (`env:CONNECTOR_MYSQL_PASSWORD`), not only the two dedicated refs
    /// migrations 0022/0023 seed — must be ADMITTED by the allowlist, while
    /// the API's own secrets and the `CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS`
    /// config flag (a real `Config` field, not a credential) must be
    /// REFUSED. The assertion is on the ERROR VARIANT, not merely
    /// `is_err()`: [`SecretError::NotFound`] means "allowed, but this test
    /// process has no such env var set"; [`SecretError::NotAllowed`] means
    /// "refused by the allowlist before ever looking". A test that only
    /// checked `is_err()` would keep passing even if the allowlist were
    /// deleted outright, since an unset env var is `NotFound` either way.
    #[tokio::test]
    async fn connector_secret_resolver_admits_credential_suffixed_refs_but_refuses_the_apis_own_secrets_and_the_probe_flag()
     {
        // An explicit empty environment, not the process one: see
        // `connector_secret_resolver`'s doc comment (a `.env` loaded by
        // `sqlx::test` made this order-dependent). Same allowlist and
        // resolver chain `AppState::new` installs.
        let resolver = super::connector_secret_resolver(
            lakehouse_core::secret::EnvSecretResolver::with_map(HashMap::new()),
            std::path::Path::new(CONNECTOR_SECRETS_DIR),
            test_keyring(),
            &SecretManagerSettings::default(),
        );

        for admitted in [
            "env:CONNECTOR_PG_PASSWORD",
            "env:CONNECTOR_S3_ACCESS_KEY",
            "env:CONNECTOR_S3_SECRET_KEY",
            "env:CONNECTOR_MYSQL_PASSWORD",
        ] {
            let err = resolver.resolve_dyn(admitted).await.unwrap_err();
            assert!(
                matches!(err, lakehouse_core::secret::SecretError::NotFound { .. }),
                "{admitted} must be allowed by the pattern allowlist (NotFound, not \
                 NotAllowed, since the explicit test environment is empty); got {err:?}"
            );
        }

        for forbidden in [
            "env:POSTGRES_PASSWORD",
            "env:DATABASE_URL",
            "env:CH_PASSWORD",
            "env:CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS",
        ] {
            let err = resolver.resolve_dyn(forbidden).await.unwrap_err();
            assert!(
                matches!(err, lakehouse_core::secret::SecretError::NotAllowed { .. }),
                "{forbidden} must be refused by the allowlist; got {err:?}"
            );
        }
    }

    /// `read_to_string` SUCCEEDS on an empty
    /// file, so "unreadable file degrades to `None`" alone does not cover
    /// the case an operator actually hits — a token file created by a mount
    /// or an init container that wrote nothing. Without this, the process
    /// would dial `Lakekeeper` with `Authorization: Bearer ` and the
    /// failure would surface as an unexplained 401 inside a provisioning
    /// call instead of "provisioning is unavailable here".
    #[test]
    fn an_empty_lakekeeper_admin_token_file_is_treated_as_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin.jwt");
        std::fs::write(&path, "   \n").unwrap();
        assert!(
            super::lakekeeper_admin_client(
                path.to_str().expect("a UTF-8 temp path"),
                "http://lakekeeper.invalid:8181"
            )
            .is_none()
        );
    }

    #[test]
    fn a_missing_lakekeeper_admin_token_file_is_treated_as_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-written.jwt");
        assert!(
            super::lakekeeper_admin_client(
                path.to_str().expect("a UTF-8 temp path"),
                "http://lakekeeper.invalid:8181"
            )
            .is_none()
        );
    }

    #[test]
    fn a_real_lakekeeper_admin_token_file_builds_a_client() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admin.jwt");
        std::fs::write(&path, "  header.payload.signature\n").unwrap();
        assert!(
            super::lakekeeper_admin_client(
                path.to_str().expect("a UTF-8 temp path"),
                "http://lakekeeper.invalid:8181"
            )
            .is_some()
        );
    }

    /// `SRC-12` part B, decision 1: both allowlists admit only the
    /// configured manager's scheme, and only when `SECRET_MANAGER` is set.
    /// The list is the one the orchestrator's tests read
    /// (`tests/fixtures/secret_manager_refs.json`), so the two cannot drift.
    #[test]
    fn the_allowlist_admits_only_the_configured_managers_scheme() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/secret_manager_refs.json"))
                .unwrap();
        let admits = |manager: Option<SecretManagerKind>, secret_ref: &str| {
            connector_allowed_patterns(manager)
                .iter()
                .any(|pattern| lakehouse_core::secret::pattern_matches(pattern, secret_ref))
        };
        for secret_ref in fixture["base_allowed"].as_array().unwrap() {
            for manager in [None, Some(SecretManagerKind::Vault)] {
                assert!(admits(manager, secret_ref.as_str().unwrap()));
            }
        }
        for secret_ref in fixture["base_refused"].as_array().unwrap() {
            for manager in SecretManagerKind::ALL.map(Some) {
                assert!(!admits(manager, secret_ref.as_str().unwrap()));
            }
        }
        let cases = fixture["allowlist"].as_array().unwrap();
        assert!(cases.len() >= 14);
        for case in cases {
            let manager = case["setting"]
                .as_str()
                .map(|name| SecretManagerKind::from_setting(name).unwrap());
            let secret_ref = case["ref"].as_str().unwrap();
            assert_eq!(
                admits(manager, secret_ref),
                case["allowed"].as_bool().unwrap(),
                "{manager:?} {secret_ref}"
            );
        }
    }

    /// With no client for the configured manager, or none configured, a
    /// reference of a manager scheme is unsupported, never an empty value.
    #[tokio::test]
    async fn a_manager_reference_without_a_manager_is_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let resolver = ConnectorSecretResolver::new(
            EnvSecretResolver::new(),
            dir.path(),
            test_keyring(),
            None,
        );
        assert!(matches!(
            resolver.resolve("vault:secret/a#k").await,
            Err(SecretError::UnsupportedRef { .. })
        ));
    }

    /// `SEC-38`: an operator-set `OIDC_JWKS_URL` is passed through exactly
    /// as given (and then no discovery request is ever made), while an
    /// unset one now leaves the address to the provider's discovery
    /// document instead of deriving the old
    /// `{issuer}/.well-known/jwks.json` path.
    #[test]
    fn oidc_config_keeps_an_explicit_jwks_url_and_otherwise_leaves_discovery_to_the_client() {
        let mut env = HashMap::new();
        env.insert(
            "OIDC_ISSUER".to_owned(),
            "https://issuer.example".to_owned(),
        );
        env.insert("OIDC_CLIENT_ID".to_owned(), "client-1".to_owned());

        let discovery = oidc_config(&Config::from_map(&env).expect("a valid test Config"))
            .expect("OIDC_ISSUER and OIDC_CLIENT_ID are both set");
        assert_eq!(discovery.jwks_url, None);

        env.insert(
            "OIDC_JWKS_URL".to_owned(),
            "https://keys.example/tenant/keys".to_owned(),
        );
        let explicit = oidc_config(&Config::from_map(&env).expect("a valid test Config"))
            .expect("OIDC_ISSUER and OIDC_CLIENT_ID are both set");
        assert_eq!(
            explicit.jwks_url.as_deref(),
            Some("https://keys.example/tenant/keys")
        );
    }
}
