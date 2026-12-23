//! A REAL connectivity probe for `POST /api/connectors/{id}/test`, for the
//! connector types this build actually knows how to dial.
//!
//! # What this module supports, and why only this much
//!
//! Five connector shapes can be genuinely dialed today (an object-storage
//! connector is tested at the endpoint and bucket in its `dial`; the legacy
//! `host` shape `<endpoint>|<bucket>` is read only for a row with no
//! adapter):
//!
//! - **`PostgreSQL`** ([`crate::pg_probe`], `SEC-14` part B) — a minimal
//!   TLS-first client that authenticates only with `SCRAM-SHA-256` and runs
//!   `SELECT 1`; `sqlx` still backs discovery, listing and deprovisioning,
//!   never the connection test.
//! - **S3-compatible object storage** (`object_store`, already a workspace
//!   dependency via `lakehouse-iceberg`) — does an authenticated
//!   `list_with_delimiter` (a cheap, bounded listing call; no data read or
//!   written).
//! - **`MySQL`**/**`MariaDB`** (`sqlx`'s `mysql` feature, WS3 item 12) —
//!   same shape as `PostgreSQL`: connect, run `SELECT 1`.
//! - **Microsoft SQL Server** (`tiberius`, a new dependency, WS3 item 12)
//!   — connect, run `SELECT 1` via `simple_query`.
//! - **A `rest` adapter's REST/vendor API** (`reqwest`, already a
//!   `lakehouse-api` dependency) — one bounded `GET` against the dial's
//!   `baseUrl`, classified on status code only.
//!
//! These are dispatched by `adapter` (`sql`/`cdc`/`files`/`rest`/`sheets`,
//! `0033_connector_ingest_spec.sql`); the free-form `kind` label is used
//! only for a pre-WS3 row with no adapter — see [`probe`]'s doc comment for
//! the `adapter`-first-then-legacy-`kind` dispatch rule.
//!
//! A `saas` adapter (`SRC-3`, the business-app vendors) is tested by the
//! child module `saas`: one `GET` of the vendor's "who am I" request.
//!
//! A `sheets` adapter is registered (`connector_type`, `0035`) but ships
//! **`supported: false` unconditionally** — see [`probe_sheets`]'s doc
//! comment for why (no verified Google service-account token exchange
//! exists in this workspace, WS3 plan review Z10 open question 4).
//!
//! Oracle, `MongoDB`, Kafka and SFTP connect only from the orchestrator
//! (`dagster/dispar_orchestrate/adapters/`); this build has no client for
//! them. (Oracle's connection test runs there since `SRC-4` T1.1, and a
//! `MongoDB` change-capture connector's since slice 5:
//! `POST /api/connectors/{id}/test` launches it and the result is recorded
//! with the sentences of [`outcome_of_orchestrator_test`]; the probes below
//! stay what the credential flows use.) They report
//! [`Outcome::not_testable_here`] (`SRC-6` F3, F4):
//! `supported: false`, no latency, so a credential change saves with
//! `verified: false` and the connector's stored health is not touched. A
//! connector with no adapter whose label names neither `PostgreSQL` nor
//! object storage has no saved connection settings, and the answer says so
//! (`SRC-84`); it says nothing about whether its type can be tested. An
//! adapter word this build does not know reports [`Outcome::unsupported`].
//! None of these ever carries a fabricated latency or success. Adding a new
//! supported type
//! means adding both a real client dependency and a new arm here — never
//! widening the `_` arm to claim more than this build can back up.
//!
//! # Credential handling
//!
//! [`probe`] receives a [`lakehouse_store::connectors::ConnectorDialInfo`]
//! (see that type's doc comment: no `Debug` impl at all) and a
//! [`DynSecretResolver`] to turn its `secret_ref`(s) into actual
//! [`SecretValue`]s (ADR 0002). **The resolver `probe` is handed must
//! already be scoped to a fixed allowlist** — see
//! `lakehouse_core::secret::AllowlistedSecretResolver` and
//! `crate::state::AppState::connector_secret_resolver`'s doc comment — NOT
//! the general-purpose `EnvSecretResolver` the rest of this process uses.
//! `probe` dials a `host` the SAME caller who supplied `secret_ref` also
//! controls (via `POST /api/connectors`), so an unrestricted resolver here
//! would let a `connector:manage` principal name any process secret
//! (`env:DATABASE_URL`, `env:CH_PASSWORD`, ...) and exfiltrate it to
//! infrastructure they own. The resolved value is used ONLY to build a
//! transient client (a `sqlx` connect string, an `object_store` builder
//! call) — it is never logged, never included in an [`Outcome::message`],
//! and never returned to the caller.
//!
//! # Error messages never echo upstream data
//!
//! A connection failure is reported as one of a small, fixed set of
//! generic failure classes (`classify_sqlx_error`/`classify_object_store_error`)
//! — "connection refused", "timed out", "authentication failed", "TLS
//! error", ... — never the underlying error's raw `Display` text. That
//! distinction matters specifically for `object_store`: a non-2xx HTTP
//! response from the dialed host is wrapped with the response body
//! included verbatim in its `Display` impl, and `probe_s3`'s `host`/`GET`
//! target is caller-controlled (see above), so echoing that text back
//! would turn `/test` into a working blind SSRF response-reader. Same
//! reasoning for `probe_postgres`.
//!
//! # SSRF: private/internal ranges are blocked before dialling
//!
//! Every dialer here resolves `host` via DNS ([`resolve_checked`]) and
//! refuses to dial it if ANY resolved address falls in a private/internal
//! range (RFC1918, loopback, link-local — which covers cloud metadata
//! endpoints at `169.254.169.254` — carrier-grade NAT, multicast, IPv6
//! unique-local, ...) — see [`is_blocked_ip`]. Checking is done against the
//! resolved address, not the literal `host` string: a hostname that
//! resolves to `10.0.0.5` is blocked exactly the same as a literal
//! `10.0.0.5`, so the check cannot be bypassed by pointing DNS at an
//! attacker-controlled name that merely LOOKS external. This is
//! gated by [`InternalHosts`] (default: blocked — see
//! `crate::config::Config::connector_probe_allow_internal_hosts` for every
//! internal address and `connector_probe_allowed_cidrs` for listed
//! networks only, and `crate::internal_hosts`). This deployment's own
//! seeded connectors (`rust/migrations/0022_prune_connector_seed.sql`)
//! point at `postgres:5432` and `http://rustfs:9000`, both internal
//! compose-network names, so on a fresh install their tests are refused
//! until the operator opts in (`SEC-15`; `.env.example`).
//!
//! # SEC-15: the dial goes to the address that was checked
//!
//! [`resolve_checked`] returns the [`Approved`] addresses, and each dialer
//! connects to one of those instead of resolving the name a second time (a
//! second resolution is a window in which the answer can change). How each
//! client is pinned:
//!
//! - `sqlx` (`PostgreSQL`, `MySQL`): the approved IP is passed as the host.
//! - `tiberius`: the `TcpStream` is connected to the approved socket
//!   address; the configured name is kept for the TDS handshake.
//! - `reqwest` (REST): `ClientBuilder::resolve_to_addrs` maps the URL's
//!   host to the approved addresses, so `Host` and SNI keep the name.
//!   Redirects are not followed and the system proxy is not used.
//! - `object_store` (S3): an [`HttpConnector`] built on a pinned `reqwest`
//!   client that follows no redirects and uses no proxy.
//!
//! `SEC-14` (TLS) must keep the NAME for certificate verification when it
//! turns verification on; the pinned address replaces only where the socket
//! connects.
//!
//! Refusals are fixed sentences. The internal-address refusal is
//! [`INTERNAL_ADDRESS_REFUSED`], which names nothing from the request; an
//! unresolved name repeats the caller's own `host`. Neither carries the
//! address a name resolved to, the resolver's own text, or an operator
//! setting's name (`SEC-99`).
//!
//! # Timeouts
//!
//! Every dial is bounded by [`DIAL_TIMEOUT`] via [`tokio::time::timeout`]
//! — a hanging operator-configured host can delay a `/test` request by at
//! most that long, never indefinitely, and never ties up the request task
//! beyond it. This sits well inside `routes::DEFAULT_REQUEST_TIMEOUT`'s
//! 60s outer bound. No retries: one attempt, one measured result.

use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use lakehouse_core::secret::{DynSecretResolver, SecretValue};
use lakehouse_store::connectors::ConnectorDialInfo;
use lakehouse_store::ingest_spec::{
    CdcDial, Dial, FilesProtocol, RestAuth, RestDial, SqlDial, SqlDriver,
};
use object_store::ObjectStore;
use object_store::aws::AmazonS3Builder;
use sqlx::Connection;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use tokio_util::compat::TokioAsyncWriteCompatExt;

use crate::connector_oauth::{self, OAuthSettings, TokenFailure};
use crate::internal_hosts::InternalHosts;

mod saas;

/// Bound on a single dial attempt (connect + one cheap operation). Chosen
/// to be a "few seconds" per the task brief — long enough that a healthy
/// LAN-local compose service never times out under normal load, short
/// enough that a hung/firewalled host resolves the request quickly.
///
/// `pub(crate)`: `connector_discover` reuses the SAME bound for its own
/// dial-then-list-schema attempt (WS3 item 14) rather than inventing a
/// second timeout constant for what is, mechanically, the same kind of
/// bounded network operation this module already disciplines.
pub(crate) const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// The result of attempting (or declining to attempt) a connectivity
/// probe. Never carries a fabricated `latency_ms` — see the field doc
/// comment.
pub struct Outcome {
    /// Whether the probe succeeded. Always `false` when `supported` is
    /// `false`.
    pub ok: bool,
    /// Whether this build knows how to dial this connector's type.
    pub supported: bool,
    /// Real measured elapsed time, or `None` when `supported` is `false`
    /// (no attempt was made).
    pub latency_ms: Option<i64>,
    /// Human-readable result message.
    pub message: String,
    /// `SRC-12` part C: the new refresh token an `OAuth2` provider issued while
    /// the probe used the stored one. A provider that rotates refresh tokens has
    /// already invalidated the old one, so a probe that dropped this would sign
    /// the connector out; the caller must store it (`routes::connector_oauth`).
    /// `None` for every other probe. Never serialized, never logged.
    pub rotated_refresh_token: Option<SecretValue>,
}

impl Outcome {
    fn unsupported(kind: &str) -> Self {
        Self {
            ok: false,
            supported: false,
            latency_ms: None,
            message: format!(
                "This build cannot test a {kind:?} connector: no live-dial implementation \
                 exists for this connector type yet."
            ),
            rotated_refresh_token: None,
        }
    }

    /// A type or setting this build declines to test, with its own reason
    /// (`SRC-6`). Same shape as [`Outcome::unsupported`]: no dial, no latency.
    fn not_testable_with(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            supported: false,
            latency_ms: None,
            message: message.into(),
            rotated_refresh_token: None,
        }
    }

    /// A connector that connects only from the orchestrator (`SRC-6` F3, F4):
    /// `supported: false`, so a credential change saves with `verified:
    /// false` and the stored `health` is left alone.
    fn not_testable_here(kind: &str) -> Self {
        Self::not_testable_with(format!(
            "A {kind} connector cannot be tested from the console: it connects from the \
             orchestrator. A load reports whether the connection worked."
        ))
    }

    fn success(elapsed: Duration, message: impl Into<String>) -> Self {
        Self {
            ok: true,
            supported: true,
            latency_ms: Some(elapsed_millis(elapsed)),
            message: message.into(),
            rotated_refresh_token: None,
        }
    }

    fn failure(elapsed: Duration, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            supported: true,
            latency_ms: Some(elapsed_millis(elapsed)),
            message: message.into(),
            rotated_refresh_token: None,
        }
    }

    /// A supported type that could not even be attempted — a
    /// misconfigured `host`/`secret_ref` shape, or the referenced
    /// credential not resolving. Still `supported: true` (this build DOES
    /// know how to dial this type) but no dial occurred, so no latency
    /// exists to report.
    fn misconfigured(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            supported: true,
            latency_ms: None,
            message: message.into(),
            rotated_refresh_token: None,
        }
    }
}

/// The connectors whose connection test runs in the orchestrator because the
/// API has no client for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrchestratorTested {
    /// An Oracle `sql` connector (`SRC-4` T1.1).
    Oracle,
    /// A `MongoDB` change-capture connector (`SRC-4` slice 5, decision S5-f).
    MongoDb,
}

impl OrchestratorTested {
    /// The product's name in the fixed sentences.
    const fn name(self) -> &'static str {
        match self {
            Self::Oracle => "Oracle",
            Self::MongoDb => "MongoDB",
        }
    }

    /// What a passed test says it did: the one statement the orchestrator ran.
    const fn success_sentence(self) -> &'static str {
        match self {
            Self::Oracle => "Connected via Oracle and ran SELECT 1 FROM DUAL.",
            Self::MongoDb => "Connected via MongoDB and ran ping.",
        }
    }
}

/// Which orchestrator test `info` takes, if any (`SRC-4` T1.1, slice 5): an
/// Oracle `sql` connector or a `MongoDB` change-capture connector. The API has
/// no client for either; its own answer for such a connector stays
/// [`Outcome::not_testable_here`] (the credential-change and rotate-secret
/// flows probe with [`probe_with`] and keep `verified: false`), and only
/// `POST /api/connectors/{id}/test` launches the real test.
#[must_use]
pub fn orchestrator_tested_source(info: &ConnectorDialInfo) -> Option<OrchestratorTested> {
    match info.adapter.as_deref() {
        Some("sql") => match Dial::parse("sql", &info.dial) {
            Ok(Dial::Sql(dial)) if dial.driver == SqlDriver::Oracle => {
                Some(OrchestratorTested::Oracle)
            }
            _ => None,
        },
        Some("cdc") => match Dial::parse("cdc", &info.dial) {
            Ok(Dial::CdcMongo(_)) => Some(OrchestratorTested::MongoDb),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `info` is tested by the orchestrator instead of by this API; see
/// [`orchestrator_tested_source`].
#[must_use]
pub fn is_tested_in_orchestrator(info: &ConnectorDialInfo) -> bool {
    orchestrator_tested_source(info).is_some()
}

/// The fixed `Outcome` of a connection test the orchestrator ran for `source`
/// and posted (`SRC-4` T1.1, slice 5), in the sentences the other drivers use
/// ("Connected via X and ran SELECT 1.", "X connection failed: <class>"): the
/// orchestrator sends a latency or a closed error class, never text, so the
/// sentence is this module's own (AGENTS.md principle 4). A figure the
/// orchestrator did not measure is not invented: a failure carries no latency.
#[must_use]
pub(crate) fn outcome_of_orchestrator_test(
    outcome: &lakehouse_store::connector_discovery::Outcome,
    source: OrchestratorTested,
) -> Outcome {
    use lakehouse_store::connector_discovery::{ErrorClass, Outcome as Reported};
    match outcome {
        Reported::Tested(tested) => Outcome::success(
            Duration::from_millis(u64::try_from(tested.latency_ms).unwrap_or(0)),
            source.success_sentence(),
        ),
        Reported::Failed(ErrorClass::Timeout) => Outcome {
            ok: false,
            supported: true,
            latency_ms: None,
            message: format!("{} connection timed out", source.name()),
            rotated_refresh_token: None,
        },
        Reported::Failed(class) => {
            let phrase = match class {
                ErrorClass::Unreachable | ErrorClass::Failed | ErrorClass::Timeout => {
                    "connection failed"
                }
                ErrorClass::SignInRefused => "authentication failed",
                ErrorClass::AddressRefused => "address not allowed by this installation",
                ErrorClass::TlsFailed => "TLS error",
                ErrorClass::NoPermission => "permission denied",
                ErrorClass::TooManyObjects | ErrorClass::NotSupported => {
                    "the connector has no saved connection settings to test"
                }
            };
            Outcome {
                ok: false,
                supported: true,
                latency_ms: None,
                message: format!("{} connection failed: {phrase}", source.name()),
                rotated_refresh_token: None,
            }
        }
        // A listing or a preview is not a test result; `finish` refuses it for
        // a test request, so this arm is not reached from the result route.
        Reported::Listing(_) | Reported::Preview(_) => Outcome {
            ok: false,
            supported: true,
            latency_ms: None,
            message: format!("{} connection failed: connection failed", source.name()),
            rotated_refresh_token: None,
        },
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "a dial bounded by DIAL_TIMEOUT (5s) never approaches i64::MAX milliseconds"
)]
fn elapsed_millis(elapsed: Duration) -> i64 {
    elapsed.as_millis() as i64
}

/// Attempt a real connectivity probe for `info`, resolving its
/// `secret_ref`(s) via `resolver` (see the module doc comment: MUST already
/// be scoped to a fixed allowlist, never the general-purpose resolver).
/// `internal_hosts` lifts the SSRF blocklist for every internal address or
/// for listed networks only — see the module doc comment and
/// [`Config::connector_probe_allow_internal_hosts`]. Never
/// panics on a malformed `host` or an unresolvable `secret_ref` — both
/// become [`Outcome::misconfigured`], never a crash.
///
/// Dispatches primarily on `info.adapter` (`sql | cdc | files | rest |
/// sheets`, `0033_connector_ingest_spec.sql`) rather than the free-form
/// `kind` label, falling back to the original `kind`-based dispatch only
/// for a pre-WS3 row with `adapter IS NULL` — mirrors the same
/// `adapter`-first-then-legacy-`kind` pattern the connector-deletion
/// deprovision step already uses (WS3 plan review X4).
///
/// [`Config::connector_probe_allow_internal_hosts`]: crate::config::Config::connector_probe_allow_internal_hosts
///
/// `ca` is the CA every TLS-able dial verifies the database server against
/// (`SEC-14` part B, [`crate::config::Config::connector_tls_ca`]); `None` is
/// D5's `require` posture. No `OAuth2` settings: the deployment-aware call is
/// [`probe_with`], which the routes use.
pub async fn probe(
    info: &ConnectorDialInfo,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
    ca: Option<&Path>,
) -> Outcome {
    probe_with(info, resolver, internal_hosts, OAuthSettings::default(), ca).await
}

/// [`probe`] with the installation's `OAuth2` settings (`SRC-12` part C): the
/// routes call this one, so a gate that admits an `http` provider is honoured
/// by the connection test as well as by the sign-in. `ca` is the CA every
/// TLS-able dial verifies the database server against (`SEC-14` part B,
/// [`crate::config::Config::connector_tls_ca`]); `None` is D5's `require`.
pub async fn probe_with(
    info: &ConnectorDialInfo,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
    oauth: OAuthSettings,
    ca: Option<&Path>,
) -> Outcome {
    match info.adapter.as_deref() {
        Some(adapter @ ("sql" | "cdc")) => {
            Box::pin(probe_dial(adapter, info, resolver, internal_hosts, ca)).await
        }
        Some("rest") => probe_rest_info(info, resolver, internal_hosts, oauth).await,
        Some("sheets") => probe_sheets(),
        // `SRC-3` T1.4: the vendor's own "who am I" request, at an address the
        // vendor table builds from the connector's account.
        Some("saas") => saas::probe_saas_info(info, resolver, internal_hosts, oauth).await,
        // SRC-6 F4: these connect only from the orchestrator. Explicit arms,
        // so the answer does not depend on falling through to the `kind`
        // dispatch, whose label for an adapter row is free-form.
        Some("mongodb") => Outcome::not_testable_here("MongoDB"),
        Some("kafka") => Outcome::not_testable_here("Kafka"),
        Some("sftp") => Outcome::not_testable_here("SFTP"),
        // SRC-6 F1: a `files` connector is tested at the endpoint and bucket
        // in its `dial`, the settings the load itself uses. `info.host` is a
        // display value for it (the wizard stores the bucket name there).
        Some("files") => probe_files(info, resolver, internal_hosts).await,
        _ => probe_by_kind(info, resolver, internal_hosts, ca).await,
    }
}

/// The original `kind`-string dispatch (pre-WS3), kept as the fallback for
/// a connector row with `adapter IS NULL` — see [`probe`]'s doc comment. An
/// adapter word this build does not know reaches it too.
async fn probe_by_kind(
    info: &ConnectorDialInfo,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
    ca: Option<&Path>,
) -> Outcome {
    let kind = info.kind.to_lowercase();
    if kind.contains("postgres") {
        probe_postgres(info, resolver, internal_hosts, ca).await
    } else if kind.contains("object storage") || kind.contains("s3") {
        probe_s3(info, resolver, internal_hosts).await
    } else if info.adapter.is_none() {
        // SRC-84: the missing thing is the saved settings, not a client for
        // the type; once they are saved the same connector may be tested.
        Outcome::not_testable_with(
            "This connector has no saved connection settings to test. Save its connection \
             settings, then test again.",
        )
    } else {
        Outcome::unsupported(&info.kind)
    }
}

/// The common connection fields [`SqlDial`] and [`CdcDial`] share — both
/// are "a [`SqlDriver`] plus `host`/`port`/`database`/`user`" — normalized
/// into one shape so [`probe_dial`] can dispatch by driver without caring
/// which of the two adapters (`sql` or `cdc`) produced it.
///
/// `pub(crate)` (fields included): `connector_discover` builds the SAME
/// shape from the SAME `Dial::Sql`/`Dial::Cdc` variants to decide which
/// driver-specific discovery connection to open (WS3 item 14) — reusing
/// this rather than a second private copy of the `From<&SqlDial>`/
/// `From<&CdcDial>` conversions below (AGENTS.md: grep for the existing
/// helper before writing one).
pub(crate) struct DialTarget<'a> {
    pub(crate) driver: SqlDriver,
    pub(crate) host: &'a str,
    pub(crate) port: u16,
    pub(crate) database: &'a str,
    pub(crate) user: &'a str,
}

impl<'a> From<&'a SqlDial> for DialTarget<'a> {
    fn from(dial: &'a SqlDial) -> Self {
        Self {
            driver: dial.driver,
            host: &dial.host,
            port: dial.port,
            database: &dial.database,
            user: &dial.user,
        }
    }
}

impl<'a> From<&'a CdcDial> for DialTarget<'a> {
    fn from(dial: &'a CdcDial) -> Self {
        Self {
            driver: dial.driver,
            host: &dial.host,
            port: dial.port,
            database: &dial.database,
            user: &dial.user,
        }
    }
}

