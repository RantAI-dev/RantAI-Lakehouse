//! Environment-driven configuration, resolved once at startup.
//!
//! Every default below reproduces a TypeScript `process.env.X ?? "..."` (or,
//! for `LLM_KEY`, `||`) fallback verbatim. The two operators are NOT
//! interchangeable: JavaScript's `??` falls back only when the variable is
//! `undefined` (an explicitly-set empty string is preserved), while `||`
//! also falls back on the empty string. [`Config::llm_key`] is the one field
//! that uses `||` semantics — see `src/services/clients/llm.ts:10`. Every
//! other field uses `??` semantics.
//!
//! Four fields are `||` fields too, on purpose (`ADM-9 review R6`):
//! [`Config::llm_url`], [`Config::llm_model`], [`Config::smtp_port`] and
//! [`Config::smtp_from`] read an EMPTY value as "not set", so the code's own
//! default applies and the environment does not own the field. The reason is
//! the deployment: `docker-compose.yml` passes these four to the API as empty
//! strings when the operator set none, and a value that reads as a value
//! made the console's own fields read-only on every compose installation.
//! An empty address is no address, an empty port is no port and an empty
//! `From` is no sender — none of the three is worth keeping.
//!
//! Sources ported (see doc comments on each field for the exact line):
//! `src/services/clients/clickhouse.ts`, `src/services/clients/dagster.ts`,
//! `src/services/clients/llm.ts`, `src/services/clients/embed-jwt.ts`,
//! `src/app/api/alerts/run/route.ts`, `src/services/clients/notify.ts`.
//! [`Config::port`] and [`Config::database_url`] are the two exceptions:
//! both have no TypeScript counterpart to port ([`Config::port`] is
//! Rust-only, [`Config::database_url`] is Phase-2-only), and each says so
//! on its own doc comment.

use std::collections::HashMap;

use lakehouse_core::ident::Ident;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use thiserror::Error;
use uuid::Uuid;

/// Stack size of every thread of the API's tokio runtime (workers and
/// `spawn_blocking` threads), set in `main`.
///
/// phase 2 catch-up with main (sqlparser 0.63): the SQL rewrite parses and
/// visits the statements the chart builders produce, and `sqlparser`'s
/// recursive descent costs stack in proportion to subquery nesting. A binned
/// breakdown with "Other" needs about 0.5 MiB in a release build but about
/// 2.1 MiB in a debug one (`cargo run`, the dev stack), which is more than
/// tokio's default 2 MiB: whether it overflowed depended on where
/// `sqlparser`'s own stack checks fell, not on a bound. 8 MiB (the size of a
/// Linux main thread) leaves a margin of roughly 3x over the debug figure and
/// 15x over release. Stack is reserved as address space and committed only as
/// used, so the cost is nil for threads that never recurse deeply.
pub const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

/// The provider address the assistant uses when neither the environment's
/// `LLM_URL` nor the console's saved row names one (`ADM-9`).
///
/// The code's own default, kept here so the resolver and the config resolve
/// to the same address: the console's Assistant tab may set the address, and
/// the deployment's own files may name one, but the value neither of them
/// names is this one.
pub const DEFAULT_LLM_URL: &str = "https://api.minimax.io/v1";

/// The model the assistant uses when neither the environment's `LLM_MODEL`
/// nor the console's saved row names one (`ADM-9`).
pub const DEFAULT_LLM_MODEL: &str = "MiniMax-M3";
/// The `prompt` the browser sign-in sends when `OIDC_PROMPT` says nothing
/// (`Config::oidc_prompt`): `"login"`, so the provider shows its login form
/// and the person in front of the browser chooses the account. See that
/// field's doc comment for why the provider's own session is not the
/// default answer.
pub const DEFAULT_OIDC_PROMPT: &str = "login";
/// `OIDC_PROMPT`'s spelling for "send no prompt parameter at all": the
/// provider decides, and reuses the session it holds for that browser. This
/// deployment's own word, not an OIDC value — the OIDC standard's `none`
/// means something else (show no UI at all, fail when there is no session)
/// and is forwarded verbatim when it is named.
pub const OIDC_PROMPT_OFF: &str = "off";

/// Errors that can occur while resolving [`Config`] from environment
/// variables.
///
/// Only `PORT`, `CATALOG_TENANT_ID`, `AI_DEFAULT_REPLY_LANGUAGE`,
/// `AI_SEMANTIC_LAYER`, `AI_ASK_BACK`, `AI_RELEVANT_TABLES`, `AI_SQL_HELP`,
/// `CONNECTOR_TYPED_CREDENTIALS`, `EMBED_TOKEN_MAX_LIFETIME_SECONDS`,
/// `CONNECTOR_TLS_CA_FILE`, `SMTP_CA_FILE`, `LAKEHOUSE_INSTALL_MODE`,
/// `LAKEHOUSE_QUERY_ENGINE`, the two engines' mutual exclusion (`BI-44`)
/// and `TRUSTED_PROXIES` can fail resolution. `PORT` is load-bearing and Rust-only (the TypeScript
/// backend runs under Next.js and never binds a port itself), so an
/// unparseable value refusing to boot is the correct, Rust-specific failure
/// mode. `SMTP_PORT` deliberately has no equivalent error variant —
/// see the doc comment on [`Config::smtp_port`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// `PORT` was set but is not a valid `u16`.
    #[error("PORT must be a valid u16, got {0:?}")]
    InvalidPort(String),
    /// `CATALOG_TENANT_ID` was set but is not a valid UUID.
    ///
    /// Fails config resolution rather than silently falling back to
    /// `None`: unlike `SMTP_PORT`, a mistyped
    /// `CATALOG_TENANT_ID` would silently flip a deployment from "the
    /// shared catalog/Dagster-job list work for the group tenant's
    /// members" to "refused for everyone" — exactly the kind of quiet
    /// behavior change a startup failure should catch instead of a
    /// request-time surprise.
    #[error("CATALOG_TENANT_ID must be a valid UUID, got {0:?}")]
    InvalidCatalogTenantId(String),
    /// `CONNECTOR_PROBE_ALLOWED_CIDRS` holds an entry that is not a network
    /// or an address. Fails config resolution for the same reason
    /// [`ConfigError::InvalidCatalogTenantId`] does: dropping the bad entry
    /// would quietly refuse the hosts the operator meant to allow.
    #[error("CONNECTOR_PROBE_ALLOWED_CIDRS: {0}")]
    MalformedAllowedCidrs(String),
    /// `UPLOAD_MAX_CONCURRENT_PER_USER` or `UPLOAD_MAX_CONCURRENT` is set but
    /// is not a whole number of 1 or more (`SEC-17`).
    ///
    /// Fails config resolution, unlike the login-throttle numbers: a limit
    /// that silently fell back to its default would leave an operator who
    /// meant to tighten it believing it holds (fail closed). Holds the
    /// variable's name and the value as given.
    #[error("{0} must be a whole number of 1 or more, got {1:?}")]
    InvalidUploadLimit(&'static str, String),
    /// `WEBHOOK_ALLOWED_CIDRS` holds an entry that is not a network or an
    /// address (`SEC-10`). Fails config resolution for the same reason
    /// [`ConfigError::MalformedAllowedCidrs`] does: a dropped entry would
    /// quietly keep refusing the internal webhook target the operator listed.
    #[error("WEBHOOK_ALLOWED_CIDRS: {0}")]
    MalformedWebhookAllowedCidrs(String),
    /// `TRUSTED_PROXIES` holds an entry that is neither a network, nor an
    /// address, nor a compose service name (`SEC-75` decision B).
    ///
    /// Fails config resolution for the same reason
    /// [`ConfigError::MalformedWebhookAllowedCidrs`] does: a dropped
    /// entry would quietly keep refusing to trust a proxy the operator
    /// listed, and the API would then see one source for every caller.
    #[error("TRUSTED_PROXIES: {0}")]
    MalformedTrustedProxies(String),
    /// `SECRET_MANAGER` or the settings of the manager it names are unusable
    /// (`SRC-12` part B). Fails config resolution: an operator who named a
    /// manager must not get an installation that quietly has none.
    #[error("{0}")]
    SecretManager(#[from] crate::secret_manager::SettingsError),
    /// `AI_DEFAULT_REPLY_LANGUAGE` was set to something other than `"id"` or
    /// `"en"`.
    ///
    /// Fails config resolution rather than being ignored: a mistyped value
    /// would leave every message too short to detect answered in the wrong
    /// language, with nothing in the logs to explain it.
    #[error("AI_DEFAULT_REPLY_LANGUAGE must be \"id\" or \"en\", got {0:?}")]
    UnsupportedAiDefaultReplyLanguage(String),
    /// `AI_SEMANTIC_LAYER` was set to something other than `"true"` or
    /// `"false"`.
    ///
    /// Fails config resolution rather than being ignored: a typo such as
    /// `"no"` would leave the layer on for an operator who meant to turn it
    /// off, and the model would keep drafting descriptions with nothing in
    /// the logs to explain why.
    #[error(
        "AI_SEMANTIC_LAYER must be \"true\" or \"false\" (unset or empty means \"true\"), got {0:?}"
    )]
    UnsupportedAiSemanticLayer(String),
    /// `AI_ASK_BACK` was set to something other than `"true"` or `"false"`.
    ///
    /// Fails config resolution for the same reason as
    /// [`Self::UnsupportedAiSemanticLayer`]: a typo such as `"no"` would
    /// leave the chat asking questions for an operator who meant to stop it.
    #[error("AI_ASK_BACK must be \"true\" or \"false\" (unset or empty means \"true\"), got {0:?}")]
    UnsupportedAiAskBack(String),
    /// `AI_SQL_HELP` was set to something other than `"true"` or `"false"`.
    ///
    /// Fails config resolution for the same reason as
    /// [`Self::UnsupportedAiAskBack`]: a typo such as `"no"` would leave the
    /// assistant proposing SQL fixes for an operator who meant to stop it.
    #[error("AI_SQL_HELP must be \"true\" or \"false\" (unset or empty means \"true\"), got {0:?}")]
    UnsupportedAiSqlHelp(String),
    /// `AI_RELEVANT_TABLES` was set to something other than `"true"` or
    /// `"false"`.
    ///
    /// Fails config resolution for the same reason as
    /// [`Self::UnsupportedAiSemanticLayer`]: a typo such as `"0"` would
    /// leave the whole map in the prompt for an operator who meant to
    /// narrow it.
    #[error(
        "AI_RELEVANT_TABLES must be \"true\" or \"false\" (unset or empty means \"true\"), got {0:?}"
    )]
    UnsupportedAiRelevantTables(String),
    /// `CONNECTOR_TYPED_CREDENTIALS` was set to something other than `"true"`
    /// or `"false"` (`SRC-12` decision 2).
    ///
    /// Fails config resolution for the same reason as
    /// [`Self::UnsupportedAiSemanticLayer`]: a typo such as `"no"` would keep
    /// typed credentials on for an operator who meant to turn them off.
    #[error(
        "CONNECTOR_TYPED_CREDENTIALS must be \"true\" or \"false\" (unset or empty means \"true\"), got {0:?}"
    )]
    UnsupportedConnectorTypedCredentials(String),
    /// `EMBED_TOKEN_MAX_LIFETIME_SECONDS` was set to something that is not a
    /// positive whole number (`SEC-12`).
    ///
    /// Fails config resolution rather than falling back to the default: a
    /// typo such as `"24h"` would quietly keep the 24-hour limit for an
    /// operator who meant a shorter one, and `0` or a negative number would
    /// refuse every token with nothing in the logs to explain it.
    #[error(
        "EMBED_TOKEN_MAX_LIFETIME_SECONDS must be a positive whole number of seconds (unset or empty means 86400), got {0:?}"
    )]
    InvalidEmbedTokenMaxLifetime(String),
    /// `CONNECTOR_TLS_CA_FILE` names a path that cannot be read as a file
    /// (`SEC-14` part B, D5). Fails config resolution rather than falling back
    /// to Trust On First Use: an operator who set a CA meant the connector
    /// dials to verify the server against it, and an unreadable path would
    /// otherwise silently keep the trust-everything posture with nothing in
    /// the logs to explain it.
    #[error("CONNECTOR_TLS_CA_FILE must name a readable file, cannot read {0:?}")]
    UnreadableConnectorTlsCaFile(std::path::PathBuf),
    /// A set `CONNECTOR_TLS_CA_FILE` contains no valid PEM certificate. We refuse
    /// start-up rather than discovering on the first connector dial that the CA
    /// file cannot be used (SEC-14B review round 1, SHOULD-FIX 6).
    #[error("CONNECTOR_TLS_CA_FILE must contain at least one PEM certificate, found none in {0:?}")]
    EmptyConnectorTlsCaFile(std::path::PathBuf),
    /// `SMTP_CA_FILE` names a path that cannot be read as a file
    /// (`SEC-56` D5). Fails config resolution for the same reason
    /// [`ConfigError::UnreadableConnectorTlsCaFile`] does: an operator who
    /// set a CA meant the mail relay's certificate to be verified against
    /// it, and an unreadable path would otherwise be discovered on the
    /// first send — as "the mail server could not be reached", which says
    /// nothing about the file that is wrong.
    #[error("SMTP_CA_FILE must name a readable file, cannot read {0:?}")]
    UnreadableSmtpCaFile(std::path::PathBuf),
    /// A set `SMTP_CA_FILE` contains no valid PEM certificate. We refuse
    /// start-up rather than discovering on the first send that the CA
    /// bundle cannot be used (`SEC-56` D5).
    #[error("SMTP_CA_FILE must contain at least one PEM certificate, found none in {0:?}")]
    EmptySmtpCaFile(std::path::PathBuf),
    /// `LAKEHOUSE_INSTALL_MODE` was set to something other than `"full"`
    /// or `"bi-only"`. Failing start-up is the only honest answer: a typo
    /// must not silently leave a customer's data being copied into a
    /// lakehouse when they asked for an in-place installation (`BI-44`).
    #[error("LAKEHOUSE_INSTALL_MODE must be \"full\" or \"bi-only\", got {0:?}")]
    InvalidInstallMode(String),
    /// `LAKEHOUSE_QUERY_ENGINE` was set to something other than
    /// `"clickhouse"` or `"trino"`. A fallback would dial an engine the
    /// operator did not choose, so the deployment refuses to boot.
    #[error("LAKEHOUSE_QUERY_ENGINE must be \"clickhouse\" or \"trino\", got {0:?}")]
    InvalidQueryEngine(String),
    /// `bi-only` was configured with both engine URLs, or with Trino
    /// chosen but no `TRINO_URL`: the owner decided that only ONE engine
    /// runs per installation so the two never compete for the host's
    /// memory (`BI-44`). The message names the conflicting variables.
    #[error("{0}")]
    EngineMutualExclusion(String),
    /// `LAKEHOUSE_DISABLED_MODULES` names a key that is not one of the
    /// twelve signed D2 modules (`ADM-5` D8). Fails config resolution and
    /// names the bad value and every valid key, so a mistyped switch stops
    /// the API instead of silently leaving a module on.
    #[error("LAKEHOUSE_DISABLED_MODULES: {0}")]
    InvalidDisabledModule(String),
}

/// The language the copilot answers in when the user's message is too short
/// to tell (`AI_DEFAULT_REPLY_LANGUAGE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyLanguage {
    /// `AI_DEFAULT_REPLY_LANGUAGE=id`.
    Indonesian,
    /// `AI_DEFAULT_REPLY_LANGUAGE=en`.
    English,
}

impl ReplyLanguage {
    /// The name the system prompt uses for this language, the same two names
    /// `routes::ai::prompt::reply_language` returns for a detected one.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Indonesian => "Indonesian",
            Self::English => "English",
        }
    }
}

/// What kind of installation this deployment is (`BI-44`).
///
/// `Full` is the existing stack: it copies source data into the lakehouse
/// and runs every service. `BiOnly` reads the customer's own database in
/// place through ONE query engine; the lakehouse-only services (object
/// store, catalog, orchestration) are not part of the installation. The
/// default is `Full`, so every existing config and deployment is unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMode {
    /// The whole lakehouse stack (the only mode before `BI-44`).
    Full,
    /// Dashboards, Query Studio and the assistant over an external source,
    /// with no copy into the lakehouse.
    BiOnly,
}

impl InstallMode {
    /// The spelling `GET /api/settings/deployment` and the console use.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::BiOnly => "bi-only",
        }
    }

    /// Parse `LAKEHOUSE_INSTALL_MODE`: trimmed and case-insensitive, with
    /// unset or empty meaning the `Full` default. A non-empty unknown value
    /// is an error, never a silent fallback.
    fn from_env_value(raw: Option<&str>) -> Result<Self, ConfigError> {
        let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(Self::Full);
        };
        if raw.eq_ignore_ascii_case("full") {
            Ok(Self::Full)
        } else if raw.eq_ignore_ascii_case("bi-only") {
            Ok(Self::BiOnly)
        } else {
            Err(ConfigError::InvalidInstallMode(raw.to_owned()))
        }
    }
}

/// The ONE query engine a `bi-only` installation reads its source through
/// (`BI-44`). In `Full` mode both engines may run; this value names the
/// default for ad hoc queries, not a restriction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QueryEngine {
    /// `ClickHouse` external engines (`PostgreSQL`, `MySQL`, remote
    /// `ClickHouse`). The default, matching every pre-`BI-44` config.
    ClickHouse,
    /// `Trino` federated catalogs (the wider source list in
    /// `docs/core/specs/bi-44.md`).
    Trino,
}

impl QueryEngine {
    /// The spelling `GET /api/settings/deployment`, the query routes and
    /// the console use.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ClickHouse => "clickhouse",
            Self::Trino => "trino",
        }
    }

    /// Parse `LAKEHOUSE_QUERY_ENGINE`: trimmed and case-insensitive, with
    /// unset or empty meaning the `ClickHouse` default. A non-empty unknown
    /// value is an error, never a silent fallback to a different engine.
    fn from_env_value(raw: Option<&str>) -> Result<Self, ConfigError> {
        let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(Self::ClickHouse);
        };
        if raw.eq_ignore_ascii_case("clickhouse") {
            Ok(Self::ClickHouse)
        } else if raw.eq_ignore_ascii_case("trino") {
            Ok(Self::Trino)
        } else {
            Err(ConfigError::InvalidQueryEngine(raw.to_owned()))
        }
    }
}

/// Resolved application configuration.
///
/// `Debug` is implemented by hand (not derived) so secret fields
/// (`ch_password`, `llm_key`, `embed_secret`, `alerts_run_token`,
/// `smtp_pass`, `database_url`, `lakekeeper_credential_secret_ref`,
/// `rustfs_access_key_secret_ref`, `rustfs_secret_key_secret_ref`,
/// `tenant_warehouse_s3_access_key`, `tenant_warehouse_s3_secret_key`)
/// never appear in a `{:?}`-formatted log line. The three `*_secret_ref` fields
/// are references, not values (see `lakehouse_core::secret`'s module doc),
/// but are redacted anyway as defense in depth against a caller pasting a
/// raw secret into a reference field by mistake — the same stance
/// `lakehouse_store::connectors::ConnectorRow` takes for its own
/// `secret_ref` field. `database_url` is redacted in full (not field-by-field like
/// `ch_url`/`ch_password`) because Postgres connection strings embed the
/// username and password inline (`postgres://user:pass@host/db`) — there
/// is no separate "password field" to redact around. `AppState`
/// carries an `Arc<Config>` into every handler, so a stray
/// `tracing::debug!(?state)` (or any other ad-hoc debug dump) must not be
/// able to leak these into JSON logs — this repo already runs
/// `check-no-secrets.sh` in CI because a secret leaked once.
#[derive(Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each bool here is an independent, unrelated env-derived toggle \
              (SMTP_SECURE, dev-mode cookie posture, OIDC JIT provisioning, \
              the connector-probe SSRF opt-out) — a state machine or enum \
              would have to model every combination of a set that is not \
              actually a state machine"
)]
pub struct Config {
    /// Whether [`crate::connector_probe`] may dial private/internal address
    /// ranges (RFC1918, loopback, link-local including the cloud metadata
    /// endpoint, IPv6 unique-local) named by a connector's `host`.
    ///
    /// Default `false` — SSRF-safe by default. `POST /api/connectors` lets
    /// the caller choose that `host`, so without this a `connector:manage`
    /// principal gets an internal port scanner with output. This
    /// deployment's own seeded connectors (`postgres:5432`,
    /// `http://rustfs:9000`) ARE internal names, so an install that wants
    /// their tests to run opts in explicitly — an opt-in rather than a
    /// default, in compose as here (`SEC-15`: compose used to default it to
    /// `true`), so the safe posture is what a deployment gets unless it says
    /// otherwise. `true` only when the env var is exactly `"true"`.
    pub connector_probe_allow_internal_hosts: bool,
    /// Private networks a connector may dial even though the SSRF guard
    /// refuses internal addresses (`CONNECTOR_PROBE_ALLOWED_CIDRS`, e.g.
    /// `192.168.18.0/24`): the narrow alternative to
    /// `connector_probe_allow_internal_hosts`. Empty by default. See
    /// [`crate::internal_hosts`] for what the list can never open.
    pub connector_probe_allowed_cidrs: Vec<ipnet::IpNet>,
    /// Internal networks alert webhooks may call (`WEBHOOK_ALLOWED_CIDRS`,
    /// `SEC-10`), in the same format as `connector_probe_allowed_cidrs` and
    /// with the same limits (the list never opens loopback, link-local,
    /// multicast or `0/8`; see [`crate::internal_hosts`]). A separate
    /// setting, not the connector one: what a connector may dial says
    /// nothing about where an alert author may send data, and there is
    /// deliberately no "allow every internal address" switch for webhooks.
    /// Empty by default.
    pub webhook_allowed_cidrs: Vec<ipnet::IpNet>,
    /// The addresses and networks of the declared edge proxies whose
    /// `X-Forwarded-For` the API reads (`TRUSTED_PROXIES`, `SEC-75`
    /// decision B).
    ///
    /// Empty by default: with nothing trusted, every request's source is
    /// the peer address, and a header nobody vouched for is never read
    /// (fail closed).
    pub trusted_proxy_cidrs: Vec<ipnet::IpNet>,
    /// The compose service names of the declared edge proxies whose
    /// `X-Forwarded-For` the API reads (`TRUSTED_PROXIES`, `SEC-75`
    /// decision B).
    ///
    /// A name, not an address, because a compose network's addresses are
    /// not fixed: the name is resolved again every few minutes (see
    /// [`crate::client_source::refresh_trusted_proxies`]).
    pub trusted_proxy_names: Vec<String>,
    /// Test-only: lets webhook tests reach a `wiremock` listener on
    /// loopback, which no deployment setting can open. `WEBHOOK_TEST_ALLOW_ALL`
    /// is read only when compiled for tests (`cfg!(test)`), so in a service
    /// build this is always `false` whatever the environment says.
    pub webhook_test_allow_all: bool,
    /// Where connector credential files physically live
    /// (`CONNECTOR_SECRETS_DIR`, default `/run/secrets`). Refs always say
    /// `file:/run/secrets/...`, the path Dagster reads inside its own
    /// container; this moves only where the API itself reads and writes
    /// them — e.g. when it runs outside Docker, where `/run/secrets` does
    /// not exist and every stored credential would fail with a 503.
    pub connector_secrets_dir: std::path::PathBuf,
    /// The installation key managed connector credentials are sealed with
    /// (`CONNECTOR_SECRETS_KEY`: 32 random bytes, base64; `SRC-12` decision
    /// 4). `None` when unset: the config still resolves (many tests and
    /// tools do not touch credentials), but `main` refuses to start without
    /// it and the credential store refuses every write.
    pub connector_secrets_key: Option<String>,
    /// The key being retired during a key change
    /// (`CONNECTOR_SECRETS_KEY_PREVIOUS`; decision 5). It opens files, it
    /// never seals.
    pub connector_secrets_key_previous: Option<String>,
    /// CA certificate (PEM) connector dials verify the database server
    /// against (`CONNECTOR_TLS_CA_FILE`; `SEC-14` part B, D5 as amended).
    /// `None` when unset or empty: a connector dial still requires TLS but
    /// takes the server's certificate on trust (`require`, D5). Set to a path
    /// that cannot be read, start-up fails
    /// ([`ConfigError::UnreadableConnectorTlsCaFile`]) — never a silent
    /// fall-back to the trust-everything posture.
    pub connector_tls_ca_file: Option<std::path::PathBuf>,
    /// The CA certificates the SMTP relay's own certificate may chain to
    /// (`SMTP_CA_FILE`; `SEC-56` D1/D6).
    ///
    /// `None` when unset or empty: the mail sender trusts the built-in
    /// roots only, exactly as it did before this setting existed (D1). The
    /// bundle's CAs are ADDED to those roots, never put in their place
    /// (D2), and the hostname check stays on (D3). The bundle is read once,
    /// here, and kept in memory: the send path does no file I/O (D6).
    pub smtp_ca: Option<lakehouse_notify::SmtpCaBundle>,
    /// The path `SMTP_CA_FILE` named, kept for the [`std::fmt::Debug`]
    /// output: the bundle itself prints its count and nothing else
    /// (`SEC-56` D9), and an operator reading a start-up log wants the
    /// path, not a count.
    pub smtp_ca_file: Option<std::path::PathBuf>,
    /// The installation's secret manager and how to sign in to it
    /// (`SECRET_MANAGER` and its manager's variables; `SRC-12` part B). The
    /// sign-in settings are secrets: this field's `Debug` prints the manager
    /// only.
    pub secret_manager: crate::secret_manager::SecretManagerSettings,
    /// Whether a user may type a credential value (`CONNECTOR_TYPED_CREDENTIALS`,
    /// default on; only the exact word `false` turns it off). Off leaves
    /// "reference a secret in the secret manager" as the only way to give a
    /// connector a credential (`SRC-12` decision 2).
    pub connector_typed_credentials: bool,
    /// The address of this product's own OAuth callback as the provider and the
    /// person's browser reach it (`CONNECTOR_OAUTH_REDIRECT_URI`, for example
    /// `https://console.example.com/api/connectors/oauth/callback`; `SRC-12`
    /// part C). Operator-set, never taken from a request (the same open-redirect
    /// reasoning as `oidc_redirect_uri`). Unset: starting an OAuth sign-in is
    /// refused with a message that names this setting. It is also the address the
    /// connector form shows, to be copied into the provider's app settings.
    pub connector_oauth_redirect_uri: Option<String>,
    /// Gate-only switch (`CONNECTOR_OAUTH_ALLOW_HTTP`, default off; only the exact
    /// word `true` turns it on): admit `http://` token, revocation and sign-in
    /// addresses of an `OAuth2` connector. Every address the product dials for
    /// `OAuth2` carries a client secret or a refresh token, so `https` is the
    /// rule; this exists so the acceptance gate (`ops/g6`) can run its own
    /// provider on a private network without a certificate. Never set it on a
    /// real installation. The address check (`resolve_checked`) applies either way.
    pub connector_oauth_allow_http: bool,
    /// Where the API reaches `Kafka Connect`'s REST API (`KAFKA_CONNECT_URL`,
    /// `SRC-4` slice 2, ADR 0016). `None` when unset or blank: a change-capture
    /// connector then answers `supported: false` with a fixed sentence instead
    /// of dialing a guessed address (fail closed). Operator-set, never taken
    /// from a request; the address is internal to the deployment's network.
    pub kafka_connect_url: Option<String>,
    /// The broker's address as `Kafka Connect` reaches it (`CDC_KAFKA_BOOTSTRAP`,
    /// the variable the code location's applier reads too; `SRC-4` slice 3,
    /// decision S3-b). A `MySQL` or `SQL Server` connector keeps its schema
    /// history in a topic on this broker and cannot start without it; unset, such
    /// a connector answers the same fixed "not configured" sentence as an unset
    /// `KAFKA_CONNECT_URL`. `PostgreSQL` does not need it.
    pub cdc_kafka_bootstrap: Option<String>,
    /// The directory the API writes each change-capture connector's source
    /// password into (`CDC_SECRETS_DIR`, `SRC-4` decision S2-a). Default
    /// `/run/cdc-secrets`, the `tmpfs` volume `docker-compose.yml` mounts here
    /// and read-only in `kafka-connect` at the SAME path, because the connector
    /// JSON names the file by this path. Set it only in a test.
    pub cdc_secrets_dir: String,
    /// The kind of installation (`LAKEHOUSE_INSTALL_MODE`, `BI-44`).
    /// `Full` by default: adding the variable to an existing deployment
    /// changes nothing. `BiOnly` makes the API report lakehouse-only
    /// services as unchecked and refuses to dial an engine the operator
    /// did not choose — see [`Config::engine_allowed`].
    pub install_mode: InstallMode,
    /// The query engine chosen for this installation
    /// (`LAKEHOUSE_QUERY_ENGINE`, `BI-44`). `ClickHouse` by default. In
    /// `Full` mode this only sets the default engine of an ad hoc query; in
    /// `BiOnly` mode it is the ONLY engine the API may use.
    pub query_engine: QueryEngine,
    /// `ClickHouse` HTTP interface URL. Default
    /// `"http://localhost:18123"` (`clickhouse.ts:11`, `??`).
    pub ch_url: String,
    /// `ClickHouse` basic-auth user. Default `"default"`
    /// (`clickhouse.ts:12`, `??`).
    pub ch_user: String,
    /// `ClickHouse` basic-auth password. Default `""`
    /// (`clickhouse.ts:13`, `??` — an explicitly empty value is preserved,
    /// not re-defaulted).
    pub ch_password: String,
    /// Dagster GraphQL endpoint. Default
    /// `"http://localhost:13030/graphql"` (`dagster.ts:6`, `??`).
    pub dagster_url: String,
    /// Dagster repository name. Default `"__repository__"`
    /// (`dagster.ts:7`, `??`).
    pub dagster_repo: String,
    /// Dagster repository location. Default
    /// `"dispar_orchestrate.definitions"` (`dagster.ts:8`, `??`).
    pub dagster_location: String,
    /// LLM chat-completions base URL. Default
    /// `"https://api.minimax.io/v1"` (`llm.ts:7`, `??`).
    ///
    /// An EMPTY `LLM_URL` is "not set": the default applies, and the
    /// environment does not own the address (`ADM-9 review R6`), so the
    /// console may set one.
    pub llm_url: String,
    /// Whether `LLM_URL` was set and non-empty. `llm_url` is the
    /// environment's value or the code default, so it alone cannot tell an
    /// operator who set `LLM_URL` from one who never set it; the
    /// console-settings resolver (`ADM-9`) needs exactly that to answer a
    /// field's `source` and refuse a console write over an environment
    /// value (`ADM-9 review R4`, the same rule as
    /// [`Config::smtp_port_from_env`]).
    pub llm_url_from_env: bool,
    /// LLM model name. Default `"MiniMax-M3"` (`llm.ts:8`, `??`).
    ///
    /// An EMPTY `LLM_MODEL` is "not set", like [`Config::llm_url`]
    /// (`ADM-9 review R6`).
    pub llm_model: String,
    /// Whether `LLM_MODEL` was set and non-empty — the model half of
    /// [`Config::llm_url_from_env`] (`ADM-9 review R4`).
    pub llm_model_from_env: bool,
    /// LLM API key: `LLM_KEY`, falling back to `MINIMAX_API_KEY`, falling
    /// back to `""` (`llm.ts:10`, `||` — an explicitly *empty* `LLM_KEY`
    /// also falls through to `MINIMAX_API_KEY`, unlike every other field
    /// here).
    pub llm_key: String,
    /// Embed JWT signing secret. `None` when unset or empty (truthy check).
    /// `SEC-12`: this is the ONLY source. No secret is generated or stored
    /// any more (the TypeScript and the earlier Rust fell back to a
    /// plain-text `console.app_kv` row); `None` means signed embedding is
    /// unavailable and says so, while the API still starts.
    pub embed_secret: Option<String>,
    /// Base URL of the Gotenberg container that makes PDFs (`GOTENBERG_URL`,
    /// `BI-1` D1/D5). `None` when unset or empty. Operator configuration,
    /// never taken from a request.
    pub gotenberg_url: Option<String>,
    /// The key render tokens are signed with (`RENDER_TOKEN_SECRET`, `BI-1`
    /// review fix (BLOCKER) R1). Server-only and independent of every other
    /// secret: `EMBED_SECRET` is held by the embedding customer, and a render
    /// token reads as whichever person it names. `None` when unset or empty:
    /// PDF export is then not set up (fail closed).
    pub render_token_secret: Option<lakehouse_core::secret::SecretValue>,
    /// The console's address as the Gotenberg container reaches it
    /// (`CONSOLE_INTERNAL_URL`, e.g. `http://lakehouse-frontend:3000`): the
    /// print view lives at `<this>/render/dashboard/<token>`. `None` when
    /// unset or empty. PDF export needs this, `GOTENBERG_URL` and
    /// `RENDER_TOKEN_SECRET` (the render token's key); any one missing means "PDF
    /// export is not set up on this deployment" (feature decision 6).
    pub console_internal_url: Option<String>,
    /// The console's address as people open it (`CONSOLE_PUBLIC_URL`, e.g.
    /// `https://lakehouse.example.com`): the link in a scheduled report's email
    /// (`RPT-1`) is `<this>/dashboards/<id>`. Operator configuration, never
    /// taken from a request (a header the caller controls would put a link of
    /// their choosing in an email to others). `None` when unset, empty or not an
    /// `http(s)` address: the email then has no link and says nothing about one.
    pub console_public_url: Option<String>,
    /// The longest lifetime (`exp - iat`) a signed embed token may have, in
    /// seconds (`SEC-12`). `EMBED_TOKEN_MAX_LIFETIME_SECONDS`; default
    /// 86400. A value that is not a positive integer fails start-up
    /// ([`ConfigError::InvalidEmbedTokenMaxLifetime`]).
    pub embed_token_max_lifetime_seconds: u64,
    /// Shared token required to call `/api/alerts/run`. `None` when unset,
    /// meaning the endpoint requires no auth (`alerts/run/route.ts:16-19`,
    /// truthy check).
    pub alerts_run_token: Option<String>,
    /// SMTP host. `None` when unset — email delivery is disabled
    /// (`notify.ts:32-33`, truthy check).
    pub smtp_host: Option<String>,
    /// SMTP port. Default `587` (`notify.ts:37`, `??`). An unparseable
    /// `SMTP_PORT` also falls back to `587` (with a `tracing::warn!` naming
    /// the bad value) rather than failing config resolution: the
    /// TypeScript's `Number(process.env.SMTP_PORT ?? 587)` never throws — a
    /// bad value there degrades to a broken email send, not a boot failure.
    /// SMTP is not load-bearing for the API surface, so in a big-bang
    /// cutover a stray `SMTP_PORT=` must not take the whole process down;
    /// `PORT` (below) is the one field that legitimately still hard-fails,
    /// since it is Rust-only and load-bearing.
    ///
    /// An EMPTY `SMTP_PORT` is "not set" and NOT a bad value
    /// (`ADM-9 review R6`): the default applies and nothing is logged — a
    /// warning would name a value the operator never chose.
    pub smtp_port: u16,
    /// Whether `SMTP_PORT` was set and non-empty (and parsed). `smtp_port`
    /// is the parsed value or the 587 default, so it alone cannot tell an
    /// operator who set `SMTP_PORT=587` from one who never set it; the
    /// console-settings resolver (`ADM-7`) needs exactly that to answer a
    /// field's `source` and refuse a console write over an environment
    /// value.
    pub smtp_port_from_env: bool,
    /// Whether to use implicit TLS: the *effective* value nodemailer would
    /// use, matching `notify.ts:40` in full —
    /// `SMTP_SECURE === "true" || port === 465`, not just the raw env var.
    ///
    /// H2: the TS call site ORs in a `port === 465` rule that a bare
    /// `SMTP_SECURE` passthrough would silently drop, leaving it as an
    /// obligation on whatever caller eventually sends email — a caller that
    /// doesn't exist yet, and so has no chance to enforce it. Folding the
    /// rule in here, at config-resolution time (where `smtp_port` is
    /// already known), means this field is always the complete, correct
    /// answer and there is nothing left for a future caller to get wrong.
    pub smtp_secure: bool,
    /// SMTP auth username. `None` when unset, in which case the
    /// TypeScript sends no auth at all (`notify.ts:41`, truthy check).
    pub smtp_user: Option<String>,
    /// SMTP auth password. Default `""` (`notify.ts:41`, `??`).
    pub smtp_pass: String,
    /// SMTP `From` header. `SMTP_FROM`, falling back to `SMTP_USER`,
    /// falling back to `"rantai-lake@localhost"` (`notify.ts:44`, `??`
    /// chain).
    ///
    /// An EMPTY value at any step of the chain is "not set" at that step
    /// (`ADM-9 review R6`): an empty `From` is no sender, and no mail
    /// server accepts one.
    pub smtp_from: String,
    /// Whether `SMTP_FROM` was set and non-empty. `smtp_from` is the
    /// fallback-chain result, so it alone cannot tell `SMTP_FROM` from the
    /// `SMTP_USER`/literal fallback; the console-settings resolver (`ADM-7`)
    /// needs that to answer `from`'s `source` (the `From` address is its own
    /// console field, independent of the auth `SMTP_USER`).
    pub smtp_from_from_env: bool,
    /// Port this service listens on. Default `8080`. Not derived from the
    /// TypeScript (which runs under Next.js), specific to this Rust
    /// service.
    pub port: u16,
    /// Whether this process is running in local development. Controls
    /// ONLY the `Secure` attribute on the auth session cookie (see
    /// `routes::auth`) — never any other request behavior, and NEVER
    /// bypasses authentication itself (there is no such flag in this
    /// codebase; see Task 3.2's report for why `AUTH_DISABLED`-style
    /// escape hatches were rejected).
    ///
    /// Resolved from `APP_ENV`, falling back to `NODE_ENV` (the same
    /// variable the Next.js frontend already sets) — `true` only when the
    /// value is exactly `"development"` or `"local"`; `false` (the safe
    /// default) otherwise, including when both are unset. Failing closed
    /// to `Secure=true` on a misconfigured/unset environment is the right
    /// default: a deployment that forgot to set `APP_ENV` must not
    /// silently ship a cookie that survives plaintext HTTP.
    pub is_dev: bool,
    /// Email for the idempotent bootstrap admin account (see
    /// `main::bootstrap_admin`). `None` when unset — no bootstrap admin is
    /// created, and startup logs instructions for setting this and
    /// [`Self::auth_bootstrap_password`].
    pub auth_bootstrap_email: Option<String>,
    /// Password for the idempotent bootstrap admin account. `None` when
    /// unset. Never logged or rendered — see the [`Config`] type doc
    /// comment.
    pub auth_bootstrap_password: Option<String>,
    /// `OIDC` issuer URL (Task 3.5). `None` when unset — `OIDC` is treated
    /// as unconfigured and [`crate::state::AuthState::oidc`] stays `None`,
    /// exactly as if this field never existed (local password auth keeps
    /// working; nothing fails at boot). Both this AND
    /// [`Self::oidc_client_id`] must be set for `OIDC` to be considered
    /// configured — see `crate::state::AppState::new`.
    pub oidc_issuer: Option<String>,
    /// This application's client id as registered with the `OIDC`
    /// provider. `None` when unset.
    pub oidc_client_id: Option<String>,
    /// `OIDC` client secret. `None` when unset. Sent during authorization-code
    /// exchange at `routes/auth.rs` (`oidc_callback`) when configured. Kept
    /// out of `Debug`.
    pub oidc_client_secret: Option<String>,
    /// A short, operator-chosen label for the configured provider (e.g.
    /// `"okta"`, `"entra"`). Combined with `"oidc:"` to form
    /// `auth_identity.provider`. Default `"default"`.
    pub oidc_provider_name: String,
    /// Whether `OIDC_PROVIDER_NAME` was set and non-empty in the environment.
    pub oidc_provider_name_from_env: bool,
    /// Explicit override for the JWKS endpoint URL. `None` when unset, in
    /// which case `SEC-38` applies: the address is the `jwks_uri` from the
    /// provider's discovery document
    /// (`{issuer}/.well-known/openid-configuration`), read on the first
    /// key lookup and cached with the key set. Set this only when a
    /// provider's discovery document is unavailable or names a key set
    /// this deployment cannot reach; an explicit value is used exactly as
    /// given and no discovery request is made.
    pub oidc_jwks_url: Option<String>,
    /// Whether an unrecognized `OIDC` subject is allowed to provision a new
    /// `app_user`. Default `false` — see
    /// `lakehouse_auth::oidc::OidcConfig::jit_provisioning`'s doc comment
    /// for why the default matters. `true` only when `OIDC_JIT_PROVISIONING`
    /// is exactly `"true"`.
    pub oidc_jit_provisioning: bool,
    /// Whether `OIDC_JIT_PROVISIONING` was set and non-empty in the environment.
    pub oidc_jit_provisioning_from_env: bool,
    /// Whether this provider's emails are trusted even when the token does
    /// not carry `email_verified: true` (`SEC-65` D3). Default `false` —
    /// the safe value the task establishes. `true` only when
    /// `OIDC_TRUST_EMAIL` is exactly `"true"` (`AGENTS.md`: booleans from
    /// the environment are parsed that way).
    pub oidc_trust_email: bool,
    /// Whether `OIDC_TRUST_EMAIL` was set and non-empty in the environment.
    pub oidc_trust_email_from_env: bool,
    /// Maps an `OIDC` group/role claim value to a local `role.name`, parsed
    /// from `OIDC_ROLE_MAP` (e.g.
    /// `"lakehouse-admins=Platform Admin,analysts=Analyst"`). Empty when
    /// unset. See [`parse_role_map`].
    pub oidc_role_map: HashMap<String, String>,
    /// Whether `OIDC_ROLE_MAP` was set and non-empty in the environment.
    pub oidc_role_map_from_env: bool,
    /// Which claim in an `OIDC` token carries the caller's groups/roles.
    /// Default `"groups"`.
    pub oidc_groups_claim: String,
    /// Whether `OIDC_GROUPS_CLAIM` was set and non-empty in the environment.
    pub oidc_groups_claim_from_env: bool,
    /// Clock-skew tolerance (seconds) `OIDC` token validation applies to
    /// `exp`/`nbf`. Default `60`. An unparseable value falls back to the
    /// default (like [`Self::smtp_port`], not load-bearing enough to fail
    /// boot over).
    pub oidc_clock_skew_seconds: u64,
    /// Authorization endpoint of the `OIDC` provider, for the
    /// browser-redirect login flow. `None` when unset. Read ONLY from
    /// `OIDC_AUTHORIZE_URL` — never taken from a request, so a caller
    /// cannot redirect a login to an arbitrary host.
    pub oidc_authorize_url: Option<String>,
    /// Token endpoint of the `OIDC` provider, used to exchange an
    /// authorization code for tokens. `None` when
    /// unset. Read ONLY from `OIDC_TOKEN_URL` — never taken from a
    /// request.
    pub oidc_token_url: Option<String>,
    /// This deployment's fixed callback URL, registered with the `OIDC`
    /// provider ahead of time — the redirect URI is fixed from
    /// configuration, never a request parameter, so it cannot be steered
    /// to an attacker-controlled host. `None` when unset. Read ONLY from
    /// `OIDC_REDIRECT_URI` — never taken from a request, closing the open-
    /// redirect class a request-supplied `redirect_uri` would allow.
    pub oidc_redirect_uri: Option<String>,
    /// This deployment's address the provider sends the browser back to
    /// after an RP-initiated logout (`OIDC_POST_LOGOUT_REDIRECT_URI`). It
    /// must be registered with the provider as a valid post-logout redirect
    /// URI, or the provider refuses the logout. `None` when unset: the
    /// sign-out then ends this deployment's session only, and the provider
    /// keeps its own session for that browser — which is why the next
    /// sign-in would land on the account that signed in last.
    ///
    /// Read ONLY from the environment — never from a request, so a caller
    /// cannot steer a sign-out to an arbitrary host.
    pub oidc_post_logout_redirect_uri: Option<String>,
    /// The `prompt` parameter the browser sign-in sends to the provider
    /// (`"login"`, `"consent"`, `"select_account"`, …). Read ONLY from
    /// `OIDC_PROMPT` — never from a request, so a caller cannot change how
    /// the provider is asked to authenticate.
    ///
    /// Default [`DEFAULT_OIDC_PROMPT`] (`"login"`): the provider shows its
    /// login form on every sign-in, so the person in front of the browser
    /// chooses the account. Without it a provider that still holds a session
    /// for that browser answers the sign-in request from it and the person is
    /// silently signed in as whoever used that browser last — a surprise on
    /// a shared machine, and the reason "sign out, then sign in again" could
    /// land on the previous person's account.
    ///
    /// [`OIDC_PROMPT_OFF`] (`"off"`) is this deployment's own spelling for
    /// "send no prompt parameter at all": the provider then decides, and
    /// reuses the session it holds for that browser. It is not an OIDC
    /// value and is never forwarded — the OIDC standard's own `none` (which
    /// asks the provider to show no UI at all, and to fail when there is no
    /// session) is forwarded verbatim when it is named.
    ///
    /// An empty value is the default, not an opt-out: compose always passes
    /// this variable (as every other `OIDC_*` one), so "empty" cannot mean
    /// "the operator said nothing".
    pub oidc_prompt: String,
    /// Whether `OIDC_PROMPT` was set and non-empty in the environment — the
    /// difference between "the operator named a prompt" and "the operator
    /// said nothing, so the default applies".
    pub oidc_prompt_from_env: bool,
    /// Lakekeeper Iceberg REST catalog base URI (P1,
    /// `lakehouse-iceberg::IcebergClientConfig::catalog_uri`). Default
    /// matches `docker-compose.yml`'s `lakekeeper` service port mapping.
    /// Rust/Phase-1b-only: no TypeScript equivalent, since the original
    /// backend never spoke to a catalog.
    pub lakekeeper_catalog_uri: String,
    /// Lakekeeper warehouse identifier this deployment writes Bronze
    /// tables into. Already the fully-resolved warehouse name — see ADR
    /// 0003 for the `TENANT_ID` → warehouse naming convention; this field
    /// is NOT `TENANT_ID` itself, callers that need the mapping applied
    /// combine `tenant::TENANT_ID` with the convention ADR 0003 defines.
    /// Default `"default"`.
    pub lakekeeper_warehouse: String,
    /// `ICEBERG_QUERY_DB` — the `ClickHouse` `DataLakeCatalog` database
    /// this API reads Iceberg tables through (compose's
    /// `clickhouse-iceberg-init` creates it as `icecat_api`). Used to
    /// resolve an Iceberg table's real columns for policy enforcement
    /// (`policy_engine`) and to read Iceberg-only catalog assets
    /// (`routes::catalog`, `routes::catalog_profile`). `None` when unset
    /// or not a plain identifier: Iceberg tables then stay unreadable
    /// through those paths, and a governed one is refused, never read raw.
    pub iceberg_query_db: Option<Ident>,
    /// Base URL of Lakekeeper's own `management/v1/*` REST API (e.g.
    /// `http://lakekeeper:8181`), used ONLY by
    /// `lakehouse_auth::openfga::LakekeeperAdminClient`
    /// to look up/create a tenant's warehouse and grant this stack's
    /// machine principals onto it. Deliberately a
    /// separate field from [`Self::lakekeeper_catalog_uri`], not the same
    /// value with a suffix stripped at the call site: the catalog URI
    /// always carries Lakekeeper's Iceberg REST catalog path
    /// (`.../catalog`, ADR 0010/0011), while the management API lives at
    /// the bare host — grepped for an existing `LAKEKEEPER_URL`/
    /// `lakekeeper_url`-shaped field first (AGENTS rule 4) and found none;
    /// `docker-compose.yml`'s `LAKEKEEPER_BASE_URI` (used by the
    /// `gold-export`/`g1`-style test runners) is the same shape and this
    /// field reads the SAME env var name for consistency. Default
    /// `"http://localhost:8181"`, matching
    /// [`Self::lakekeeper_catalog_uri`]'s dev-default host/port.
    pub lakekeeper_base_url: String,
    /// `secretRef` (see `lakehouse_core::secret`) for Lakekeeper's own
    /// `OAuth2` client-credential, when Lakekeeper authorization is enabled.
    /// `None` when unset, meaning Lakekeeper is assumed to be running in
    /// no-auth (open) mode — see the P1b report for R1's status in this
    /// deployment. This field carries a REFERENCE (an `env:VAR_NAME`
    /// string), never a credential value — same guarantee
    /// `lakehouse_store::connectors`'s `secret_ref` field carries, and
    /// resolved the same way, through a
    /// `lakehouse_core::secret::SecretResolver`.
    pub lakekeeper_credential_secret_ref: Option<String>,
    /// S3-compatible object store endpoint backing the Lakekeeper
    /// warehouse (`RustFS` by default; `SeaweedFS` in P2 — see
    /// `docs/STORAGE-COMPATIBILITY.md`, once P2 lands). Default matches
    /// `docker-compose.yml`'s `rustfs` service port mapping.
    pub rustfs_s3_endpoint: String,
    /// S3 region string sent to the object store client. `RustFS` does not
    /// enforce AWS region semantics, but the S3 API requires *a* value.
    /// Default `"us-east-1"`.
    pub rustfs_s3_region: String,
    /// Bucket the lakehouse warehouse's Iceberg tables live under. Default
    /// matches `docker-compose.yml`'s `LAKEHOUSE_WAREHOUSE_BUCKET` default.
    pub lakehouse_warehouse_bucket: String,
    /// `secretRef` for the `RustFS`/S3 access key. Only used as a fallback
    /// when Lakekeeper is not vending per-table credentials (e.g. a direct
    /// `object_store` health check outside the catalog path) — the G1 test
    /// itself must NOT use this field on the write path; see
    /// `lakehouse-iceberg`'s crate doc comment on why vended credentials,
    /// not static ones, are the point. `None` when unset.
    pub rustfs_access_key_secret_ref: Option<String>,
    /// `secretRef` for the `RustFS`/S3 secret key. Same caveat as
    /// [`Self::rustfs_access_key_secret_ref`].
    pub rustfs_secret_key_secret_ref: Option<String>,
    /// Postgres connection string for Phase 2 OLTP storage (`lakehouse-store`).
    /// **No default** (`SEC-37`): unset (or empty) is `""`, which
    /// [`crate::state::AppState::new`] turns into "no Postgres pool" — the
    /// state `main` already handles with a warning and every Phase 2 route
    /// answers 503 for. It used to default to a `localhost:5432` DSN whose
    /// user and password were both written in the repository — a default
    /// credential (`AGENTS.md` rule 5); compose always sets `DATABASE_URL`
    /// (built from the must-set `POSTGRES_PASSWORD`), so only a run outside
    /// compose can reach the unset state. Rust/Phase-2-only: no TypeScript
    /// equivalent exists, since Phase 1 never wrote to persistent storage.
    /// An unreachable or
    /// misconfigured Postgres is deliberately NOT a boot-time failure — see
    /// the doc comment on `lakehouse_store::connect_lazy` — so, unlike
    /// `port`, this field has no dedicated [`ConfigError`] variant either;
    /// whatever non-empty string is here is handed to `connect_lazy` as-is
    /// and any problem with it surfaces lazily, at first use, as an ordinary
    /// request-time error.
    pub database_url: String,
    /// The password of the console's OWN database role
    /// (`LAKEHOUSE_DB_APP_PASSWORD`, `SEC-78` decision 1). `None` when unset
    /// or empty.
    ///
    /// Only the `migrate` command needs it: it is what sets the role's
    /// password, and the server path never holds it (the server connects
    /// with the role, not with its password). It is a
    /// [`lakehouse_core::secret::SecretValue`], so it is neither logged nor
    /// printed.
    pub db_app_password: Option<lakehouse_core::secret::SecretValue>,
    /// The password of the source reader role (`LAKEHOUSE_DB_SOURCE_READER_PASSWORD`,
    /// `ops-145` decision 1). `None` when unset or empty.
    ///
    /// Only the `migrate` command needs it, for the same reason as
    /// [`Self::db_app_password`]. The Dagster code location holds this
    /// password, never the console's.
    pub db_source_reader_password: Option<lakehouse_core::secret::SecretValue>,
    /// The schemas the source reader role may read (`SOURCE_READER_SCHEMAS`,
    /// `ops-145` decision 2): a comma list, default `ingest_demo`.
    ///
    /// Only the `migrate` command reads it. A console schema in the list is
    /// refused there, see [`crate::db_roles::setup_source_reader_role`].
    pub source_reader_schemas: Vec<String>,
    /// ADR 0010/0011 — path to a file holding the `gold-export` Lakekeeper
    /// principal's pre-minted static bearer token (`iceberg-catalog-rest`'s
    /// `token` property — see `lakehouse-iceberg::catalog`'s module doc on
    /// why this build uses a static token, not an `OAuth2` exchange).
    /// Deliberately a **file path**, not a `secretRef`: the token is
    /// minted at compose bring-up by `ops/oidc-mock` onto a shared volume
    /// (`lakehouse_oidc_tokens`) every writer in this stack already reads
    /// directly from disk the same way (`docker-compose.yml`'s
    /// `g1-test-runner`, `trino`, ...; SRC-4 S2 review SHOULD-FIX 2) — there is no
    /// static value to put behind an `env:` `secretRef` ahead of time.
    /// Always set to a default path — `/tokens/gold-export.jwt`, matching
    /// where `docker-compose.yml`'s `lakehouse-api` service mounts the
    /// shared token volume — rather than `None`-when-unset: unlike a real
    /// secret, there is no meaningful "intentionally absent" state here,
    /// only "the file isn't there (yet)", which `routes::gold` treats as
    /// Gold export being unconfigured (503) at request time, when it
    /// actually tries to read the file.
    pub lakekeeper_gold_export_token_file: String,
    /// WS2 amendment A0 (ADR 0011 Decision 4) — path to a file holding the
    /// `lakehouse-api-reader` Lakekeeper principal's pre-minted static
    /// bearer token, read by WS2's `/api/lakehouse/*` catalog routes
    /// through the shared `crate::lakekeeper_token::read_token_file`
    /// helper (the same one [`Self::lakekeeper_gold_export_token_file`]
    /// uses). A separate, narrower-scoped principal from `gold-export`:
    /// `gold-export` can create/modify/select, and these routes only ever
    /// read catalog metadata.
    ///
    /// Same "always a default path, never `None`-when-unset" shape as
    /// [`Self::lakekeeper_gold_export_token_file`], and the same no-refresh
    /// caveat: the file is re-read on every (re)connect, so a re-minted
    /// token is picked up without restarting this process, but nothing
    /// re-mints one before its 30-day expiry (ADR 0011's known gap).
    pub lakekeeper_read_token_file: String,
    /// Path to a file holding an ADMIN-scoped Lakekeeper
    /// bearer token, read by `AppState::lakekeeper_admin` through the same
    /// shared `crate::lakekeeper_token::read_token_file` helper
    /// [`Self::lakekeeper_gold_export_token_file`]/
    /// [`Self::lakekeeper_read_token_file`] already use (AGENTS rule 4: no
    /// second reader). Unlike those two narrower-scoped principals, this
    /// token must be able to call Lakekeeper's `management/v1/*` API
    /// (create warehouses, grant permissions) — `POST
    /// /api/identity/tenants`'s provisioning path is the
    /// only caller. Same "always a default path, never `None`-when-unset"
    /// shape as those two fields: default `/tokens/admin.jwt`, matching the
    /// compose mount path `lakekeeper-authz-init` already uses for its own
    /// admin token (`docker-compose.yml`), which mounts the same volume
    /// subpath into `lakehouse-api`. A missing or unreadable file leaves
    /// `AppState::lakekeeper_admin` at `None` (provisioning degrades to
    /// unavailable) rather than panicking at boot or constructing a client
    /// with an empty-string token that would only surface as a confusing
    /// 401 from Lakekeeper later.
    pub lakekeeper_admin_token_file: String,
    /// DATA-5 / ADR 0016 point 4 — the storage address an operator
    /// PUBLISHES for outside readers.
    ///
    /// `Lakekeeper` vends the deployment's own internal name
    /// (`http://rustfs:9000`), which resolves only inside the deployment,
    /// so the API's door (`routes::iceberg_door`) swaps it for this one in
    /// a table-load and a credentials response. `None` when unset, and
    /// unset means OUTSIDE READING IS OFF: every door route answers 503
    /// naming this setting, and the console says "Not measured" with that
    /// reason — never a count of zero, and never a vended address an
    /// outside tool cannot reach.
    ///
    /// Not a secret: it is an address, not a credential.
    pub outside_s3_endpoint: Option<String>,
    /// DATA-5 / ADR 0016 point 3 — path to a file holding the
    /// `outside-readers` Lakekeeper principal's pre-minted static bearer
    /// token: the identity the door forwards an outside tool's catalog
    /// call under (the tool's own key never reaches `Lakekeeper`).
    ///
    /// Same "always a default path, never `None`-when-unset" shape, and
    /// the same shared reader, as
    /// [`Self::lakekeeper_gold_export_token_file`] and
    /// [`Self::lakekeeper_read_token_file`] (AGENTS rule 4: no second
    /// reader). An empty value means the setting is unset, which the door
    /// reports as "not set up" (503) rather than trying to read it.
    pub lakekeeper_outside_read_token_file: String,
    /// S3-compatible endpoint `POST /api/identity/tenants` creates tenant
    /// Lakekeeper warehouses against. `None` when unset.
    ///
    /// A DEDICATED setting, not [`Self::rustfs_s3_endpoint`] (the process's
    /// own object-store client config, used for the shared warehouse's
    /// health check) — ADR 0002 Addendum 2's rule ("the allowlist must
    /// never name a secret the API's own process depends on") applies here
    /// by the same reasoning even though this is a plain endpoint URL, not
    /// a `secretRef`: keeping tenant-warehouse provisioning's storage
    /// config namespaced separately from this process's own means a future
    /// change to one (e.g. rotating `RUSTFS_S3_ENDPOINT` for the shared
    /// warehouse) cannot silently also repoint where every NEW tenant's
    /// data lands. A deployment MAY set this to the same value as
    /// `RUSTFS_S3_ENDPOINT` — the local compose stack does — but the two
    /// settings are never read from each other.
    ///
    /// Together with [`Self::tenant_warehouse_s3_access_key`]/
    /// [`Self::tenant_warehouse_s3_secret_key`], this being unset is what
    /// makes tenant-warehouse provisioning REFUSE honestly
    /// (`lakehouse_api::error::tenant_warehouse_storage_not_configured`)
    /// rather than attempt a call `Lakekeeper` would reject — see
    /// `routes::identity::create_tenant`'s module doc comment.
    pub tenant_warehouse_s3_endpoint: Option<String>,
    /// Bucket every tenant warehouse is created under
    /// (`storage-profile.bucket`; tenants are separated within it by
    /// `key-prefix`, not by bucket).
    ///
    /// MUST NOT equal [`Self::lakehouse_warehouse_bucket`] — every
    /// deployment's `lakekeeper-warehouse-init` (`docker-compose.yml`)
    /// creates the shared `default` warehouse at THAT bucket's storage
    /// profile ROOT, with no `key-prefix` at all. `Lakekeeper` refuses to
    /// create a second warehouse anywhere inside a bucket a root-level
    /// profile already claims (`CreateWarehouseStorageProfileOverlap`), so
    /// pointing tenant warehouses at the same bucket makes EVERY tenant
    /// provisioning attempt fail this way, regardless of `key-prefix` —
    /// this was `routes::identity::tenant_warehouse_storage`'s bug before
    /// this field existed (it read `lakehouse_warehouse_bucket` directly).
    /// `tenant_warehouse_storage` refuses honestly when the two are equal,
    /// at the same point it refuses when unset — see that function's doc
    /// comment. Default `"lakehouse-tenant-warehouses"`, a name that is
    /// never `lakehouse_warehouse_bucket`'s own default
    /// (`"lakehouse-warehouse"`) so a deployment that sets neither still
    /// gets two distinct buckets, not a same-named collision.
    pub tenant_warehouse_s3_bucket: String,
    /// S3 region string sent to `Lakekeeper` for a tenant warehouse's
    /// `storage-profile.region`. Non-secret, so — unlike the endpoint/
    /// access-key/secret-key trio above — this has a sane default rather
    /// than gating the "is tenant warehouse storage configured" check:
    /// `RustFS`/most on-prem S3 gateways do not enforce AWS region
    /// semantics but the S3 API requires *a* value, same rationale as
    /// [`Self::rustfs_s3_region`]. Default `"us-east-1"`.
    pub tenant_warehouse_s3_region: String,
    /// `true` sends `storage-profile.path-style-access: true` — required
    /// for `RustFS` and most on-prem S3 gateways, matching
    /// `docker-compose.yml`'s `lakekeeper-warehouse-init` body. Default
    /// `true`; a deployment fronting a virtual-hosted-style store (most of
    /// AWS S3 today) sets this to `false`.
    pub tenant_warehouse_s3_path_style_access: bool,
    /// `true` sends `storage-profile.sts-enabled: true`, matching
    /// `docker-compose.yml`'s `lakekeeper-warehouse-init` body — whether
    /// `Lakekeeper` should vend STS-scoped credentials for tables under a
    /// tenant's warehouse. Default `true`.
    pub tenant_warehouse_sts_enabled: bool,
    /// The role `Lakekeeper` assumes to vend a tenant warehouse's STS
    /// credentials (`storage-profile.sts-role-arn`). Default matches
    /// `docker-compose.yml`'s `lakekeeper-warehouse-init` literal — a
    /// fixed dev/test ARN (`000000000000` is the well-known "no real AWS
    /// account" id), not a real deployment's credential. Meaningless when
    /// [`Self::tenant_warehouse_sts_enabled`] is `false`; still always
    /// sent, mirroring the init body.
    pub tenant_warehouse_sts_role_arn: String,
    /// AWS-shaped access key id for the storage credential every tenant
    /// warehouse is created with (`storage-credential.aws-access-key-id`).
    /// `None` when unset — see [`Self::tenant_warehouse_s3_endpoint`]'s doc
    /// comment for the "dedicated, not the process's own `RUSTFS_ACCESS_KEY`"
    /// rationale and the honest-refusal behavior this being unset triggers.
    pub tenant_warehouse_s3_access_key: Option<String>,
    /// AWS-shaped secret access key for that same storage credential
    /// (`storage-credential.aws-secret-access-key`). `None` when unset.
    /// Redacted in [`Config`]'s `Debug` impl like every other secret field
    /// here, and wrapped in [`lakehouse_auth::Secret`] the moment it
    /// crosses into `lakehouse_auth::openfga` (see
    /// `routes::identity::tenant_warehouse_storage`) — never logged, never
    /// placed in an error.
    pub tenant_warehouse_s3_secret_key: Option<String>,
    /// `ClickHouse` schema Gold marts live in (ADR 0010: `serving.*`).
    /// `routes::gold`'s export route reads `{gold_source_schema}.{mart}`.
    /// Default `"serving"`.
    pub gold_source_schema: String,
    /// Shared token gating `POST /api/gold/export/{mart}`, same D4 shape
    /// as [`Self::alerts_run_token`]: with this set, a matching
    /// `x-run-token` header/`?token=` is required; with it unset, only a
    /// service-identity principal is let through. `None` when unset.
    pub gold_export_run_token: Option<String>,
    /// Hard cap on how many source rows a single `POST
    /// /api/gold/export/{mart}` call will export (code-review fix: the
    /// prior implementation read an entire mart into memory with no limit
    /// at all, and a large mart could OOM the whole API process — not
    /// just the export request, every route it serves). Checked against
    /// `ClickHouse`'s `count()` for the source table BEFORE any row data
    /// is read (`gold_export::export_mart`); a mart over the cap fails
    /// the export outright with an error naming both the mart and the cap,
    /// rather than silently truncating — silent truncation would publish
    /// a partial mart to Iceberg as if it were the complete one, which is
    /// worse than refusing. Not parsed as a genuinely load-bearing value
    /// (like [`Self::port`]): an unparsable override falls back to the
    /// default rather than failing config resolution, same posture as
    /// [`Self::oidc_clock_skew_seconds`]. Default `5_000_000`.
    pub gold_export_max_rows: u64,
    /// How many source rows `gold_export::export_mart` reads from
    /// `ClickHouse` and appends to Iceberg per batch, instead of
    /// materializing the whole mart at once (the same OOM defect
    /// [`Self::gold_export_max_rows`] documents). Each batch is one
    /// `SELECT ... LIMIT n OFFSET n FORMAT JSON` round trip and one
    /// `GoldTable::append` (one new Parquet file/snapshot). Same
    /// non-load-bearing parsing posture as
    /// [`Self::gold_export_max_rows`]. Default `20_000`.
    pub gold_export_batch_size: u64,
    /// The least number of seconds between two "Send now" presses on the same
    /// scheduled-report subscription (`BI-35`): each press makes the whole
    /// report (a PDF, chart files) and emails the recipients, so a double click
    /// or a loop would send the same report over and over. The count is kept in
    /// the process, so it resets on a restart and is per replica. `0` turns the
    /// limit off. Not load-bearing in the sense of [`Self::port`]: an
    /// unparsable override falls back to the default. Default `60`.
    pub report_send_now_interval_secs: u64,
    /// Shared token gating `POST /api/agents/employees/{id}/run`
    /// (Tier 3, copilot-operations-handover plan), same D4 shape as
    /// [`Self::gold_export_run_token`]/[`Self::alerts_run_token`]: with
    /// this set, a matching `x-run-token` header/`?token=` runs the
    /// employee headlessly with `trigger = "schedule"` (this is what
    /// `dagster/dispar_orchestrate`'s digital-employee schedule factory
    /// authenticates with, mirroring `gold_export_job`). Unlike gold/alerts,
    /// the fallback when this is unset (or the token doesn't match) is NOT
    /// "service-identity principal only" — an authenticated principal
    /// holding `agent:manage` (a human clicking "Run now" in the console)
    /// is also accepted, with `trigger = "manual"`. `None` when unset.
    pub agent_run_token: Option<String>,
    /// Shared token Dagster's maintenance job uses to authenticate against
    /// `GET /api/lakehouse/maintenance-policies`. `None` when unset. When
    /// set, `lakehouse-api` also seeds a scope-less service identity from
    /// it — see `main::bootstrap_lakehouse_maintenance_service`'s doc
    /// comment for why no scopes are granted.
    pub lakehouse_maintenance_token: Option<String>,
    /// Shared token Dagster's `ingest_job` (`dagster/dispar_orchestrate`'s
    /// ingest schedule factory) uses to authenticate against
    /// `GET /api/connectors/ingestible` and a CDC connector's `dial`.
    /// `None` when unset. When set, `lakehouse-api` also seeds a service
    /// identity scoped to `ingest:read` ONLY from it — see
    /// `main::bootstrap_ingest_run_service`'s doc comment for why that
    /// scope, and no broader one, is granted.
    pub ingest_service_token: Option<String>,
    /// Shared token `dagster/dispar_orchestrate`'s authored-pipeline
    /// factory (`authored_factory.py`) uses to read
    /// `GET /api/pipelines/runnable`. `None` when unset. When set,
    /// `lakehouse-api` also seeds a service identity scoped to
    /// `pipeline:read` and `pipeline:write` (never `*:*`) from it — see
    /// `main::bootstrap_pipeline_run_service`'s doc comment (WS4 item G3).
    pub pipeline_run_token: Option<String>,
    /// Base URL of the `Trino` coordinator `routes::query::run` talks to
    /// for `engine: "trino"` requests (WS2 §4). Not a secret — an internal
    /// service address, like [`Self::ch_url`] — so it's printed verbatim
    /// by [`std::fmt::Debug`]. Always has a default: the `trino` compose
    /// profile is optional, so `AppState::trino` is always constructed and
    /// an unreachable `Trino` becomes a per-request 503, never a missing
    /// field. Default `"http://trino:8080"`.
    pub trino_url: String,
    /// Hard cap on rows a single `Trino` statement may accumulate across
    /// `nextUri` pages before [`lakehouse_trino::TrinoClient::run_statement`]
    /// cancels the query and returns `TrinoError::TooManyRows` — same
    /// non-load-bearing parsing posture as [`Self::gold_export_max_rows`]:
    /// an unparsable override falls back to the default rather than
    /// failing config resolution. Default `10_000`.
    pub trino_max_rows: usize,
    /// Same `TRINO_URL` env var as [`Self::trino_url`], read a second way
    /// for `health::probe_trino` (WS5, grand plan §7): `None` when
    /// `TRINO_URL` is unset, never the baked-in `"http://trino:8080"`
    /// default `trino_url` always carries. The query-engine field
    /// (`trino_url`) is deliberately always-present so `routes::query::run`
    /// can turn an unreachable `Trino` into a per-request 503; the health
    /// probe needs the opposite posture — "was this deployment ever told a
    /// Trino URL at all" — since `trino` is a `profiles: ["trino"]`-gated
    /// compose service and a deployment that never enables that profile
    /// must never see a fabricated Trino outage on `/api/ops/services`. Two
    /// fields, one env var, two honest fallback rules for two different
    /// callers.
    pub trino_health_url: Option<String>,
    /// `OpenFGA` base URL (e.g. `http://openfga:8080`), used only by
    /// [`crate::health::probe_openfga`]. `None` when unset — `OpenFGA` has
    /// no host port in this compose file (`docker-compose.yml:406-425`, PR
    /// #33 review blocker 2, deliberate), so a bare-metal or single-service
    /// deployment of `lakehouse-api` may have no route to it at all; same
    /// "unset means unprobed, not unhealthy" posture as
    /// [`Self::trino_health_url`].
    pub openfga_url: Option<String>,
    /// UUID of the tenant that owns this deployment's single shared
    /// catalog and Dagster-job list (also governs the `Dagster`-job half
    /// of `GET /api/pipelines`).
    /// `bronze_meta.dataset_catalog` (six columns: slug, title,
    /// description, tier, `updated_at`, `table_name`) and a `Dagster` code
    /// location are both one-per-deployment resources with no tenant
    /// column at all — nothing in this schema associates either with any
    /// ONE tenant. `None` when unset: with more than one tenant in the
    /// deployment, `routes::catalog::catalog_tenant_refusal` then refuses
    /// both surfaces to every non-`"*:*"` principal rather than leaking
    /// every tenant's data into a shared list. Set this to restore access
    /// for the tenant that actually owns the shared deployment (e.g. the
    /// seeded `0002_seed_identity.sql` group tenant) — see the
    /// `docs/OPERATIONS.md` upgrade note.
    pub catalog_tenant_id: Option<Uuid>,
    /// Language the copilot replies in when the latest chat message is too
    /// short for `routes::ai::prompt::reply_language` to detect one
    /// (`total revenue`, `2024?`). `None` when unset or empty: the
    /// prompt's wording is then unchanged from before the setting existed
    /// (the Latin-script line keeps its English fallback, a message with no
    /// letters gets none). A detected language always wins over this
    /// default.
    pub ai_default_reply_language: Option<ReplyLanguage>,
    /// Whether the semantic layer is on (`AI_SEMANTIC_LAYER`): the
    /// background pass that drafts a description of each table and column,
    /// and the copilot's DATA MAP reading those descriptions. When on, the
    /// chat's system prompt also gets the rules for counting in a table
    /// grouped by several columns. `true` when unset or empty, and for
    /// `"true"`; `false` only for `"false"`. The routes that read and correct
    /// the descriptions answer either way.
    pub ai_semantic_layer: bool,
    /// Whether the chat may ask the user which reading of an unclear word
    /// they mean (`AI_ASK_BACK`): the `ask_user` tool, the rules that tell
    /// the model when to ask, and the user's remembered words in the
    /// prompt. `true` when unset or empty, and for `"true"`; `false` only
    /// for `"false"`. The routes under `/api/ai/terms` answer either way.
    pub ai_ask_back: bool,
    /// Whether the assistant may explain a Query Studio statement and propose
    /// a corrected one (`AI_SQL_HELP`): the `propose_sql` tool and the rules
    /// that tell the model when to call it. `true` when unset or empty, and
    /// for `"true"`; `false` only for `"false"`.
    pub ai_sql_help: bool,
    /// Whether the prompt carries only the tables a question names
    /// (`AI_RELEVANT_TABLES`), instead of every table in full. `true` when
    /// unset or empty, and for `"true"`; `false` only for `"false"`.
    pub ai_relevant_tables: bool,
    /// Feature modules switched off for this whole installation
    /// (`LAKEHOUSE_DISABLED_MODULES`; `ADM-5` D1/D2/D6). Parsed and expanded
    /// once at start: `dashboards` also carries `reports` and `embed`, and
    /// the stored list is what `GET /api/auth/me` reports to the console.
    /// Empty means everything is on. An unknown key fails config resolution
    /// ([`ConfigError::InvalidDisabledModule`]).
    pub disabled_modules: Vec<crate::modules::Module>,
    /// Exact `connector_type.name` values switched off for this whole
    /// installation (`LAKEHOUSE_DISABLED_CONNECTOR_TYPES`; `ADM-5` D1/D12).
    /// Trimmed and deduplicated at parse time. The names are checked against
    /// the database's `connector_type` table at start-up, because only the
    /// table owns the valid names (D8). Empty means every type is on.
    pub disabled_connector_types: Vec<String>,
    /// The commit this image was built from — `rust/Dockerfile`'s `ARG
    /// GIT_SHA=unknown` / `ENV GIT_SHA=${GIT_SHA}` pair (WS4 item C2), the
    /// same convention `dagster/Dockerfile` already uses for the code
    /// location image. Compared against an op's own `commit` metadata by
    /// `crate::pipeline_source::check_commit` to decide whether
    /// `GET /api/pipelines/{id}/source?op=` may honestly claim "this is
    /// the code that ran" — default `"unknown"` (not an `Option`: an
    /// unset `GIT_SHA` is a real, comparable value here, and
    /// `check_commit` already treats the literal `"unknown"` as
    /// unverifiable on either side).
    pub git_sha: String,
    /// Maximum failed password-login attempts within
    /// [`Self::login_failure_window_secs`] before the key is locked.
    /// Zero, negative, or unparseable values fall back to the default (5).
    pub login_max_failures: u32,
    /// Window (seconds) within which [`Self::login_max_failures`] failed
    /// attempts lock the key. Zero, negative, or unparseable values fall
    /// back to the default (900).
    pub login_failure_window_secs: u32,
    /// Lockout duration (seconds) applied when [`Self::login_max_failures`]
    /// is reached within [`Self::login_failure_window_secs`]. Zero,
    /// negative, or unparseable values fall back to the default (300).
    pub login_lockout_secs: u32,
    /// Days to retain expired/revoked sessions, revoked service
    /// credentials, and stale throttle rows before the cleanup background
    /// task deletes them. Zero, negative, or unparseable values fall back
    /// to the default (30).
    pub auth_retention_days: u32,
    /// Whether the environment names [`Self::login_max_failures`] with a
    /// whole number of 1 or more (`ADM-8`).
    ///
    /// The flag, not the value: the console may not change a setting the
    /// environment owns (plan D1), and the value alone cannot say whether
    /// the environment named it or the code default supplied it. An
    /// unparseable value does not count — the operator's value is invalid,
    /// the code default is in effect, and the console is free to set a real
    /// one (the same rule as [`Self::smtp_port_from_env`]).
    pub login_max_failures_from_env: bool,
    /// Whether the environment names
    /// [`Self::login_failure_window_secs`] with a whole number of 1 or more
    /// (`ADM-8`). See [`Self::login_max_failures_from_env`].
    pub login_failure_window_secs_from_env: bool,
    /// Whether the environment names [`Self::login_lockout_secs`] with a
    /// whole number of 1 or more (`ADM-8`). See
    /// [`Self::login_max_failures_from_env`].
    pub login_lockout_secs_from_env: bool,
    /// Whether the environment names [`Self::auth_retention_days`] with a
    /// whole number of 1 or more (`ADM-8`). See
    /// [`Self::login_max_failures_from_env`].
    pub auth_retention_days_from_env: bool,
    /// Whether the environment names
    /// [`Self::embed_token_max_lifetime_seconds`] with a whole number of 1
    /// or more (`ADM-8`). See [`Self::login_max_failures_from_env`].
    pub embed_token_max_lifetime_from_env: bool,
    /// Files one user may have being received, and loads one user may have
    /// running, at once: `UPLOAD_MAX_CONCURRENT_PER_USER`, default 4
    /// (`SEC-17`). A value that is not a whole number of 1 or more fails
    /// config resolution ([`ConfigError::InvalidUploadLimit`]).
    pub upload_max_concurrent_per_user: u32,
    /// The same, for the whole installation: `UPLOAD_MAX_CONCURRENT`,
    /// default 16 (`SEC-17`).
    pub upload_max_concurrent: u32,
    /// Large loads that may run at once in the whole installation: loads
    /// whose files total more than 512 MiB (`DATA-37` decision D1).
    /// `UPLOAD_MAX_CONCURRENT_LARGE`, default 2 (decision D2). Two are
    /// about 4.4 GiB of job memory, which leaves room for the stack on the
    /// 16 GiB minimum host, and the stack's own idle memory is not
    /// measured. A value that is not a whole number of 1 or more fails
    /// config resolution ([`ConfigError::InvalidUploadLimit`]).
    pub upload_max_concurrent_large: u32,
    /// How many files may be READ at once per API process: the workbook and
    /// Parquet files an upload converts, each read by a child process
    /// (`SEC-22` D3). `UPLOAD_MAX_CONVERSIONS`, default 2. A request that
    /// arrives when every slot is taken is refused at once (429), not
    /// queued. A value that is not a whole number of 1 or more fails config
    /// resolution ([`ConfigError::InvalidUploadLimit`]).
    pub upload_max_conversions: u32,
    /// The memory limit the child that reads an uploaded file sets for
    /// itself: `UPLOAD_CONVERT_MEMORY_MB`, default 1280 MiB. The number is
    /// the measured peak of the largest allowed workbook times 1.5, rounded
    /// up to 128 MiB (`SEC-22` D7; the measurement is in
    /// `ops/g9/sec22_measure.py` and its numbers in
    /// `docs/plans/SEC-22-RESULT.md`). A value that is not a whole number of
    /// 1 or more fails config resolution
    /// ([`ConfigError::InvalidUploadLimit`]).
    pub upload_convert_memory_mb: u32,
    /// Hours after which an upload session whose pieces never all arrived
    /// is aborted and removed: `UPLOAD_SESSION_TTL_HOURS`, default 24
    /// (`DATA-17`, decision 8 of the feature page, *proposed* and signed by
    /// default). A value that is not a whole number of 1 or more fails config
    /// resolution ([`ConfigError::InvalidUploadLimit`]). Read by the hourly
    /// sweep (`upload_sweep`); the compose file does not pass it through yet,
    /// so a container runs with the default.
    pub upload_session_ttl_hours: u32,
    /// Failed connector runs in a row at which the connector is paused and
    /// `connector_disabled` is raised (`SRC-11` decision D3), from
    /// `CONNECTOR_AUTO_DISABLE_AFTER`. Zero, negative, or unparseable values
    /// fall back to the default (30,
    /// `lakehouse_store::connectors::DEFAULT_AUTO_DISABLE_AFTER`). The gate
    /// lowers it for its own job and says so; it is not a per-connector
    /// setting.
    pub connector_auto_disable_after: i32,
    /// How long one connector run may run before the API stops treating it as
    /// going (`SRC-39`, QA `TC-1702`): `INGEST_RUN_MAX_RUNTIME_SECONDS`,
    /// default 21600 (six hours). The run route cancels a run older than this
    /// plus its grace, records it as failed with `timed_out`, and lets the
    /// next run start; the orchestrator's own run monitoring enforces the
    /// same number through the `dagster/max_runtime` tag. Zero, negative, or
    /// unparseable values keep the default.
    pub ingest_run_max_runtime_seconds: u32,
    /// How long a connector run the orchestrator has taken off its queue may
    /// take to start before the API stops holding the connector for it
    /// (`SRC-39`, QA `TC-1702`): `INGEST_RUN_START_TIMEOUT_SECONDS`, default
    /// 600 (ten minutes). A run still waiting in the orchestrator's queue is
    /// judged by [`Config::ingest_run_max_runtime_seconds`] instead
    /// (`review round 1, R1`): its run monitoring never ends a queued run.
    /// It MUST equal `start_timeout_seconds` in `dagster/dagster.yaml`:
    /// whoever changes one changes both. Zero, negative, or unparseable
    /// values keep the default.
    pub ingest_run_start_timeout_seconds: u32,
}