/// Route a `sql`/`cdc` adapter's `dial` to the right driver-specific
/// probe.
///
/// Every driver dials from the parsed `dial`, never from `info.host`.
///
/// `SqlDriver::Postgres` used to re-enter [`probe_postgres`] via
/// `info.host`'s legacy `<user>@<host>:<port>/<database>` string. That
/// held for the seeded `conn-pg-lakehouse` row (whose `host` and `dial`
/// name the same target), but the connector wizard derives `host` from
/// `dial.host` alone — a bare hostname — so every Postgres connector
/// created through the console failed its test with "host must be shaped
/// <user>@<host>:<port>/<database>" no matter what credential it had.
/// Postgres now dials the same [`DialTarget`] `Mysql`/`Mssql` do, through
/// [`dial_postgres`], the one Postgres dial both paths share.
async fn probe_dial(
    adapter: &str,
    info: &ConnectorDialInfo,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
    ca: Option<&Path>,
) -> Outcome {
    let parsed = match Dial::parse(adapter, &info.dial) {
        Ok(dial) => dial,
        Err(err) => return Outcome::misconfigured(format!("connector's dial is invalid: {err}")),
    };
    let target = match &parsed {
        Dial::Sql(dial) => DialTarget::from(dial),
        Dial::Cdc(dial) => DialTarget::from(dial),
        // `SRC-4` slice 5: the API has no `MongoDB` client; like a batch `MongoDB`
        // connector, only the orchestrator dials it.
        Dial::CdcMongo(_) => return Outcome::not_testable_here("MongoDB"),
        Dial::Files(_)
        | Dial::Rest(_)
        | Dial::Sheets(_)
        | Dial::Mongo(_)
        | Dial::Kafka(_)
        | Dial::Sftp(_)
        | Dial::Saas(_) => {
            return Outcome::misconfigured(format!(
                "connector is misconfigured: its dial does not match its own adapter {adapter:?}"
            ));
        }
    };
    match target.driver {
        SqlDriver::Postgres => {
            let target = PgDialTarget {
                user: target.user,
                host: target.host,
                port: target.port,
                database: target.database,
            };
            dial_postgres(&target, &info.secret_ref, resolver, internal_hosts, ca).await
        }
        SqlDriver::Mysql => {
            probe_mysql(
                &target,
                &info.secret_ref,
                resolver,
                internal_hosts,
                mysql_family_label(&info.kind),
            )
            .await
        }
        SqlDriver::Mssql => {
            Box::pin(probe_mssql(
                &target,
                &info.secret_ref,
                resolver,
                internal_hosts,
                ca,
            ))
            .await
        }
        // SRC-6 F3: the API has no Oracle client; only the orchestrator's
        // `oracle.py` adapter dials it. `supported: false` lets a credential
        // change save (`verified: false`) and leaves `health` alone.
        SqlDriver::Oracle => Outcome::not_testable_here("Oracle"),
    }
}

/// Real connectivity probe for a `mysql`-driver `sql`/`cdc` dial (WS3 item
/// 13). `resolve_checked` runs FIRST, before `secret_ref` is even
/// resolved — see the module doc comment's "SSRF" section and this file's
/// `probe_mysql_blocks_an_internal_host_before_dialing` test, which hands
/// this function a resolver that panics if it is ever called, proving the
/// blocked path never reaches secret resolution let alone a dial.
async fn probe_mysql(
    target: &DialTarget<'_>,
    secret_ref: &str,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
    label: &'static str,
) -> Outcome {
    let approved = match resolve_checked(target.host, target.port, internal_hosts).await {
        Ok(approved) => approved,
        Err(message) => return Outcome::misconfigured(message),
    };
    let password = match resolver.resolve_dyn(secret_ref).await {
        Ok(secret) => secret,
        Err(err) => {
            return Outcome::misconfigured(format!(
                "could not resolve the connector's credential: {err}"
            ));
        }
    };
    let options = mysql_connect_options(
        &approved,
        target.user,
        password.expose_secret(),
        target.database,
    );

    let started = Instant::now();
    let attempt = tokio::time::timeout(DIAL_TIMEOUT, async {
        let mut conn = MySqlConnection::connect_with(&options).await?;
        sqlx::query("SELECT 1").execute(&mut conn).await?;
        conn.close().await
    })
    .await;
    let elapsed = started.elapsed();

    match attempt {
        Ok(Ok(())) => Outcome::success(elapsed, format!("Connected via {label} and ran SELECT 1.")),
        Ok(Err(err)) => Outcome::failure(
            elapsed,
            format!("{label} connection failed: {}", classify_sqlx_error(&err)),
        ),
        Err(_) => Outcome::failure(
            elapsed,
            format!(
                "{label} connection timed out after {}s",
                DIAL_TIMEOUT.as_secs()
            ),
        ),
    }
}

/// What a `mysql`-driver connector's test calls its server (`SRC-41` D19, QA
/// `LH-SRC-6-19`): `MariaDB` for the type named exactly that (`0035`), `MySQL`
/// for `MySQL` and any other text (`MySQL CDC`, a stale label). `kind` itself
/// is never put into the sentence.
fn mysql_family_label(kind: &str) -> &'static str {
    if kind == "MariaDB" {
        "MariaDB"
    } else {
        "MySQL"
    }
}

/// Classify a `tiberius` connection error into one of a small set of
/// generic failure classes — same discipline as `classify_sqlx_error`, see
/// the module doc comment's "Error messages never echo upstream data"
/// section.
///
/// `pub(crate)`: reused by `connector_discover` for its own SQL Server
/// discovery-connection failures (WS3 item 14) — see
/// `classify_sqlx_error`'s doc comment for the same reasoning.
pub(crate) fn classify_tiberius_error(err: &tiberius::error::Error) -> &'static str {
    match err {
        tiberius::error::Error::Io { kind, .. } => match kind {
            std::io::ErrorKind::ConnectionRefused => "connection refused",
            std::io::ErrorKind::TimedOut => "timed out",
            std::io::ErrorKind::PermissionDenied => "permission denied",
            _ => "connection failed",
        },
        tiberius::error::Error::Tls(_) => "TLS error",
        // SQL Server error 18456: "Login failed for user" -- the
        // documented code for an authentication rejection.
        tiberius::error::Error::Server(_) if err.code() == Some(18_456) => "authentication failed",
        tiberius::error::Error::Server(_) => "database rejected the connection",
        _ => "connection failed",
    }
}

/// Real connectivity probe for an `mssql`-driver `sql`/`cdc` dial (WS3
/// item 13), via the `tiberius` driver (`rust/crates/lakehouse-api/Cargo.toml`,
/// WS3 item 12). `resolve_checked` runs FIRST,
/// before `secret_ref` is resolved or a `TcpStream` is even opened — see
/// `probe_mssql_blocks_an_internal_host_before_dialing`, which mirrors
/// `probe_mysql`'s own SSRF test with a panicking resolver.
///
/// `SEC-14` part B (D5/E3): the session always requests encryption
/// ([`apply_mssql_tls`]) and, with a CA, verifies the chain against it.
async fn probe_mssql(
    target: &DialTarget<'_>,
    secret_ref: &str,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
    ca: Option<&Path>,
) -> Outcome {
    let approved = match resolve_checked(target.host, target.port, internal_hosts).await {
        Ok(approved) => approved,
        Err(message) => return Outcome::misconfigured(message),
    };
    let password = match resolver.resolve_dyn(secret_ref).await {
        Ok(secret) => secret,
        Err(err) => {
            return Outcome::misconfigured(format!(
                "could not resolve the connector's credential: {err}"
            ));
        }
    };

    let mut config = tiberius::Config::new();
    config.host(target.host);
    config.port(target.port);
    config.database(target.database);
    config.authentication(tiberius::AuthMethod::sql_server(
        target.user,
        password.expose_secret(),
    ));
    apply_mssql_tls(&mut config, ca);
    // SEC-15: the socket goes to the approved address; `config.host` keeps
    // the configured name for the TDS handshake, which is what `SEC-14`
    // needs for certificate verification.
    let started = Instant::now();
    let attempt = tokio::time::timeout(DIAL_TIMEOUT, async move {
        let tcp = connect_pinned(&approved).await?;
        let mut client = Box::pin(tiberius::Client::connect(config, tcp.compat_write())).await?;
        // A literal, constant query string -- never built from caller
        // input (tiberius's own `simple_query` doc comment: do not use
        // this with user-specified input).
        client
            .simple_query("SELECT 1")
            .await?
            .into_first_result()
            .await?;
        Ok::<(), tiberius::error::Error>(())
    })
    .await;
    let elapsed = started.elapsed();

    match attempt {
        Ok(Ok(())) => Outcome::success(elapsed, "Connected via SQL Server and ran SELECT 1."),
        Ok(Err(err)) => Outcome::failure(
            elapsed,
            format!(
                "SQL Server connection failed: {}",
                classify_tiberius_error(&err)
            ),
        ),
        Err(_) => Outcome::failure(
            elapsed,
            format!(
                "SQL Server connection timed out after {}s",
                DIAL_TIMEOUT.as_secs()
            ),
        ),
    }
}

/// Classify a `reqwest` error into one of a small set of generic failure
/// classes, using only its typed accessors (`is_connect`/`is_timeout`) —
/// never `Display`, which can echo request/response detail. See the
/// module doc comment's "Error messages never echo upstream data" section.
fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_connect() {
        "connection refused"
    } else if err.is_timeout() {
        "timed out"
    } else {
        "connection failed"
    }
}

fn probe_rest_misconfigured_dial(adapter: &str) -> Outcome {
    Outcome::misconfigured(format!(
        "connector is misconfigured: its dial does not match its own adapter {adapter:?}"
    ))
}

/// Parses `info.dial` as a `rest` adapter's [`RestDial`] and hands it to
/// [`probe_rest`] — the [`ConnectorDialInfo`]-facing entry point
/// [`probe`]'s dispatcher calls.
async fn probe_rest_info(
    info: &ConnectorDialInfo,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
    oauth: OAuthSettings,
) -> Outcome {
    match Dial::parse("rest", &info.dial) {
        Ok(Dial::Rest(dial)) => {
            probe_rest_with(
                &dial,
                &info.secret_ref,
                info.secret_ref_secondary.as_deref(),
                resolver,
                internal_hosts,
                oauth,
            )
            .await
        }
        Ok(_) => probe_rest_misconfigured_dial("rest"),
        Err(err) => Outcome::misconfigured(format!("connector's dial is invalid: {err}")),
    }
}

/// Real connectivity probe for a `rest` adapter's dial (WS3 item 13).
/// `resolve_checked` runs FIRST, against `dial.base_url`'s own
/// host/port, before any credential is resolved or request sent — see
/// `probe_rest_blocks_an_internal_host_before_dialing`.
#[cfg(test)]
async fn probe_rest(
    dial: &RestDial,
    secret_ref: &str,
    secret_ref_secondary: Option<&str>,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
) -> Outcome {
    probe_rest_with(
        dial,
        secret_ref,
        secret_ref_secondary,
        resolver,
        internal_hosts,
        OAuthSettings::default(),
    )
    .await
}