/// Placeholder shown for secret fields instead of their real value.
const REDACTED: &str = "<redacted>";

impl std::fmt::Debug for Config {
    /// Renders every field verbatim except the secret ones, which are
    /// rendered as `"<redacted>"` regardless of whether they're set — see
    /// the type-level doc comment for why this can't be `#[derive(Debug)]`.
    #[allow(
        clippy::too_many_lines,
        reason = "one flat field->render mapping, one line per Config \
                  field, same shape (and same non-reason to split) as \
                  Config::from_map above -- WS3 item 28 added \
                  ingest_service_token, pushing this over the line count"
    )]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("install_mode", &self.install_mode)
            .field("query_engine", &self.query_engine)
            .field("disabled_modules", &self.disabled_modules)
            .field("disabled_connector_types", &self.disabled_connector_types)
            .field("ch_url", &self.ch_url)
            .field("ch_user", &self.ch_user)
            .field("ch_password", &REDACTED)
            .field("dagster_url", &self.dagster_url)
            .field("dagster_repo", &self.dagster_repo)
            .field("dagster_location", &self.dagster_location)
            .field("llm_url", &self.llm_url)
            .field("llm_url_from_env", &self.llm_url_from_env)
            .field("llm_model", &self.llm_model)
            .field("llm_model_from_env", &self.llm_model_from_env)
            .field("llm_key", &REDACTED)
            .field(
                "embed_secret",
                &self.embed_secret.as_ref().map(|_| REDACTED),
            )
            .field(
                "render_token_secret",
                &self.render_token_secret.as_ref().map(|_| REDACTED),
            )
            .field("gotenberg_url", &self.gotenberg_url)
            .field("console_internal_url", &self.console_internal_url)
            .field("console_public_url", &self.console_public_url)
            .field(
                "embed_token_max_lifetime_seconds",
                &self.embed_token_max_lifetime_seconds,
            )
            .field(
                "alerts_run_token",
                &self.alerts_run_token.as_ref().map(|_| REDACTED),
            )
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("smtp_port_from_env", &self.smtp_port_from_env)
            .field("smtp_secure", &self.smtp_secure)
            .field("smtp_user", &self.smtp_user)
            .field("smtp_pass", &REDACTED)
            .field("smtp_from", &self.smtp_from)
            .field("smtp_from_from_env", &self.smtp_from_from_env)
            .field("lakekeeper_catalog_uri", &self.lakekeeper_catalog_uri)
            .field("lakekeeper_warehouse", &self.lakekeeper_warehouse)
            .field("outside_s3_endpoint", &self.outside_s3_endpoint)
            .field(
                "lakekeeper_outside_read_token_file",
                &self.lakekeeper_outside_read_token_file,
            )
            .field("iceberg_query_db", &self.iceberg_query_db)
            .field("lakekeeper_base_url", &self.lakekeeper_base_url)
            .field(
                "lakekeeper_credential_secret_ref",
                &self
                    .lakekeeper_credential_secret_ref
                    .as_ref()
                    .map(|_| REDACTED),
            )
            .field("rustfs_s3_endpoint", &self.rustfs_s3_endpoint)
            .field("rustfs_s3_region", &self.rustfs_s3_region)
            .field(
                "lakehouse_warehouse_bucket",
                &self.lakehouse_warehouse_bucket,
            )
            .field(
                "rustfs_access_key_secret_ref",
                &self.rustfs_access_key_secret_ref.as_ref().map(|_| REDACTED),
            )
            .field(
                "rustfs_secret_key_secret_ref",
                &self.rustfs_secret_key_secret_ref.as_ref().map(|_| REDACTED),
            )
            .field("port", &self.port)
            .field("is_dev", &self.is_dev)
            .field("auth_bootstrap_email", &self.auth_bootstrap_email)
            .field(
                "auth_bootstrap_password",
                &self.auth_bootstrap_password.as_ref().map(|_| REDACTED),
            )
            .field("oidc_issuer", &self.oidc_issuer)
            .field("oidc_client_id", &self.oidc_client_id)
            .field(
                "oidc_client_secret",
                &self.oidc_client_secret.as_ref().map(|_| REDACTED),
            )
            .field("oidc_provider_name", &self.oidc_provider_name)
            .field(
                "oidc_provider_name_from_env",
                &self.oidc_provider_name_from_env,
            )
            .field("oidc_jwks_url", &self.oidc_jwks_url)
            .field("oidc_jit_provisioning", &self.oidc_jit_provisioning)
            .field(
                "oidc_jit_provisioning_from_env",
                &self.oidc_jit_provisioning_from_env,
            )
            .field("oidc_trust_email", &self.oidc_trust_email)
            .field("oidc_trust_email_from_env", &self.oidc_trust_email_from_env)
            .field("oidc_role_map", &self.oidc_role_map)
            .field("oidc_role_map_from_env", &self.oidc_role_map_from_env)
            .field("oidc_groups_claim", &self.oidc_groups_claim)
            .field(
                "oidc_groups_claim_from_env",
                &self.oidc_groups_claim_from_env,
            )
            .field(
                "connector_probe_allow_internal_hosts",
                &self.connector_probe_allow_internal_hosts,
            )
            .field(
                "connector_probe_allowed_cidrs",
                &self.connector_probe_allowed_cidrs,
            )
            .field("webhook_allowed_cidrs", &self.webhook_allowed_cidrs)
            .field("trusted_proxy_cidrs", &self.trusted_proxy_cidrs)
            .field("trusted_proxy_names", &self.trusted_proxy_names)
            .field("webhook_test_allow_all", &self.webhook_test_allow_all)
            .field("connector_secrets_dir", &self.connector_secrets_dir)
            .field(
                "connector_secrets_key",
                &self.connector_secrets_key.as_ref().map(|_| REDACTED),
            )
            .field(
                "connector_secrets_key_previous",
                &self
                    .connector_secrets_key_previous
                    .as_ref()
                    .map(|_| REDACTED),
            )
            .field("connector_tls_ca_file", &self.connector_tls_ca_file)
            .field("smtp_ca_file", &self.smtp_ca_file)
            .field("smtp_ca", &self.smtp_ca)
            .field("secret_manager", &self.secret_manager)
            .field(
                "connector_typed_credentials",
                &self.connector_typed_credentials,
            )
            .field(
                "connector_oauth_redirect_uri",
                &self.connector_oauth_redirect_uri,
            )
            .field(
                "connector_oauth_allow_http",
                &self.connector_oauth_allow_http,
            )
            .field("kafka_connect_url", &self.kafka_connect_url)
            .field("cdc_kafka_bootstrap", &self.cdc_kafka_bootstrap)
            .field("cdc_secrets_dir", &self.cdc_secrets_dir)
            .field("oidc_clock_skew_seconds", &self.oidc_clock_skew_seconds)
            .field("oidc_authorize_url", &self.oidc_authorize_url)
            .field("oidc_token_url", &self.oidc_token_url)
            .field("oidc_redirect_uri", &self.oidc_redirect_uri)
            .field(
                "oidc_post_logout_redirect_uri",
                &self.oidc_post_logout_redirect_uri,
            )
            .field("oidc_prompt", &self.oidc_prompt)
            .field("oidc_prompt_from_env", &self.oidc_prompt_from_env)
            .field("database_url", &REDACTED)
            .field(
                "db_app_password",
                &self.db_app_password.as_ref().map(|_| REDACTED),
            )
            .field(
                "db_source_reader_password",
                &self.db_source_reader_password.as_ref().map(|_| REDACTED),
            )
            .field("source_reader_schemas", &self.source_reader_schemas)
            .field(
                "lakekeeper_gold_export_token_file",
                &self.lakekeeper_gold_export_token_file,
            )
            .field(
                "lakekeeper_read_token_file",
                &self.lakekeeper_read_token_file,
            )
            .field(
                "lakekeeper_admin_token_file",
                &self.lakekeeper_admin_token_file,
            )
            .field(
                "tenant_warehouse_s3_endpoint",
                &self.tenant_warehouse_s3_endpoint,
            )
            .field(
                "tenant_warehouse_s3_bucket",
                &self.tenant_warehouse_s3_bucket,
            )
            .field(
                "tenant_warehouse_s3_region",
                &self.tenant_warehouse_s3_region,
            )
            .field(
                "tenant_warehouse_s3_path_style_access",
                &self.tenant_warehouse_s3_path_style_access,
            )
            .field(
                "tenant_warehouse_sts_enabled",
                &self.tenant_warehouse_sts_enabled,
            )
            .field(
                "tenant_warehouse_sts_role_arn",
                &self.tenant_warehouse_sts_role_arn,
            )
            .field(
                "tenant_warehouse_s3_access_key",
                &self
                    .tenant_warehouse_s3_access_key
                    .as_ref()
                    .map(|_| REDACTED),
            )
            .field(
                "tenant_warehouse_s3_secret_key",
                &self
                    .tenant_warehouse_s3_secret_key
                    .as_ref()
                    .map(|_| REDACTED),
            )
            .field("gold_source_schema", &self.gold_source_schema)
            .field(
                "gold_export_run_token",
                &self.gold_export_run_token.as_ref().map(|_| REDACTED),
            )
            .field("gold_export_max_rows", &self.gold_export_max_rows)
            .field("gold_export_batch_size", &self.gold_export_batch_size)
            .field(
                "report_send_now_interval_secs",
                &self.report_send_now_interval_secs,
            )
            .field(
                "agent_run_token",
                &self.agent_run_token.as_ref().map(|_| REDACTED),
            )
            .field(
                "lakehouse_maintenance_token",
                &self.lakehouse_maintenance_token.as_ref().map(|_| REDACTED),
            )
            .field(
                "ingest_service_token",
                &self.ingest_service_token.as_ref().map(|_| REDACTED),
            )
            .field(
                "pipeline_run_token",
                &self.pipeline_run_token.as_ref().map(|_| REDACTED),
            )
            .field("trino_url", &self.trino_url)
            .field("trino_max_rows", &self.trino_max_rows)
            .field("trino_health_url", &self.trino_health_url)
            .field("openfga_url", &self.openfga_url)
            .field("catalog_tenant_id", &self.catalog_tenant_id)
            .field("ai_default_reply_language", &self.ai_default_reply_language)
            .field("ai_semantic_layer", &self.ai_semantic_layer)
            .field("ai_ask_back", &self.ai_ask_back)
            .field("ai_sql_help", &self.ai_sql_help)
            .field("ai_relevant_tables", &self.ai_relevant_tables)
            .field("git_sha", &self.git_sha)
            .field("login_max_failures", &self.login_max_failures)
            .field(
                "login_max_failures_from_env",
                &self.login_max_failures_from_env,
            )
            .field("login_failure_window_secs", &self.login_failure_window_secs)
            .field(
                "login_failure_window_secs_from_env",
                &self.login_failure_window_secs_from_env,
            )
            .field("login_lockout_secs", &self.login_lockout_secs)
            .field(
                "login_lockout_secs_from_env",
                &self.login_lockout_secs_from_env,
            )
            .field("auth_retention_days", &self.auth_retention_days)
            .field(
                "auth_retention_days_from_env",
                &self.auth_retention_days_from_env,
            )
            .field(
                "embed_token_max_lifetime_from_env",
                &self.embed_token_max_lifetime_from_env,
            )
            .field(
                "upload_max_concurrent_per_user",
                &self.upload_max_concurrent_per_user,
            )
            .field("upload_max_concurrent", &self.upload_max_concurrent)
            .field(
                "upload_max_concurrent_large",
                &self.upload_max_concurrent_large,
            )
            .field("upload_max_conversions", &self.upload_max_conversions)
            .field("upload_convert_memory_mb", &self.upload_convert_memory_mb)
            .field("upload_session_ttl_hours", &self.upload_session_ttl_hours)
            .field(
                "connector_auto_disable_after",
                &self.connector_auto_disable_after,
            )
            .field(
                "ingest_run_max_runtime_seconds",
                &self.ingest_run_max_runtime_seconds,
            )
            .field(
                "ingest_run_start_timeout_seconds",
                &self.ingest_run_start_timeout_seconds,
            )
            .finish()
    }
}

/// `??`-style lookup: fall back to `default` only when `key` is absent from
/// `env`. A present-but-empty value is returned as-is.
fn or_default(env: &HashMap<String, String>, key: &str, default: &str) -> String {
    env.get(key).cloned().unwrap_or_else(|| default.to_owned())
}

/// Truthy-style lookup, matching JavaScript's `if (process.env.X)`: `None`
/// when `key` is absent *or* present-but-empty.
fn truthy(env: &HashMap<String, String>, key: &str) -> Option<String> {
    env.get(key).filter(|v| !v.is_empty()).cloned()
}

/// Whether an operator explicitly named an engine's URL. An empty or
/// whitespace-only value is "not set": compose files and `.env` templates
/// pass empty strings for variables nobody filled in (`ADM-9 review R6`),
/// and an empty address cannot dial anything.
fn explicitly_set(env: &HashMap<String, String>, key: &str) -> bool {
    env.get(key).is_some_and(|value| !value.trim().is_empty())
}

/// The `BI-44` mutual-exclusion gate: in `bi-only` mode exactly one engine
/// may be named, and it must be the chosen one. The owner decided the two
/// never run side by side so they do not compete for the host's memory.
/// `Full` mode is deliberately untouched — a deployment with both URLs
/// keeps working exactly as before this setting existed.
fn validate_bi_only_engines(
    install_mode: InstallMode,
    query_engine: QueryEngine,
    env: &HashMap<String, String>,
) -> Result<(), ConfigError> {
    if install_mode != InstallMode::BiOnly {
        return Ok(());
    }
    let trino_set = explicitly_set(env, "TRINO_URL");
    let clickhouse_set = explicitly_set(env, "CH_URL");
    let side_by_side = "ClickHouse and Trino cannot run side by side in bi-only mode; unset the other engine's URL";
    match query_engine {
        QueryEngine::Trino if !trino_set => Err(ConfigError::EngineMutualExclusion(format!(
            "LAKEHOUSE_QUERY_ENGINE=trino in bi-only mode requires TRINO_URL to be set; {side_by_side}"
        ))),
        QueryEngine::Trino if clickhouse_set => Err(ConfigError::EngineMutualExclusion(format!(
            "LAKEHOUSE_QUERY_ENGINE=trino in bi-only mode forbids CH_URL; {side_by_side}"
        ))),
        QueryEngine::ClickHouse if trino_set => Err(ConfigError::EngineMutualExclusion(format!(
            "LAKEHOUSE_QUERY_ENGINE=clickhouse in bi-only mode forbids TRINO_URL; {side_by_side}"
        ))),
        _ => Ok(()),
    }
}

/// Reads an on/off switch that is on unless set. Empty is unset (see
/// [`truthy`]), unset and `true` are on, only the exact word `false` is off.
/// Any other value is an error built by `unsupported`, so a typo such as
/// `no` fails startup instead of silently keeping the switch on.
fn parse_switch(
    env: &HashMap<String, String>,
    key: &str,
    unsupported: fn(String) -> ConfigError,
) -> Result<bool, ConfigError> {
    match truthy(env, key).as_deref() {
        None | Some("true") => Ok(true),
        Some("false") => Ok(false),
        Some(other) => Err(unsupported(other.to_owned())),
    }
}

/// Parses `key` as a `u64`, falling back to `default` when absent or
/// unparseable. Same non-load-bearing posture as
/// [`Config::oidc_clock_skew_seconds`]: a garbage override must not fail
/// config resolution, only silently keep the documented default. Used by
/// [`Config::gold_export_max_rows`]/[`Config::gold_export_batch_size`].
fn parse_u64_or_default(env: &HashMap<String, String>, key: &str, default: u64) -> u64 {
    env.get(key)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

/// Parses `key` as a positive `u32`, falling back to `default` when
/// absent, zero, negative, or unparseable. Used by
/// [`Config::login_max_failures`]/[`Config::login_failure_window_secs`]/[
/// `Config::login_lockout_secs`]/[`Config::auth_retention_days`].
fn parse_positive_u32_or_default(env: &HashMap<String, String>, key: &str, default: u32) -> u32 {
    env.get(key)
        .and_then(|v| v.parse::<i64>().ok()) // negative parses as i64, rejects as < 1
        .filter(|v| *v > 0)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(default)
}

/// Reads one of the two run limits of `SRC-39` (QA `TC-1702`; `review round
/// 1, R9`).
///
/// The same rule the orchestrator's `RunLimitSettings.from_env` applies
/// (`dagster/dispar_orchestrate/ingest_factory.py`): surrounding spaces
/// trimmed, ASCII digits only, a value from 1 to `u32::MAX`. It is not
/// [`parse_positive_u32_or_default`]: that one accepts a leading `+` and
/// rejects a padded number, so `"86_400"` or `" 900 "` would be read one way
/// here and another there, and the API would cancel a run the orchestrator
/// still believes in.
///
/// A value that cannot be read keeps `default`, with a warning that names the
/// variable and never the value (the orchestrator's own rule; the API used to
/// fall back without a word). An empty value is unset — the normal case in
/// compose, which passes `${X:-}` — and warns about nothing.
fn parse_run_limit(env: &HashMap<String, String>, key: &str, default: u32) -> u32 {
    let Some(raw) = env.get(key) else {
        return default;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return default;
    }
    if trimmed.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(value) = trimmed.parse::<u32>()
        && value > 0
    {
        return value;
    }
    tracing::warn!(
        variable = key,
        "a run limit is not a whole number of seconds of 1 or more; using the default"
    );
    default
}

/// Whether the environment names `key` with a whole number of 1 or more
/// (`ADM-8`): a setting the environment owns is read-only in the console, and
/// the value alone cannot say whether the environment named it or the code
/// default supplied it.
///
/// The same rule as [`parse_positive_u32_or_default`]: an unparseable value
/// does not count, because the operator's value is invalid and the code
/// default is in effect.
fn env_sets_positive_u32(env: &HashMap<String, String>, key: &str) -> bool {
    env.get(key)
        .and_then(|raw| raw.parse::<i64>().ok())
        .filter(|value| *value > 0)
        .is_some_and(|value| u32::try_from(value).is_ok())
}

/// Whether the environment names `key` with a whole number of 1 or more
/// (`ADM-8`), for a setting counted in seconds as a `u64`. See
/// [`env_sets_positive_u32`].
fn env_sets_positive_u64(env: &HashMap<String, String>, key: &str) -> bool {
    env.get(key)
        .and_then(|raw| raw.parse::<u64>().ok())
        .is_some_and(|value| value > 0)
}

/// Parses `key` as a whole number of 1 or more, `default` when unset or
/// empty (see [`truthy`]). Anything else is an error: see
/// [`ConfigError::InvalidUploadLimit`]. Used by the two `SEC-17` upload limits.
fn parse_limit(
    env: &HashMap<String, String>,
    key: &'static str,
    default: u32,
) -> Result<u32, ConfigError> {
    match truthy(env, key) {
        None => Ok(default),
        Some(raw) => raw
            .parse::<u32>()
            .ok()
            .filter(|n| *n >= 1)
            .ok_or(ConfigError::InvalidUploadLimit(key, raw)),
    }
}

/// `EMBED_TOKEN_MAX_LIFETIME_SECONDS` (`SEC-12`): unset or empty is the
/// 24-hour default; anything else must be a positive whole number.
fn parse_embed_token_max_lifetime(env: &HashMap<String, String>) -> Result<u64, ConfigError> {
    match truthy(env, "EMBED_TOKEN_MAX_LIFETIME_SECONDS") {
        None => Ok(lakehouse_embed::DEFAULT_MAX_LIFETIME_SECONDS),
        Some(raw) => raw
            .parse::<u64>()
            .ok()
            .filter(|v| *v > 0)
            .ok_or(ConfigError::InvalidEmbedTokenMaxLifetime(raw)),
    }
}

/// What is wrong with a CA file a setting named (`SEC-56` D5).
///
/// Each setting maps this to its OWN [`ConfigError`] variant, so the
/// message names the setting that is wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaFileProblemKind {
    /// The path cannot be read as a file (it is missing, or it is a
    /// directory).
    Unreadable,
    /// The file holds no PEM certificate.
    Empty,
}

/// A CA file a setting named, and what is wrong with it (`SEC-56` D5).
#[derive(Debug, Clone, PartialEq, Eq)]
struct CaFileProblem {
    /// The path the setting named.
    path: std::path::PathBuf,
    /// What is wrong with it.
    kind: CaFileProblemKind,
}

/// Read the CA file a setting names, if it names one (`SEC-56` D5).
///
/// ONE helper for every setting that points at a CA file, so the checks
/// are the same everywhere: a set path that cannot be read, or that holds
/// no PEM certificate, stops the API at start rather than being discovered
/// on the first dial or the first send. An unset or empty setting is
/// "no CA file" — the same truthy rule every other setting uses.
///
/// The bytes are returned with the path, so a caller that needs the
/// certificates (`SMTP_CA_FILE`) does not read the file a second time.
fn parse_ca_file(
    env: &HashMap<String, String>,
    variable: &str,
) -> Result<Option<(std::path::PathBuf, Vec<u8>)>, CaFileProblem> {
    let Some(raw) = truthy(env, variable) else {
        return Ok(None);
    };
    let path = std::path::PathBuf::from(raw);
    // `read` (not `File::open`) so a directory, which opens but cannot be
    // read as a certificate, is caught here too.
    let bytes = std::fs::read(&path).map_err(|_| CaFileProblem {
        path: path.clone(),
        kind: CaFileProblemKind::Unreadable,
    })?;
    let mut count = 0usize;
    for certificate in CertificateDer::pem_slice_iter(&bytes) {
        certificate.map_err(|_| CaFileProblem {
            path: path.clone(),
            kind: CaFileProblemKind::Empty,
        })?;
        count += 1;
    }
    if count == 0 {
        return Err(CaFileProblem {
            path,
            kind: CaFileProblemKind::Empty,
        });
    }
    Ok(Some((path, bytes)))
}

/// `CONNECTOR_TLS_CA_FILE` (`SEC-14` part B, D5): unset or empty is "no CA,
/// require TLS only"; a set path is read now so an unreadable one stops the
/// API at start rather than on the first connector dial.
fn parse_connector_tls_ca_file(
    env: &HashMap<String, String>,
) -> Result<Option<std::path::PathBuf>, ConfigError> {
    match parse_ca_file(env, "CONNECTOR_TLS_CA_FILE") {
        Ok(None) => Ok(None),
        Ok(Some((path, _bytes))) => Ok(Some(path)),
        Err(problem) => Err(match problem.kind {
            CaFileProblemKind::Unreadable => {
                ConfigError::UnreadableConnectorTlsCaFile(problem.path)
            }
            CaFileProblemKind::Empty => ConfigError::EmptyConnectorTlsCaFile(problem.path),
        }),
    }
}

/// `SMTP_CA_FILE` (`SEC-56` D1/D5/D6): unset or empty is "no bundle", and
/// the sender behaves exactly as it did before the setting existed. A set
/// path is read now, and the certificates are kept in memory, so the send
/// path does no file I/O and a replaced file takes effect at the next
/// restart.
fn parse_smtp_ca_file(
    env: &HashMap<String, String>,
) -> Result<Option<(std::path::PathBuf, lakehouse_notify::SmtpCaBundle)>, ConfigError> {
    let Some((path, bytes)) =
        parse_ca_file(env, "SMTP_CA_FILE").map_err(|problem| match problem.kind {
            CaFileProblemKind::Unreadable => ConfigError::UnreadableSmtpCaFile(problem.path),
            CaFileProblemKind::Empty => ConfigError::EmptySmtpCaFile(problem.path),
        })?
    else {
        return Ok(None);
    };
    // The file was validated above with the same PEM parser, so this can
    // only fail if the file changed between the two reads; it is reported
    // as an empty bundle rather than ignored.
    let bundle = lakehouse_notify::SmtpCaBundle::from_pem(&bytes)
        .map_err(|_| ConfigError::EmptySmtpCaFile(path.clone()))?;
    Ok(Some((path, bundle)))
}