/// [`probe_rest`] with the installation's `OAuth2` settings.
#[allow(
    clippy::too_many_lines,
    reason = "one arm per authentication shape, each short; splitting would scatter the one request that follows"
)]
async fn probe_rest_with(
    dial: &RestDial,
    secret_ref: &str,
    secret_ref_secondary: Option<&str>,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
    oauth: OAuthSettings,
) -> Outcome {
    let Some((host, port)) = parse_endpoint_host_port(&dial.base_url) else {
        return Outcome::misconfigured(
            "connector is misconfigured: a rest adapter's baseUrl must be an http(s):// URL",
        );
    };
    let approved = match resolve_checked(host, port, internal_hosts).await {
        Ok(approved) => approved,
        Err(message) => return Outcome::misconfigured(message),
    };
    // QA `LH-SEC-15-02` (`SEC-99`): the store refuses this at save time. A
    // row stored before that check existed still reaches here, and the
    // request builder would reject the header only when it is sent — reported
    // as "connection failed" after no connection, the defect QA saw. Refuse
    // it as a misconfiguration before the client is built or any credential
    // is resolved.
    if let RestAuth::ApiKey { header } = &dial.auth
        && !lakehouse_store::ingest_spec::is_http_header_name(header)
    {
        return Outcome::misconfigured(format!(
            "connector is misconfigured: {}",
            lakehouse_store::ingest_spec::REST_API_KEY_HEADER_REFUSED
        ));
    }
    // `SRC-49` (1) (QA `TC-1712`): the load and the preview call the declared
    // endpoints (`adapters/rest.py` joins `baseUrl + path`), so the test calls
    // the first one with the credential; the base URL alone answers for a wrong
    // key too. The URL goes through the same pinned client and host check the
    // base URL does (`pinned_http_client`), so a path that would name another
    // host is refused. With no declared endpoint only the base URL can be
    // called, and the message on success says so.
    let endpoint_url = dial
        .endpoints
        .first()
        .map(|endpoint| format!("{}{}", dial.base_url, endpoint.path));
    let target_url = endpoint_url.as_deref().unwrap_or(&dial.base_url);
    let client = match pinned_http_client(target_url, host, port, &approved) {
        Ok(client) => client,
        // `PR #859 review S3`: when the base URL alone is fine, it is the
        // declared endpoint's path that changed the host or added a user name,
        // and the message must say so instead of blaming the base URL.
        Err(_) if endpoint_url.is_some() && url_names_target(&dial.base_url, host, port) => {
            return Outcome::misconfigured(
                "connector is misconfigured: the first declared endpoint's path must be a plain \
                 path on the base URL (starting with /), not another host or a user name",
            );
        }
        Err(message) => return Outcome::misconfigured(message),
    };

    let request = client.get(target_url);
    let mut rotated: Option<SecretValue> = None;
    let request = match &dial.auth {
        RestAuth::ApiKey { header } => {
            let key = match resolver.resolve_dyn(secret_ref).await {
                Ok(secret) => secret,
                Err(err) => {
                    return Outcome::misconfigured(format!(
                        "could not resolve the connector's credential: {err}"
                    ));
                }
            };
            request.header(header, key.expose_secret())
        }
        RestAuth::Bearer => {
            let token = match resolver.resolve_dyn(secret_ref).await {
                Ok(secret) => secret,
                Err(err) => {
                    return Outcome::misconfigured(format!(
                        "could not resolve the connector's credential: {err}"
                    ));
                }
            };
            request.bearer_auth(token.expose_secret())
        }
        RestAuth::Basic => {
            // Username in the primary slot, password in the secondary --
            // the same two fields, in the same order, the Dagster adapter
            // reads (`secret_field_names`' `("rest", "basic")` row;
            // `adapters/rest.py` base64-encodes `username:password`), so a
            // connector that passes this test is one ingest can use.
            let Some(secondary) = secret_ref_secondary else {
                return Outcome::misconfigured(
                    "connector is misconfigured: REST basic auth needs a username and a \
                     password, and this connector stores only one credential",
                );
            };
            let (username, password) = match (
                resolver.resolve_dyn(secret_ref).await,
                resolver.resolve_dyn(secondary).await,
            ) {
                (Ok(username), Ok(password)) => (username, password),
                (Err(err), _) | (_, Err(err)) => {
                    return Outcome::misconfigured(format!(
                        "could not resolve the connector's credential: {err}"
                    ));
                }
            };
            request.basic_auth(username.expose_secret(), Some(password.expose_secret()))
        }
        RestAuth::Oauth2ClientCredentials { token_url } => {
            // `SRC-12` part C: the test performs the token request the load
            // performs (decision 7), so a wrong client id or secret is found
            // here and not on the first run. The id is the primary slot, the
            // secret the secondary one (`secret_field_names`).
            let Some(secondary) = secret_ref_secondary else {
                return Outcome::misconfigured(
                    "connector is misconfigured: OAuth2 client credentials need a client id and \
                     a client secret, and this connector stores only one credential",
                );
            };
            let (client_id, client_secret) = match (
                resolver.resolve_dyn(secret_ref).await,
                resolver.resolve_dyn(secondary).await,
            ) {
                (Ok(id), Ok(secret)) => (id, secret),
                (Err(err), _) | (_, Err(err)) => {
                    return Outcome::misconfigured(format!(
                        "could not resolve the connector's credential: {err}"
                    ));
                }
            };
            let started = Instant::now();
            let tokens = match connector_oauth::token_request(
                token_url,
                &[
                    ("grant_type", "client_credentials"),
                    ("client_id", client_id.expose_secret()),
                    ("client_secret", client_secret.expose_secret()),
                ],
                internal_hosts,
                oauth,
            )
            .await
            {
                Ok(tokens) => tokens,
                Err(failure) => return token_failure_outcome(&failure, started.elapsed()),
            };
            request.bearer_auth(tokens.access_token.expose_secret())
        }
        RestAuth::Oauth2AuthorizationCode {
            client_id,
            token_url,
            ..
        } => {
            // Client secret in the primary slot, refresh token in the
            // secondary. No refresh token yet means nobody has signed in:
            // nothing is wrong with the connector, and a failure here would
            // make `set_credential` refuse the client secret that has to be
            // saved BEFORE the first sign-in, so this is `supported: false`
            // with the reason, never a fabricated success.
            let client_secret = match resolver.resolve_dyn(secret_ref).await {
                Ok(secret) => secret,
                Err(err) => {
                    return Outcome::misconfigured(format!(
                        "could not resolve the connector's credential: {err}"
                    ));
                }
            };
            let refresh_token = match secret_ref_secondary {
                Some(secondary) => resolver.resolve_dyn(secondary).await.ok(),
                None => None,
            };
            let Some(refresh_token) = refresh_token else {
                return Outcome::not_testable_with(
                    "Nobody has signed in to this connector yet, so the connection cannot be \
                     tested. Use Sign in on the connector page, then test again.",
                );
            };
            let started = Instant::now();
            let tokens = match connector_oauth::token_request(
                token_url,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token.expose_secret()),
                    ("client_id", client_id),
                    ("client_secret", client_secret.expose_secret()),
                ],
                internal_hosts,
                oauth,
            )
            .await
            {
                Ok(tokens) => tokens,
                Err(failure) => return token_failure_outcome(&failure, started.elapsed()),
            };
            // A rotating provider has retired the token just used; the caller
            // stores the new one (`Outcome::rotated_refresh_token`).
            rotated = tokens.refresh_token;
            request.bearer_auth(tokens.access_token.expose_secret())
        }
    };

    let started = Instant::now();
    let attempt = tokio::time::timeout(DIAL_TIMEOUT, request.send()).await;
    let elapsed = started.elapsed();

    let mut outcome = match attempt {
        // SEC-15: a redirect is reported, never followed; the `Location`
        // is not echoed (it is the server's text, and may name an address).
        Ok(Ok(response)) if response.status().is_redirection() => Outcome::failure(
            elapsed,
            format!(
                "REST request was answered with a redirect (HTTP {}); connection tests do \
                 not follow redirects",
                response.status().as_u16()
            ),
        ),
        Ok(Ok(response)) if response.status().is_success() => Outcome::success(
            elapsed,
            if endpoint_url.is_some() {
                "Connected via REST: the first declared endpoint answered with a successful \
                 response."
            } else {
                "Connected via REST and received a successful response. Only the base URL was \
                 checked: this connector declares no endpoint."
            },
        ),
        // `SRC-49` (1): a 401/403 is the source refusing the credential, in
        // words, the way the preview says it (`SIGN_IN_REFUSED`).
        Ok(Ok(response)) if matches!(response.status().as_u16(), 401 | 403) => Outcome::failure(
            elapsed,
            format!(
                "REST request rejected: the source refused the connector's credential (HTTP {})",
                response.status().as_u16()
            ),
        ),
        Ok(Ok(response)) => Outcome::failure(
            elapsed,
            format!("REST request rejected: HTTP {}", response.status().as_u16()),
        ),
        Ok(Err(err)) => Outcome::failure(
            elapsed,
            format!("REST request failed: {}", classify_reqwest_error(&err)),
        ),
        Err(_) => Outcome::failure(
            elapsed,
            format!("REST request timed out after {}s", DIAL_TIMEOUT.as_secs()),
        ),
    };
    // Whatever the request to the API itself answered, a provider that rotated
    // the refresh token has already retired the old one: hand the new one back.
    outcome.rotated_refresh_token = rotated;
    outcome
}

/// The outcome for a token request that did not succeed (`SRC-12` part C): a
/// refused address is a misconfiguration (no request was made), a refused
/// credential or an unreachable provider is a failed test. The text is
/// [`TokenFailure::message`], fixed, never the provider's own words.
fn token_failure_outcome(failure: &TokenFailure, elapsed: Duration) -> Outcome {
    match failure {
        TokenFailure::Address(message) => Outcome::misconfigured(message.clone()),
        TokenFailure::Refused(_) | TokenFailure::Unavailable => Outcome::failure(
            elapsed,
            format!("OAuth token request failed: {}", failure.message()),
        ),
    }
}

/// `SEC-15`: whether `url`, as the HTTP client will parse it, names exactly
/// the `host`/`port` that [`resolve_checked`] approved. The check parses the
/// URL with [`parse_endpoint_host_port`]'s hand-rolled splitter, the client
/// with the `url` crate; a URL the two read differently could make the client
/// dial a host the check never saw, so a mismatch is refused.
pub(crate) fn url_names_target(url: &str, host: &str, port: u16) -> bool {
    // A URL serializes an IPv6 host in brackets (`url::Url::host_str` returns
    // `[::1]`), while `parse_endpoint_host_port` returns the bare address a
    // resolver takes. Compare like with like (`SEC-99`).
    let expected = match host.parse::<std::net::Ipv6Addr>() {
        Ok(_) => format!("[{host}]"),
        Err(_) => host.to_owned(),
    };
    reqwest::Url::parse(url).is_ok_and(|parsed| {
        parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(&expected))
            && parsed.port_or_known_default() == Some(port)
            && parsed.username().is_empty()
            && parsed.password().is_none()
    })
}

/// `SEC-15`: the `reqwest` client for the REST test. The URL's host is mapped
/// to the [`Approved`] addresses (the `Host` header and SNI keep the name),
/// redirects are not followed (a redirect would be a second target nobody
/// checked) and the system proxy is not used (a proxy resolves the name
/// itself, which defeats the pin).
///
/// # Errors
///
/// A fixed message when `url` does not name the checked host and port, or the
/// client cannot be built.
pub(crate) fn pinned_http_client(
    url: &str,
    host: &str,
    port: u16,
    approved: &Approved,
) -> Result<reqwest::Client, String> {
    if !url_names_target(url, host, port) {
        return Err(
            "connector is misconfigured: a rest adapter's baseUrl must be a plain http(s):// URL \
             with a host and an optional port, and no user name or password"
                .to_owned(),
        );
    }
    reqwest::Client::builder()
        .resolve_to_addrs(host, approved.all())
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|err| {
            tracing::warn!(error = %err, "SEC-15: could not build the pinned REST client");
            "could not build the HTTP client for this test".to_owned()
        })
}

/// `SEC-15`: the HTTP client `object_store` uses for the S3 test, pinned like
/// [`pinned_http_client`] (approved addresses, no redirects, no proxy).
/// `object_store`'s own client follows redirects and cannot be told not to
/// (a `ClientOptions` DNS resolver pins names, but a redirect to an address
/// literal would not use it), so the connector supplies a `reqwest` 0.13
/// client built here instead.
#[derive(Debug)]
struct PinnedHttpConnector {
    host: String,
    addrs: Vec<std::net::SocketAddr>,
}

impl object_store::client::HttpConnector for PinnedHttpConnector {
    fn connect(
        &self,
        _options: &object_store::ClientOptions,
    ) -> object_store::Result<object_store::client::HttpClient> {
        let client = reqwest013::Client::builder()
            .resolve_to_addrs(&self.host, &self.addrs)
            .redirect(reqwest013::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|err| object_store::Error::Generic {
                store: "S3",
                source: Box::new(err),
            })?;
        Ok(object_store::client::HttpClient::new(client))
    }
}

/// `sheets` ships `supported: false` unconditionally in Tier 1 (WS3 plan
/// review Z10, open question 4): a real Google service-account
/// JWT-bearer token exchange requires SIGNING a claim set with the
/// account's RSA private key, and no such signing path has been
/// implemented or verified against a real service account. `jsonwebtoken =
/// "9"` (`rust/Cargo.toml`) is already a workspace dependency, but
/// `lakehouse-auth`'s `oidc` module uses it to VERIFY tokens this API
/// receives, not to MINT a service-account assertion — mirrors
/// `dagster/dispar_orchestrate`'s own `adapters/sheets.py`, which ships
/// the SAME unconditional `supported: false` for the same reason on the
/// Dagster side. This function therefore never resolves a `secretRef` and
/// never opens a connection to `oauth2.googleapis.com`/
/// `sheets.googleapis.com` at all — "unsupported, honestly" (AGENTS.md
/// rule 14) over a crypto code path nobody has run against a real service
/// account, not a partial implementation that only sometimes dials.
fn probe_sheets() -> Outcome {
    Outcome {
        ok: false,
        supported: false,
        latency_ms: None,
        message: "This build cannot test a Google Sheets connector: no verified \
                   service-account token exchange exists yet."
            .to_owned(),
        rotated_refresh_token: None,
    }
}

/// A private/internal address this build refuses to dial by default — see
/// the module doc comment's "SSRF" section. Covers:
///
/// - RFC1918 IPv4 (`10/8`, `172.16/12`, `192.168/16`) via
///   [`std::net::Ipv4Addr::is_private`].
/// - Loopback (`127/8`, `::1`).
/// - Link-local (`169.254/16` — this is where cloud metadata services
///   (AWS/GCP/Azure instance metadata) live, `fe80::/10`).
/// - The unspecified address (`0.0.0.0`, `::`), and the rest of `0/8`
///   ("this network"), which Linux routes to the local host.
/// - IPv6 unique-local (`fc00::/7`) and the deprecated site-local range
///   (`fec0::/10`).
/// - `SEC-15`: multicast (`224/4`, `ff00::/8`), carrier-grade NAT
///   (`100.64/10`, RFC 6598: addresses an operator's provider network or an
///   overlay such as Tailscale uses) and the reserved/broadcast block
///   (`240/4`, which includes `255.255.255.255`). Multicast was already
///   refused by the orchestrator's `ssrf_guard.py` and by the allow-list
///   (`internal_hosts::never_listed`), but not by this check.
/// - An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`), an IPv4-compatible one
///   (`::a.b.c.d`) and the NAT64 well-known prefix (`64:ff9b::/96`) whose
///   embedded IPv4 address is itself any of the above — otherwise this whole
///   check is bypassable by asking DNS for an AAAA record wrapping a blocked
///   IPv4 address.
fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(*v4),
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            let segments = v6.segments();
            let octets = v6.octets();
            let embedded_v4 =
                std::net::Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]);
            let is_v4_mapped = v6.to_ipv4_mapped().is_some();
            let is_v4_compatible = segments[..6].iter().all(|segment| *segment == 0);
            let is_nat64 = segments[0] == 0x0064
                && segments[1] == 0xff9b
                && segments[2..6].iter().all(|segment| *segment == 0);
            if (is_v4_mapped || is_v4_compatible || is_nat64) && is_blocked_v4(embedded_v4) {
                return true;
            }
            let first_segment = segments[0];
            let is_unique_local = first_segment & 0xfe00 == 0xfc00; // fc00::/7
            let is_link_local = first_segment & 0xffc0 == 0xfe80; // fe80::/10
            let is_site_local = first_segment & 0xffc0 == 0xfec0; // fec0::/10
            is_unique_local || is_link_local || is_site_local
        }
    }
}

/// The IPv4 half of [`is_blocked_ip`].
fn is_blocked_v4(v4: std::net::Ipv4Addr) -> bool {
    let octets = v4.octets();
    let is_this_network = octets[0] == 0; // 0/8
    let is_shared_address_space = octets[0] == 100 && octets[1] & 0xc0 == 64; // 100.64/10
    let is_reserved = octets[0] >= 240; // 240/4, incl. 255.255.255.255
    v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_multicast()
        || is_this_network
        || is_shared_address_space
        || is_reserved
}

/// The addresses [`resolve_checked`] approved for one `host:port`: every
/// address the name resolved to, all of which passed the check (a name that
/// resolves to even one blocked address is refused as a whole).
///
/// `SEC-15`: a dialer connects to one of THESE, never to the name again. The
/// name is resolved once, here; resolving it a second time at dial time would
/// let the answer change in between, so the address that was checked would
/// not be the address that was dialled (a DNS rebind). The type has no
/// public constructor outside this module, so holding one is the proof that
/// the check ran.
#[derive(Debug, Clone)]
pub(crate) struct Approved {
    primary: std::net::SocketAddr,
    all: Vec<std::net::SocketAddr>,
}

impl Approved {
    /// The address a single-address client (a `sqlx` host string, a
    /// `TcpStream`) connects to: the first one the resolver returned, i.e.
    /// the one the operating system ranks first for this host. A client that
    /// is pinned to one address does not fall back to the others.
    pub(crate) fn primary(&self) -> std::net::SocketAddr {
        self.primary
    }

    /// [`Self::primary`]'s IP as the text a client library takes as a
    /// `host`. An IPv6 address is returned without brackets, which is what
    /// `sqlx` and `tokio` expect for a host string.
    pub(crate) fn primary_host(&self) -> String {
        self.primary.ip().to_string()
    }

    /// Every approved address, for a client that can be given a list
    /// (`reqwest`).
    pub(crate) fn all(&self) -> &[std::net::SocketAddr] {
        &self.all
    }
}

/// `SEC-15`: `PostgreSQL` connect options that dial the [`Approved`] address
/// (host and port), never the name. The TLS posture is pinned explicitly
/// rather than left to `sqlx`'s default so it is a decision this module
/// states; `SEC-14` part B changed it from `Prefer` (attempt TLS, fall back
/// to plaintext, which is what this deployment's compose-network Postgres
/// needed while it did not terminate TLS) to `Require`/`VerifyCa` -- see
/// [`pg_options_for_address`], the one place that decision is written down.
pub(crate) fn pg_connect_options(
    approved: &Approved,
    user: &str,
    password: &str,
    database: &str,
    ca: Option<&Path>,
) -> PgConnectOptions {
    pg_options_for_address(
        &approved.primary_host(),
        approved.primary().port(),
        user,
        password,
        database,
        ca,
    )
}

/// The one place the `PostgreSQL` TLS mode is set for connector dials
/// (`SEC-15 review fix (SHOULD-FIX 2)`; `SEC-14` part B changed it here).
/// `host` must already be an approved IP text, not a name:
/// [`pg_connect_options`] passes [`Approved::primary_host`], and
/// `connector_deprovision::PgTarget` carries the same text and port.
///
/// `SEC-14` part B (D5/E1), the posture stated rather than inherited: with no
/// `ca` it is [`PgSslMode::Require`] -- encrypt, and take the server
/// certificate as-is; with one it is [`PgSslMode::VerifyCa`] against that CA.
/// Never [`PgSslMode::Prefer`] (attempt TLS, fall back to plaintext) and
/// never [`PgSslMode::Disable`].
///
/// Because these options dial the approved ADDRESS rather than the
/// configured NAME (`SEC-15`), `VerifyCa` can prove only the chain: a name
/// check would compare the certificate against an IP literal and fail every
/// dial. `verify-ca` is therefore the strongest mode this helper can use,
/// and the connection test is what checks the name -- it dials the approved
/// address with a client of its own (`pg_probe`, D5/E2).
// PR #192 review BLOCKER 10: pub for integration tests.
#[must_use]
pub fn pg_options_for_address(
    host: &str,
    port: u16,
    user: &str,
    password: &str,
    database: &str,
    ca: Option<&Path>,
) -> PgConnectOptions {
    let options = PgConnectOptions::new()
        .host(host)
        .port(port)
        .username(user)
        .password(password)
        .database(database);
    match ca {
        Some(path) => options.ssl_mode(PgSslMode::VerifyCa).ssl_root_cert(path),
        None => options.ssl_mode(PgSslMode::Require),
    }
}

/// `SEC-14` part B (D5/E3): the ONE place a SQL Server dial's TLS posture
/// is set, shared by the connection test ([`probe_mssql`]), schema discovery
/// and listing so no dial can drift from another.
///
/// Stated rather than inherited: `tiberius`'s own default already requires
/// encryption with its `rustls` feature, but a default that changes with a
/// feature flag is not a decision this module makes, and the previous
/// comment here said only "Tier 1 has no cert-pinning story".
///
/// * No CA (D5's `require`): the session is encrypted and the presented
///   certificate is accepted without a chain check — the same posture
///   [`pg_options_for_address`] takes with no CA.
/// * With a CA: [`tiberius::Config::trust_cert_ca`] verifies the chain
///   against it. Tiberius adds the configured CA to native system roots, so
///   SQL Server accepts either the configured CA or any public root, unlike
///   the PostgreSQL connection test (`pg_probe`), which trusts only the
///   configured CA bundle (SEC-14B review round 1, SHOULD-FIX 7). The `sqlx`
///   PostgreSQL dials are in between: `sqlx` adds the public webpki roots to
///   the bundle it is given. tiberius checks the certificate's names against
///   `config.host`, which is the CONFIGURED name (see the `SEC-15` socket note
///   at each call site), so this is verify-full for SQL Server, not verify-ca.
///
/// The two arms are mutually exclusive on purpose: `trust_cert_ca` panics
/// when it is called after `trust_cert`, so one `match` keeps them apart.
pub(crate) fn apply_mssql_tls(config: &mut tiberius::Config, ca: Option<&Path>) {
    config.encryption(tiberius::EncryptionLevel::Required);
    match ca {
        Some(path) => config.trust_cert_ca(path.to_string_lossy().into_owned()),
        None => config.trust_cert(),
    }
}