/// Parse `OIDC_ROLE_MAP`'s `"group1=Role One,group2=Role Two"` format into
/// a lookup from external group name to local `role.name`. A malformed
/// entry (no `=`, or an empty group/role name) is skipped rather than
/// failing config resolution — the same "operator-edited free text degrades
/// gracefully" stance `lakehouse_auth::permissions::PermissionSet::parse`
/// takes for `role.permissions`, and for the same reason: a broken mapping
/// entry silently granting nothing is a safer failure mode than refusing to
/// boot over a typo in one group name.
fn parse_role_map(raw: &str) -> HashMap<String, String> {
    raw.split(',')
        .filter_map(|entry| {
            let (group, role) = entry.split_once('=')?;
            let (group, role) = (group.trim(), role.trim());
            if group.is_empty() || role.is_empty() {
                return None;
            }
            Some((group.to_owned(), role.to_owned()))
        })
        .collect()
}

/// Parse `SOURCE_READER_SCHEMAS`' `"schema1,schema2"` format into the list
/// of schema names. Entries are trimmed, and an empty entry is skipped, the
/// same way [`parse_role_map`] skips a malformed one: a stray comma is not a
/// reason to refuse to start.
fn parse_schema_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|schema| !schema.is_empty())
        .map(str::to_owned)
        .collect()
}

impl Config {
    /// Resolve configuration from an explicit map, for testability without
    /// touching real process environment.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] in four cases:
    ///
    /// - [`ConfigError::InvalidPort`], if `PORT` is set to a value that does
    ///   not parse as a `u16`.
    /// - [`ConfigError::InvalidCatalogTenantId`], if `CATALOG_TENANT_ID` is
    ///   set and non-empty but is not a valid UUID.
    /// - [`ConfigError::UnsupportedAiDefaultReplyLanguage`], if
    ///   `AI_DEFAULT_REPLY_LANGUAGE` is set and non-empty but is neither
    ///   `id` nor `en`.
    /// - [`ConfigError::UnsupportedAiSemanticLayer`], if `AI_SEMANTIC_LAYER`
    ///   is set and non-empty but is neither `true` nor `false`.
    /// - [`ConfigError::UnsupportedAiAskBack`], if `AI_ASK_BACK` is set and
    ///   non-empty but is neither `true` nor `false`.
    /// - [`ConfigError::UnsupportedAiSqlHelp`], if `AI_SQL_HELP` is set and
    ///   non-empty but is neither `true` nor `false`.
    /// - [`ConfigError::UnsupportedAiRelevantTables`], if
    ///   `AI_RELEVANT_TABLES` is set and non-empty but is neither `true`
    ///   nor `false`.
    /// - [`ConfigError::InvalidUploadLimit`], if
    ///   `UPLOAD_MAX_CONCURRENT_PER_USER`, `UPLOAD_MAX_CONCURRENT`,
    ///   `UPLOAD_MAX_CONVERSIONS`, `UPLOAD_CONVERT_MEMORY_MB` or
    ///   `UPLOAD_SESSION_TTL_HOURS` is set and non-empty but is not a whole number of 1 or more.
    /// - [`ConfigError::UnreadableSmtpCaFile`] or
    ///   [`ConfigError::EmptySmtpCaFile`], if `SMTP_CA_FILE` is set and
    ///   non-empty but names a file that cannot be read, or one that holds
    ///   no PEM certificate (`SEC-56` D5).
    /// - [`ConfigError::InvalidInstallMode`] or
    ///   [`ConfigError::InvalidQueryEngine`], if either `BI-44` setting is
    ///   non-empty but not one of its two names.
    /// - [`ConfigError::EngineMutualExclusion`], if `bi-only` mode names
    ///   both engine URLs, or names Trino without a `TRINO_URL`.
    /// - [`ConfigError::InvalidDisabledModule`], if
    ///   `LAKEHOUSE_DISABLED_MODULES` names a key outside the signed D2 set.
    ///
    /// An unparseable `SMTP_PORT` does NOT error — see [`Config::smtp_port`].
    #[allow(
        clippy::too_many_lines,
        reason = "one flat env->field mapping, one line per Config field; \
                  splitting it would just move the same lines behind an \
                  extra layer of indirection with no independent unit to \
                  test (WS2 task A0 added lakekeeper_read_token_file, \
                  crossing the 100-line lint threshold)"
    )]
    pub fn from_map(env: &HashMap<String, String>) -> Result<Self, ConfigError> {
        // `SMTP_PORT`: an empty value is "not set", not a bad value
        // (`ADM-9 review R6`). Compose passes the variable as an empty
        // string when the operator set none, and an empty port is no
        // port: the code's own 587 applies, with no warning — a warning
        // would name a value the operator never chose. A value that IS set
        // and unparseable still warns and falls back to 587, as before.
        let smtp_port = match truthy(env, "SMTP_PORT") {
            Some(raw) => raw.parse::<u16>().unwrap_or_else(|_| {
                tracing::warn!(
                    smtp_port = %raw,
                    "SMTP_PORT is not a valid u16; falling back to 587"
                );
                587
            }),
            None => 587,
        };
        // `SMTP_PORT` set, non-empty and parseable — the console may not
        // override it (`ADM-7` D1). An unparseable `SMTP_PORT` does not
        // count: the operator's value is invalid, and `smtp_port` already
        // fell back to 587, so the console is free to set a real port. An
        // EMPTY one does not count either (`ADM-9 review R6`): it is not
        // set at all.
        let smtp_port_from_env = env
            .get("SMTP_PORT")
            .is_some_and(|raw| !raw.is_empty() && raw.parse::<u16>().is_ok());
        // `SMTP_FROM` set and non-empty — the one env value the `From` field
        // owns; the `SMTP_USER`/literal fallback is not it.
        let smtp_from_from_env = env.get("SMTP_FROM").is_some_and(|raw| !raw.is_empty());
        let port = match env.get("PORT") {
            Some(raw) => raw
                .parse::<u16>()
                .map_err(|_| ConfigError::InvalidPort(raw.clone()))?,
            None => 8080,
        };
        // `TRUSTED_PROXIES` (`SEC-75` decision B): the networks, addresses
        // and compose service names of the declared edge proxies whose
        // `X-Forwarded-For` the API reads. Refused when an entry is none
        // of those, for the same reason `CONNECTOR_PROBE_ALLOWED_CIDRS`
        // is: a dropped entry would quietly stop trusting a proxy the
        // operator meant to trust.
        let trusted_proxies = crate::client_source::parse_trusted_proxies(
            env.get("TRUSTED_PROXIES").map_or("", String::as_str),
        )
        .map_err(ConfigError::MalformedTrustedProxies)?;

        // LLM_KEY || MINIMAX_API_KEY || "" — the one `||` chain in this
        // config; an empty LLM_KEY falls through to MINIMAX_API_KEY.
        let llm_key = truthy(env, "LLM_KEY")
            .or_else(|| truthy(env, "MINIMAX_API_KEY"))
            .unwrap_or_default();

        // `LLM_URL` and `LLM_MODEL` set and non-empty: the environment owns
        // that field, so the console shows it read-only and a save that
        // sends it is refused (`ADM-9 review R4`). The same rule as
        // `SMTP_PORT`: the value alone cannot tell an operator who set it
        // from one who never did. An EMPTY value is "not set"
        // (`ADM-9 review R6`): compose passes both as empty strings when
        // the operator set none, and an empty address or model is no
        // address or model at all.
        let llm_url_from_env = env.get("LLM_URL").is_some_and(|raw| !raw.is_empty());
        let llm_model_from_env = env.get("LLM_MODEL").is_some_and(|raw| !raw.is_empty());

        // `SMTP_FROM` → `SMTP_USER` → "rantai-lake@localhost", with an EMPTY
        // value meaning "not set" at every step (`ADM-9 review R6`):
        // compose passes `SMTP_FROM` as an empty string when the operator
        // set none, and an empty `From` is no sender — the old behaviour
        // kept it as an empty address and sent mail with no sender.
        let smtp_from = truthy(env, "SMTP_FROM")
            .or_else(|| truthy(env, "SMTP_USER"))
            .unwrap_or_else(|| "rantai-lake@localhost".to_owned());

        // `CONNECTOR_TLS_CA_FILE`: read the file now so an unreadable path
        // stops the API at start, not on the first connector dial (T1).
        let connector_tls_ca_file = parse_connector_tls_ca_file(env)?;

        // `SMTP_CA_FILE`: the same rule, the same checks, its own error
        // variants so the message names its own setting (`SEC-56` D5). The
        // bundle is kept in memory: the send path does no file I/O (D6).
        let (smtp_ca_file, smtp_ca) = match parse_smtp_ca_file(env)? {
            Some((path, bundle)) => (Some(path), Some(bundle)),
            None => (None, None),
        };

        // `BI-44`: resolve the two installation settings before any field
        // is built, then check the one-engine invariant. A typo or a
        // both-engines config stops the process here rather than silently
        // starting a second memory-hungry service.
        let install_mode =
            InstallMode::from_env_value(env.get("LAKEHOUSE_INSTALL_MODE").map(String::as_str))?;
        let query_engine =
            QueryEngine::from_env_value(env.get("LAKEHOUSE_QUERY_ENGINE").map(String::as_str))?;
        validate_bi_only_engines(install_mode, query_engine, env)?;

        // `ADM-5`: parse both switches before the fields are built. An
        // unknown module name fails resolution here (D8); connector type
        // names are validated against the database at start-up.
        let disabled_modules = crate::modules::parse_disabled_modules(
            env.get("LAKEHOUSE_DISABLED_MODULES")
                .map_or("", String::as_str),
        )
        .map_err(|err| ConfigError::InvalidDisabledModule(err.to_string()))?;
        let disabled_connector_types = crate::modules::parse_disabled_connector_types(
            env.get("LAKEHOUSE_DISABLED_CONNECTOR_TYPES")
                .map_or("", String::as_str),
        );

        Ok(Self {
            install_mode,
            query_engine,
            ch_url: or_default(env, "CH_URL", "http://localhost:18123"),
            ch_user: or_default(env, "CH_USER", "default"),
            ch_password: or_default(env, "CH_PASSWORD", ""),
            dagster_url: or_default(env, "DAGSTER_URL", "http://localhost:13030/graphql"),
            dagster_repo: or_default(env, "DAGSTER_REPO", "__repository__"),
            dagster_location: or_default(env, "DAGSTER_LOCATION", "dispar_orchestrate.definitions"),
            // `ADM-9 review R6`: an empty value is "not set", so the code's
            // own default applies (an empty `LLM_URL` used to build a
            // client with no address at all).
            llm_url: truthy(env, "LLM_URL").unwrap_or_else(|| DEFAULT_LLM_URL.to_owned()),
            llm_url_from_env,
            llm_model: truthy(env, "LLM_MODEL").unwrap_or_else(|| DEFAULT_LLM_MODEL.to_owned()),
            llm_model_from_env,
            llm_key,
            embed_secret: truthy(env, "EMBED_SECRET"),
            render_token_secret: truthy(env, "RENDER_TOKEN_SECRET")
                .map(lakehouse_core::secret::SecretValue::new),
            gotenberg_url: truthy(env, "GOTENBERG_URL"),
            console_internal_url: truthy(env, "CONSOLE_INTERNAL_URL"),
            console_public_url: truthy(env, "CONSOLE_PUBLIC_URL")
                .map(|url| url.trim_end_matches('/').to_owned())
                .filter(|url| url.starts_with("https://") || url.starts_with("http://")),
            embed_token_max_lifetime_seconds: parse_embed_token_max_lifetime(env)?,
            embed_token_max_lifetime_from_env: env_sets_positive_u64(
                env,
                "EMBED_TOKEN_MAX_LIFETIME_SECONDS",
            ),
            alerts_run_token: truthy(env, "ALERTS_RUN_TOKEN"),
            smtp_host: truthy(env, "SMTP_HOST"),
            smtp_port,
            smtp_port_from_env,
            // notify.ts:40 in full: `SMTP_SECURE === "true" || port === 465`.
            smtp_secure: env.get("SMTP_SECURE").is_some_and(|v| v == "true") || smtp_port == 465,
            smtp_user: truthy(env, "SMTP_USER"),
            smtp_pass: or_default(env, "SMTP_PASS", ""),
            smtp_from,
            smtp_from_from_env,
            port,
            is_dev: env
                .get("APP_ENV")
                .or_else(|| env.get("NODE_ENV"))
                .is_some_and(|v| v == "development" || v == "local"),
            auth_bootstrap_email: truthy(env, "AUTH_BOOTSTRAP_EMAIL"),
            auth_bootstrap_password: truthy(env, "AUTH_BOOTSTRAP_PASSWORD"),
            oidc_issuer: truthy(env, "OIDC_ISSUER"),
            oidc_client_id: truthy(env, "OIDC_CLIENT_ID"),
            oidc_client_secret: truthy(env, "OIDC_CLIENT_SECRET"),
            oidc_provider_name: truthy(env, "OIDC_PROVIDER_NAME")
                .unwrap_or_else(|| "default".to_owned()),
            oidc_provider_name_from_env: truthy(env, "OIDC_PROVIDER_NAME").is_some(),
            oidc_jwks_url: truthy(env, "OIDC_JWKS_URL"),
            oidc_jit_provisioning: env
                .get("OIDC_JIT_PROVISIONING")
                .is_some_and(|v| v == "true"),
            oidc_jit_provisioning_from_env: truthy(env, "OIDC_JIT_PROVISIONING").is_some(),
            oidc_trust_email: env.get("OIDC_TRUST_EMAIL").is_some_and(|v| v == "true"),
            oidc_trust_email_from_env: truthy(env, "OIDC_TRUST_EMAIL").is_some(),
            oidc_role_map: parse_role_map(env.get("OIDC_ROLE_MAP").map_or("", String::as_str)),
            oidc_role_map_from_env: truthy(env, "OIDC_ROLE_MAP").is_some(),
            oidc_groups_claim: truthy(env, "OIDC_GROUPS_CLAIM")
                .unwrap_or_else(|| "groups".to_owned()),
            oidc_groups_claim_from_env: truthy(env, "OIDC_GROUPS_CLAIM").is_some(),
            connector_probe_allow_internal_hosts: env
                .get("CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS")
                .is_some_and(|v| v == "true"),
            connector_probe_allowed_cidrs: crate::internal_hosts::parse_cidrs(
                env.get("CONNECTOR_PROBE_ALLOWED_CIDRS")
                    .map_or("", String::as_str),
            )
            .map_err(ConfigError::MalformedAllowedCidrs)?,
            webhook_allowed_cidrs: crate::internal_hosts::parse_cidrs(
                env.get("WEBHOOK_ALLOWED_CIDRS").map_or("", String::as_str),
            )
            .map_err(ConfigError::MalformedWebhookAllowedCidrs)?,
            // `SEC-75` decision B: the proxies whose `X-Forwarded-For`
            // the API reads. A list of networks, addresses and compose
            // service names; an entry that is none of them refuses the
            // configuration instead of being dropped (a dropped entry
            // would quietly stop trusting a proxy the operator listed).
            trusted_proxy_cidrs: trusted_proxies.0,
            trusted_proxy_names: trusted_proxies.1,
            webhook_test_allow_all: cfg!(test)
                && env
                    .get("WEBHOOK_TEST_ALLOW_ALL")
                    .is_some_and(|v| v == "true"),
            connector_secrets_dir: truthy(env, "CONNECTOR_SECRETS_DIR").map_or_else(
                || std::path::PathBuf::from(crate::state::CONNECTOR_SECRETS_DIR),
                std::path::PathBuf::from,
            ),
            connector_secrets_key: truthy(env, "CONNECTOR_SECRETS_KEY"),
            connector_secrets_key_previous: truthy(env, "CONNECTOR_SECRETS_KEY_PREVIOUS"),
            connector_tls_ca_file,
            smtp_ca,
            smtp_ca_file,
            secret_manager: crate::secret_manager::SecretManagerSettings::from_map(env)?,
            connector_typed_credentials: parse_switch(
                env,
                "CONNECTOR_TYPED_CREDENTIALS",
                ConfigError::UnsupportedConnectorTypedCredentials,
            )?,
            connector_oauth_redirect_uri: truthy(env, "CONNECTOR_OAUTH_REDIRECT_URI"),
            connector_oauth_allow_http: env
                .get("CONNECTOR_OAUTH_ALLOW_HTTP")
                .is_some_and(|v| v == "true"),
            kafka_connect_url: truthy(env, "KAFKA_CONNECT_URL"),
            cdc_kafka_bootstrap: truthy(env, "CDC_KAFKA_BOOTSTRAP"),
            cdc_secrets_dir: or_default(
                env,
                "CDC_SECRETS_DIR",
                lakehouse_store::cdc::CDC_SECRETS_DIR,
            ),
            oidc_clock_skew_seconds: env
                .get("OIDC_CLOCK_SKEW_SECONDS")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(60),
            oidc_authorize_url: truthy(env, "OIDC_AUTHORIZE_URL"),
            oidc_token_url: truthy(env, "OIDC_TOKEN_URL"),
            oidc_redirect_uri: truthy(env, "OIDC_REDIRECT_URI"),
            oidc_post_logout_redirect_uri: truthy(env, "OIDC_POST_LOGOUT_REDIRECT_URI"),
            // An empty value is the DEFAULT, not an opt-out: compose always
            // passes this variable (as every other `OIDC_*` one), so empty
            // cannot mean "the operator said nothing". `off` is the
            // spelling for "send no prompt at all".
            oidc_prompt: match env.get("OIDC_PROMPT") {
                Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
                _ => DEFAULT_OIDC_PROMPT.to_owned(),
            },
            oidc_prompt_from_env: env.get("OIDC_PROMPT").is_some_and(|v| !v.trim().is_empty()),
            lakekeeper_catalog_uri: or_default(
                env,
                "LAKEKEEPER_CATALOG_URI",
                "http://localhost:8181/catalog",
            ),
            lakekeeper_warehouse: or_default(env, "LAKEKEEPER_WAREHOUSE", "default"),
            iceberg_query_db: truthy(env, "ICEBERG_QUERY_DB").and_then(|v| Ident::new(v).ok()),
            lakekeeper_base_url: or_default(env, "LAKEKEEPER_BASE_URI", "http://localhost:8181"),
            lakekeeper_credential_secret_ref: truthy(env, "LAKEKEEPER_CREDENTIAL_SECRET_REF"),
            rustfs_s3_endpoint: or_default(env, "RUSTFS_S3_ENDPOINT", "http://localhost:9010"),
            rustfs_s3_region: or_default(env, "RUSTFS_S3_REGION", "us-east-1"),
            lakehouse_warehouse_bucket: or_default(
                env,
                "LAKEHOUSE_WAREHOUSE_BUCKET",
                "lakehouse-warehouse",
            ),
            rustfs_access_key_secret_ref: truthy(env, "RUSTFS_ACCESS_KEY_SECRET_REF"),
            rustfs_secret_key_secret_ref: truthy(env, "RUSTFS_SECRET_KEY_SECRET_REF"),
            database_url: or_default(env, "DATABASE_URL", ""),
            db_app_password: truthy(env, "LAKEHOUSE_DB_APP_PASSWORD")
                .map(lakehouse_core::secret::SecretValue::new),
            db_source_reader_password: truthy(env, "LAKEHOUSE_DB_SOURCE_READER_PASSWORD")
                .map(lakehouse_core::secret::SecretValue::new),
            source_reader_schemas: parse_schema_list(&or_default(
                env,
                "SOURCE_READER_SCHEMAS",
                "ingest_demo",
            )),
            lakekeeper_gold_export_token_file: or_default(
                env,
                "LAKEKEEPER_GOLD_EXPORT_TOKEN_FILE",
                "/tokens/gold-export.jwt",
            ),
            lakekeeper_read_token_file: or_default(
                env,
                "LAKEKEEPER_READ_TOKEN_FILE",
                "/tokens/lakehouse-api-reader.jwt",
            ),
            lakekeeper_admin_token_file: or_default(
                env,
                "LAKEKEEPER_ADMIN_TOKEN_FILE",
                "/tokens/admin.jwt",
            ),
            outside_s3_endpoint: truthy(env, "OUTSIDE_S3_ENDPOINT"),
            lakekeeper_outside_read_token_file: or_default(
                env,
                "LAKEKEEPER_OUTSIDE_READ_TOKEN_FILE",
                "/tokens/outside-readers.jwt",
            ),
            tenant_warehouse_s3_endpoint: truthy(env, "TENANT_WAREHOUSE_S3_ENDPOINT"),
            tenant_warehouse_s3_bucket: or_default(
                env,
                "TENANT_WAREHOUSE_S3_BUCKET",
                "lakehouse-tenant-warehouses",
            ),
            tenant_warehouse_s3_region: or_default(env, "TENANT_WAREHOUSE_S3_REGION", "us-east-1"),
            tenant_warehouse_s3_path_style_access: env
                .get("TENANT_WAREHOUSE_S3_PATH_STYLE_ACCESS")
                .is_none_or(|v| v == "true"),
            tenant_warehouse_sts_enabled: env
                .get("TENANT_WAREHOUSE_STS_ENABLED")
                .is_none_or(|v| v == "true"),
            tenant_warehouse_sts_role_arn: or_default(
                env,
                "TENANT_WAREHOUSE_STS_ROLE_ARN",
                "arn:aws:iam::000000000000:role/lakekeeper",
            ),
            tenant_warehouse_s3_access_key: truthy(env, "TENANT_WAREHOUSE_S3_ACCESS_KEY"),
            tenant_warehouse_s3_secret_key: truthy(env, "TENANT_WAREHOUSE_S3_SECRET_KEY"),
            gold_source_schema: or_default(env, "GOLD_SOURCE_SCHEMA", "serving"),
            gold_export_run_token: truthy(env, "GOLD_EXPORT_RUN_TOKEN"),
            gold_export_max_rows: parse_u64_or_default(env, "GOLD_EXPORT_MAX_ROWS", 5_000_000),
            gold_export_batch_size: parse_u64_or_default(env, "GOLD_EXPORT_BATCH_SIZE", 20_000),
            report_send_now_interval_secs: parse_u64_or_default(
                env,
                "REPORT_SEND_NOW_INTERVAL_SECS",
                60,
            ),
            agent_run_token: truthy(env, "AGENT_RUN_TOKEN"),
            lakehouse_maintenance_token: truthy(env, "LAKEHOUSE_MAINTENANCE_TOKEN"),
            ingest_service_token: truthy(env, "INGEST_SERVICE_TOKEN"),
            pipeline_run_token: truthy(env, "PIPELINE_RUN_TOKEN"),
            trino_url: or_default(env, "TRINO_URL", "http://trino:8080"),
            #[allow(
                clippy::cast_possible_truncation,
                reason = "trino_max_rows is a small row-count cap; usize is 64-bit on every \
                          platform this service is built for, so parsing as u64 and narrowing \
                          cannot truncate a realistic value"
            )]
            trino_max_rows: parse_u64_or_default(env, "TRINO_MAX_ROWS", 10_000) as usize,
            trino_health_url: truthy(env, "TRINO_URL"),
            openfga_url: truthy(env, "OPENFGA_URL"),
            // A malformed value fails config resolution rather than
            // silently disabling the tenant-ownership check — see
            // ConfigError::InvalidCatalogTenantId's doc comment.
            catalog_tenant_id: truthy(env, "CATALOG_TENANT_ID")
                .map(|raw| {
                    raw.parse::<Uuid>()
                        .map_err(|_err| ConfigError::InvalidCatalogTenantId(raw))
                })
                .transpose()?,
            // `truthy`, not a direct read: docker-compose.yml passes an empty
            // string on every deployment that sets nothing, and that must
            // mean unset, not a startup failure.
            ai_default_reply_language: truthy(env, "AI_DEFAULT_REPLY_LANGUAGE")
                .map(|raw| match raw.as_str() {
                    "id" => Ok(ReplyLanguage::Indonesian),
                    "en" => Ok(ReplyLanguage::English),
                    _ => Err(ConfigError::UnsupportedAiDefaultReplyLanguage(raw)),
                })
                .transpose()?,
            // Same `truthy` reason as above: an empty string means unset,
            // and unset means on. Only the exact word `false` turns it off.
            ai_semantic_layer: parse_switch(
                env,
                "AI_SEMANTIC_LAYER",
                ConfigError::UnsupportedAiSemanticLayer,
            )?,
            ai_ask_back: parse_switch(env, "AI_ASK_BACK", ConfigError::UnsupportedAiAskBack)?,
            ai_sql_help: parse_switch(env, "AI_SQL_HELP", ConfigError::UnsupportedAiSqlHelp)?,
            ai_relevant_tables: parse_switch(
                env,
                "AI_RELEVANT_TABLES",
                ConfigError::UnsupportedAiRelevantTables,
            )?,
            disabled_modules,
            disabled_connector_types,
            git_sha: or_default(env, "GIT_SHA", "unknown"),
            login_max_failures: parse_positive_u32_or_default(env, "LOGIN_MAX_FAILURES", 5),
            login_max_failures_from_env: env_sets_positive_u32(env, "LOGIN_MAX_FAILURES"),
            login_failure_window_secs: parse_positive_u32_or_default(
                env,
                "LOGIN_FAILURE_WINDOW_SECS",
                900,
            ),
            login_failure_window_secs_from_env: env_sets_positive_u32(
                env,
                "LOGIN_FAILURE_WINDOW_SECS",
            ),
            login_lockout_secs: parse_positive_u32_or_default(env, "LOGIN_LOCKOUT_SECS", 300),
            login_lockout_secs_from_env: env_sets_positive_u32(env, "LOGIN_LOCKOUT_SECS"),
            auth_retention_days: parse_positive_u32_or_default(env, "AUTH_RETENTION_DAYS", 30),
            auth_retention_days_from_env: env_sets_positive_u32(env, "AUTH_RETENTION_DAYS"),
            upload_max_concurrent_per_user: parse_limit(env, "UPLOAD_MAX_CONCURRENT_PER_USER", 4)?,
            upload_max_concurrent: parse_limit(env, "UPLOAD_MAX_CONCURRENT", 16)?,
            upload_max_concurrent_large: parse_limit(env, "UPLOAD_MAX_CONCURRENT_LARGE", 2)?,
            upload_max_conversions: parse_limit(env, "UPLOAD_MAX_CONVERSIONS", 2)?,
            upload_convert_memory_mb: parse_limit(
                env,
                "UPLOAD_CONVERT_MEMORY_MB",
                crate::upload_convert::DEFAULT_MEMORY_MIB,
            )?,
            upload_session_ttl_hours: parse_limit(env, "UPLOAD_SESSION_TTL_HOURS", 24)?,
            connector_auto_disable_after: i32::try_from(parse_positive_u32_or_default(
                env,
                "CONNECTOR_AUTO_DISABLE_AFTER",
                30,
            ))
            .unwrap_or(lakehouse_store::connectors::DEFAULT_AUTO_DISABLE_AFTER),
            ingest_run_max_runtime_seconds: parse_run_limit(
                env,
                "INGEST_RUN_MAX_RUNTIME_SECONDS",
                21_600,
            ),
            ingest_run_start_timeout_seconds: parse_run_limit(
                env,
                "INGEST_RUN_START_TIMEOUT_SECONDS",
                600,
            ),
        })
    }

    /// Resolve configuration from the real process environment.
    ///
    /// # Errors
    ///
    /// See [`Config::from_map`].
    pub fn from_env() -> Result<Self, ConfigError> {
        let env: HashMap<String, String> = std::env::vars().collect();
        Self::from_map(&env)
    }

    /// The internal addresses a connector dial may reach: every one of
    /// them, or only the allowlisted networks. Passed to
    /// `connector_probe`/`connector_discover`'s SSRF check.
    #[must_use]
    pub fn connector_internal_hosts(&self) -> crate::internal_hosts::InternalHosts {
        crate::internal_hosts::InternalHosts {
            allow_all: self.connector_probe_allow_internal_hosts,
            allowed: self.connector_probe_allowed_cidrs.clone(),
        }
    }

    /// What an `OAuth2` connector may dial (`SRC-12` part C): `https` only,
    /// unless the gate-only switch admits `http`.
    #[must_use]
    pub fn oauth_settings(&self) -> crate::connector_oauth::OAuthSettings {
        crate::connector_oauth::OAuthSettings {
            allow_http: self.connector_oauth_allow_http,
        }
    }

    /// The CA a connector dial verifies the database server against
    /// (`CONNECTOR_TLS_CA_FILE`; `SEC-14` part B, D5/D6). `None` is D5's
    /// `require` posture: TLS is still required, the server certificate is
    /// trusted as-is.
    ///
    /// Every connector dial takes this and never reads the field directly,
    /// so "which CA does a dial verify against" is one accessor rather than
    /// a setting read at six call sites.
    #[must_use]
    pub fn connector_tls_ca(&self) -> Option<&std::path::Path> {
        self.connector_tls_ca_file.as_deref()
    }

    /// The internal addresses an alert webhook may call (`SEC-10`): only the
    /// listed networks, never "all" (see
    /// [`Config::webhook_allowed_cidrs`]).
    #[must_use]
    pub fn webhook_internal_hosts(&self) -> crate::internal_hosts::InternalHosts {
        crate::internal_hosts::InternalHosts {
            allow_all: self.webhook_test_allow_all,
            allowed: self.webhook_allowed_cidrs.clone(),
        }
    }

    /// Whether this installation reads its source in place and runs only
    /// one query engine (`BI-44`).
    #[must_use]
    pub const fn is_bi_only(&self) -> bool {
        matches!(self.install_mode, InstallMode::BiOnly)
    }

    /// Whether `module` is switched off for this installation (`ADM-5` D2,
    /// with D6's dashboards → reports/embed implication).
    #[must_use]
    pub fn is_module_disabled(&self, module: crate::modules::Module) -> bool {
        crate::modules::is_disabled(&self.disabled_modules, module)
    }

    /// Whether the connector type named `name` (an exact
    /// `connector_type.name` value) is switched off for this installation
    /// (`ADM-5` D12).
    #[must_use]
    pub fn is_connector_type_disabled(&self, name: &str) -> bool {
        self.disabled_connector_types
            .iter()
            .any(|disabled| disabled == name)
    }

    /// The engine a request that names none gets: the installation's
    /// chosen engine in `bi-only` mode, `ClickHouse` in the full stack
    /// (unchanged pre-`BI-44` behaviour).
    #[must_use]
    pub const fn default_query_engine_name(&self) -> &'static str {
        self.query_engine.name()
    }

    /// Whether a request may name this engine at all. In `bi-only` mode
    /// only the configured engine is a real service; the other one was
    /// deliberately not started, so a request naming it must be refused
    /// before anything dials it. Unknown names are never allowed here, so
    /// a typo cannot fall through to the full stack's `ClickHouse`
    /// fallback (`sql_rewrite::Engine::from_name`). The full stack keeps
    /// its two engines and its fallback for unknown names.
    #[must_use]
    pub fn engine_allowed(&self, engine_name: &str) -> bool {
        if !self.is_bi_only() {
            return true;
        }
        engine_name.trim() == self.query_engine.name()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// With no `SOURCE_READER_SCHEMAS`, the source reader may read `ingest_demo`
    /// and nothing else (`ops-145`, decision 2).
    #[test]
    fn the_source_reader_reads_ingest_demo_when_no_schema_list_is_set() {
        let cfg = Config::from_map(&map(&[])).unwrap();
        assert_eq!(cfg.source_reader_schemas, vec!["ingest_demo".to_owned()]);
        assert!(cfg.db_source_reader_password.is_none());
    }

    /// The schema list is a comma list: entries are trimmed, and an empty
    /// entry is skipped rather than refused.
    #[test]
    fn the_source_reader_schema_list_trims_entries_and_skips_empty_ones() {
        let cfg =
            Config::from_map(&map(&[("SOURCE_READER_SCHEMAS", " ingest_demo , ,sales,")])).unwrap();
        assert_eq!(
            cfg.source_reader_schemas,
            vec!["ingest_demo".to_owned(), "sales".to_owned()]
        );
    }

    /// The source reader's password is read from its own variable, and its
    /// `Debug` output does not carry the value.
    #[test]
    fn the_source_reader_password_is_read_from_its_variable_and_not_debug_printed() {
        let cfg = Config::from_map(&map(&[(
            "LAKEHOUSE_DB_SOURCE_READER_PASSWORD",
            "sec84-test-value-not-a-secret",
        )]))
        .unwrap();
        let password = cfg
            .db_source_reader_password
            .as_ref()
            .expect("the password is read");
        assert_eq!(password.expose_secret(), "sec84-test-value-not-a-secret");
        assert!(!format!("{cfg:?}").contains("sec84-test-value-not-a-secret"));
    }

    /// A plain identifier is kept; anything that could not be interpolated
    /// safely into `ClickHouse` SQL turns the feature off instead.
    #[test]
    fn iceberg_query_db_accepts_only_a_plain_identifier() {
        let cfg = Config::from_map(&map(&[("ICEBERG_QUERY_DB", "icecat_api")])).unwrap();
        assert_eq!(
            cfg.iceberg_query_db.as_ref().map(Ident::as_str),
            Some("icecat_api")
        );
        let cfg = Config::from_map(&map(&[("ICEBERG_QUERY_DB", "x`; DROP")])).unwrap();
        assert_eq!(cfg.iceberg_query_db, None);
    }

    /// H1: `{:?}` must never leak a secret value, however it's populated.
    #[test]
    fn debug_redacts_all_secret_fields() {
        let env = map(&[
            ("CH_PASSWORD", "s3cret-ch-pass"),
            ("LLM_KEY", "s3cret-llm-key"),
            ("EMBED_SECRET", "s3cret-embed"),
            ("RENDER_TOKEN_SECRET", "s3cret-render"),
            ("ALERTS_RUN_TOKEN", "s3cret-alerts-token"),
            ("SMTP_PASS", "s3cret-smtp-pass"),
            ("AGENT_RUN_TOKEN", "s3cret-agent-run-token"),
            (
                "LAKEHOUSE_MAINTENANCE_TOKEN",
                "s3cret-lakehouse-maintenance-token",
            ),
            (
                "DATABASE_URL",
                "postgres://u:s3cret-pg-pass@db.internal:5432/lakehouse",
            ),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        let rendered = format!("{cfg:?}");
        for secret in [
            "s3cret-ch-pass",
            "s3cret-llm-key",
            "s3cret-embed",
            "s3cret-render",
            "s3cret-alerts-token",
            "s3cret-smtp-pass",
            "s3cret-agent-run-token",
            "s3cret-lakehouse-maintenance-token",
            "s3cret-pg-pass",
            "db.internal",
        ] {
            assert!(
                !rendered.contains(secret),
                "Debug output leaked secret {secret:?}: {rendered}"
            );
        }
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn defaults_match_typescript_fallbacks() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.ch_url, "http://localhost:18123");
        assert_eq!(cfg.ch_user, "default");
        assert_eq!(cfg.ch_password, "");
        assert_eq!(cfg.dagster_url, "http://localhost:13030/graphql");
        assert_eq!(cfg.dagster_repo, "__repository__");
        assert_eq!(cfg.dagster_location, "dispar_orchestrate.definitions");
        assert_eq!(cfg.llm_url, "https://api.minimax.io/v1");
        assert_eq!(cfg.llm_model, "MiniMax-M3");
        assert_eq!(cfg.llm_key, "");
        assert_eq!(cfg.embed_secret, None);
        assert_eq!(cfg.gotenberg_url, None);
        assert!(cfg.render_token_secret.is_none());
        assert_eq!(cfg.console_internal_url, None);
        assert_eq!(cfg.console_public_url, None);
        assert_eq!(cfg.embed_token_max_lifetime_seconds, 86_400);
        assert_eq!(cfg.alerts_run_token, None);
        assert_eq!(cfg.smtp_host, None);
        assert_eq!(cfg.smtp_port, 587);
        assert!(!cfg.smtp_secure);
        assert_eq!(cfg.smtp_user, None);
        assert_eq!(cfg.smtp_pass, "");
        assert_eq!(cfg.smtp_from, "rantai-lake@localhost");
        // `SEC-37`: no default credentials in code. Unset `DATABASE_URL` is
        // an empty string, and means exactly "no Postgres pool" — the same
        // state a malformed URL already degrades to, handled by `main`'s own
        // warning. It must NOT be turned into a made-up localhost DSN with a
        // known password.
        assert_eq!(cfg.database_url, "");
        assert_eq!(cfg.lakekeeper_catalog_uri, "http://localhost:8181/catalog");
        assert_eq!(cfg.lakekeeper_warehouse, "default");
        assert_eq!(cfg.iceberg_query_db, None);
        assert_eq!(cfg.lakekeeper_base_url, "http://localhost:8181");
        assert_eq!(cfg.lakekeeper_credential_secret_ref, None);
        assert_eq!(cfg.rustfs_s3_endpoint, "http://localhost:9010");
        assert_eq!(cfg.rustfs_s3_region, "us-east-1");
        assert_eq!(cfg.lakehouse_warehouse_bucket, "lakehouse-warehouse");
        assert_eq!(cfg.rustfs_access_key_secret_ref, None);
        assert_eq!(cfg.rustfs_secret_key_secret_ref, None);
        // OIDC unconfigured by default — graceful degradation, see the
        // `oidc_issuer`/`oidc_client_id` field doc comments.
        assert_eq!(cfg.oidc_issuer, None);
        assert_eq!(cfg.oidc_client_id, None);
        assert_eq!(cfg.oidc_client_secret, None);
        assert_eq!(cfg.oidc_provider_name, "default");
        assert_eq!(cfg.oidc_jwks_url, None);
        assert!(!cfg.oidc_jit_provisioning);
        assert!(cfg.oidc_role_map.is_empty());
        assert_eq!(cfg.oidc_groups_claim, "groups");
        assert_eq!(cfg.oidc_clock_skew_seconds, 60);
        assert_eq!(cfg.oidc_authorize_url, None);
        assert_eq!(cfg.oidc_token_url, None);
        assert_eq!(cfg.oidc_redirect_uri, None);
        assert_eq!(
            cfg.lakekeeper_gold_export_token_file,
            "/tokens/gold-export.jwt"
        );
        assert_eq!(
            cfg.lakekeeper_read_token_file,
            "/tokens/lakehouse-api-reader.jwt"
        );
        assert_eq!(cfg.lakekeeper_admin_token_file, "/tokens/admin.jwt");
        assert_eq!(cfg.gold_source_schema, "serving");
        assert_eq!(cfg.gold_export_run_token, None);
        assert_eq!(cfg.gold_export_max_rows, 5_000_000);
        assert_eq!(cfg.gold_export_batch_size, 20_000);
        assert_eq!(cfg.agent_run_token, None);
        assert_eq!(cfg.lakehouse_maintenance_token, None);
        assert_eq!(cfg.ingest_service_token, None);
        assert_eq!(cfg.pipeline_run_token, None);
        assert_eq!(cfg.trino_url, "http://trino:8080");
        assert_eq!(cfg.trino_max_rows, 10_000);
        // Safe-by-default: SSRF blocking is ON unless explicitly disabled.
        assert!(!cfg.connector_probe_allow_internal_hosts);
    }

    /// Isolated from `defaults_match_typescript_fallbacks` so `cargo test
    /// -p lakehouse-api lakekeeper_admin_token_file` actually selects a
    /// test.
    #[test]
    fn lakekeeper_admin_token_file_defaults_to_the_tokens_admin_jwt_path() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.lakekeeper_admin_token_file, "/tokens/admin.jwt");
    }

    #[test]
    fn lakekeeper_admin_token_file_and_base_url_are_overridable() {
        let env = map(&[
            (
                "LAKEKEEPER_ADMIN_TOKEN_FILE",
                "/secrets/lakekeeper-admin.jwt",
            ),
            ("LAKEKEEPER_BASE_URI", "http://lakekeeper.internal:8181"),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(
            cfg.lakekeeper_admin_token_file,
            "/secrets/lakekeeper-admin.jwt"
        );
        assert_eq!(cfg.lakekeeper_base_url, "http://lakekeeper.internal:8181");
    }

    /// Unset by default — this being `None` is exactly what
    /// `routes::identity::create_tenant` checks to refuse tenant
    /// provisioning honestly instead of sending Lakekeeper a request built
    /// from empty-string credentials.
    #[test]
    fn tenant_warehouse_storage_settings_default_to_unset_access_credentials() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.tenant_warehouse_s3_endpoint, None);
        assert_eq!(cfg.tenant_warehouse_s3_access_key, None);
        assert_eq!(cfg.tenant_warehouse_s3_secret_key, None);
        // Non-secret fields still get sane defaults, matching
        // `docker-compose.yml`'s `lakekeeper-warehouse-init` body.
        // Distinct from `lakehouse_warehouse_bucket`'s own default
        // (`"lakehouse-warehouse"`) — see `tenant_warehouse_s3_bucket`'s
        // doc comment for why the two must never collide.
        assert_eq!(
            cfg.tenant_warehouse_s3_bucket,
            "lakehouse-tenant-warehouses"
        );
        assert_ne!(
            cfg.tenant_warehouse_s3_bucket,
            cfg.lakehouse_warehouse_bucket
        );
        assert_eq!(cfg.tenant_warehouse_s3_region, "us-east-1");
        assert!(cfg.tenant_warehouse_s3_path_style_access);
        assert!(cfg.tenant_warehouse_sts_enabled);
        assert_eq!(
            cfg.tenant_warehouse_sts_role_arn,
            "arn:aws:iam::000000000000:role/lakekeeper"
        );
    }

    #[test]
    fn tenant_warehouse_storage_settings_are_overridable() {
        let env = map(&[
            (
                "TENANT_WAREHOUSE_S3_ENDPOINT",
                "http://rustfs.internal:9000",
            ),
            ("TENANT_WAREHOUSE_S3_BUCKET", "acme-tenant-warehouses"),
            ("TENANT_WAREHOUSE_S3_REGION", "eu-central-1"),
            ("TENANT_WAREHOUSE_S3_PATH_STYLE_ACCESS", "false"),
            ("TENANT_WAREHOUSE_STS_ENABLED", "false"),
            (
                "TENANT_WAREHOUSE_STS_ROLE_ARN",
                "arn:aws:iam::123456789012:role/tenant-warehouse",
            ),
            ("TENANT_WAREHOUSE_S3_ACCESS_KEY", "tenant-access-key"),
            ("TENANT_WAREHOUSE_S3_SECRET_KEY", "tenant-secret-key"),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(
            cfg.tenant_warehouse_s3_endpoint.as_deref(),
            Some("http://rustfs.internal:9000")
        );
        assert_eq!(cfg.tenant_warehouse_s3_bucket, "acme-tenant-warehouses");
        assert_eq!(cfg.tenant_warehouse_s3_region, "eu-central-1");
        assert!(!cfg.tenant_warehouse_s3_path_style_access);
        assert!(!cfg.tenant_warehouse_sts_enabled);
        assert_eq!(
            cfg.tenant_warehouse_sts_role_arn,
            "arn:aws:iam::123456789012:role/tenant-warehouse"
        );
        assert_eq!(
            cfg.tenant_warehouse_s3_access_key.as_deref(),
            Some("tenant-access-key")
        );
        assert_eq!(
            cfg.tenant_warehouse_s3_secret_key.as_deref(),
            Some("tenant-secret-key")
        );
    }

    /// `Config`'s hand-written `Debug` never leaks the tenant-warehouse
    /// secret pair, same guarantee every other secret field on this struct
    /// already has (`ch_password`, `llm_key`, ...).
    #[test]
    fn tenant_warehouse_s3_credentials_are_redacted_in_debug_output() {
        let env = map(&[
            ("TENANT_WAREHOUSE_S3_ACCESS_KEY", "tenant-access-key"),
            ("TENANT_WAREHOUSE_S3_SECRET_KEY", "tenant-secret-key"),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("tenant-access-key"));
        assert!(!rendered.contains("tenant-secret-key"));
    }

    #[test]
    fn trino_settings_are_overridable() {
        let env = map(&[
            ("TRINO_URL", "http://trino.internal:9999"),
            ("TRINO_MAX_ROWS", "42"),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.trino_url, "http://trino.internal:9999");
        assert_eq!(cfg.trino_max_rows, 42);
    }

    /// Same non-load-bearing posture as `GOLD_EXPORT_MAX_ROWS`: a garbage
    /// override must not fail config resolution — it falls back to the
    /// documented default instead.
    #[test]
    fn invalid_trino_max_rows_falls_back_to_default_instead_of_erroring() {
        let env = map(&[("TRINO_MAX_ROWS", "not-a-number")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.trino_max_rows, 10_000);
    }

    #[test]
    fn gold_export_max_rows_and_batch_size_are_overridable() {
        let env = map(&[
            ("GOLD_EXPORT_MAX_ROWS", "123"),
            ("GOLD_EXPORT_BATCH_SIZE", "7"),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.gold_export_max_rows, 123);
        assert_eq!(cfg.gold_export_batch_size, 7);
    }

    /// `BI-35`: "Send now" waits 60 seconds between presses unless told
    /// otherwise; `0` turns it off; garbage falls back to the default.
    #[test]
    fn the_send_now_interval_defaults_to_sixty_seconds_and_is_overridable() {
        let cfg = Config::from_map(&map(&[])).unwrap();
        assert_eq!(cfg.report_send_now_interval_secs, 60);
        let cfg = Config::from_map(&map(&[("REPORT_SEND_NOW_INTERVAL_SECS", "5")])).unwrap();
        assert_eq!(cfg.report_send_now_interval_secs, 5);
        let cfg = Config::from_map(&map(&[("REPORT_SEND_NOW_INTERVAL_SECS", "0")])).unwrap();
        assert_eq!(cfg.report_send_now_interval_secs, 0);
        let cfg = Config::from_map(&map(&[("REPORT_SEND_NOW_INTERVAL_SECS", "soon")])).unwrap();
        assert_eq!(cfg.report_send_now_interval_secs, 60);
    }

    /// Same non-load-bearing posture as `OIDC_CLOCK_SKEW_SECONDS`: a
    /// garbage override must not fail config resolution — it falls back to
    /// the documented default instead.
    #[test]
    fn invalid_gold_export_row_settings_fall_back_to_defaults_instead_of_erroring() {
        let env = map(&[
            ("GOLD_EXPORT_MAX_ROWS", "not-a-number"),
            ("GOLD_EXPORT_BATCH_SIZE", "also-not-a-number"),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.gold_export_max_rows, 5_000_000);
        assert_eq!(cfg.gold_export_batch_size, 20_000);
    }

    /// `SRC-11` decision D3: 30 failed runs in a row unless the gate (or an
    /// operator) sets another positive number; garbage keeps the default.
    #[test]
    fn connector_auto_disable_after_defaults_to_thirty_and_ignores_garbage() {
        let default = lakehouse_store::connectors::DEFAULT_AUTO_DISABLE_AFTER;
        assert_eq!(default, 30);
        assert_eq!(
            Config::from_map(&map(&[]))
                .unwrap()
                .connector_auto_disable_after,
            default
        );
        for bad in ["0", "-3", "many", ""] {
            let cfg = Config::from_map(&map(&[("CONNECTOR_AUTO_DISABLE_AFTER", bad)])).unwrap();
            assert_eq!(cfg.connector_auto_disable_after, default, "{bad:?}");
        }
        let cfg = Config::from_map(&map(&[("CONNECTOR_AUTO_DISABLE_AFTER", "4")])).unwrap();
        assert_eq!(cfg.connector_auto_disable_after, 4);
    }

    /// `SRC-39` (QA `TC-1702`): six hours a run may run, ten minutes a run
    /// the orchestrator launched may take to start; a value that is not a
    /// whole number of 1 or more keeps the default.
    ///
    /// `review round 1, R9`: the orchestrator reads the same setting by the
    /// same rule, so `"86_400"` (which `int()` would take), a number above
    /// `u32::MAX` and a padded value are all decided here as they are there:
    /// `" 900 "` is 900, `"86_400"` and `"4294967296"` keep the default.
    #[test]
    fn the_run_limits_default_to_six_hours_and_ten_minutes_and_ignore_garbage() {
        let cfg = Config::from_map(&map(&[])).unwrap();
        assert_eq!(cfg.ingest_run_max_runtime_seconds, 21_600);
        assert_eq!(cfg.ingest_run_start_timeout_seconds, 600);
        for bad in ["0", "-3", "many", "", "86_400", "4294967296", "+900", "1.5"] {
            let cfg = Config::from_map(&map(&[
                ("INGEST_RUN_MAX_RUNTIME_SECONDS", bad),
                ("INGEST_RUN_START_TIMEOUT_SECONDS", bad),
            ]))
            .unwrap();
            assert_eq!(cfg.ingest_run_max_runtime_seconds, 21_600, "{bad:?}");
            assert_eq!(cfg.ingest_run_start_timeout_seconds, 600, "{bad:?}");
        }
        let cfg = Config::from_map(&map(&[
            ("INGEST_RUN_MAX_RUNTIME_SECONDS", "900"),
            ("INGEST_RUN_START_TIMEOUT_SECONDS", "120"),
        ]))
        .unwrap();
        assert_eq!(cfg.ingest_run_max_runtime_seconds, 900);
        assert_eq!(cfg.ingest_run_start_timeout_seconds, 120);
        // `review round 1, R9`: both services trim, so a padded value is read,
        // not thrown away.
        let cfg = Config::from_map(&map(&[
            ("INGEST_RUN_MAX_RUNTIME_SECONDS", " 900 "),
            ("INGEST_RUN_START_TIMEOUT_SECONDS", " 120 "),
        ]))
        .unwrap();
        assert_eq!(cfg.ingest_run_max_runtime_seconds, 900);
        assert_eq!(cfg.ingest_run_start_timeout_seconds, 120);
    }

    /// The compose stack's documented opt-out — only the literal string
    /// `"true"` flips the default, matching every other boolean flag in
    /// this config (`OIDC_JIT_PROVISIONING`, `SMTP_SECURE`).
    #[test]
    fn connector_probe_allow_internal_hosts_requires_the_literal_string_true() {
        let cfg =
            Config::from_map(&map(&[("CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS", "yes")])).unwrap();
        assert!(!cfg.connector_probe_allow_internal_hosts);

        let cfg =
            Config::from_map(&map(&[("CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS", "true")])).unwrap();
        assert!(cfg.connector_probe_allow_internal_hosts);
    }

    /// The narrow alternative: listed networks only, parsed at startup,
    /// and a bad entry refuses to boot rather than being dropped.
    #[test]
    fn connector_probe_allowed_cidrs_parses_the_list_and_refuses_a_bad_entry() {
        let cfg = Config::from_map(&map(&[])).unwrap();
        assert_eq!(cfg.connector_probe_allowed_cidrs, [] as [ipnet::IpNet; 0]);
        assert_eq!(
            cfg.connector_internal_hosts(),
            crate::internal_hosts::InternalHosts::NONE
        );

        let cfg = Config::from_map(&map(&[(
            "CONNECTOR_PROBE_ALLOWED_CIDRS",
            "192.168.18.0/24, 10.1.2.3",
        )]))
        .unwrap();
        assert_eq!(cfg.connector_probe_allowed_cidrs.len(), 2);
        assert!(
            cfg.connector_internal_hosts()
                .permits(&"192.168.18.205".parse().unwrap())
        );

        let err = Config::from_map(&map(&[("CONNECTOR_PROBE_ALLOWED_CIDRS", "lan")])).unwrap_err();
        assert!(matches!(err, ConfigError::MalformedAllowedCidrs(_)));
    }

    /// `SEC-10`: the webhook allowlist is empty by default, parsed at start,
    /// opens exactly the listed hosts and no other, never reaches loopback or
    /// the metadata address, is independent of the connector list, and a
    /// malformed entry refuses to boot rather than being ignored.
    #[test]
    fn webhook_allowed_cidrs_allow_exactly_the_listed_hosts_and_refuse_a_bad_entry() {
        let cfg = Config::from_map(&map(&[])).unwrap();
        assert_eq!(cfg.webhook_allowed_cidrs, [] as [ipnet::IpNet; 0]);
        assert!(
            !cfg.webhook_internal_hosts()
                .permits(&"192.168.18.205".parse().unwrap())
        );

        let cfg = Config::from_map(&map(&[(
            "WEBHOOK_ALLOWED_CIDRS",
            "192.168.18.205, 10.1.0.0/16",
        )]))
        .unwrap();
        let hosts = cfg.webhook_internal_hosts();
        assert!(!hosts.allow_all);
        assert!(hosts.permits(&"192.168.18.205".parse().unwrap()));
        assert!(!hosts.permits(&"192.168.18.206".parse().unwrap()));
        assert!(hosts.permits(&"10.1.7.7".parse().unwrap()));
        assert!(!hosts.permits(&"10.2.0.1".parse().unwrap()));
        assert!(!hosts.permits(&"127.0.0.1".parse().unwrap()));
        assert!(!hosts.permits(&"169.254.169.254".parse().unwrap()));

        // The connector setting does not leak into webhooks, or back.
        let cfg = Config::from_map(&map(&[
            ("CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS", "true"),
            ("CONNECTOR_PROBE_ALLOWED_CIDRS", "192.168.18.0/24"),
        ]))
        .unwrap();
        assert!(
            !cfg.webhook_internal_hosts()
                .permits(&"192.168.18.205".parse().unwrap())
        );

        let err = Config::from_map(&map(&[("WEBHOOK_ALLOWED_CIDRS", "lan")])).unwrap_err();
        assert!(matches!(err, ConfigError::MalformedWebhookAllowedCidrs(_)));
    }

    /// `KAFKA_CONNECT_URL` is unset by default, and a blank value is unset too:
    /// the API never dials a guessed address (`SRC-4` decision S2-b).
    #[test]
    fn kafka_connect_url_is_unset_by_default_and_blank_counts_as_unset() {
        assert_eq!(
            Config::from_map(&HashMap::new()).unwrap().kafka_connect_url,
            None
        );
        let cfg = Config::from_map(&map(&[("KAFKA_CONNECT_URL", "")])).unwrap();
        assert_eq!(cfg.kafka_connect_url, None);
        let cfg =
            Config::from_map(&map(&[("KAFKA_CONNECT_URL", "http://kafka-connect:8083")])).unwrap();
        assert_eq!(
            cfg.kafka_connect_url.as_deref(),
            Some("http://kafka-connect:8083")
        );
    }

    /// `CDC_KAFKA_BOOTSTRAP` is unset by default and blank counts as unset: a
    /// `MySQL` or `SQL Server` connector then answers "not configured".
    #[test]
    fn cdc_kafka_bootstrap_is_unset_by_default_and_blank_counts_as_unset() {
        assert_eq!(
            Config::from_map(&HashMap::new())
                .unwrap()
                .cdc_kafka_bootstrap,
            None
        );
        let cfg = Config::from_map(&map(&[("CDC_KAFKA_BOOTSTRAP", "")])).unwrap();
        assert_eq!(cfg.cdc_kafka_bootstrap, None);
        let cfg = Config::from_map(&map(&[("CDC_KAFKA_BOOTSTRAP", "kafka:9092")])).unwrap();
        assert_eq!(cfg.cdc_kafka_bootstrap.as_deref(), Some("kafka:9092"));
    }

    #[test]
    fn oidc_role_map_parses_the_documented_format() {
        let env = map(&[(
            "OIDC_ROLE_MAP",
            "lakehouse-admins=Platform Admin,analysts=Analyst",
        )]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(
            cfg.oidc_role_map
                .get("lakehouse-admins")
                .map(String::as_str),
            Some("Platform Admin")
        );
        assert_eq!(
            cfg.oidc_role_map.get("analysts").map(String::as_str),
            Some("Analyst")
        );
    }

    #[test]
    fn oidc_role_map_skips_malformed_entries() {
        let env = map(&[("OIDC_ROLE_MAP", "no-equals-sign,=empty-group,role-only=")]);
        let cfg = Config::from_map(&env).unwrap();
        assert!(cfg.oidc_role_map.is_empty());
    }

    #[test]
    fn oidc_jit_provisioning_requires_the_exact_string_true() {
        let env = map(&[("OIDC_JIT_PROVISIONING", "TRUE")]);
        let cfg = Config::from_map(&env).unwrap();
        assert!(!cfg.oidc_jit_provisioning);

        let env = map(&[("OIDC_JIT_PROVISIONING", "true")]);
        let cfg = Config::from_map(&env).unwrap();
        assert!(cfg.oidc_jit_provisioning);
    }

    #[test]
    fn invalid_oidc_clock_skew_falls_back_to_default_instead_of_erroring() {
        let env = map(&[("OIDC_CLOCK_SKEW_SECONDS", "not-a-number")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.oidc_clock_skew_seconds, 60);
    }

    /// H1 for the new secret field: `{:?}` must never leak
    /// `OIDC_CLIENT_SECRET`.
    #[test]
    fn debug_redacts_oidc_client_secret() {
        let env = map(&[("OIDC_CLIENT_SECRET", "s3cret-oidc-client-secret")]);
        let cfg = Config::from_map(&env).unwrap();
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("s3cret-oidc-client-secret"));
    }

    /// H1 for the new `secretRef`-shaped fields: `{:?}` must never leak the
    /// reference string, even though it is not a value — see the type-level
    /// doc comment for why these are redacted anyway.
    #[test]
    fn debug_redacts_secret_ref_fields() {
        let env = map(&[
            (
                "LAKEKEEPER_CREDENTIAL_SECRET_REF",
                "env:LAKEKEEPER_CREDENTIAL",
            ),
            ("RUSTFS_ACCESS_KEY_SECRET_REF", "env:RUSTFS_ACCESS_KEY"),
            ("RUSTFS_SECRET_KEY_SECRET_REF", "env:RUSTFS_SECRET_KEY"),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        let rendered = format!("{cfg:?}");
        for secret_ref in [
            "env:LAKEKEEPER_CREDENTIAL",
            "env:RUSTFS_ACCESS_KEY",
            "env:RUSTFS_SECRET_KEY",
        ] {
            assert!(
                !rendered.contains(secret_ref),
                "Debug output leaked secretRef {secret_ref:?}: {rendered}"
            );
        }
    }

    #[test]
    fn lakekeeper_and_rustfs_fields_are_overridable() {
        let env = map(&[
            (
                "LAKEKEEPER_CATALOG_URI",
                "http://lakekeeper.internal:8181/catalog",
            ),
            ("LAKEKEEPER_WAREHOUSE", "tenant-acme"),
            ("RUSTFS_S3_ENDPOINT", "http://rustfs.internal:9000"),
            ("RUSTFS_S3_REGION", "eu-west-1"),
            ("LAKEHOUSE_WAREHOUSE_BUCKET", "acme-warehouse"),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(
            cfg.lakekeeper_catalog_uri,
            "http://lakekeeper.internal:8181/catalog"
        );
        assert_eq!(cfg.lakekeeper_warehouse, "tenant-acme");
        assert_eq!(cfg.rustfs_s3_endpoint, "http://rustfs.internal:9000");
        assert_eq!(cfg.rustfs_s3_region, "eu-west-1");
        assert_eq!(cfg.lakehouse_warehouse_bucket, "acme-warehouse");
    }

    #[test]
    fn database_url_is_overridable() {
        let env = map(&[("DATABASE_URL", "postgres://x:y@example.com/z")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.database_url, "postgres://x:y@example.com/z");
    }

    #[test]
    fn llm_key_falls_back_to_minimax_api_key() {
        let env = map(&[("MINIMAX_API_KEY", "mk-123")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.llm_key, "mk-123");
    }

    #[test]
    fn llm_key_prefers_explicit_llm_key() {
        let env = map(&[("LLM_KEY", "explicit"), ("MINIMAX_API_KEY", "mk-123")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.llm_key, "explicit");
    }

    #[test]
    fn empty_llm_key_falls_through_to_minimax() {
        // `||` semantics: an explicitly empty LLM_KEY is falsy in JS, so it
        // falls through to MINIMAX_API_KEY — unlike `??`.
        let env = map(&[("LLM_KEY", ""), ("MINIMAX_API_KEY", "mk-123")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.llm_key, "mk-123");
    }

    #[test]
    fn empty_ch_password_is_preserved_not_defaulted() {
        // `??` semantics: an explicitly empty CH_PASSWORD is NOT undefined,
        // so it is kept as-is rather than replaced by a default.
        let env = map(&[("CH_PASSWORD", "")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.ch_password, "");
    }

    #[test]
    fn port_defaults_to_8080() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.port, 8080);
    }

    #[test]
    fn invalid_port_is_an_error() {
        let env = map(&[("PORT", "not-a-number")]);
        let err = Config::from_map(&env).unwrap_err();
        assert_eq!(err, ConfigError::InvalidPort("not-a-number".to_owned()));
    }

    #[test]
    fn smtp_from_falls_back_to_smtp_user_then_literal() {
        let env = map(&[("SMTP_USER", "bot@example.com")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.smtp_from, "bot@example.com");
    }

    /// `ADM-9 review R6`: an EMPTY value means "not set" for the four
    /// variables `docker-compose.yml` hands to the API — `LLM_URL`,
    /// `LLM_MODEL`, `SMTP_PORT` and `SMTP_FROM`. Compose passes them as
    /// empty strings when the operator set none, and a value that read as
    /// a value made the console's own fields read-only on every compose
    /// installation.
    ///
    /// Each of the four was wrong on its own terms before the fix, which is
    /// why the empty value cannot simply be kept: an empty `LLM_URL` built
    /// a client with no address, an empty `LLM_MODEL` named no model, and
    /// an empty `SMTP_FROM` was kept as an empty `From` — mail sent with no
    /// sender, which no mail server accepts.
    #[test]
    fn an_empty_llm_url_is_unset_and_the_default_applies() {
        let env = map(&[("LLM_URL", "")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.llm_url, DEFAULT_LLM_URL);
        // The environment says nothing about the address, so the console
        // owns it.
        assert!(!cfg.llm_url_from_env);
    }

    /// The model half of the same rule (`ADM-9 review R6`).
    #[test]
    fn an_empty_llm_model_is_unset_and_the_default_applies() {
        let env = map(&[("LLM_MODEL", "")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.llm_model, DEFAULT_LLM_MODEL);
        assert!(!cfg.llm_model_from_env);
    }

    /// An empty `SMTP_PORT` is "not set", not a bad value
    /// (`ADM-9 review R6`): the default applies, no warning is logged (a
    /// warning would name a value the operator never chose), and the
    /// environment does not own the port, so the console may set one.
    ///
    /// The old behaviour treated the empty value as an unparseable one and
    /// logged a warning naming it — an operator who set nothing was told
    /// their own deployment had a bad port.
    #[test]
    fn an_empty_smtp_port_is_unset_and_the_default_applies() {
        let env = map(&[("SMTP_PORT", "")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.smtp_port, 587);
        assert!(!cfg.smtp_port_from_env);
    }

    /// An empty `SMTP_FROM` is no sender: it falls through to `SMTP_USER`,
    /// and to the literal when there is no account either (`ADM-9 review
    /// R6`).
    #[test]
    fn an_empty_smtp_from_falls_through_to_smtp_user_then_the_literal() {
        let env = map(&[("SMTP_FROM", ""), ("SMTP_USER", "bot@example.com")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.smtp_from, "bot@example.com");
        assert!(!cfg.smtp_from_from_env);

        let env = map(&[("SMTP_FROM", "")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.smtp_from, "rantai-lake@localhost");
        assert!(!cfg.smtp_from_from_env);
    }

    /// The four together, the way compose hands them over: present, empty,
    /// and therefore unset (`ADM-9 review R6`).
    #[test]
    fn the_four_empty_values_compose_passes_are_all_unset() {
        let env = map(&[
            ("LLM_URL", ""),
            ("LLM_MODEL", ""),
            ("SMTP_PORT", ""),
            ("SMTP_FROM", ""),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.llm_url, DEFAULT_LLM_URL);
        assert_eq!(cfg.llm_model, DEFAULT_LLM_MODEL);
        assert_eq!(cfg.smtp_port, 587);
        assert_eq!(cfg.smtp_from, "rantai-lake@localhost");
        assert!(!cfg.llm_url_from_env);
        assert!(!cfg.llm_model_from_env);
        assert!(!cfg.smtp_port_from_env);
        assert!(!cfg.smtp_from_from_env);
    }

    #[test]
    fn smtp_secure_requires_exact_string_true() {
        let env = map(&[("SMTP_SECURE", "TRUE")]);
        let cfg = Config::from_map(&env).unwrap();
        assert!(!cfg.smtp_secure);
    }

    /// H2: `smtp_secure` is the *effective* nodemailer value —
    /// `notify.ts:40`'s `port === 465` half of the OR must be folded in even
    /// when `SMTP_SECURE` itself is unset.
    #[test]
    fn smtp_secure_is_true_when_port_465_even_without_smtp_secure_env() {
        let env = map(&[("SMTP_PORT", "465")]);
        let cfg = Config::from_map(&env).unwrap();
        assert!(cfg.smtp_secure);
    }

    #[test]
    fn smtp_secure_true_env_wins_regardless_of_port() {
        let env = map(&[("SMTP_SECURE", "true"), ("SMTP_PORT", "25")]);
        let cfg = Config::from_map(&env).unwrap();
        assert!(cfg.smtp_secure);
    }

    /// B3: an unparseable `SMTP_PORT` must NOT prevent the process from
    /// booting — it degrades to the default port (587), matching the
    /// TypeScript's `Number(x ?? 587)`, which never throws. Only `PORT`
    /// (Rust-only, load-bearing) is allowed to hard-fail config resolution.
    #[test]
    fn invalid_smtp_port_falls_back_to_default_instead_of_erroring() {
        let env = map(&[("SMTP_PORT", "nope")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.smtp_port, 587);
    }

    /// A wildly out-of-range value (`u16::MAX` + 1) also falls back rather
    /// than erroring, exactly like the non-numeric case above. It is a
    /// value the operator DID set, so it still warns.
    #[test]
    fn out_of_range_smtp_port_falls_back_to_default_instead_of_erroring() {
        let env = map(&[("SMTP_PORT", "70000")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.smtp_port, 587);
    }

    /// `PORT` remains hard-failing: it is Rust-only and load-bearing, unlike
    /// `SMTP_PORT`.
    #[test]
    fn invalid_port_still_hard_fails_config_resolution() {
        let env = map(&[("PORT", "nope")]);
        let err = Config::from_map(&env).unwrap_err();
        assert_eq!(err, ConfigError::InvalidPort("nope".to_owned()));
    }

    /// WS5 (plan review Y1) — `trino_health_url`/`openfga_url` are
    /// both genuinely optional: an unset URL must resolve to `None`, not a
    /// baked-in host:port, so `health::probe_all` never dials a service
    /// this deployment never configured.
    #[test]
    fn trino_health_and_openfga_urls_are_none_by_default() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.trino_health_url, None);
        assert_eq!(cfg.openfga_url, None);
    }

    #[test]
    fn trino_health_and_openfga_urls_are_overridable() {
        let env = map(&[
            ("TRINO_URL", "http://trino.internal:8080"),
            ("OPENFGA_URL", "http://openfga:8080"),
        ]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(
            cfg.trino_health_url.as_deref(),
            Some("http://trino.internal:8080")
        );
        assert_eq!(cfg.openfga_url.as_deref(), Some("http://openfga:8080"));
    }

    #[test]
    fn empty_trino_url_is_treated_as_unset_for_the_health_probe() {
        // `truthy()` semantics, matching every other optional field here —
        // an operator setting `TRINO_URL=` in an env file must not probe an
        // empty-string endpoint, even though the query-engine `trino_url`
        // field falls back to its own baked-in default for that same case.
        let env = map(&[("TRINO_URL", "")]);
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.trino_health_url, None);
        // `trino_url` (query-engine field) uses `??` semantics like every
        // other `or_default` field here — an explicit empty value is
        // preserved, not re-defaulted (`or_default`'s own doc comment).
        assert_eq!(cfg.trino_url, "");
    }

    // The browser login flow's authorize/token/redirect
    // URLs are fixed from configuration only — a
    // request can never supply or override them.
    #[test]
    fn oidc_flow_urls_default_to_none_and_are_read_when_set() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.oidc_authorize_url, None);
        assert_eq!(cfg.oidc_token_url, None);
        assert_eq!(cfg.oidc_redirect_uri, None);
        // The sign-in asks the provider for its login form by default, so a
        // shared browser does not silently sign the next person in as the
        // previous one.
        assert_eq!(cfg.oidc_prompt, "login");
        assert!(!cfg.oidc_prompt_from_env);

        let mut env = HashMap::new();
        env.insert(
            "OIDC_AUTHORIZE_URL".to_owned(),
            "http://idp.invalid/authorize".to_owned(),
        );
        env.insert(
            "OIDC_TOKEN_URL".to_owned(),
            "http://idp.invalid/token".to_owned(),
        );
        env.insert(
            "OIDC_REDIRECT_URI".to_owned(),
            "https://lake.invalid/api/auth/oidc/callback".to_owned(),
        );
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(
            cfg.oidc_authorize_url.as_deref(),
            Some("http://idp.invalid/authorize")
        );
        assert_eq!(
            cfg.oidc_token_url.as_deref(),
            Some("http://idp.invalid/token")
        );
        assert_eq!(
            cfg.oidc_redirect_uri.as_deref(),
            Some("https://lake.invalid/api/auth/oidc/callback")
        );
    }

    // `OIDC_PROMPT` says what the browser sign-in asks the provider for.
    // An empty value is the DEFAULT (compose always passes the variable, so
    // empty cannot mean "the operator said nothing"); `off` is the
    // deployment's own spelling for "send no prompt at all".
    #[test]
    fn oidc_prompt_defaults_to_login_and_off_is_the_deployments_own_spelling() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.oidc_prompt, "login");
        assert!(!cfg.oidc_prompt_from_env);

        // Empty is the default, not an opt-out.
        let cfg = Config::from_map(&map(&[("OIDC_PROMPT", "")])).unwrap();
        assert_eq!(cfg.oidc_prompt, "login");
        assert!(!cfg.oidc_prompt_from_env);

        let cfg = Config::from_map(&map(&[("OIDC_PROMPT", "consent")])).unwrap();
        assert_eq!(cfg.oidc_prompt, "consent");
        assert!(cfg.oidc_prompt_from_env);

        let cfg = Config::from_map(&map(&[("OIDC_PROMPT", "off")])).unwrap();
        assert_eq!(cfg.oidc_prompt, "off");
        assert!(cfg.oidc_prompt_from_env);

        // Surrounding whitespace is not part of the value.
        let cfg = Config::from_map(&map(&[("OIDC_PROMPT", "  login  ")])).unwrap();
        assert_eq!(cfg.oidc_prompt, "login");
        assert!(cfg.oidc_prompt_from_env);
    }

    // An operator-stated owning tenant for the shared catalog/Dagster-job
    // surfaces.
    #[test]
    fn catalog_tenant_id_defaults_to_none_and_parses_when_set() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.catalog_tenant_id, None);

        let mut env = HashMap::new();
        env.insert(
            "CATALOG_TENANT_ID".to_owned(),
            "11111111-1111-4111-8111-000000000001".to_owned(),
        );
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(
            cfg.catalog_tenant_id,
            Some("11111111-1111-4111-8111-000000000001".parse().unwrap())
        );
    }

    #[test]
    fn catalog_tenant_id_fails_config_resolution_when_set_but_not_a_uuid() {
        let mut env = HashMap::new();
        env.insert("CATALOG_TENANT_ID".to_owned(), "not-a-uuid".to_owned());
        let err = Config::from_map(&env)
            .expect_err("a malformed CATALOG_TENANT_ID must fail config resolution, not silently disable itself");
        assert_eq!(
            err,
            ConfigError::InvalidCatalogTenantId("not-a-uuid".to_owned())
        );
    }

    fn env_with_default_reply_language(value: &str) -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert("AI_DEFAULT_REPLY_LANGUAGE".to_owned(), value.to_owned());
        env
    }

    #[test]
    fn the_default_reply_language_is_none_when_the_setting_is_absent() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.ai_default_reply_language, None);
    }

    #[test]
    fn an_empty_default_reply_language_means_unset_not_an_error() {
        // docker-compose.yml passes `${AI_DEFAULT_REPLY_LANGUAGE:-}`, an
        // empty string on every deployment that sets nothing.
        let cfg = Config::from_map(&env_with_default_reply_language("")).unwrap();
        assert_eq!(cfg.ai_default_reply_language, None);
    }

    #[test]
    fn the_default_reply_language_id_parses_to_indonesian() {
        let cfg = Config::from_map(&env_with_default_reply_language("id")).unwrap();
        assert_eq!(
            cfg.ai_default_reply_language,
            Some(ReplyLanguage::Indonesian)
        );
        assert_eq!(ReplyLanguage::Indonesian.name(), "Indonesian");
    }

    #[test]
    fn the_default_reply_language_en_parses_to_english() {
        let cfg = Config::from_map(&env_with_default_reply_language("en")).unwrap();
        assert_eq!(cfg.ai_default_reply_language, Some(ReplyLanguage::English));
        assert_eq!(ReplyLanguage::English.name(), "English");
    }

    #[test]
    fn an_upper_case_default_reply_language_is_refused() {
        let err = Config::from_map(&env_with_default_reply_language("ID"))
            .expect_err("only the lower-case values id and en are accepted");
        assert_eq!(
            err,
            ConfigError::UnsupportedAiDefaultReplyLanguage("ID".to_owned())
        );
    }

    #[test]
    fn an_unknown_default_reply_language_is_refused_with_the_accepted_values_named() {
        let err = Config::from_map(&env_with_default_reply_language("fr"))
            .expect_err("a language other than id or en must fail config resolution");
        assert_eq!(
            err,
            ConfigError::UnsupportedAiDefaultReplyLanguage("fr".to_owned())
        );
        let message = err.to_string();
        assert!(message.contains("\"id\""), "{message}");
        assert!(message.contains("\"en\""), "{message}");
    }

    fn env_with_semantic_layer(value: &str) -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert("AI_SEMANTIC_LAYER".to_owned(), value.to_owned());
        env
    }

    #[test]
    fn the_semantic_layer_is_on_when_the_setting_is_absent() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert!(cfg.ai_semantic_layer);
    }

    #[test]
    fn an_empty_semantic_layer_setting_means_on_not_an_error() {
        // docker-compose.yml passes `${AI_SEMANTIC_LAYER:-}`, an empty string
        // on every deployment that sets nothing.
        let cfg = Config::from_map(&env_with_semantic_layer("")).unwrap();
        assert!(cfg.ai_semantic_layer);
    }

    #[test]
    fn the_semantic_layer_setting_true_means_on() {
        let cfg = Config::from_map(&env_with_semantic_layer("true")).unwrap();
        assert!(cfg.ai_semantic_layer);
    }

    #[test]
    fn the_semantic_layer_setting_false_means_off() {
        let cfg = Config::from_map(&env_with_semantic_layer("false")).unwrap();
        assert!(!cfg.ai_semantic_layer);
    }

    #[test]
    fn an_unknown_semantic_layer_setting_is_refused_with_the_accepted_values_named() {
        let err = Config::from_map(&env_with_semantic_layer("yes"))
            .expect_err("only true and false are accepted, a typo must not leave the layer on");
        assert_eq!(
            err,
            ConfigError::UnsupportedAiSemanticLayer("yes".to_owned())
        );
        let message = err.to_string();
        assert!(message.contains("\"true\""), "{message}");
        assert!(message.contains("\"false\""), "{message}");
    }

    /// `SRC-12` decision 2: typing a credential value is on unless the
    /// operator says exactly `false`, and a typo is refused at start-up.
    #[test]
    fn typed_credentials_are_on_unless_the_operator_says_false() {
        for unset in [None, Some(""), Some("true")] {
            let env = unset.map_or_else(HashMap::new, |v| {
                HashMap::from([("CONNECTOR_TYPED_CREDENTIALS".to_owned(), v.to_owned())])
            });
            assert!(Config::from_map(&env).unwrap().connector_typed_credentials);
        }
        let off = HashMap::from([("CONNECTOR_TYPED_CREDENTIALS".to_owned(), "false".to_owned())]);
        assert!(!Config::from_map(&off).unwrap().connector_typed_credentials);
        let typo = HashMap::from([("CONNECTOR_TYPED_CREDENTIALS".to_owned(), "no".to_owned())]);
        assert_eq!(
            Config::from_map(&typo).unwrap_err(),
            ConfigError::UnsupportedConnectorTypedCredentials("no".to_owned())
        );
    }

    /// `SRC-12` part C: the callback address is the operator's; the gate-only
    /// `http` switch is off unless the operator says exactly `true`.
    #[test]
    fn the_oauth_callback_is_the_operators_and_http_is_off_unless_exactly_true() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.connector_oauth_redirect_uri, None);
        assert!(!cfg.connector_oauth_allow_http);
        for off in ["", "TRUE", "1", "yes", "false"] {
            let env = HashMap::from([("CONNECTOR_OAUTH_ALLOW_HTTP".to_owned(), off.to_owned())]);
            assert!(
                !Config::from_map(&env).unwrap().connector_oauth_allow_http,
                "{off:?} must not turn it on"
            );
        }
        let on = HashMap::from([
            ("CONNECTOR_OAUTH_ALLOW_HTTP".to_owned(), "true".to_owned()),
            (
                "CONNECTOR_OAUTH_REDIRECT_URI".to_owned(),
                "https://console.example.com/api/connectors/oauth/callback".to_owned(),
            ),
        ]);
        let cfg = Config::from_map(&on).unwrap();
        assert!(cfg.connector_oauth_allow_http);
        assert_eq!(
            cfg.connector_oauth_redirect_uri.as_deref(),
            Some("https://console.example.com/api/connectors/oauth/callback")
        );
    }

    fn env_with(key: &str, value: &str) -> HashMap<String, String> {
        HashMap::from([(key.to_owned(), value.to_owned())])
    }

    #[test]
    fn ask_back_is_on_when_the_setting_is_absent_or_empty() {
        // docker-compose.yml passes `${AI_ASK_BACK:-}`, an empty string on
        // every deployment that sets nothing.
        assert!(Config::from_map(&HashMap::new()).unwrap().ai_ask_back);
        assert!(
            Config::from_map(&env_with("AI_ASK_BACK", ""))
                .unwrap()
                .ai_ask_back
        );
        assert!(
            Config::from_map(&env_with("AI_ASK_BACK", "true"))
                .unwrap()
                .ai_ask_back
        );
    }

    #[test]
    fn ask_back_setting_false_means_off() {
        let cfg = Config::from_map(&env_with("AI_ASK_BACK", "false")).unwrap();
        assert!(!cfg.ai_ask_back);
    }

    #[test]
    fn the_embed_token_lifetime_limit_defaults_to_24_hours_and_can_be_set() {
        for unset in [None, Some("")] {
            let env = unset.map_or_else(HashMap::new, |v| {
                env_with("EMBED_TOKEN_MAX_LIFETIME_SECONDS", v)
            });
            let cfg = Config::from_map(&env).unwrap();
            assert_eq!(cfg.embed_token_max_lifetime_seconds, 86_400);
        }
        let cfg = Config::from_map(&env_with("EMBED_TOKEN_MAX_LIFETIME_SECONDS", "3600")).unwrap();
        assert_eq!(cfg.embed_token_max_lifetime_seconds, 3600);
    }

    #[test]
    fn an_embed_token_lifetime_limit_that_is_not_a_positive_integer_stops_the_api() {
        // `SEC-12`: not a silent fallback to the default.
        for bad in ["24h", "0", "-5", "1.5", " 60"] {
            let err = Config::from_map(&env_with("EMBED_TOKEN_MAX_LIFETIME_SECONDS", bad))
                .expect_err("only a positive whole number is accepted");
            assert_eq!(
                err,
                ConfigError::InvalidEmbedTokenMaxLifetime(bad.to_owned())
            );
        }
    }

    /// `SEC-14` part B (D5): unset or empty means "no CA, require TLS only";
    /// a readable file is kept as the path a dial verifies the server against.
    #[test]
    fn a_connector_tls_ca_file_is_absent_by_default_and_kept_when_readable() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.connector_tls_ca_file, None);

        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = crate::tls_proxy::pem_certificate(certified.cert.der());
        std::fs::write(&ca, cert).unwrap();
        let env = env_with("CONNECTOR_TLS_CA_FILE", ca.to_str().unwrap());
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.connector_tls_ca_file.as_deref(), Some(ca.as_path()));

        // Empty is unset, exactly like every other truthy setting.
        let cfg = Config::from_map(&env_with("CONNECTOR_TLS_CA_FILE", "")).unwrap();
        assert_eq!(cfg.connector_tls_ca_file, None);
    }

    /// `SEC-14` T1: a set path that cannot be read stops the API at start with
    /// a message naming the variable, never a silent fall back to trusting
    /// every server certificate.
    #[test]
    fn an_unreadable_connector_tls_ca_file_stops_the_api() {
        for path in [
            std::path::PathBuf::from("/nonexistent/rantai/ca.pem"),
            // A directory: opens but is not a readable certificate file.
            std::path::PathBuf::from("/"),
        ] {
            let env = env_with("CONNECTOR_TLS_CA_FILE", path.to_str().unwrap());
            let err = Config::from_map(&env).expect_err("an unreadable path must fail start-up");
            assert_eq!(err, ConfigError::UnreadableConnectorTlsCaFile(path));
            assert!(
                err.to_string().contains("CONNECTOR_TLS_CA_FILE"),
                "the message must name the variable: {err}"
            );
        }
    }

    /// `SEC-14` part B, SHOULD-FIX 6: a set path that contains no PEM certificate
    /// stops the API at start with a message naming the variable, never a silent fall
    /// back to discovering it on the first connector dial.
    #[test]
    fn an_empty_connector_tls_ca_file_stops_the_api() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        // File is empty (0 bytes, no PEM certificate)
        let env = env_with("CONNECTOR_TLS_CA_FILE", temp.path().to_str().unwrap());
        let err = Config::from_map(&env).expect_err("an empty CA file must fail start-up");
        assert_eq!(
            err,
            ConfigError::EmptyConnectorTlsCaFile(temp.path().to_path_buf())
        );
        assert!(
            err.to_string().contains("CONNECTOR_TLS_CA_FILE"),
            "the message must name the variable: {err}"
        );

        // File has non-PEM text
        std::fs::write(temp.path(), "this is not a pem certificate\n").unwrap();
        let err = Config::from_map(&env).expect_err("a non-PEM CA file must fail start-up");
        assert_eq!(
            err,
            ConfigError::EmptyConnectorTlsCaFile(temp.path().to_path_buf())
        );
        assert!(
            err.to_string().contains("CONNECTOR_TLS_CA_FILE"),
            "the message must name the variable: {err}"
        );
    }

    /// A PEM certificate minted for the test (`SEC-56` D8: nothing is
    /// committed to this repository).
    fn a_minted_certificate() -> String {
        let certified =
            rcgen::generate_simple_self_signed(vec!["relay.example.com".to_string()]).unwrap();
        crate::tls_proxy::pem_certificate(certified.cert.der())
    }

    /// `SEC-56` D1/D6: unset or empty means "no bundle", and the sender
    /// behaves exactly as it did before the setting existed.
    #[test]
    fn an_smtp_ca_file_is_absent_by_default_and_empty_means_absent() {
        let cfg = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(cfg.smtp_ca, None);
        assert_eq!(cfg.smtp_ca_file, None);

        let cfg = Config::from_map(&env_with("SMTP_CA_FILE", "")).unwrap();
        assert_eq!(cfg.smtp_ca, None);
        assert_eq!(cfg.smtp_ca_file, None);
    }

    /// `SEC-56` D2/D6: a readable bundle is kept in memory, and the path
    /// is kept beside it for the `Debug` output.
    #[test]
    fn a_readable_smtp_ca_file_is_read_into_a_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        let mut pem = a_minted_certificate();
        pem.push_str(&a_minted_certificate());
        std::fs::write(&ca, pem).unwrap();

        let env = env_with("SMTP_CA_FILE", ca.to_str().unwrap());
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.smtp_ca_file.as_deref(), Some(ca.as_path()));
        let bundle = cfg.smtp_ca.as_ref().expect("the bundle is read");
        assert_eq!(bundle.len(), 2);
    }

    /// `SEC-56` D5: a set path that cannot be read stops the API at start
    /// with a message naming the variable — never a silent fall back to
    /// trusting every certificate.
    #[test]
    fn an_unreadable_smtp_ca_file_stops_the_api() {
        for path in [
            std::path::PathBuf::from("/nonexistent/rantai/smtp-ca.pem"),
            // A directory: opens but is not a readable certificate file.
            std::path::PathBuf::from("/"),
        ] {
            let env = env_with("SMTP_CA_FILE", path.to_str().unwrap());
            let err = Config::from_map(&env).expect_err("an unreadable path must fail start-up");
            assert_eq!(err, ConfigError::UnreadableSmtpCaFile(path));
            assert!(
                err.to_string().contains("SMTP_CA_FILE"),
                "the message must name the variable: {err}"
            );
        }
    }

    /// `SEC-56` D5: a set path that holds no PEM certificate stops the API
    /// at start, with a message naming the variable.
    #[test]
    fn an_empty_smtp_ca_file_stops_the_api() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        // The file is empty (0 bytes, no PEM certificate).
        let env = env_with("SMTP_CA_FILE", temp.path().to_str().unwrap());
        let err = Config::from_map(&env).expect_err("an empty CA file must fail start-up");
        assert_eq!(err, ConfigError::EmptySmtpCaFile(temp.path().to_path_buf()));
        assert!(
            err.to_string().contains("SMTP_CA_FILE"),
            "the message must name the variable: {err}"
        );

        // The file has non-PEM text.
        std::fs::write(temp.path(), "this is not a pem certificate\n").unwrap();
        let err = Config::from_map(&env).expect_err("a non-PEM CA file must fail start-up");
        assert_eq!(err, ConfigError::EmptySmtpCaFile(temp.path().to_path_buf()));
        assert!(
            err.to_string().contains("SMTP_CA_FILE"),
            "the message must name the variable: {err}"
        );
    }

    #[test]
    fn sql_help_is_on_when_the_setting_is_absent_or_empty() {
        assert!(Config::from_map(&HashMap::new()).unwrap().ai_sql_help);
        assert!(
            Config::from_map(&env_with("AI_SQL_HELP", ""))
                .unwrap()
                .ai_sql_help
        );
        assert!(
            Config::from_map(&env_with("AI_SQL_HELP", "true"))
                .unwrap()
                .ai_sql_help
        );
    }

    #[test]
    fn sql_help_setting_false_means_off() {
        let cfg = Config::from_map(&env_with("AI_SQL_HELP", "false")).unwrap();
        assert!(!cfg.ai_sql_help);
    }

    #[test]
    fn an_unknown_sql_help_setting_is_refused_with_the_accepted_values_named() {
        let err = Config::from_map(&env_with("AI_SQL_HELP", "maybe"))
            .expect_err("only true and false are accepted, a typo must not leave the help on");
        assert_eq!(err, ConfigError::UnsupportedAiSqlHelp("maybe".to_owned()));
        let message = err.to_string();
        assert!(message.contains("\"true\""), "{message}");
        assert!(message.contains("\"false\""), "{message}");
    }

    #[test]
    fn an_unknown_ask_back_setting_is_refused_with_the_accepted_values_named() {
        let err = Config::from_map(&env_with("AI_ASK_BACK", "no"))
            .expect_err("only true and false are accepted, a typo must not leave the chat asking");
        assert_eq!(err, ConfigError::UnsupportedAiAskBack("no".to_owned()));
        let message = err.to_string();
        assert!(message.contains("\"true\""), "{message}");
        assert!(message.contains("\"false\""), "{message}");
    }

    #[test]
    fn relevant_tables_is_on_when_the_setting_is_absent_or_empty() {
        assert!(
            Config::from_map(&HashMap::new())
                .unwrap()
                .ai_relevant_tables
        );
        assert!(
            Config::from_map(&env_with("AI_RELEVANT_TABLES", ""))
                .unwrap()
                .ai_relevant_tables
        );
        assert!(
            Config::from_map(&env_with("AI_RELEVANT_TABLES", "true"))
                .unwrap()
                .ai_relevant_tables
        );
    }

    #[test]
    fn relevant_tables_setting_false_means_off() {
        let cfg = Config::from_map(&env_with("AI_RELEVANT_TABLES", "false")).unwrap();
        assert!(!cfg.ai_relevant_tables);
    }

    #[test]
    fn an_unknown_relevant_tables_setting_is_refused_with_the_accepted_values_named() {
        let err = Config::from_map(&env_with("AI_RELEVANT_TABLES", "0"))
            .expect_err("only true and false are accepted, a typo must not leave the full map on");
        assert_eq!(
            err,
            ConfigError::UnsupportedAiRelevantTables("0".to_owned())
        );
        let message = err.to_string();
        assert!(message.contains("\"true\""), "{message}");
        assert!(message.contains("\"false\""), "{message}");
    }

    // ── SEC-17: upload limits ───────────────────────────────────────────

    #[test]
    fn the_upload_limits_default_to_4_per_user_and_16_in_total() {
        for env in [HashMap::new(), env_with("UPLOAD_MAX_CONCURRENT", "")] {
            let cfg = Config::from_map(&env).unwrap();
            assert_eq!(cfg.upload_max_concurrent_per_user, 4);
            assert_eq!(cfg.upload_max_concurrent, 16);
        }
    }

    #[test]
    fn the_upload_limits_are_read_from_their_variables() {
        let mut env = env_with("UPLOAD_MAX_CONCURRENT_PER_USER", "2");
        env.insert("UPLOAD_MAX_CONCURRENT".to_owned(), "9".to_owned());
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.upload_max_concurrent_per_user, 2);
        assert_eq!(cfg.upload_max_concurrent, 9);
    }

    #[test]
    fn an_upload_limit_that_is_not_a_whole_number_of_one_or_more_is_refused() {
        for bad in ["0", "-1", "abc", "2.5", " 3"] {
            let err = Config::from_map(&env_with("UPLOAD_MAX_CONCURRENT_PER_USER", bad))
                .expect_err("a bad limit must stop start-up, not fall back to the default");
            assert_eq!(
                err,
                ConfigError::InvalidUploadLimit("UPLOAD_MAX_CONCURRENT_PER_USER", bad.to_owned())
            );
        }
        let err = Config::from_map(&env_with("UPLOAD_MAX_CONCURRENT", "0")).expect_err("zero");
        assert!(matches!(
            err,
            ConfigError::InvalidUploadLimit("UPLOAD_MAX_CONCURRENT", _)
        ));
    }

    // ── DATA-37: the limit on large loads ─────────────────────────────────

    #[test]
    fn the_large_load_limit_defaults_to_two_and_is_read_from_its_variable() {
        for env in [HashMap::new(), env_with("UPLOAD_MAX_CONCURRENT_LARGE", "")] {
            let cfg = Config::from_map(&env).unwrap();
            assert_eq!(cfg.upload_max_concurrent_large, 2);
        }
        let cfg = Config::from_map(&env_with("UPLOAD_MAX_CONCURRENT_LARGE", "3")).unwrap();
        assert_eq!(cfg.upload_max_concurrent_large, 3);
    }

    #[test]
    fn a_large_load_limit_that_is_not_a_whole_number_of_one_or_more_is_refused() {
        for bad in ["0", "-1", "abc", "2.5", " 3"] {
            let err = Config::from_map(&env_with("UPLOAD_MAX_CONCURRENT_LARGE", bad))
                .expect_err("a bad limit must stop start-up, not fall back to the default");
            assert_eq!(
                err,
                ConfigError::InvalidUploadLimit("UPLOAD_MAX_CONCURRENT_LARGE", bad.to_owned())
            );
        }
    }

    // ── SEC-22: the limits of the child that reads an uploaded file ─────

    #[test]
    fn the_conversion_limits_default_to_two_conversions_and_the_measured_peak() {
        for env in [
            HashMap::new(),
            env_with("UPLOAD_MAX_CONVERSIONS", ""),
            env_with("UPLOAD_CONVERT_MEMORY_MB", ""),
        ] {
            let cfg = Config::from_map(&env).unwrap();
            assert_eq!(cfg.upload_max_conversions, 2);
            assert_eq!(
                cfg.upload_convert_memory_mb,
                crate::upload_convert::DEFAULT_MEMORY_MIB
            );
        }
    }

    #[test]
    fn the_conversion_limits_are_read_from_their_variables() {
        let mut env = env_with("UPLOAD_MAX_CONVERSIONS", "4");
        env.insert("UPLOAD_CONVERT_MEMORY_MB".to_owned(), "256".to_owned());
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.upload_max_conversions, 4);
        assert_eq!(cfg.upload_convert_memory_mb, 256);
    }

    #[test]
    fn a_conversion_limit_that_is_not_a_whole_number_of_one_or_more_is_refused() {
        for (name, bad) in [
            ("UPLOAD_MAX_CONVERSIONS", "0"),
            ("UPLOAD_CONVERT_MEMORY_MB", "0"),
            ("UPLOAD_MAX_CONVERSIONS", "abc"),
            ("UPLOAD_CONVERT_MEMORY_MB", "-1"),
        ] {
            let err = Config::from_map(&env_with(name, bad))
                .expect_err("a bad limit must stop start-up, not fall back to the default");
            assert_eq!(
                err,
                ConfigError::InvalidUploadLimit(name, bad.to_owned()),
                "{name}"
            );
        }
    }

    /// `BI-1` D1: the PDF renderer's two addresses are plain configuration;
    /// empty is unset, so a compose default of `""` means "not set up".
    #[test]
    fn the_pdf_renderer_addresses_are_read_and_empty_means_unset() {
        let mut env = HashMap::new();
        env.insert(
            "GOTENBERG_URL".to_owned(),
            "http://gotenberg:3000".to_owned(),
        );
        env.insert(
            "CONSOLE_INTERNAL_URL".to_owned(),
            "http://lakehouse-frontend:3000".to_owned(),
        );
        let cfg = Config::from_map(&env).unwrap();
        assert_eq!(cfg.gotenberg_url.as_deref(), Some("http://gotenberg:3000"));
        assert_eq!(
            cfg.console_internal_url.as_deref(),
            Some("http://lakehouse-frontend:3000")
        );
        env.insert("CONSOLE_INTERNAL_URL".to_owned(), String::new());
        let blank = Config::from_map(&env).unwrap();
        assert_eq!(blank.console_internal_url, None);
    }

    /// `RPT-1`: the console's public address is plain configuration; empty, a
    /// non-`http(s)` value and a trailing slash are handled so a link built
    /// from it is never `javascript:` or `//`.
    #[test]
    fn the_console_public_address_is_read_trimmed_and_must_be_http() {
        let with = |value: &str| {
            let mut env = HashMap::new();
            env.insert("CONSOLE_PUBLIC_URL".to_owned(), value.to_owned());
            Config::from_map(&env).unwrap().console_public_url
        };
        assert_eq!(
            with("https://lakehouse.example.com/").as_deref(),
            Some("https://lakehouse.example.com")
        );
        assert_eq!(with("").as_deref(), None);
        assert_eq!(with("javascript:alert(1)").as_deref(), None);
        assert_eq!(with("lakehouse.example.com").as_deref(), None);
    }

    #[test]
    fn the_upload_session_lifetime_defaults_to_24_hours_and_a_bad_value_is_refused() {
        assert_eq!(
            Config::from_map(&HashMap::new())
                .unwrap()
                .upload_session_ttl_hours,
            24
        );
        let cfg = Config::from_map(&env_with("UPLOAD_SESSION_TTL_HOURS", "6")).unwrap();
        assert_eq!(cfg.upload_session_ttl_hours, 6);
        for bad in ["0", "-1", "abc"] {
            let err = Config::from_map(&env_with("UPLOAD_SESSION_TTL_HOURS", bad))
                .expect_err("a bad lifetime must stop start-up");
            assert_eq!(
                err,
                ConfigError::InvalidUploadLimit("UPLOAD_SESSION_TTL_HOURS", bad.to_owned())
            );
        }
    }

    /// `BI-44`: an installation that never set the new variables keeps
    /// every pre-existing config and its `ClickHouse` default, including a
    /// deployment that names BOTH engine URLs (the full stack runs both).
    #[test]
    fn the_full_installation_remains_the_default_with_both_engines_allowed() {
        let cfg = Config::from_map(&map(&[
            ("CH_URL", "http://clickhouse:8123"),
            ("TRINO_URL", "http://trino:8080"),
        ]))
        .unwrap();
        assert_eq!(cfg.install_mode, InstallMode::Full);
        assert_eq!(cfg.query_engine, QueryEngine::ClickHouse);
        assert!(!cfg.is_bi_only());
        assert_eq!(cfg.default_query_engine_name(), "clickhouse");
        assert!(cfg.engine_allowed("clickhouse"));
        assert!(cfg.engine_allowed("trino"));
        assert!(cfg.engine_allowed("typo"));
    }

    /// The two values are trimmed and case-insensitive; an empty value is
    /// the same as unset, but a non-empty unknown one refuses to boot.
    #[test]
    fn install_mode_and_query_engine_parse_trimmed_and_fail_closed_on_unknown_values() {
        let cfg = Config::from_map(&map(&[
            ("LAKEHOUSE_INSTALL_MODE", " BI-ONLY "),
            ("LAKEHOUSE_QUERY_ENGINE", " TrInO "),
            ("TRINO_URL", "http://trino:8080"),
        ]))
        .unwrap();
        assert_eq!(cfg.install_mode, InstallMode::BiOnly);
        assert_eq!(cfg.query_engine, QueryEngine::Trino);
        assert_eq!(cfg.default_query_engine_name(), "trino");
        assert_eq!(
            Config::from_map(&env_with("LAKEHOUSE_INSTALL_MODE", "half")).unwrap_err(),
            ConfigError::InvalidInstallMode("half".to_owned())
        );
        assert_eq!(
            Config::from_map(&env_with("LAKEHOUSE_QUERY_ENGINE", "duckdb")).unwrap_err(),
            ConfigError::InvalidQueryEngine("duckdb".to_owned())
        );
        let empty = Config::from_map(&map(&[
            ("LAKEHOUSE_INSTALL_MODE", ""),
            ("LAKEHOUSE_QUERY_ENGINE", "  "),
        ]))
        .unwrap();
        assert_eq!(empty.install_mode, InstallMode::Full);
        assert_eq!(empty.query_engine, QueryEngine::ClickHouse);
    }

    /// The owner's one-engine rule (`BI-44`): a Trino-only install must
    /// name `TRINO_URL` and must not name `CH_URL`; an empty URL is not an
    /// explicit setting.
    #[test]
    fn bi_only_trino_requires_its_url_and_forbids_clickhouse() {
        let cfg = Config::from_map(&map(&[
            ("LAKEHOUSE_INSTALL_MODE", "bi-only"),
            ("LAKEHOUSE_QUERY_ENGINE", "trino"),
            ("TRINO_URL", "http://trino:8080"),
            ("CH_URL", "  "),
        ]))
        .unwrap();
        assert!(cfg.is_bi_only());
        assert!(cfg.engine_allowed("trino"));
        assert!(!cfg.engine_allowed("clickhouse"));
        assert!(!cfg.engine_allowed("typo"));
        let err = Config::from_map(&map(&[
            ("LAKEHOUSE_INSTALL_MODE", "bi-only"),
            ("LAKEHOUSE_QUERY_ENGINE", "trino"),
        ]))
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::EngineMutualExclusion(_)),
            "a missing Trino URL must refuse start-up: {err:?}"
        );
        let err = Config::from_map(&map(&[
            ("LAKEHOUSE_INSTALL_MODE", "bi-only"),
            ("LAKEHOUSE_QUERY_ENGINE", "trino"),
            ("TRINO_URL", "http://trino:8080"),
            ("CH_URL", "http://clickhouse:8123"),
        ]))
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::EngineMutualExclusion(_)),
            "a second engine must refuse start-up: {err:?}"
        );
    }

    /// The mirror of the Trino case: a ClickHouse-only install refuses a
    /// `TRINO_URL` but needs none of its own (the code default applies).
    #[test]
    fn bi_only_clickhouse_forbids_a_trino_url() {
        let cfg = Config::from_map(&map(&[
            ("LAKEHOUSE_INSTALL_MODE", "bi-only"),
            ("LAKEHOUSE_QUERY_ENGINE", "clickhouse"),
            ("TRINO_URL", ""),
        ]))
        .unwrap();
        assert!(cfg.engine_allowed("clickhouse"));
        assert!(!cfg.engine_allowed("trino"));
        assert_eq!(cfg.default_query_engine_name(), "clickhouse");
        let err = Config::from_map(&map(&[
            ("LAKEHOUSE_INSTALL_MODE", "bi-only"),
            ("LAKEHOUSE_QUERY_ENGINE", "clickhouse"),
            ("CH_URL", "http://clickhouse:8123"),
            ("TRINO_URL", "http://trino:8080"),
        ]))
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::EngineMutualExclusion(_)),
            "a second engine must refuse start-up: {err:?}"
        );
    }

    /// `ADM-5` D1/D2/D6: both switches parse from the environment, an
    /// unset or empty variable is everything on, whitespace and duplicates
    /// are tolerated, and `dashboards` expands to `reports` and `embed`.
    #[test]
    fn adm5_disabled_modules_parse_and_expand_d6() {
        let cfg = Config::from_map(&map(&[])).unwrap();
        assert_eq!(cfg.disabled_modules, Vec::<crate::modules::Module>::new());
        assert_eq!(cfg.disabled_connector_types, Vec::<String>::new());

        let cfg = Config::from_map(&map(&[
            (
                "LAKEHOUSE_DISABLED_MODULES",
                " pipelines , reports , pipelines ",
            ),
            (
                "LAKEHOUSE_DISABLED_CONNECTOR_TYPES",
                " Kafka , MongoDB , Kafka ",
            ),
        ]))
        .unwrap();
        assert_eq!(
            cfg.disabled_modules,
            vec![
                crate::modules::Module::Pipelines,
                crate::modules::Module::Reports
            ]
        );
        assert_eq!(
            cfg.disabled_connector_types,
            vec!["Kafka".to_owned(), "MongoDB".to_owned()]
        );
        assert!(cfg.is_module_disabled(crate::modules::Module::Pipelines));
        assert!(!cfg.is_module_disabled(crate::modules::Module::Alerts));
        assert!(cfg.is_connector_type_disabled("Kafka"));
        assert!(!cfg.is_connector_type_disabled("PostgreSQL"));

        let cfg = Config::from_map(&map(&[("LAKEHOUSE_DISABLED_MODULES", "dashboards")])).unwrap();
        assert_eq!(
            cfg.disabled_modules,
            vec![
                crate::modules::Module::Dashboards,
                crate::modules::Module::Reports,
                crate::modules::Module::Embed
            ]
        );
        assert!(cfg.is_module_disabled(crate::modules::Module::Reports));
        assert!(cfg.is_module_disabled(crate::modules::Module::Embed));
    }

    /// `ADM-5` D8: a mistyped module name fails config resolution and the
    /// error names the mistyped value and lists the valid modules.
    #[test]
    fn adm5_unknown_module_refuses_start_up_and_names_the_value_and_valid_keys() {
        let err = Config::from_map(&map(&[(
            "LAKEHOUSE_DISABLED_MODULES",
            "pipelines,pipelnes",
        )]))
        .unwrap_err();
        let message = err.to_string();
        assert!(matches!(err, ConfigError::InvalidDisabledModule(_)));
        assert!(message.contains("pipelnes"), "{message}");
        for module in crate::modules::Module::ALL {
            assert!(message.contains(module.as_str()), "{message}");
        }
    }
}