/// `SEC-15`: `MySQL`/`MariaDB` connect options that dial the [`Approved`]
/// address. `SEC-14` part B leaves `MySQL` alone (D9): it keeps `Preferred`,
/// the one posture here that still falls back to plaintext, and says so
/// rather than reading as an oversight. The password is not sent over that
/// plaintext fallback: `SEC-41` decision 4 keeps `sqlx`'s `mysql-rsa` feature
/// off, so a server that asks for the password without TLS is refused with
/// `MYSQL_PLAINTEXT_PASSWORD_REFUSED` rather than handed it.
pub(crate) fn mysql_connect_options(
    approved: &Approved,
    user: &str,
    password: &str,
    database: &str,
) -> MySqlConnectOptions {
    MySqlConnectOptions::new()
        .host(&approved.primary_host())
        .port(approved.primary().port())
        .username(user)
        .password(password)
        .database(database)
        .ssl_mode(MySqlSslMode::Preferred)
}

/// `SEC-15`: open the TCP connection for a `tiberius` client to the
/// [`Approved`] address, never the name. The client's own `host` setting
/// stays the configured name for the TDS handshake.
pub(crate) async fn connect_pinned(approved: &Approved) -> std::io::Result<tokio::net::TcpStream> {
    let tcp = tokio::net::TcpStream::connect(approved.primary()).await?;
    tcp.set_nodelay(true)?;
    Ok(tcp)
}

/// The refusal text for a host that resolves to an address
/// [`is_blocked_ip`] covers. One fixed sentence: it names no address, no
/// host and no operator setting (`SEC-15` feature page decision 6; QA
/// `LH-SEC-15-07`, `SEC-99`). The host and resolved address go to the server
/// log, and the two settings an operator would use go there with them and in
/// `docs/OPERATIONS.md` — a connector manager is not the person who can
/// change them, so naming them in the answer only told an attacker which
/// knobs to aim at.
pub const INTERNAL_ADDRESS_REFUSED: &str = "This address is internal and connection tests to it \
     are blocked. Ask your operator if it should be allowed.";

/// Whether `message` (a refusal from [`resolve_checked`]) is the
/// internal-address one, as opposed to a name that did not resolve. The
/// classifier in `connector_listing` must not match fixed text a second time.
#[must_use]
pub(crate) fn is_internal_address_refusal(message: &str) -> bool {
    message == INTERNAL_ADDRESS_REFUSED
}

/// Resolve `host:port` via DNS and refuse it if any resolved address is
/// private/internal and `internal_hosts` does not permit it — see the module doc
/// comment's "SSRF" section for why this resolves rather than
/// pattern-matching the literal `host` string. On success returns the
/// [`Approved`] addresses, and the caller must dial one of those (`SEC-15`:
/// see [`Approved`]).
///
/// # Errors
///
/// Returns a fixed message safe to surface directly (`SEC-15`, feature page
/// decision 6): the internal-address refusal is [`INTERNAL_ADDRESS_REFUSED`],
/// which names nothing from the request; an unresolved name gets its own
/// fixed sentence with the caller's `host`. Never the address the name
/// resolved to, the resolver's error text, or an operator setting's name.
/// The detail goes to the server log. There is no upstream response data at
/// this stage, only DNS resolution.
///
/// `pub(crate)`, not private: `routes::connectors::ingest_spec_put` calls
/// this directly to run the SAME check as a second, non-authoritative
/// SSRF guard at `PUT .../ingest-spec` save time (WS3 plan judge review
/// Z1) — see that function's doc comment for why a save-time check can
/// only ever be advisory, not a substitute for this dial-time one.
pub(crate) async fn resolve_checked(
    host: &str,
    port: u16,
    internal_hosts: &InternalHosts,
) -> Result<Approved, String> {
    let addrs: Vec<std::net::SocketAddr> = match tokio::net::lookup_host((host, port)).await {
        Ok(iter) => iter.collect(),
        Err(err) => {
            tracing::warn!(%host, error = %err, "SEC-15: connector host did not resolve");
            return Err(format!("could not resolve host {host:?}"));
        }
    };
    check_addrs(host, addrs, internal_hosts)
}

/// The first of `addrs` that [`is_blocked_ip`] refuses and `internal_hosts`
/// does not permit, if any: the one address policy, shared by the connector
/// dials and the alert webhook sender (`SEC-10`, `webhook_guard`) so there
/// is a single implementation of what "internal" means. `allow_all` skips
/// the check entirely, as it always has.
pub(crate) fn first_refused(
    addrs: &[std::net::SocketAddr],
    internal_hosts: &InternalHosts,
) -> Option<IpAddr> {
    if internal_hosts.allow_all {
        return None;
    }
    addrs
        .iter()
        .map(std::net::SocketAddr::ip)
        .find(|ip| is_blocked_ip(ip) && !internal_hosts.permits(ip))
}

/// The decision half of [`resolve_checked`], on addresses already resolved:
/// separate so the mixed-answer case (one public and one internal address)
/// can be tested without a resolver.
fn check_addrs(
    host: &str,
    addrs: Vec<std::net::SocketAddr>,
    internal_hosts: &InternalHosts,
) -> Result<Approved, String> {
    let Some(&primary) = addrs.first() else {
        tracing::warn!(%host, "SEC-15: connector host resolved to no address");
        return Err(format!("host {host:?} did not resolve to any address"));
    };
    if let Some(refused) = first_refused(&addrs, internal_hosts) {
        // QA `LH-SEC-15-07` (`SEC-99`): the person-facing answer is one
        // fixed sentence; the host, the address and the two operator
        // settings live here, in the log.
        tracing::warn!(
            %host,
            resolved = %refused,
            "SEC-15: refused a connector host that resolves to an internal address; an \
             operator can list its network in CONNECTOR_PROBE_ALLOWED_CIDRS or set \
             CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS=true"
        );
        return Err(INTERNAL_ADDRESS_REFUSED.to_owned());
    }
    Ok(Approved {
        primary,
        all: addrs,
    })
}

/// The pieces [`probe_postgres`] needs to build a [`PgConnectOptions`]
/// field-by-field, parsed from `host` shaped
/// `<user>@<host>:<port>/<database>` (`0022_prune_connector_seed.sql`'s
/// `conn-pg-lakehouse` row). This is NOT a DSN (it carries no password) —
/// [`probe_postgres`] combines it with the resolved credential in-memory,
/// for this dial only, and NEVER by interpolating strings into a
/// `postgres://` URL: `PgConnectOptions` fields are individually bound, so
/// a `host`/`database` value that smuggled `sslmode=disable`,
/// `options=...`, or a `?`-query string cannot reach `sqlx` as anything
/// other than a literal hostname/database name.
///
/// `pub(crate)`, not private: `crate::connector_deprovision` parses the
/// exact same `host` shape to build the `PgTarget` it dials to drop a
/// deleted connector's replication slot/publication — reusing this parser
/// rather than duplicating the `<user>@<host>:<port>/<database>` split
/// keeps there being exactly one place that shape is defined.
pub(crate) struct PgDialTarget<'a> {
    pub(crate) user: &'a str,
    pub(crate) host: &'a str,
    pub(crate) port: u16,
    pub(crate) database: &'a str,
}

pub(crate) fn parse_postgres_host(host: &str) -> Option<PgDialTarget<'_>> {
    let (user, rest) = host.split_once('@')?;
    if user.is_empty() {
        return None;
    }
    let (host_and_port, database) = rest.split_once('/')?;
    if database.is_empty() {
        return None;
    }
    let (host, port_str) = host_and_port.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    let port: u16 = port_str.parse().ok()?;
    Some(PgDialTarget {
        user,
        host,
        port,
        database,
    })
}

/// What a `MySQL` dial says when the server asked for its password over a
/// connection that is not encrypted and this build has no RSA backend to
/// send it (`SEC-41` decision 4, spec D3: the `mysql-rsa` feature stays off,
/// so the password is never RSA-encrypted to a server that did not offer
/// TLS). One sentence, safe to show: it repeats no upstream text.
pub(crate) const MYSQL_PLAINTEXT_PASSWORD_REFUSED: &str = "This MySQL server asks for its \
     password over an unencrypted connection. Turn on TLS on the server, or use \
     mysql_native_password for this user.";

/// Whether `err` is `sqlx-mysql` 0.9's refusal to send a password without
/// TLS, i.e. the `caching_sha2_password` full-auth or `sha256_password` path
/// with the `rsa` feature off.
///
/// The type is the discriminator `sqlx` offers: `rsa_backend::encrypt`
/// returns [`sqlx::Error::Configuration`] (`sqlx-mysql-0.9.0/src/
/// connection/auth.rs`, the `#[cfg(not(feature = "rsa"))]` module), and
/// `sqlx` has no dedicated error kind for it — so the guard also matches the
/// one fixed sentence that module returns. Both halves are ours to check:
/// the text is `sqlx`'s own constant, never a server's reply.
pub(crate) fn is_mysql_plaintext_password_refusal(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Configuration(source) => {
            source.to_string().contains("RSA auth backend disabled")
        }
        _ => false,
    }
}

/// Classify a `sqlx` connection error into one of a small set of generic
/// failure classes — see the module doc comment's "Error messages never
/// echo upstream data" section for why this never formats `err` itself.
///
/// `pub(crate)`: `connector_discover` classifies its own Postgres/`MySQL`
/// discovery-connection failures through this SAME function (WS3 item
/// 14) rather than a second copy — the "never echo upstream data"
/// property must hold identically for both callers.
pub(crate) fn classify_sqlx_error(err: &sqlx::Error) -> &'static str {
    match err {
        sqlx::Error::Io(io_err) => match io_err.kind() {
            std::io::ErrorKind::ConnectionRefused => "connection refused",
            std::io::ErrorKind::TimedOut => "timed out",
            std::io::ErrorKind::PermissionDenied => "permission denied",
            _ => "connection failed",
        },
        // `SEC-41` decision 4: the operator can act on this one (it names
        // TLS), so it gets its own sentence instead of "connection failed".
        sqlx::Error::Configuration(_) if is_mysql_plaintext_password_refusal(err) => {
            MYSQL_PLAINTEXT_PASSWORD_REFUSED
        }
        sqlx::Error::Tls(_) => "TLS error",
        sqlx::Error::Database(db_err) => match db_err.code().as_deref() {
            // PostgreSQL error codes: 28P01 invalid_password,
            // 28000 invalid_authorization_specification.
            Some("28P01" | "28000") => "authentication failed",
            _ => "database rejected the connection",
        },
        sqlx::Error::PoolTimedOut => "timed out",
        _ => "connection failed",
    }
}

async fn probe_postgres(
    info: &ConnectorDialInfo,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
    ca: Option<&Path>,
) -> Outcome {
    let Some(target) = parse_postgres_host(&info.host) else {
        return Outcome::misconfigured(
            "connector is misconfigured: PostgreSQL host must be shaped \
             \"<user>@<host>:<port>/<database>\"",
        );
    };
    dial_postgres(&target, &info.secret_ref, resolver, internal_hosts, ca).await
}

/// The one real Postgres dial, shared by [`probe_postgres`] (a pre-WS3 row's
/// legacy `host` string) and [`probe_dial`] (a `sql`/`cdc` adapter's
/// `dial`). `resolve_checked` runs FIRST, before `secret_ref` is resolved —
/// the same SSRF ordering every other probe here keeps.
///
/// Since `SEC-14` part B (E2/D8) this dial is [`crate::pg_probe`], not
/// `sqlx`: the test must refuse a server that asks for a cleartext or MD5
/// password rather than answer it, which `sqlx` offers no way to do, and it
/// upgrades to TLS before the startup packet, so no credential can leave
/// over a plaintext channel. `sqlx` still backs the other Postgres dials
/// (discovery, listing, deprovisioning), which now require TLS too.
async fn dial_postgres(
    target: &PgDialTarget<'_>,
    secret_ref: &str,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
    ca: Option<&Path>,
) -> Outcome {
    let approved = match resolve_checked(target.host, target.port, internal_hosts).await {
        Ok(approved) => approved,
        Err(message) => return Outcome::misconfigured(message),
    };
    let password = match resolver.resolve_dyn(secret_ref).await {
        Ok(secret) => secret,
        Err(err) => {
            return Outcome::misconfigured(format!(
                "could not resolve the connector's credential: {err}"
            ));
        }
    };
    let started = Instant::now();
    // `pg_probe` speaks the protocol itself so it can refuse every
    // authentication method but SCRAM-SHA-256, and it requires TLS before
    // the startup packet (D5/D8). The credential stays a `SecretValue` and
    // is exposed only inside the SCRAM computation.
    let attempt = tokio::time::timeout(
        DIAL_TIMEOUT,
        crate::pg_probe::connect_and_select(target, &approved, &password, ca),
    )
    .await;
    let elapsed = started.elapsed();

    match attempt {
        Ok(Ok(())) => Outcome::success(elapsed, "Connected via PostgreSQL and ran SELECT 1."),
        // `PgProbeError`'s Display is one fixed class per failure kind, never
        // upstream text (`SEC-11`).
        Ok(Err(err)) => Outcome::failure(elapsed, format!("PostgreSQL connection failed: {err}")),
        Err(_) => Outcome::failure(
            elapsed,
            format!(
                "PostgreSQL connection timed out after {}s",
                DIAL_TIMEOUT.as_secs()
            ),
        ),
    }
}

/// Parses `host` as `<endpoint>|<bucket>` — the shape
/// `0022_prune_connector_seed.sql`'s `conn-s3-warehouse` row uses.
fn parse_s3_host(host: &str) -> Option<(&str, &str)> {
    let (endpoint, bucket) = host.split_once('|')?;
    if endpoint.is_empty() || bucket.is_empty() {
        return None;
    }
    Some((endpoint, bucket))
}

/// Extracts `(host, port)` from an `http://`/`https://` endpoint URL,
/// without pulling in a full URL-parsing dependency — `object_store`'s
/// `AmazonS3Builder::with_endpoint` only ever needs `host`/`port` from
/// this to be handed to [`resolve_checked`], not the whole URL structure.
///
/// An IPv6 host is returned bare: the URL's brackets (`[::1]`) are stripped
/// (`SEC-99`), because [`resolve_checked`] and [`url_names_target`] both
/// work with the address text, not URL syntax.
///
/// `pub(crate)`, not private: `routes::connectors::ingest_spec_put` reuses
/// this to pull `host`/`port` out of a `files` adapter's `dial.endpoint`
/// and a `rest` adapter's `dial.baseUrl` for the same save-time SSRF check
/// [`resolve_checked`]'s doc comment describes — the two adapters whose
/// dial shape names a URL rather than a bare `host`/`port` pair.
pub(crate) fn parse_endpoint_host_port(endpoint: &str) -> Option<(&str, u16)> {
    let (authority, default_port) = if let Some(rest) = endpoint.strip_prefix("https://") {
        (rest, 443)
    } else {
        // REL-9: `?` on the remaining prefix says the same thing as the
        // explicit `else { return None; }` it replaced (clippy's
        // `question_mark` under 1.99); an endpoint with neither scheme is
        // not a URL this function understands.
        (endpoint.strip_prefix("http://")?, 80)
    };
    let authority = authority.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    // QA `LH-SEC-15-07` (`SEC-99`): an IPv6 URL host is bracketed
    // (`http://[::1]:8080/`), and no resolver accepts the brackets. Strip
    // them and return the bare address — the same text a host field carries
    // — so `resolve_checked` resolves the literal and the IPv6 half of its
    // block is exercised instead of failing as "could not resolve".
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        return match after.strip_prefix(':') {
            Some(port_str) => Some((host, port_str.parse().ok()?)),
            None if after.is_empty() => Some((host, default_port)),
            None => None,
        };
    }
    match authority.rsplit_once(':') {
        Some((host, port_str)) => {
            let port: u16 = port_str.parse().ok()?;
            Some((host, port))
        }
        None => Some((authority, default_port)),
    }
}

/// Why [`pinned_https_client`] gave no client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinRefusal {
    /// The address is not an `https` address with a host.
    NotHttps,
    /// The host did not resolve, or resolves inside the deployment's network.
    Refused,
    /// The client could not be built.
    Build,
}

/// A client for one `https` address, pinned to the addresses
/// [`resolve_checked`] approved for its host (so a name that resolves inside
/// the deployment's network is refused and a second lookup cannot change the
/// answer), with `timeout` and no redirect followed. The one copy for the
/// print view's image fetch and the frame check (`BI-72`, rule 4).
///
/// # Errors
///
/// [`PinRefusal`] naming which step refused; never the resolver's own text.
pub(crate) async fn pinned_https_client(
    url: &str,
    internal_hosts: &InternalHosts,
    timeout: Duration,
) -> Result<reqwest::Client, PinRefusal> {
    let Some((host, port)) = parse_endpoint_host_port(url).filter(|_| url.starts_with("https://"))
    else {
        return Err(PinRefusal::NotHttps);
    };
    let Ok(checked) = resolve_checked(host, port, internal_hosts).await else {
        return Err(PinRefusal::Refused);
    };
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, checked.all())
        .build()
        .map_err(|_| PinRefusal::Build)
}

/// Classify an `object_store` request error into one of a small set of
/// generic failure classes — see the module doc comment's "Error messages
/// never echo upstream data" section. Deliberately never formats `err`
/// itself: `object_store::Error::Generic`'s `Display` impl includes the
/// upstream HTTP response body verbatim, and this probe's `host` is
/// caller-controlled (see the module doc comment), so doing so would leak
/// arbitrary response bodies from wherever the caller pointed this probe.
pub(crate) fn classify_object_store_error(err: &object_store::Error) -> &'static str {
    match err {
        object_store::Error::NotFound { .. } => "not found",
        object_store::Error::PermissionDenied { .. } => "permission denied",
        object_store::Error::Unauthenticated { .. } => "authentication failed",
        object_store::Error::NotSupported { .. } => "not supported",
        _ => classify_via_reqwest_source(err),
    }
}

/// Walks an error's `source()` chain looking for a wrapped
/// [`reqwest::Error`] to classify connect/timeout failures more precisely.
/// Only ever reads `reqwest::Error`'s typed accessors (`is_connect`,
/// `is_timeout`) — never its `Display` text, which can itself carry
/// upstream detail.
fn classify_via_reqwest_source(err: &(dyn std::error::Error + 'static)) -> &'static str {
    let mut current: Option<&(dyn std::error::Error + 'static)> = err.source();
    while let Some(inner) = current {
        if let Some(reqwest_err) = inner.downcast_ref::<reqwest::Error>() {
            if reqwest_err.is_connect() {
                return "connection refused";
            }
            if reqwest_err.is_timeout() {
                return "timed out";
            }
            if reqwest_err.is_status() {
                return "request rejected by upstream";
            }
        }
        current = inner.source();
    }
    "connection failed"
}

/// The S3 client for [`probe_s3`], pinned to the [`Approved`] addresses of
/// `endpoint_host` (see [`PinnedHttpConnector`]). Separate from `probe_s3` so
/// a test can build the same client against a stand-in server.
pub(crate) fn s3_client(
    endpoint: &str,
    bucket: &str,
    endpoint_host: &str,
    approved: &Approved,
    access_key_id: &str,
    secret_access_key: &str,
) -> object_store::Result<object_store::aws::AmazonS3> {
    AmazonS3Builder::new()
        .with_endpoint(endpoint)
        .with_bucket_name(bucket)
        .with_access_key_id(access_key_id)
        .with_secret_access_key(secret_access_key)
        // Self-hosted (RustFS), not real AWS S3: path-style addressing, and
        // `object_store` must be told explicitly this is not talking to
        // AWS or it refuses a plain-http/self-signed endpoint outright —
        // same posture `lakehouse-iceberg::storage`'s client uses.
        .with_virtual_hosted_style_request(false)
        .with_allow_http(true)
        // SEC-15: the pinned, redirect-free HTTP client.
        .with_http_connector(PinnedHttpConnector {
            host: endpoint_host.to_owned(),
            addrs: approved.all().to_vec(),
        })
        .build()
}

/// Test a `files` adapter's connector at the endpoint and bucket in its
/// `dial` (`SRC-6` F1, F2). The legacy `host` shape is not read here; a row
/// with no adapter reaches [`probe_s3`] through [`probe_by_kind`] instead.
async fn probe_files(
    info: &ConnectorDialInfo,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
) -> Outcome {
    let dial = match Dial::parse("files", &info.dial) {
        Ok(Dial::Files(dial)) => dial,
        Ok(_) => {
            return Outcome::misconfigured(
                "connector is misconfigured: its dial does not match its own adapter \"files\"",
            );
        }
        Err(err) => return Outcome::misconfigured(format!("connector's dial is invalid: {err}")),
    };
    match dial.protocol {
        FilesProtocol::S3 => match dial.endpoint.as_deref() {
            Some(endpoint) if !endpoint.is_empty() => {
                dial_s3(endpoint, &dial.bucket, info, resolver, internal_hosts).await
            }
            // D3: testing AWS S3 itself (no endpoint) is out of scope, and
            // saying so is honest where a guessed success would not be.
            _ => Outcome::not_testable_with(
                "This connector has no endpoint, so it cannot be tested from the console. Set \
                 an endpoint to test it.",
            ),
        },
        FilesProtocol::Sftp => Outcome::not_testable_with(
            "An SFTP connection cannot be tested from the console, and the object-storage \
             connector type does not load over SFTP. Use the SFTP connector type.",
        ),
    }
}

/// The legacy S3 test for a row with no adapter: `host` is shaped
/// `<endpoint>|<bucket>` (`0022_prune_connector_seed.sql`). Dials through
/// [`dial_s3`], the one S3 dial both paths share.
async fn probe_s3(
    info: &ConnectorDialInfo,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
) -> Outcome {
    let Some((endpoint, bucket)) = parse_s3_host(&info.host) else {
        return Outcome::misconfigured(
            "connector is misconfigured: S3 host must be shaped \"<endpoint>|<bucket>\"",
        );
    };
    dial_s3(endpoint, bucket, info, resolver, internal_hosts).await
}

/// Dial `bucket` at `endpoint` with the connector's two credentials: the
/// address check, `url_names_target`, the pinned client and the listing
/// (`SEC-15`), shared by [`probe_files`] and [`probe_s3`] (`SRC-6` F1).
async fn dial_s3(
    endpoint: &str,
    bucket: &str,
    info: &ConnectorDialInfo,
    resolver: &dyn DynSecretResolver,
    internal_hosts: &InternalHosts,
) -> Outcome {
    let Some((endpoint_host, endpoint_port)) = parse_endpoint_host_port(endpoint) else {
        return Outcome::misconfigured(
            "connector is misconfigured: S3 endpoint must be an http(s):// URL",
        );
    };
    let approved = match resolve_checked(endpoint_host, endpoint_port, internal_hosts).await {
        Ok(approved) => approved,
        Err(message) => return Outcome::misconfigured(message),
    };
    if !url_names_target(endpoint, endpoint_host, endpoint_port) {
        return Outcome::misconfigured(
            "connector is misconfigured: S3 endpoint must be a plain http(s):// URL with a host \
             and an optional port, and no user name or password",
        );
    }
    let Some(secret_ref_secondary) = info.secret_ref_secondary.as_deref() else {
        return Outcome::misconfigured(
            "connector is misconfigured: an S3 connector needs both secretRef (access key id) \
             and a secondary secretRef (secret access key)",
        );
    };
    let access_key = match resolver.resolve_dyn(&info.secret_ref).await {
        Ok(secret) => secret,
        Err(err) => {
            return Outcome::misconfigured(format!(
                "could not resolve the connector's access-key credential: {err}"
            ));
        }
    };
    let secret_key = match resolver.resolve_dyn(secret_ref_secondary).await {
        Ok(secret) => secret,
        Err(err) => {
            return Outcome::misconfigured(format!(
                "could not resolve the connector's secret-key credential: {err}"
            ));
        }
    };

    let built = s3_client(
        endpoint,
        bucket,
        endpoint_host,
        &approved,
        access_key.expose_secret(),
        secret_key.expose_secret(),
    );
    let client = match built {
        Ok(client) => client,
        Err(err) => {
            // The error's own text is not the caller's to read (principle
            // 4); it goes to the log.
            tracing::warn!(error = %err, "SEC-15: could not build the S3 test client");
            return Outcome::misconfigured("failed to build the S3 client for this connector");
        }
    };

    let started = Instant::now();
    let attempt = tokio::time::timeout(DIAL_TIMEOUT, client.list_with_delimiter(None)).await;
    let elapsed = started.elapsed();

    match attempt {
        Ok(Ok(_)) => Outcome::success(elapsed, "Connected via S3 and listed the bucket."),
        Ok(Err(err)) => Outcome::failure(
            elapsed,
            format!(
                "S3 connection failed: {}",
                classify_object_store_error(&err)
            ),
        ),
        Err(_) => Outcome::failure(
            elapsed,
            format!("S3 connection timed out after {}s", DIAL_TIMEOUT.as_secs()),
        ),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_core::secret::EnvSecretResolver;

    use super::*;

    fn info(
        kind: &str,
        host: &str,
        secret_ref: &str,
        secondary: Option<&str>,
    ) -> ConnectorDialInfo {
        ConnectorDialInfo {
            kind: kind.to_owned(),
            host: host.to_owned(),
            secret_ref: secret_ref.to_owned(),
            secret_ref_secondary: secondary.map(str::to_owned),
            // These tests exercise `probe`'s type-based dispatch, not the
            // adapter-based deprovision dispatch WS3 added — every case
            // here is a pre-WS3-shaped fixture (WS3 plan review X4).
            adapter: None,
            dial: serde_json::json!({}),
        }
    }

    #[tokio::test]
    async fn unknown_adapter_never_fabricates_a_latency_or_success() {
        let resolver = EnvSecretResolver::with_map(std::collections::HashMap::new());
        for kind in ["Kafka", "MQTT", "MongoDB", "Oracle", "SAP / ERP", "SFTP"] {
            let mut row = info(kind, "h", "env:X", None);
            row.adapter = Some("unknown-adapter".to_owned());
            let outcome = probe(&row, &resolver, &InternalHosts::NONE, None).await;
            assert!(!outcome.supported, "{kind} must be unsupported");
            assert!(!outcome.ok, "{kind} must never report ok=true");
            assert!(
                outcome.latency_ms.is_none(),
                "{kind} must never report a latency"
            );
            assert!(
                outcome.message.contains(kind),
                "{kind}: {}",
                outcome.message
            );
        }
    }

    #[tokio::test]
    async fn postgres_malformed_host_is_misconfigured_not_a_panic() {
        let resolver = EnvSecretResolver::with_map(std::collections::HashMap::new());
        let outcome = probe(
            &info("PostgreSQL", "not-a-valid-host-shape", "env:X", None),
            &resolver,
            &InternalHosts::NONE,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
    }

    #[tokio::test]
    async fn postgres_unreachable_host_reports_real_elapsed_time_and_failure() {
        let mut map = std::collections::HashMap::new();
        map.insert("PG_TEST_PASSWORD".to_owned(), "irrelevant".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        // Port 1 on localhost: nothing listens there, so this fails fast
        // via connection-refused rather than exercising the 5s timeout —
        // keeps this test quick while still measuring a real elapsed time.
        // `InternalHosts::ALL` — this test is specifically about
        // the dial-failure path, not the SSRF blocklist (covered
        // separately below), and 127.0.0.1 is itself blocked by default.
        let outcome = probe(
            &info(
                "PostgreSQL",
                "u@127.0.0.1:1/db",
                "env:PG_TEST_PASSWORD",
                None,
            ),
            &resolver,
            &InternalHosts::ALL,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_some());
        assert!(outcome.message.contains("PostgreSQL connection failed"));
    }

    /// Blocker 2: a loopback host must be refused by default, before any
    /// dial is attempted — no latency, because no attempt was made.
    #[tokio::test]
    async fn postgres_loopback_host_is_blocked_by_default() {
        let mut map = std::collections::HashMap::new();
        map.insert("PG_TEST_PASSWORD".to_owned(), "irrelevant".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe(
            &info(
                "PostgreSQL",
                "u@127.0.0.1:1/db",
                "env:PG_TEST_PASSWORD",
                None,
            ),
            &resolver,
            &InternalHosts::NONE,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(
            outcome.latency_ms.is_none(),
            "a blocked host must never be dialed, so no latency exists"
        );
        assert_eq!(outcome.message, INTERNAL_ADDRESS_REFUSED);
    }

    /// A private RFC1918 host (not just loopback) must also be blocked.
    #[tokio::test]
    async fn postgres_rfc1918_host_is_blocked_by_default() {
        let mut map = std::collections::HashMap::new();
        map.insert("PG_TEST_PASSWORD".to_owned(), "irrelevant".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe(
            &info(
                "PostgreSQL",
                "u@10.1.2.3:5432/db",
                "env:PG_TEST_PASSWORD",
                None,
            ),
            &resolver,
            &InternalHosts::NONE,
            None,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
    }

    /// The documented opt-out: with `InternalHosts::ALL`, a
    /// loopback/private host is no longer blocked and the probe proceeds
    /// to a real (here, failing) dial attempt — proving the flag actually
    /// takes effect, not just that the default blocks.
    #[tokio::test]
    async fn postgres_loopback_host_is_reachable_when_internal_hosts_allowed() {
        let mut map = std::collections::HashMap::new();
        map.insert("PG_TEST_PASSWORD".to_owned(), "irrelevant".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe(
            &info(
                "PostgreSQL",
                "u@127.0.0.1:1/db",
                "env:PG_TEST_PASSWORD",
                None,
            ),
            &resolver,
            &InternalHosts::ALL,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(
            outcome.latency_ms.is_some(),
            "allowing every internal host must let this reach the real dial attempt"
        );
        assert!(outcome.message.contains("PostgreSQL connection failed"));
    }

    /// `SRC-6` F3, F4: the four orchestrator-only types answer the same way
    /// when they arrive as an adapter row: not supported, no latency, a
    /// message that names the type and no other product.
    #[tokio::test]
    async fn orchestrator_only_adapters_are_not_testable_here_with_no_latency() {
        let resolver = EnvSecretResolver::with_map(std::collections::HashMap::new());
        let cases = [
            (
                "sql",
                "Oracle",
                serde_json::json!({
                    "driver": "oracle", "host": "db.invalid", "port": 1521,
                    "database": "ORCL", "user": "u", "sslMode": "disable"
                }),
            ),
            ("mongodb", "MongoDB", serde_json::json!({})),
            ("kafka", "Kafka", serde_json::json!({})),
            ("sftp", "SFTP", serde_json::json!({})),
        ];
        for (adapter, kind, dial) in cases {
            let mut row = info(kind, "h", "env:X", None);
            row.adapter = Some(adapter.to_owned());
            row.dial = dial;
            let outcome = probe(&row, &resolver, &InternalHosts::NONE, None).await;
            assert!(!outcome.supported, "{kind} must be unsupported");
            assert!(!outcome.ok, "{kind} must never report ok=true");
            assert!(outcome.latency_ms.is_none(), "{kind} has no latency");
            assert!(
                outcome.message.starts_with(&format!(
                    "A {kind} connector cannot be tested from the console"
                )),
                "{kind}: {}",
                outcome.message
            );
            for other in ["PostgreSQL", "S3", "object storage", "MySQL"] {
                assert!(
                    !outcome.message.contains(other),
                    "{kind} message names {other}: {}",
                    outcome.message
                );
            }
        }
    }

    /// `SRC-6` F4: the generic message no longer lists "supported today",
    /// a list that left out `MySQL`, SQL Server and REST.
    #[tokio::test]
    async fn unsupported_message_does_not_list_what_is_supported() {
        let resolver = EnvSecretResolver::with_map(std::collections::HashMap::new());
        let mut row = info("MQTT", "h", "env:X", None);
        row.adapter = Some("unknown-adapter".to_owned());
        let outcome = probe(&row, &resolver, &InternalHosts::NONE, None).await;
        assert!(!outcome.supported);
        assert!(!outcome.message.contains("Supported today"));
        assert!(!outcome.message.contains("PostgreSQL"));
    }

    /// `SRC-84`: with no adapter the connector has no saved settings, which
    /// is not the same as a type this build cannot test.
    #[tokio::test]
    async fn a_business_app_with_no_saved_settings_is_told_to_save_them() {
        let resolver = EnvSecretResolver::with_map(std::collections::HashMap::new());
        let outcome = probe(
            &info("Zendesk", "h", "env:X", None),
            &resolver,
            &InternalHosts::NONE,
            None,
        )
        .await;
        assert!(!outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
        assert_eq!(
            outcome.message,
            "This connector has no saved connection settings to test. Save its connection \
             settings, then test again."
        );
    }

    #[tokio::test]
    async fn s3_missing_secondary_secret_ref_is_misconfigured() {
        let resolver = EnvSecretResolver::with_map(std::collections::HashMap::new());
        let outcome = probe(
            &info("Object storage", "http://127.0.0.1:1|bucket", "env:X", None),
            &resolver,
            &InternalHosts::ALL,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
    }

    #[tokio::test]
    async fn s3_unreachable_endpoint_reports_real_elapsed_time_and_failure() {
        let mut map = std::collections::HashMap::new();
        map.insert("AK".to_owned(), "ak".to_owned());
        map.insert("SK".to_owned(), "sk".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe(
            &info(
                "Object storage",
                "http://127.0.0.1:1|bucket",
                "env:AK",
                Some("env:SK"),
            ),
            &resolver,
            &InternalHosts::ALL,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_some());
    }

    /// Blocker 2 for the S3 probe: a loopback endpoint is blocked before
    /// any HTTP request is made.
    #[tokio::test]
    async fn s3_loopback_endpoint_is_blocked_by_default() {
        let mut map = std::collections::HashMap::new();
        map.insert("AK".to_owned(), "ak".to_owned());
        map.insert("SK".to_owned(), "sk".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe(
            &info(
                "Object storage",
                "http://127.0.0.1:1|bucket",
                "env:AK",
                Some("env:SK"),
            ),
            &resolver,
            &InternalHosts::NONE,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
        assert_eq!(outcome.message, INTERNAL_ADDRESS_REFUSED);
    }

    /// A link-local address (169.254/16 — cloud metadata service range)
    /// must be blocked too, not just RFC1918/loopback.
    #[tokio::test]
    async fn s3_link_local_metadata_endpoint_is_blocked_by_default() {
        let mut map = std::collections::HashMap::new();
        map.insert("AK".to_owned(), "ak".to_owned());
        map.insert("SK".to_owned(), "sk".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe(
            &info(
                "Object storage",
                "http://169.254.169.254|bucket",
                "env:AK",
                Some("env:SK"),
            ),
            &resolver,
            &InternalHosts::NONE,
            None,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
    }

    /// A `files` row the way the wizard stores it: `host` is the bucket name
    /// and the endpoint lives in `dial` (`SRC-6` F1).
    fn files_info(host: &str, dial: serde_json::Value) -> ConnectorDialInfo {
        ConnectorDialInfo {
            kind: "Object storage".to_owned(),
            host: host.to_owned(),
            secret_ref: "env:AK".to_owned(),
            secret_ref_secondary: Some("env:SK".to_owned()),
            adapter: Some("files".to_owned()),
            dial,
        }
    }

    fn s3_keys() -> EnvSecretResolver {
        let mut map = std::collections::HashMap::new();
        map.insert("AK".to_owned(), "ak".to_owned());
        map.insert("SK".to_owned(), "sk".to_owned());
        EnvSecretResolver::with_map(map)
    }

    /// `SRC-6` F1: the bucket-name `host` the wizard writes is not parsed;
    /// the dial's endpoint is dialled, so the failure is a real one.
    #[tokio::test]
    async fn files_connector_is_tested_at_its_dial_endpoint_not_its_host() {
        let outcome = probe(
            &files_info(
                "my-bucket",
                serde_json::json!({
                    "protocol": "s3", "endpoint": "http://127.0.0.1:1",
                    "bucket": "my-bucket", "format": "csv"
                }),
            ),
            &s3_keys(),
            &InternalHosts::ALL,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_some(), "{}", outcome.message);
        assert!(!outcome.message.contains("must be shaped"));
    }

    /// `SRC-6` F2: `set_credential` and `ingest_spec_put` probe a candidate
    /// built with the request's new dial; the new endpoint is what is tested,
    /// even when `host` still names an old one.
    #[tokio::test]
    async fn files_candidate_with_a_new_dial_endpoint_is_dialled_there_not_at_host() {
        let outcome = probe(
            &files_info(
                "http://169.254.169.254|old-bucket",
                serde_json::json!({
                    "protocol": "s3", "endpoint": "http://127.0.0.1:1",
                    "bucket": "new-bucket", "format": "csv"
                }),
            ),
            &s3_keys(),
            &InternalHosts::ALL,
            None,
        )
        .await;
        // The old host would have been refused with no latency; the dial's
        // unreachable endpoint was attempted and timed.
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_some(), "{}", outcome.message);
    }

    #[tokio::test]
    async fn files_dial_loopback_endpoint_is_blocked_by_default() {
        let outcome = probe(
            &files_info(
                "my-bucket",
                serde_json::json!({
                    "protocol": "s3", "endpoint": "http://127.0.0.1:1",
                    "bucket": "my-bucket", "format": "csv"
                }),
            ),
            &s3_keys(),
            &InternalHosts::NONE,
            None,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
        assert_eq!(outcome.message, INTERNAL_ADDRESS_REFUSED);
    }

    #[tokio::test]
    async fn files_dial_without_an_endpoint_is_unsupported_with_no_latency() {
        let outcome = probe(
            &files_info(
                "my-bucket",
                serde_json::json!({"protocol": "s3", "bucket": "my-bucket", "format": "csv"}),
            ),
            &s3_keys(),
            &InternalHosts::ALL,
            None,
        )
        .await;
        assert!(!outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
        assert!(outcome.message.contains("no endpoint"));
    }

    #[tokio::test]
    async fn files_dial_with_the_sftp_protocol_is_unsupported_with_no_latency() {
        let outcome = probe(
            &files_info(
                "my-bucket",
                serde_json::json!({
                    "protocol": "sftp", "endpoint": "http://127.0.0.1:1",
                    "bucket": "/", "format": "csv"
                }),
            ),
            &s3_keys(),
            &InternalHosts::ALL,
            None,
        )
        .await;
        assert!(!outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
        assert!(outcome.message.contains("SFTP connector type"));
    }

    #[tokio::test]
    async fn files_connector_with_an_invalid_dial_is_misconfigured() {
        let outcome = probe(
            &files_info("my-bucket", serde_json::json!({})),
            &s3_keys(),
            &InternalHosts::ALL,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
        assert!(outcome.message.contains("dial is invalid"));
    }

    /// QA `LH-SEC-15-07` (`SEC-99`): the refusal a person sees is one fixed
    /// sentence that names no address, no host and no operator setting. It
    /// used to name `CONNECTOR_PROBE_ALLOWED_CIDRS` / `..._INTERNAL_HOSTS`,
    /// which only told the caller which knobs exist; the same detail is
    /// logged for the operator instead.
    ///
    /// `SEC-25` (c) still holds: the sentence reads with single spaces.
    #[test]
    fn the_internal_address_refusal_is_one_fixed_sentence_with_no_address_or_setting() {
        let err = check_addrs("db.internal", vec![sock("10.0.0.5")], &InternalHosts::NONE)
            .expect_err("a RFC1918 address must be refused");
        assert_eq!(
            err,
            "This address is internal and connection tests to it are blocked. Ask your operator \
             if it should be allowed."
        );
        assert_eq!(err, INTERNAL_ADDRESS_REFUSED);
        for leaked in [
            "CONNECTOR_PROBE",
            "private/internal",
            "10.0.0.5",
            "db.internal",
        ] {
            assert!(!err.contains(leaked), "{leaked:?} leaked into {err:?}");
        }
    }

    #[test]
    fn is_blocked_ip_covers_every_documented_range() {
        let blocked = [
            "127.0.0.1",       // loopback
            "10.0.0.1",        // RFC1918
            "172.16.5.5",      // RFC1918
            "192.168.1.1",     // RFC1918
            "169.254.169.254", // link-local / cloud metadata
            "0.0.0.0",         // unspecified
            "::1",             // IPv6 loopback
            "fc00::1",         // IPv6 unique-local
            "fe80::1",         // IPv6 link-local
            "::ffff:10.0.0.1", // IPv4-mapped IPv6, private
            // SEC-15 additions (see `is_blocked_ip`'s doc comment):
            "0.1.2.3",                // rest of 0/8, "this network"
            "100.64.0.1",             // carrier-grade NAT, low edge
            "100.127.255.254",        // carrier-grade NAT, high edge
            "224.0.0.1",              // IPv4 multicast
            "239.255.255.250",        // IPv4 multicast, high end
            "240.0.0.1",              // reserved
            "255.255.255.255",        // broadcast
            "ff02::1",                // IPv6 multicast
            "fec0::1",                // IPv6 site-local
            "::ffff:127.0.0.1",       // IPv4-mapped loopback
            "::ffff:169.254.169.254", // IPv4-mapped metadata address
            "::ffff:100.64.0.1",      // IPv4-mapped carrier-grade NAT
            "::10.0.0.1",             // IPv4-compatible, private
            "64:ff9b::a00:1",         // NAT64 well-known prefix wrapping 10.0.0.1
            "64:ff9b::7f00:1",        // NAT64 wrapping 127.0.0.1
        ];
        for ip in blocked {
            let addr: IpAddr = ip.parse().unwrap();
            assert!(is_blocked_ip(&addr), "{ip} should be blocked");
        }

        let allowed = [
            "8.8.8.8",
            "1.1.1.1",
            "2606:4700:4700::1111", // Cloudflare public IPv6
            // Just outside the ranges added by SEC-15.
            "100.63.255.255",
            "100.128.0.1",
            "223.255.255.255",
            "1.0.0.1",
            "64:ff9b::808:808", // NAT64 wrapping 8.8.8.8
            "::ffff:8.8.8.8",
        ];
        for ip in allowed {
            let addr: IpAddr = ip.parse().unwrap();
            assert!(!is_blocked_ip(&addr), "{ip} should not be blocked");
        }
    }

    /// Blocker 2's core requirement: the check must apply to the RESOLVED
    /// address, not the literal `host` string — a hostname that resolves
    /// to a blocked address is blocked exactly like the literal address
    /// would be, so pointing DNS at an innocuous-looking name cannot
    /// bypass the filter.
    #[tokio::test]
    async fn resolve_checked_blocks_a_hostname_that_resolves_to_loopback() {
        let err = resolve_checked("localhost", 1, &InternalHosts::NONE)
            .await
            .unwrap_err();
        assert_eq!(err, INTERNAL_ADDRESS_REFUSED);
    }

    #[tokio::test]
    async fn resolve_checked_allows_a_hostname_when_internal_hosts_allowed() {
        resolve_checked("localhost", 1, &InternalHosts::ALL)
            .await
            .expect("allowing every internal host must let a loopback-resolving host through");
    }

    /// QA `LH-SEC-15-07` (`SEC-99`): every internal literal form reaches the
    /// address guard and is refused THERE — the one fixed sentence, not "not
    /// a valid hostname" (the old shape rule) and not "could not resolve"
    /// (brackets handed to a resolver). A public IPv6 literal is approved:
    /// the guard, not the shape rule, decides what is internal.
    #[tokio::test]
    async fn resolve_checked_refuses_every_internal_ip_literal_form() {
        for host in [
            "::1",                    // IPv6 loopback
            "fe80::1",                // IPv6 link-local
            "fc00::1",                // IPv6 unique-local
            "::ffff:127.0.0.1",       // IPv4-mapped IPv6 loopback
            "::ffff:169.254.169.254", // IPv4-mapped cloud metadata
            "2130706433",             // 127.0.0.1 written in decimal
        ] {
            let err = resolve_checked(host, 1, &InternalHosts::NONE)
                .await
                .unwrap_err();
            assert_eq!(err, INTERNAL_ADDRESS_REFUSED, "{host}");
        }
        resolve_checked("2001:db8::1", 1, &InternalHosts::NONE)
            .await
            .expect("a public IPv6 literal must be approved by the guard");
    }

    /// QA `LH-SEC-15-07` (`SEC-99`): a bracketed IPv6 URL host is URL syntax,
    /// not a resolver input. The splitter returns the bare address and
    /// `url_names_target` compares it with the URL's own bracketed form.
    #[test]
    fn an_ipv6_url_host_is_split_to_its_bare_address() {
        assert_eq!(
            parse_endpoint_host_port("http://[::1]:8080/health"),
            Some(("::1", 8080))
        );
        assert_eq!(
            parse_endpoint_host_port("https://[2001:db8::1]/"),
            Some(("2001:db8::1", 443))
        );
        assert_eq!(parse_endpoint_host_port("http://[::1]"), Some(("::1", 80)));
        assert!(url_names_target("http://[::1]:8080/", "::1", 8080));
        assert!(!url_names_target("http://[::1]:8080/", "2001:db8::1", 8080));
        // A bracket that never closes is not a host this splitter understands.
        assert_eq!(parse_endpoint_host_port("http://[::1:8080/"), None);
    }

    /// QA `LH-SEC-15-07` (`SEC-99`): the product path that produced the
    /// finding — a REST base URL with `[::1]` — is refused by the guard with
    /// its own sentence, not reported as an unresolvable host.
    #[tokio::test]
    async fn probe_rest_refuses_a_bracketed_ipv6_loopback_by_the_guard() {
        let dial = RestDial {
            base_url: "http://[::1]:8080/v1".to_owned(),
            auth: RestAuth::Bearer,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        };
        let outcome = probe_rest(
            &dial,
            "env:UNUSED",
            None,
            &PanicIfCalledResolver,
            &InternalHosts::NONE,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
        assert_eq!(outcome.message, INTERNAL_ADDRESS_REFUSED);
    }

    /// QA `LH-SEC-15-07` (`SEC-99`): a bare IPv6 loopback in a `sql` dial's
    /// `host` field used to be rejected by `validate_hostname` before the
    /// probe ran; it now parses and is refused by the guard, before the
    /// credential is resolved.
    #[tokio::test]
    async fn probe_postgres_refuses_a_bare_ipv6_loopback_by_the_guard() {
        let outcome = probe(
            &wizard_postgres_info("::1", 5432, "env:UNUSED"),
            &PanicIfCalledResolver,
            &InternalHosts::NONE,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
        assert_eq!(outcome.message, INTERNAL_ADDRESS_REFUSED);
    }

    /// QA `LH-SEC-15-02` (`SEC-99`): an `api_key` header name that is not an
    /// HTTP token is refused as a misconfiguration before any credential is
    /// resolved or client built. A row stored before the save-time check
    /// existed still took the old path and reported "connection failed" at
    /// 0 ms with no connection made.
    #[tokio::test]
    async fn probe_rest_refuses_an_invalid_api_key_header_name_before_dialing() {
        let dial = RestDial {
            // Numeric TEST-NET-3 address: the address guard approves it with
            // no DNS and nothing is dialled.
            base_url: "http://203.0.113.10/v1".to_owned(),
            auth: RestAuth::ApiKey {
                header: "bad header".to_owned(),
            },
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        };
        let outcome = probe_rest(
            &dial,
            "env:UNUSED",
            None,
            &PanicIfCalledResolver,
            &InternalHosts::ALL,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
        assert!(
            outcome
                .message
                .contains(lakehouse_store::ingest_spec::REST_API_KEY_HEADER_REFUSED),
            "{}",
            outcome.message
        );
    }

    /// `CONNECTOR_PROBE_ALLOWED_CIDRS`: a listed private network is
    /// reachable and an unlisted one is not. The refusal itself names
    /// neither switch (`SEC-99`); those go to the log and the docs.
    /// IP literals, so no DNS is involved.
    #[tokio::test]
    async fn resolve_checked_allows_only_an_allowlisted_private_network() {
        let lan = InternalHosts {
            allow_all: false,
            allowed: crate::internal_hosts::parse_cidrs("192.168.18.0/24").unwrap(),
        };
        resolve_checked("192.168.18.205", 1, &lan)
            .await
            .expect("an address inside the listed network is reachable");

        let err = resolve_checked("10.0.0.5", 1, &lan).await.unwrap_err();
        assert_eq!(err, INTERNAL_ADDRESS_REFUSED);
    }

    /// Listing loopback does not open it: only allowing every internal
    /// host does.
    #[tokio::test]
    async fn resolve_checked_never_lets_the_allowlist_open_loopback() {
        let listed = InternalHosts {
            allow_all: false,
            allowed: crate::internal_hosts::parse_cidrs("127.0.0.0/8").unwrap(),
        };
        assert!(resolve_checked("127.0.0.1", 1, &listed).await.is_err());
    }

    fn sock(ip: &str) -> std::net::SocketAddr {
        std::net::SocketAddr::new(ip.parse().unwrap(), 5432)
    }

    /// SEC-15 (K1): a name with one public and one internal address is
    /// refused as a whole, whichever order the resolver returned them in.
    #[test]
    fn check_addrs_refuses_a_mixed_answer_in_either_order() {
        for addrs in [
            vec![sock("93.184.216.34"), sock("10.0.0.5")],
            vec![sock("10.0.0.5"), sock("93.184.216.34")],
        ] {
            let err = check_addrs("db.example.com", addrs, &InternalHosts::NONE).unwrap_err();
            // `SEC-99`: the refusal names no host and no address at all.
            assert_eq!(err, INTERNAL_ADDRESS_REFUSED);
        }
    }

    /// SEC-15 (K1): an all-public answer is approved whole, in resolver
    /// order, and `primary` is the first.
    #[test]
    fn check_addrs_approves_every_public_address_and_keeps_the_resolver_order() {
        let approved = check_addrs(
            "db.example.com",
            vec![sock("93.184.216.34"), sock("2606:2800:220:1::1")],
            &InternalHosts::NONE,
        )
        .unwrap();
        assert_eq!(approved.primary(), sock("93.184.216.34"));
        assert_eq!(approved.all().len(), 2);
        assert_eq!(approved.primary_host(), "93.184.216.34");
    }

    /// SEC-15 (K1): an allow-listed network approves an internal address;
    /// a mixed answer is still refused when ONE address is outside the list.
    #[test]
    fn check_addrs_honours_the_allow_list_and_allow_all() {
        let lan = InternalHosts {
            allow_all: false,
            allowed: crate::internal_hosts::parse_cidrs("192.168.18.0/24").unwrap(),
        };
        assert!(check_addrs("db.lan", vec![sock("192.168.18.7")], &lan).is_ok());
        assert!(
            check_addrs(
                "db.lan",
                vec![sock("192.168.18.7"), sock("192.168.19.7")],
                &lan
            )
            .is_err()
        );
        assert!(check_addrs("db.lan", vec![sock("127.0.0.1")], &InternalHosts::ALL).is_ok());
    }

    #[test]
    fn check_addrs_refuses_an_empty_answer() {
        let err = check_addrs("db.example.com", Vec::new(), &InternalHosts::ALL).unwrap_err();
        assert!(err.contains("did not resolve to any address"), "{err}");
    }

    /// SEC-15 (K1): a name that does not resolve is refused with a fixed
    /// sentence carrying the caller's own host and nothing from the
    /// resolver. `.invalid` is reserved (RFC 6761) and never resolves.
    #[tokio::test]
    async fn resolve_checked_reports_an_unresolvable_name_without_resolver_text() {
        let err = resolve_checked("no-such-host.invalid", 5432, &InternalHosts::NONE)
            .await
            .unwrap_err();
        assert_eq!(err, "could not resolve host \"no-such-host.invalid\"");
    }

    /// SEC-15 (K1): the refusal of a blocked literal names the caller's
    /// host and no address (the host IS the literal here, so the check is
    /// that nothing beyond the host string and the fixed advice appears).
    #[tokio::test]
    async fn resolve_checked_refusal_for_a_name_that_resolves_internally_contains_no_address() {
        let err = resolve_checked("localhost", 1, &InternalHosts::NONE)
            .await
            .unwrap_err();
        for resolved in ["127.0.0.1", "::1"] {
            assert!(!err.contains(resolved), "{err}");
        }
    }

    /// SEC-15 (K1): `resolve_checked` hands back the address it approved.
    #[tokio::test]
    async fn resolve_checked_returns_the_approved_address() {
        let approved = resolve_checked("127.0.0.1", 4242, &InternalHosts::ALL)
            .await
            .unwrap();
        assert_eq!(approved.primary(), sock_with_port("127.0.0.1", 4242));
        assert_eq!(approved.primary_host(), "127.0.0.1");
    }

    fn sock_with_port(ip: &str, port: u16) -> std::net::SocketAddr {
        std::net::SocketAddr::new(ip.parse().unwrap(), port)
    }

    // -- SEC-15 K2/K3: the dial goes to the approved address; no redirects --

    fn approved_for(addr: std::net::SocketAddr, host: &str) -> Approved {
        check_addrs(host, vec![addr], &InternalHosts::ALL).unwrap()
    }

    /// SEC-15 (K2): the `PostgreSQL` and `MySQL` options carry the approved
    /// address and port, not the name the connector was configured with.
    #[test]
    fn sql_connect_options_dial_the_approved_address_not_the_name() {
        let approved = approved_for(sock_with_port("192.0.2.9", 6543), "db.example.com");
        let pg = pg_connect_options(&approved, "u", "p", "d", None);
        assert_eq!(pg.get_host(), "192.0.2.9");
        assert_eq!(pg.get_port(), 6543);
        let mysql = mysql_connect_options(&approved, "u", "p", "d");
        assert_eq!(mysql.get_host(), "192.0.2.9");
        assert_eq!(mysql.get_port(), 6543);
    }

    /// `SEC-14` part B (E3, D5): a SQL Server dial always requires
    /// encryption, and verifies the CA when one is configured. tiberius
    /// exposes no getter for either (`Config`'s fields are crate-private),
    /// so both are read through its `Debug` -- `encryption: Required`,
    /// `bypass: true` for the accept-anything posture, and the
    /// `File("<path>")` an extra CA is recorded as.
    #[test]
    fn mssql_tls_requires_encryption_and_uses_the_ca_when_set() {
        let mut without_ca = tiberius::Config::new();
        apply_mssql_tls(&mut without_ca, None);
        let without_ca = format!("{without_ca:?}");
        assert!(
            without_ca.contains("encryption: Required"),
            "encryption must be required, never optional: {without_ca}"
        );
        assert!(
            without_ca.contains("bypass: true"),
            "with no CA the certificate is taken as-is (D5's require): {without_ca}"
        );
        assert!(
            !without_ca.contains("VerifyCa") && !without_ca.contains("VerifyFull"),
            "the bypass posture must not claim to verify: {without_ca}"
        );

        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, b"-----BEGIN CERTIFICATE-----\n").unwrap();
        let mut with_ca = tiberius::Config::new();
        apply_mssql_tls(&mut with_ca, Some(ca.as_path()));
        let with_ca = format!("{with_ca:?}");
        assert!(
            with_ca.contains("encryption: Required"),
            "a CA must not change the encryption level: {with_ca}"
        );
        assert!(
            with_ca.contains(&format!("File({:?})", ca.to_str().unwrap())),
            "the CA file must be attached to the config: {with_ca}"
        );
        assert!(
            !with_ca.contains("bypass: true"),
            "with a CA the chain is verified, not bypassed: {with_ca}"
        );
    }

    /// `SEC-14` part B (E1, D5): the sqlx `PostgreSQL` TLS mode is `Require`
    /// with no CA -- never `Prefer`, which falls back to plaintext, and never
    /// `Disable` -- and `VerifyCa` with that CA attached when
    /// `CONNECTOR_TLS_CA_FILE` is set.
    ///
    /// sqlx 0.8's `PgSslMode` is `Copy + Debug` but not `PartialEq`, and
    /// `ssl_root_cert` has no getter, so both are read through the options'
    /// `Debug`: the variant names and the `File("<path>")` it prints.
    #[test]
    fn pg_tls_mode_is_require_without_a_ca_and_verify_ca_with_one() {
        let approved = approved_for(sock_with_port("192.0.2.9", 5432), "db.example.com");

        let without = format!("{:?}", pg_connect_options(&approved, "u", "p", "d", None));
        assert!(
            without.contains("Require"),
            "with no CA a dial must still require TLS: {without}"
        );
        assert!(
            !without.contains("Prefer") && !without.contains("Disable"),
            "the mode must never be one that falls back to plaintext: {without}"
        );

        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, b"-----BEGIN CERTIFICATE-----\n").unwrap();
        let with = format!(
            "{:?}",
            pg_connect_options(&approved, "u", "p", "d", Some(ca.as_path()))
        );
        assert!(
            with.contains("VerifyCa"),
            "with a CA a dial must verify the chain: {with}"
        );
        assert!(
            with.contains(ca.to_str().unwrap()),
            "the CA file must be attached to the options: {with}"
        );
    }

    /// SEC-15 (K2): the `tiberius` socket goes to the approved address. The
    /// name given for the check does not resolve at all (`.invalid`), so a
    /// connection can only arrive if the dial used the address.
    #[tokio::test]
    async fn connect_pinned_dials_the_approved_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let approved = approved_for(listener.local_addr().unwrap(), "mssql.invalid");
        let (accepted, connected) = tokio::join!(listener.accept(), connect_pinned(&approved));
        accepted.unwrap();
        connected.unwrap();
    }

    /// SEC-15 (K2): the REST client reaches a server through a name that
    /// resolves nowhere, because the name is pinned to the approved address;
    /// an unpinned client cannot (the control).
    #[tokio::test]
    async fn pinned_http_client_dials_the_approved_address_not_the_name() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let addr = *server.address();
        let url = format!("http://pinned-rest.invalid:{}/", addr.port());
        assert!(
            reqwest::Client::new().get(&url).send().await.is_err(),
            "control: the name must not resolve without the pin"
        );
        let approved = approved_for(addr, "pinned-rest.invalid");
        let client =
            pinned_http_client(&url, "pinned-rest.invalid", addr.port(), &approved).unwrap();
        let response = client.get(&url).send().await.unwrap();
        assert!(response.status().is_success());
    }

    /// SEC-15 (K2): a URL the client would read as another host than the
    /// one that was checked is refused instead of dialled.
    #[test]
    fn pinned_http_client_refuses_a_url_that_names_another_host() {
        let approved = approved_for(sock_with_port("93.184.216.34", 80), "example.com");
        for url in [
            "http://example.com@10.0.0.1/",
            "http://other.example.org/",
            "http://example.com:81/",
            "not a url",
        ] {
            assert!(
                pinned_http_client(url, "example.com", 80, &approved).is_err(),
                "{url} must be refused"
            );
        }
        assert!(
            pinned_http_client("http://example.com/path?q=1", "example.com", 80, &approved).is_ok()
        );
    }

    /// SEC-15 (K3): a redirect is reported as one and the second request is
    /// never made; the message carries neither the `Location` nor its address.
    #[tokio::test]
    async fn probe_rest_reports_a_redirect_and_never_follows_it() {
        let target = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&target)
            .await;
        let origin = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/internal", target.uri())),
            )
            .mount(&origin)
            .await;
        let dial = RestDial {
            base_url: origin.uri(),
            auth: RestAuth::Bearer,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        };
        let mut map = std::collections::HashMap::new();
        map.insert("REST_TEST_TOKEN".to_owned(), "irrelevant".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe_rest(
            &dial,
            "env:REST_TEST_TOKEN",
            None,
            &resolver,
            &InternalHosts::ALL,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.supported);
        assert!(outcome.message.contains("redirect"), "{}", outcome.message);
        assert!(outcome.message.contains("302"), "{}", outcome.message);
        assert!(
            !outcome
                .message
                .contains(&target.address().port().to_string()),
            "the Location must not be echoed: {}",
            outcome.message
        );
        assert_eq!(
            target.received_requests().await.unwrap().len(),
            0,
            "the redirect target must never be requested"
        );
    }

    fn empty_bucket_listing() -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200)
            .insert_header("Content-Type", "application/xml")
            .set_body_string(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <ListBucketResult><Name>bucket</Name><KeyCount>0</KeyCount>\
                 <IsTruncated>false</IsTruncated></ListBucketResult>",
            )
    }

    /// SEC-15 (K2): the S3 client reaches a server through a name that
    /// resolves nowhere.
    #[tokio::test]
    async fn s3_client_dials_the_approved_address_not_the_name() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(empty_bucket_listing())
            .mount(&server)
            .await;
        let addr = *server.address();
        let endpoint = format!("http://pinned-s3.invalid:{}", addr.port());
        let approved = approved_for(addr, "pinned-s3.invalid");
        let client = s3_client(
            &endpoint,
            "bucket",
            "pinned-s3.invalid",
            &approved,
            "ak",
            "sk",
        )
        .unwrap();
        tokio::time::timeout(DIAL_TIMEOUT, client.list_with_delimiter(None))
            .await
            .expect("the listing must finish inside the dial bound")
            .expect("the pinned client must reach the stand-in server");
    }

    /// SEC-15 (K3, S3): a redirect from the S3 endpoint is not followed.
    #[tokio::test]
    async fn s3_client_does_not_follow_a_redirect() {
        let target = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(empty_bucket_listing())
            .mount(&target)
            .await;
        let origin = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/internal", target.uri())),
            )
            .mount(&origin)
            .await;
        let addr = *origin.address();
        let approved = approved_for(addr, "127.0.0.1");
        let client =
            s3_client(&origin.uri(), "bucket", "127.0.0.1", &approved, "ak", "sk").unwrap();
        let listed = tokio::time::timeout(DIAL_TIMEOUT, client.list_with_delimiter(None))
            .await
            .expect("the listing must finish inside the dial bound");
        assert!(listed.is_err(), "a redirect is not a successful listing");
        assert_eq!(
            target.received_requests().await.unwrap().len(),
            0,
            "the redirect target must never be requested"
        );
    }

    // -- WS3 item 13: probe_mysql/probe_mssql/probe_rest/probe_sheets --

    /// A resolver that panics if `resolve_dyn` is ever called — used to
    /// prove a blocked SSRF outcome never even reaches secret resolution,
    /// let alone a driver connection attempt.
    #[derive(Debug)]
    struct PanicIfCalledResolver;

    #[async_trait::async_trait]
    impl DynSecretResolver for PanicIfCalledResolver {
        async fn resolve_dyn(
            &self,
            _secret_ref: &str,
        ) -> Result<lakehouse_core::secret::SecretValue, lakehouse_core::secret::SecretError>
        {
            panic!(
                "resolve_checked must block an internal host BEFORE any secret is resolved, \
                 but resolve_dyn was called"
            );
        }
    }

    fn sql_dial(driver: SqlDriver, host: &str, port: u16) -> SqlDial {
        SqlDial {
            driver,
            host: host.to_owned(),
            port,
            database: "x".to_owned(),
            user: "u".to_owned(),
            ssl_mode: None,
            ssl_server_cert_dn: None,
        }
    }

    /// Mirrors `postgres_loopback_host_is_blocked_by_default`: a loopback
    /// host must be refused before `probe_mysql` ever touches
    /// `resolver`/a `MySqlConnection`.
    #[tokio::test]
    async fn probe_mysql_blocks_an_internal_host_before_dialing() {
        let dial = sql_dial(SqlDriver::Mysql, "127.0.0.1", 3306);
        let target = DialTarget::from(&dial);
        let outcome = probe_mysql(
            &target,
            "env:UNUSED",
            &PanicIfCalledResolver,
            &InternalHosts::NONE,
            "MySQL",
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.supported);
        assert!(
            outcome.latency_ms.is_none(),
            "a blocked host must never be dialed, so no latency exists"
        );
        assert_eq!(outcome.message, INTERNAL_ADDRESS_REFUSED);
    }

    /// `SRC-41` D19 (QA `LH-SRC-6-19`): a failed test of a `MariaDB` connector
    /// names `MariaDB`, and a `MySQL` one names `MySQL`. Fails if the call
    /// passes the constant `"MySQL"`.
    #[tokio::test]
    async fn a_mariadb_connectors_failed_test_names_mariadb_and_a_mysql_connectors_names_mysql() {
        let mut map = std::collections::HashMap::new();
        map.insert("PG_TEST_PASSWORD".to_owned(), "irrelevant".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let info = |kind: &str| ConnectorDialInfo {
            kind: kind.to_owned(),
            host: "127.0.0.1".to_owned(),
            secret_ref: "env:PG_TEST_PASSWORD".to_owned(),
            secret_ref_secondary: None,
            adapter: Some("sql".to_owned()),
            dial: serde_json::json!({
                "driver": "mysql", "host": "127.0.0.1", "port": 1,
                "database": "x", "user": "u",
            }),
        };

        let maria = probe(&info("MariaDB"), &resolver, &InternalHosts::ALL, None).await;
        assert!(
            maria.message.contains("MariaDB connection failed"),
            "{}",
            maria.message
        );
        assert!(!maria.message.contains("MySQL"), "{}", maria.message);

        let mysql = probe(&info("MySQL"), &resolver, &InternalHosts::ALL, None).await;
        assert!(
            mysql.message.contains("MySQL connection failed"),
            "{}",
            mysql.message
        );
    }

    /// The label is one of two constants, chosen by the type's exact name; the
    /// type's own text never reaches the sentence (`SRC-41` D19).
    #[test]
    fn the_label_is_one_of_two_constants() {
        assert_eq!(mysql_family_label("MariaDB"), "MariaDB");
        assert_eq!(mysql_family_label("MySQL"), "MySQL");
        assert_eq!(mysql_family_label("MySQL CDC"), "MySQL");
        assert_eq!(mysql_family_label("mariadb; x"), "MySQL");
    }

    /// A `sql`-adapter Postgres connector as the console wizard creates it:
    /// `host` is a BARE hostname (`hostFromDial`), and user/port/database
    /// live only in `dial`.
    fn wizard_postgres_info(host: &str, port: u16, secret_ref: &str) -> ConnectorDialInfo {
        ConnectorDialInfo {
            kind: "PostgreSQL".to_owned(),
            host: host.to_owned(),
            secret_ref: secret_ref.to_owned(),
            secret_ref_secondary: None,
            adapter: Some("sql".to_owned()),
            dial: serde_json::json!({
                "driver": "postgres",
                "host": host,
                "port": port,
                "database": "insurance_db",
                "user": "insurer",
            }),
        }
    }

    /// Regression: a wizard-created Postgres connector used to fail every
    /// test with "host must be shaped <user>@<host>:<port>/<database>",
    /// because `probe_dial` re-parsed `info.host` instead of using `dial`.
    /// It must now reach a real dial attempt against `dial`'s target.
    #[tokio::test]
    async fn wizard_postgres_connector_dials_from_its_dial_not_its_host() {
        let mut map = std::collections::HashMap::new();
        map.insert("PG_TEST_PASSWORD".to_owned(), "irrelevant".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe(
            &wizard_postgres_info("127.0.0.1", 1, "env:PG_TEST_PASSWORD"),
            &resolver,
            &InternalHosts::ALL,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(
            outcome.latency_ms.is_some(),
            "must reach a real dial attempt: {}",
            outcome.message
        );
        assert!(
            outcome.message.contains("PostgreSQL connection failed"),
            "{}",
            outcome.message
        );
        assert!(
            !outcome.message.contains("must be shaped"),
            "{}",
            outcome.message
        );
    }

    /// The dial-based Postgres path keeps the SSRF ordering: an internal
    /// host is refused before the credential is ever resolved.
    #[tokio::test]
    async fn wizard_postgres_connector_blocks_an_internal_host_before_resolving() {
        let outcome = probe(
            &wizard_postgres_info("127.0.0.1", 5432, "env:UNUSED"),
            &PanicIfCalledResolver,
            &InternalHosts::NONE,
            None,
        )
        .await;
        assert!(outcome.supported);
        assert!(!outcome.ok);
        assert!(outcome.latency_ms.is_none());
        assert_eq!(outcome.message, INTERNAL_ADDRESS_REFUSED);
    }

    /// Same property as above, for `probe_mssql` — proves the guard sits
    /// before `tiberius::Config`/`TcpStream::connect` too, not only before
    /// `sqlx`.
    #[tokio::test]
    async fn probe_mssql_blocks_an_internal_host_before_dialing() {
        let dial = sql_dial(SqlDriver::Mssql, "127.0.0.1", 1433);
        let target = DialTarget::from(&dial);
        let outcome = probe_mssql(
            &target,
            "env:UNUSED",
            &PanicIfCalledResolver,
            &InternalHosts::NONE,
            None,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.supported);
        assert!(outcome.latency_ms.is_none());
        assert_eq!(outcome.message, INTERNAL_ADDRESS_REFUSED);
    }

    /// Same property for `probe_rest` — the guard runs against
    /// `dial.base_url`'s own host/port before any header is built or
    /// request sent.
    #[tokio::test]
    async fn probe_rest_blocks_an_internal_host_before_dialing() {
        let dial = RestDial {
            base_url: "http://127.0.0.1:1".to_owned(),
            auth: RestAuth::Bearer,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        };
        let outcome = probe_rest(
            &dial,
            "env:UNUSED",
            None,
            &PanicIfCalledResolver,
            &InternalHosts::NONE,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.supported);
        assert!(outcome.latency_ms.is_none());
        assert_eq!(outcome.message, INTERNAL_ADDRESS_REFUSED);
    }

    #[tokio::test]
    async fn probe_rest_reports_ok_on_a_2xx_response() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let dial = RestDial {
            base_url: server.uri(),
            // RestAuth has no "no auth" variant (ADR 0013) -- Bearer is
            // the smallest variant that exercises the resolver, with the
            // resolved token unused by wiremock's unconditional 200 mock.
            auth: RestAuth::Bearer,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        };
        // InternalHosts::ALL -- wiremock's ephemeral server binds
        // loopback, and this test is about the 2xx-success path, not the
        // SSRF blocklist (covered separately above).
        let mut map = std::collections::HashMap::new();
        map.insert("REST_TEST_TOKEN".to_owned(), "irrelevant".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe_rest(
            &dial,
            "env:REST_TEST_TOKEN",
            None,
            &resolver,
            &InternalHosts::ALL,
        )
        .await;
        assert!(outcome.ok, "{}", outcome.message);
        assert!(outcome.supported);
        assert!(outcome.latency_ms.is_some());
    }

    #[tokio::test]
    async fn probe_rest_reports_the_status_code_never_the_body_on_a_4xx_response() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(403).set_body_string("secret upstream detail"),
            )
            .mount(&server)
            .await;
        let dial = RestDial {
            base_url: server.uri(),
            auth: RestAuth::Bearer,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        };
        let mut map = std::collections::HashMap::new();
        map.insert("REST_TEST_TOKEN".to_owned(), "irrelevant".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe_rest(
            &dial,
            "env:REST_TEST_TOKEN",
            None,
            &resolver,
            &InternalHosts::ALL,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.supported);
        assert!(outcome.message.contains("403"));
        assert!(
            !outcome.message.contains("secret upstream detail"),
            "the response body must never be echoed: {}",
            outcome.message
        );
    }

    /// `SRC-49` (1) (`TC-1712`): a declared endpoint is the one called, with
    /// the credential, and a wrong key on it fails the test where the base URL
    /// alone would have passed.
    #[tokio::test]
    async fn probe_rest_calls_the_first_declared_endpoint_with_the_key() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/orders"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer good-key",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/orders"))
            .respond_with(wiremock::ResponseTemplate::new(401))
            .with_priority(10)
            .mount(&server)
            .await;
        // The base URL answers anything: it is not the call that decides.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let dial = RestDial {
            base_url: server.uri(),
            auth: RestAuth::Bearer,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![lakehouse_store::ingest_spec::RestEndpoint {
                path: "/orders".to_owned(),
                records_path: None,
            }],
        };
        let mut good = std::collections::HashMap::new();
        good.insert("REST_TEST_TOKEN".to_owned(), "good-key".to_owned());
        let outcome = probe_rest(
            &dial,
            "env:REST_TEST_TOKEN",
            None,
            &EnvSecretResolver::with_map(good),
            &InternalHosts::ALL,
        )
        .await;
        assert!(outcome.ok, "{}", outcome.message);
        assert!(outcome.message.contains("first declared endpoint"));

        // A wrong key is refused by the endpoint, and the test says so.
        let mut wrong = std::collections::HashMap::new();
        wrong.insert("REST_TEST_TOKEN".to_owned(), "wrong-key".to_owned());
        let outcome = probe_rest(
            &dial,
            "env:REST_TEST_TOKEN",
            None,
            &EnvSecretResolver::with_map(wrong),
            &InternalHosts::ALL,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.supported);
        assert!(
            outcome
                .message
                .contains("refused the connector's credential")
        );
        assert!(outcome.message.contains("401"));
    }

    /// `SRC-49` (1): with no declared endpoint the base URL is called, and the
    /// success message says that only the base URL was checked.
    #[tokio::test]
    async fn probe_rest_with_no_endpoint_calls_the_base_url_and_says_so() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let dial = RestDial {
            base_url: server.uri(),
            auth: RestAuth::Bearer,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        };
        let mut map = std::collections::HashMap::new();
        map.insert("REST_TEST_TOKEN".to_owned(), "irrelevant".to_owned());
        let outcome = probe_rest(
            &dial,
            "env:REST_TEST_TOKEN",
            None,
            &EnvSecretResolver::with_map(map),
            &InternalHosts::ALL,
        )
        .await;
        assert!(outcome.ok, "{}", outcome.message);
        assert!(outcome.message.contains("Only the base URL was checked"));
    }

    /// `SRC-49` (1), `PR #859 review S3`: an endpoint path that would name
    /// another host is refused, and the message names the endpoint, not the
    /// base URL. Nothing is called.
    #[tokio::test]
    async fn probe_rest_names_the_endpoint_when_its_path_changes_the_host() {
        let server = wiremock::MockServer::start().await;
        let dial = RestDial {
            base_url: server.uri(),
            auth: RestAuth::Bearer,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![lakehouse_store::ingest_spec::RestEndpoint {
                path: "@other.example/x".to_owned(),
                records_path: None,
            }],
        };
        let mut map = std::collections::HashMap::new();
        map.insert("REST_TEST_TOKEN".to_owned(), "irrelevant".to_owned());
        let outcome = probe_rest(
            &dial,
            "env:REST_TEST_TOKEN",
            None,
            &EnvSecretResolver::with_map(map),
            &InternalHosts::ALL,
        )
        .await;
        assert!(!outcome.ok);
        assert!(
            outcome.message.contains("declared endpoint"),
            "{}",
            outcome.message
        );
        assert!(!outcome.message.contains("baseUrl"), "{}", outcome.message);
        assert!(
            !outcome.message.contains("other.example"),
            "{}",
            outcome.message
        );
        assert!(
            server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
        );
    }

    /// `SRC-49` (1): a redirect from a declared endpoint still fails, and is
    /// not followed.
    #[tokio::test]
    async fn probe_rest_still_fails_on_a_redirect_from_a_declared_endpoint() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/orders"))
            .respond_with(
                wiremock::ResponseTemplate::new(302).insert_header("location", "http://elsewhere/"),
            )
            .mount(&server)
            .await;
        let dial = RestDial {
            base_url: server.uri(),
            auth: RestAuth::Bearer,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![lakehouse_store::ingest_spec::RestEndpoint {
                path: "/orders".to_owned(),
                records_path: None,
            }],
        };
        let mut map = std::collections::HashMap::new();
        map.insert("REST_TEST_TOKEN".to_owned(), "irrelevant".to_owned());
        let outcome = probe_rest(
            &dial,
            "env:REST_TEST_TOKEN",
            None,
            &EnvSecretResolver::with_map(map),
            &InternalHosts::ALL,
        )
        .await;
        assert!(!outcome.ok);
        assert!(outcome.message.contains("redirect"), "{}", outcome.message);
        assert!(
            !outcome.message.contains("elsewhere"),
            "{}",
            outcome.message
        );
    }

    /// Basic auth sends the username (primary) and password (secondary)
    /// as one standard `Authorization: Basic base64(user:pass)` header --
    /// the header the Dagster adapter sends at ingest time.
    #[tokio::test]
    async fn probe_rest_basic_auth_sends_the_username_and_password_pair() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::header(
                "authorization",
                "Basic dXNlcjpwYXNz",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let dial = RestDial {
            base_url: server.uri(),
            auth: RestAuth::Basic,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        };
        let mut map = std::collections::HashMap::new();
        map.insert("REST_TEST_USERNAME".to_owned(), "user".to_owned());
        map.insert("REST_TEST_PASSWORD".to_owned(), "pass".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe_rest(
            &dial,
            "env:REST_TEST_USERNAME",
            Some("env:REST_TEST_PASSWORD"),
            &resolver,
            &InternalHosts::ALL,
        )
        .await;
        assert!(outcome.ok, "{}", outcome.message);
    }

    // ── SRC-12 part C: the connection test performs the OAuth token request ──

    const OAUTH_GATE: OAuthSettings = OAuthSettings { allow_http: true };

    fn oauth_code_dial(server: &wiremock::MockServer) -> RestDial {
        RestDial {
            base_url: format!("{}/api", server.uri()),
            auth: RestAuth::Oauth2AuthorizationCode {
                client_id: "app-1".to_owned(),
                authorize_url: format!("{}/authorize", server.uri()),
                token_url: format!("{}/token", server.uri()),
                revocation_url: None,
                scopes: vec![],
            },
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        }
    }

    fn oauth_secrets(refresh_token: bool) -> EnvSecretResolver {
        let mut map = std::collections::HashMap::new();
        map.insert(
            "OAUTH_CLIENT_SECRET".to_owned(),
            "client-secret-1".to_owned(),
        );
        if refresh_token {
            map.insert("OAUTH_REFRESH_TOKEN".to_owned(), "refresh-1".to_owned());
        }
        EnvSecretResolver::with_map(map)
    }

    async fn token_endpoint(
        server: &wiremock::MockServer,
        response: wiremock::ResponseTemplate,
        expected_calls: u64,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/token"))
            .respond_with(response)
            .expect(expected_calls)
            .mount(server)
            .await;
    }

    async fn api_endpoint(server: &wiremock::MockServer, bearer: &str, status: u16) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/api"))
            .and(wiremock::matchers::header(
                "authorization",
                format!("Bearer {bearer}").as_str(),
            ))
            .respond_with(wiremock::ResponseTemplate::new(status))
            .mount(server)
            .await;
    }

    async fn probe_code(
        server: &wiremock::MockServer,
        resolver: &EnvSecretResolver,
        secondary: Option<&str>,
        settings: OAuthSettings,
    ) -> Outcome {
        probe_rest_with(
            &oauth_code_dial(server),
            "env:OAUTH_CLIENT_SECRET",
            secondary,
            resolver,
            &InternalHosts::ALL,
            settings,
        )
        .await
    }

    #[tokio::test]
    async fn probe_rest_authorization_code_refreshes_then_calls_the_api_and_hands_back_a_rotated_token()
     {
        let server = wiremock::MockServer::start().await;
        token_endpoint(
            &server,
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "access-1", "refresh_token": "refresh-2"
            })),
            1,
        )
        .await;
        api_endpoint(&server, "access-1", 200).await;
        let outcome = probe_code(
            &server,
            &oauth_secrets(true),
            Some("env:OAUTH_REFRESH_TOKEN"),
            OAUTH_GATE,
        )
        .await;
        assert!(outcome.ok, "{}", outcome.message);
        // The provider retired refresh-1; the caller must store this one.
        assert_eq!(
            outcome
                .rotated_refresh_token
                .as_ref()
                .map(SecretValue::expose_secret),
            Some("refresh-2")
        );
        let token_request = &server.received_requests().await.unwrap()[0];
        let body = String::from_utf8_lossy(&token_request.body).into_owned();
        assert!(body.contains("grant_type=refresh_token"), "{body}");
        assert!(body.contains("refresh_token=refresh-1"), "{body}");
        assert!(body.contains("client_id=app-1"), "{body}");
        assert!(!outcome.message.contains("access-1") && !outcome.message.contains("refresh-"));
    }

    #[tokio::test]
    async fn probe_rest_authorization_code_keeps_a_rotated_token_when_the_api_rejects_the_call() {
        let server = wiremock::MockServer::start().await;
        token_endpoint(
            &server,
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "access-1", "refresh_token": "refresh-2"
            })),
            1,
        )
        .await;
        api_endpoint(&server, "access-1", 401).await;
        let outcome = probe_code(
            &server,
            &oauth_secrets(true),
            Some("env:OAUTH_REFRESH_TOKEN"),
            OAUTH_GATE,
        )
        .await;
        assert!(outcome.supported && !outcome.ok);
        assert!(
            outcome.rotated_refresh_token.is_some(),
            "a failed call must not lose the provider's new refresh token"
        );
    }

    #[tokio::test]
    async fn probe_rest_authorization_code_without_a_refresh_token_is_not_testable_and_dials_nothing()
     {
        let server = wiremock::MockServer::start().await;
        token_endpoint(&server, wiremock::ResponseTemplate::new(500), 0).await;
        // No secondary slot value, and a secondary that names nothing.
        for secondary in [None, Some("env:OAUTH_REFRESH_TOKEN")] {
            let outcome = probe_code(&server, &oauth_secrets(false), secondary, OAUTH_GATE).await;
            assert!(!outcome.supported && !outcome.ok, "{}", outcome.message);
            assert!(outcome.message.contains("signed in"), "{}", outcome.message);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn probe_rest_authorization_code_refused_refresh_is_a_failure_without_the_providers_words()
     {
        let server = wiremock::MockServer::start().await;
        token_endpoint(
            &server,
            wiremock::ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant", "error_description": "PROVIDER-WORDS"
            })),
            1,
        )
        .await;
        let outcome = probe_code(
            &server,
            &oauth_secrets(true),
            Some("env:OAUTH_REFRESH_TOKEN"),
            OAUTH_GATE,
        )
        .await;
        assert!(outcome.supported && !outcome.ok);
        assert!(
            outcome.message.contains("sign in again"),
            "{}",
            outcome.message
        );
        assert!(!outcome.message.contains("PROVIDER-WORDS"));
        assert!(!outcome.message.contains("invalid_grant"));
        assert!(outcome.rotated_refresh_token.is_none());
    }

    #[tokio::test]
    async fn probe_rest_authorization_code_refuses_an_http_token_address_unless_the_gate_switch_is_on()
     {
        let server = wiremock::MockServer::start().await;
        token_endpoint(&server, wiremock::ResponseTemplate::new(500), 0).await;
        let outcome = probe_code(
            &server,
            &oauth_secrets(true),
            Some("env:OAUTH_REFRESH_TOKEN"),
            OAuthSettings::default(),
        )
        .await;
        assert!(!outcome.ok, "{}", outcome.message);
        assert!(outcome.message.contains("https"), "{}", outcome.message);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn probe_rest_client_credentials_performs_the_token_request_the_load_performs() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/token"))
            .and(wiremock::matchers::body_string_contains(
                "grant_type=client_credentials",
            ))
            .and(wiremock::matchers::body_string_contains("client_id=id-1"))
            .and(wiremock::matchers::body_string_contains(
                "client_secret=secret-1",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "access_token": "access-9" })),
            )
            .expect(1)
            .mount(&server)
            .await;
        api_endpoint(&server, "access-9", 200).await;
        let dial = RestDial {
            base_url: format!("{}/api", server.uri()),
            auth: RestAuth::Oauth2ClientCredentials {
                token_url: format!("{}/token", server.uri()),
            },
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        };
        let mut map = std::collections::HashMap::new();
        map.insert("OAUTH_CC_ID".to_owned(), "id-1".to_owned());
        map.insert("OAUTH_CC_SECRET".to_owned(), "secret-1".to_owned());
        let resolver = EnvSecretResolver::with_map(map);
        let outcome = probe_rest_with(
            &dial,
            "env:OAUTH_CC_ID",
            Some("env:OAUTH_CC_SECRET"),
            &resolver,
            &InternalHosts::ALL,
            OAUTH_GATE,
        )
        .await;
        assert!(outcome.ok, "{}", outcome.message);
        assert!(outcome.rotated_refresh_token.is_none());
    }

    #[tokio::test]
    async fn probe_rest_basic_auth_without_a_password_slot_is_misconfigured() {
        let server = wiremock::MockServer::start().await;
        let dial = RestDial {
            base_url: server.uri(),
            auth: RestAuth::Basic,
            pagination: lakehouse_store::ingest_spec::RestPagination::None,
            endpoints: vec![],
        };
        let outcome = probe_rest(
            &dial,
            "env:UNUSED",
            None,
            &PanicIfCalledResolver,
            &InternalHosts::ALL,
        )
        .await;
        assert!(!outcome.ok);
        assert!(
            outcome.message.contains("username and a"),
            "{}",
            outcome.message
        );
    }

    /// `sheets` never dials anything, in any state -- proves it reports
    /// `supported: false` even though this test never seeds a
    /// `secret_ref` at all, matching Tier 1's unconditional posture (see
    /// `probe_sheets`'s doc comment).
    #[test]
    fn probe_sheets_is_unconditionally_unsupported() {
        let outcome = probe_sheets();
        assert!(!outcome.ok);
        assert!(!outcome.supported);
        assert!(outcome.latency_ms.is_none());
    }

    /// `SEC-41` decision 4: `sqlx-mysql` 0.9 without `mysql-rsa` refuses to
    /// send a password to a server that asked for it over a plaintext
    /// connection. That refusal must reach the operator as the one fixed
    /// sentence (it names TLS), and no other `Configuration` error may be
    /// mistaken for it.
    #[test]
    fn a_mysql_password_refusal_over_plaintext_has_its_own_sentence() {
        // The exact `Error::Configuration` text `sqlx-mysql` 0.9's
        // `#[cfg(not(feature = "rsa"))]` backend returns.
        let refusal = sqlx::Error::Configuration(
            "RSA auth backend disabled; enable feature `mysql-rsa` (or `rsa` if using \
             sqlx-mysql directly) or use TLS."
                .into(),
        );
        assert!(is_mysql_plaintext_password_refusal(&refusal));
        assert_eq!(
            classify_sqlx_error(&refusal),
            MYSQL_PLAINTEXT_PASSWORD_REFUSED,
            "the refusal must keep its own actionable sentence"
        );
        assert!(
            MYSQL_PLAINTEXT_PASSWORD_REFUSED.contains("Turn on TLS"),
            "the sentence must tell the operator what to do: {MYSQL_PLAINTEXT_PASSWORD_REFUSED}"
        );

        // A `Configuration` error from anywhere else stays generic: the
        // match is on `sqlx`'s own fixed text, never on "any configuration
        // problem".
        let other = sqlx::Error::Configuration("some other option".into());
        assert!(!is_mysql_plaintext_password_refusal(&other));
        assert_eq!(classify_sqlx_error(&other), "connection failed");
    }

    /// `SRC-4` T1.1: only an Oracle `sql` connector is tested by the
    /// orchestrator; the others keep their own answer.
    #[test]
    fn only_an_oracle_sql_connector_is_tested_in_the_orchestrator() {
        let mut row = info("Oracle", "h", "env:X", None);
        row.adapter = Some("sql".to_owned());
        row.dial = serde_json::json!({
            "driver": "oracle", "host": "db.invalid", "port": 1521,
            "database": "ORCL", "user": "u", "sslMode": "disable"
        });
        assert!(is_tested_in_orchestrator(&row));

        row.dial = serde_json::json!({
            "driver": "postgres", "host": "db.invalid", "port": 5432,
            "database": "d", "user": "u"
        });
        assert!(!is_tested_in_orchestrator(&row));

        let mut mongo = info("MongoDB", "h", "env:X", None);
        mongo.adapter = Some("mongodb".to_owned());
        assert!(!is_tested_in_orchestrator(&mongo));
        assert!(!is_tested_in_orchestrator(&info(
            "Oracle", "h", "env:X", None
        )));
    }

    /// `SRC-4` T1.1: what the orchestrator reports becomes the fixed sentences,
    /// with a latency only for a success.
    #[test]
    fn the_orchestrators_test_result_becomes_a_fixed_outcome() {
        use lakehouse_store::connector_discovery::{ErrorClass, Outcome as Reported, Tested};

        let passed = outcome_of_orchestrator_test(
            &Reported::Tested(Tested {
                latency_ms: 212,
                mongo_setup: None,
                oracle_setup: None,
            }),
            OrchestratorTested::Oracle,
        );
        assert!(passed.ok && passed.supported);
        assert_eq!(passed.latency_ms, Some(212));
        assert_eq!(
            passed.message,
            "Connected via Oracle and ran SELECT 1 FROM DUAL."
        );

        for (class, sentence) in [
            (
                ErrorClass::SignInRefused,
                "Oracle connection failed: authentication failed",
            ),
            (
                ErrorClass::Unreachable,
                "Oracle connection failed: connection failed",
            ),
            (ErrorClass::Timeout, "Oracle connection timed out"),
            (
                ErrorClass::NoPermission,
                "Oracle connection failed: permission denied",
            ),
        ] {
            let failed =
                outcome_of_orchestrator_test(&Reported::Failed(class), OrchestratorTested::Oracle);
            assert!(!failed.ok && failed.supported, "{class:?}");
            assert!(failed.latency_ms.is_none(), "no latency was measured");
            assert_eq!(failed.message, sentence);
        }
    }

    /// `SRC-4` slice 5 (S5-f): a `MongoDB` change-capture connector is tested by the
    /// orchestrator too, and its result is said in `MongoDB`'s own name.
    #[test]
    fn a_mongodb_cdc_connector_is_tested_in_the_orchestrator_and_reported_in_its_name() {
        use lakehouse_store::connector_discovery::{ErrorClass, Outcome as Reported, Tested};

        let mut row = info("MongoDB CDC", "h", "env:X", None);
        row.adapter = Some("cdc".to_owned());
        row.dial = serde_json::json!({
            "driver": "mongodb", "hosts": ["m.invalid:27017"], "database": "shop",
            "user": "u", "replicaSet": "rs0"
        });
        assert_eq!(
            orchestrator_tested_source(&row),
            Some(OrchestratorTested::MongoDb)
        );
        // A SQL change-capture connector is tested by the API itself.
        row.dial = serde_json::json!({
            "driver": "postgres", "host": "db.invalid", "port": 5432, "database": "d",
            "user": "u", "slotName": "s", "publicationName": "p"
        });
        assert_eq!(orchestrator_tested_source(&row), None);

        let passed = outcome_of_orchestrator_test(
            &Reported::Tested(Tested {
                latency_ms: 9,
                mongo_setup: None,
                oracle_setup: None,
            }),
            OrchestratorTested::MongoDb,
        );
        assert!(passed.ok && passed.supported);
        assert_eq!(passed.latency_ms, Some(9));
        assert_eq!(passed.message, "Connected via MongoDB and ran ping.");
        for (class, sentence) in [
            (
                ErrorClass::SignInRefused,
                "MongoDB connection failed: authentication failed",
            ),
            (ErrorClass::Timeout, "MongoDB connection timed out"),
        ] {
            let failed =
                outcome_of_orchestrator_test(&Reported::Failed(class), OrchestratorTested::MongoDb);
            assert!(!failed.ok && failed.supported && failed.latency_ms.is_none());
            assert_eq!(failed.message, sentence);
        }
    }
}
