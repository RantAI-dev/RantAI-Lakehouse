//! `lakehouse-api` — the axum HTTP service for the `RantAI` Lakehouse
//! backend.
//!
//! This crate contains the application routes, configuration, policy, background
//! sweeps, and start-up lifecycle for the `lakehouse-api` service. The binary
//! target (`src/main.rs`) is a thin wrapper that invokes [`run`].
#![allow(clippy::multiple_crate_versions)]

pub mod audit_compaction;
pub mod audit_coverage;
pub mod auth;
pub mod bounded;
pub mod bronze_inventory;
pub mod bronze_stats_cache;
pub mod capture_lag;
pub mod catalog_search_cache;
pub mod cdc_lifecycle;
pub mod cdc_oracle;
pub mod cdc_secrets;
pub mod cdc_setup_check;
pub mod cdc_setup_probe;
pub mod client_source;
pub mod config;
pub mod connector_deprovision;
pub mod connector_discover;
pub mod connector_listing;
pub mod connector_oauth;
pub mod connector_probe;
pub mod connector_secret_store;
pub mod crypto_provider;
pub mod csv_export;
pub mod csv_safe;
mod dashboard_visibility;
pub mod db_roles;
pub mod error;
pub mod export;
pub mod gold_export;
pub mod gold_export_history;
pub mod gold_latest_copy;
pub mod gold_lock;
pub mod health;
pub mod iceberg_sync;
pub mod in_place;
pub mod internal_hosts;
pub mod json;
pub mod kafka_connect;
pub mod lakehouse_catalog;
pub mod lakekeeper_token;
pub mod modules;
pub mod next_run;
pub mod orchestrator_reconciler;
pub mod orchestrator_reloader;
pub mod pdf;
pub mod pg_probe;
pub mod pipeline_compile;
pub mod pipeline_forms;
pub mod pipeline_lag;
pub mod pipeline_publish;
pub mod pipeline_source;
pub mod policy;
pub mod policy_engine;
pub mod query_limits;
pub mod query_params;
pub mod readiness;
pub mod result_cache;
pub mod routes;
pub mod runtime_settings;
pub mod rustfs_client;
pub mod secret_crypto;
pub mod secret_manager;
pub mod sql_guard;
pub mod sql_lex;
pub mod sql_lineage;
pub mod sql_rewrite;
pub mod state;
pub mod table_access;
pub mod tenant;
pub mod tenant_scope;
pub mod tile_pool;

// Test-only: the TLS-terminating proxy in front of the shared test
// Postgres (`SEC-14` part B). Declared in both this crate's module roots
// because `main.rs` compiles the same sources into the binary.
#[cfg(test)]
mod tls_proxy;

pub mod transform_grammar;
pub mod upload_convert;
pub mod upload_formats;
pub mod upload_limits;
pub mod upload_parquet;
pub mod upload_parquet_parts;
pub mod upload_parquet_range;
pub mod upload_parse;
pub mod upload_store;
pub mod upload_sweep;
pub mod upload_types;
pub mod upload_workbook;
pub mod upstream_error;
pub mod webhook_guard;

use anyhow::Context;
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::state::AppState;

/// Runs the `lakehouse-api` HTTP service to completion.
///
/// # Errors
///
/// Returns an error if configuration resolution, database migration, secret sealing,
/// TCP socket binding, or the server loop fails.
pub async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .json()
        .init();

    let config = Config::from_env().context("failed to resolve configuration from environment")?;
    // SRC-12 decision 5: `lakehouse-api rotate-secrets-key` re-seals the
    // managed credentials and exits; it never starts the server.
    // SEC-78 decision 2: `lakehouse-api migrate` runs the migrations and
    // sets the console's own database role up; it never starts the server.
    if let Some(command) = std::env::args().nth(1) {
        return match command.as_str() {
            "rotate-secrets-key" => rotate_secrets_key(&config).await,
            "migrate" => migrate_database(&config).await,
            other => {
                anyhow::bail!(
                    "unknown command {other:?}; the only commands are migrate and \
                     rotate-secrets-key"
                )
            }
        };
    }
    warn_if_catalog_tenant_unconfigured(&config);
    let port = config.port;
    let state = AppState::new(config);

    // SRC-12 decisions 4 and 9: refuse to serve without the credential key
    // (compose already refuses to start the container; this covers a run
    // outside compose), then seal any plain managed file an older build
    // wrote and remove the leftovers of an interrupted change.
    seal_connector_secrets_at_startup(&state).await?;

    // OPS-4: the application database's start-up step. The API does NOT
    // migrate any more (`SEC-78` decision 4): the `migrate` command does
    // that, with the owner's role, and this process only READS the
    // database — it refuses to serve on a schema that is behind this build.
    // The two ways that can fail are NOT the same thing, and
    // `bring_database_up` decides between them: a reachable database whose
    // schema is not this build's version stops the process, while an
    // unreachable one degrades (Phase 1 routes serve) and retries loudly.
    // See that function's doc comment.
    bring_database_up(&state).await?;

    // `ADM-5` D8/D12: a switch that names a connector type the database does
    // not know must stop the process, not silently leave that type on. Runs
    // after the pool is up and before the listener binds.
    validate_disabled_connector_types(&state).await?;

    // DATA-41 D4: build the catalog search copy once, in the background,
    // now that the application database is up. On a catalog of 10,000
    // tables the build takes about five seconds, and the first person to
    // search should not pay for it. A search that arrives first builds the
    // copy inline, single-flight, as before.
    routes::catalog::spawn_startup_search_copy(&state);

    // Task 3.2: idempotently seed the one bootstrap admin, from
    // `AUTH_BOOTSTRAP_EMAIL`/`AUTH_BOOTSTRAP_PASSWORD` — see
    // `bootstrap_admin`'s doc comment for what happens when either is unset.
    bootstrap_admin(&state).await;

    // Copilot-operations-handover, Tier 3: idempotently seed the service
    // identity Dagster's digital-employee schedules authenticate as, from
    // `AGENT_RUN_TOKEN` — see `bootstrap_agent_run_service`'s doc comment
    // for what happens when it's unset.
    bootstrap_agent_run_service(&state).await;

    // WS4 item G3: same shape, for Dagster's authored-pipeline schedule
    // factory (`dagster/dispar_orchestrate/authored_factory.py`, Phase E),
    // from `PIPELINE_RUN_TOKEN` — see `bootstrap_pipeline_run_service`'s
    // doc comment for what happens when it's unset, and why this identity
    // is scoped to both `pipeline:read` and `pipeline:write`.
    bootstrap_pipeline_run_service(&state).await;

    // WS0 item 11: same shape, for Dagster's `alerts_run_schedule`
    // (`dagster/dispar_orchestrate/alerts_run.py`), from
    // `ALERTS_RUN_TOKEN` — see `bootstrap_alerts_run_service`'s doc
    // comment for what happens when it's unset.
    bootstrap_alerts_run_service(&state).await;

    // Same shape again, for Dagster's maintenance job's policy fetch, from
    // `LAKEHOUSE_MAINTENANCE_TOKEN` — see
    // `bootstrap_lakehouse_maintenance_service`'s doc comment for what
    // happens when it's unset.
    bootstrap_lakehouse_maintenance_service(&state).await;

    // WS3 item 28 (plan review X7): same shape, for Dagster's ingest
    // schedule factory (`dagster/dispar_orchestrate`'s ingest_job/
    // ingest_schedules), from `INGEST_SERVICE_TOKEN` — see
    // `bootstrap_ingest_run_service`'s doc comment for what happens when
    // it's unset, and why this identity is scoped to `ingest:read` only.
    bootstrap_ingest_run_service(&state).await;

    // ADR 0015: record the columns of the Silver and Gold tables as they are
    // now, in the background — an engine that is not reachable yet is a
    // warning in the log, and the alerts tick tries again.
    routes::schema_versions::spawn_pass(&state);

    // AI-16: draft a description for every table that has none, in the
    // background; the alerts tick and a finished run start the next passes.
    routes::ai::semantic::spawn_pass(&state);

    // Gold-publish-per-mart plan T1: same shape, for Dagster's nightly
    // Gold export schedule (`dagster/dispar_orchestrate/gold_export.py`),
    // from `GOLD_EXPORT_RUN_TOKEN` — see
    // `bootstrap_gold_export_service`'s doc comment for what happens when
    // it's unset, and why this identity carries no scopes at all.
    bootstrap_gold_export_service(&state).await;

    // SEC-5: spawn the auth-cleanup background task (purges expired
    // sessions, revoked credentials, and stale throttle rows once an
    // hour). Without a Postgres pool it logs once and spawns nothing —
    // cleanup depends on the database being reachable.
    spawn_auth_cleanup(&state);
    // `SEC-75` decision 3: the sweep that writes the summary rows of the
    // closed audit-compaction windows. It runs every minute, because a
    // window is fifteen minutes long and a summary that waits for the next
    // hour is a summary an operator reads too late.
    spawn_audit_compaction(&state);
    // `SEC-75` decision B: the trusted proxies' compose service names are
    // resolved BEFORE the first request is served — a named proxy that is
    // not resolved yet is not trusted, and then every caller looks like
    // the proxy — and again every five minutes after that. See
    // `resolve_trusted_proxies` and `spawn_trusted_proxy_refresh`.
    resolve_trusted_proxies(&state).await;
    spawn_trusted_proxy_refresh(&state);
    spawn_trash_sweep(&state);
    // SRC-11 D5/D6: the daily removal of run log lines and attempts older
    // than 30 days.
    spawn_run_log_cleanup(&state);
    // QS-3: the saved queries that waited in the trash for more than 30
    // days are removed for good, at start and every hour.
    routes::spawn_saved_query_trash_sweep(&state);
    // RPT-1 D3: the scheduled-report runner (a tick every minute, a daily
    // 90-day cleanup of deliveries).
    routes::report_runner::spawn(&state);
    // BI-19 part A (D2): the public links dashboards carried before links
    // moved to Postgres, copied once, each expiring in 30 days.
    routes::public_links::spawn_legacy_copy(&state);
    // DATA-17 decision 8: abort and remove chunked uploads nobody finished.
    spawn_upload_session_sweep(&state);
    // `SRC-4` slice 2 (S2-a): write the change-capture password files again
    // (`tmpfs` empties on a restart) and start the connectors that need it.
    let cdc_state = state.clone();
    tokio::spawn(async move { cdc_lifecycle::reconcile_at_start(&cdc_state).await });
    // `BLD-23` / `LH-EXTRA-16`: every 60 s reconcile expected runnable authored
    // pipelines in `Postgres` against `authored__*` jobs loaded in `Dagster`,
    // scheduling a single-flight reload on drift or code-location load error.
    orchestrator_reconciler::spawn(&state);

    let app = routes::router(state);

    let addr = format!("0.0.0.0:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("failed to bind {addr}"))?;
    tracing::info!(%addr, "lakehouse-api listening");

    // `SEC-75` decision B: the API is served with the peer's address, so
    // a request's source can be told from the proxy's `X-Forwarded-For`
    // when the proxy is trusted (see `crate::client_source`). Without the
    // connect information every request would look like it came from the
    // proxy, and the per-source limit would be one limit for everybody.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("server error")?;

    Ok(())
}

/// How often the trusted proxies' compose service names are resolved
/// again (`SEC-75` decision B): five minutes.
///
/// A compose network's addresses are not fixed — a container that is
/// recreated comes back with another one — so a name resolved once at
/// start-up would stop matching after the next deploy. Five minutes is
/// short enough that a restarted proxy is trusted again while an
/// operator is still looking at it, and long enough that the resolver
/// asks the network's DNS almost never.
const TRUSTED_PROXY_REFRESH: std::time::Duration = std::time::Duration::from_secs(300);

/// Resolve the trusted proxies' compose service names now.
///
/// Before the first request is served: a named proxy that is not
/// resolved yet is not trusted, and then every caller looks like the
/// proxy itself — one source for everybody, which is the limit this
/// feature exists to remove.
///
/// A name that does not resolve is logged and skipped (see
/// [`crate::client_source::refresh_trusted_proxies`]): the proxy is then
/// not trusted, which is the fail-closed direction.
async fn resolve_trusted_proxies(state: &AppState) {
    crate::client_source::refresh_trusted_proxies(&state.trusted_proxies).await;
}

/// Resolve the trusted proxies' service names again, every
/// [`TRUSTED_PROXY_REFRESH`].
///
/// The names were resolved before the server started serving (see
/// [`resolve_trusted_proxies`]); from here on they are resolved again
/// every five minutes, because a compose network's addresses are not
/// fixed.
fn spawn_trusted_proxy_refresh(state: &AppState) {
    let state = state.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + TRUSTED_PROXY_REFRESH,
            TRUSTED_PROXY_REFRESH,
        );
        loop {
            ticker.tick().await;
            crate::client_source::refresh_trusted_proxies(&state.trusted_proxies).await;
        }
    });
}

/// `ADM-5` D8/D12: check every name in `LAKEHOUSE_DISABLED_CONNECTOR_TYPES`
/// against `connector_type.name` before the API starts serving.
///
/// Empty list is always fine (no database needed). A non-empty list with no
/// pool, an unreadable `connector_type` table, or any name not in the table
/// refuses start-up and names both the wrong value(s) and the valid names.
///
/// # Errors
///
/// Returns an error when a configured connector type name is unknown, or
/// when the database (or its pool) cannot be read to check the names.
pub async fn validate_disabled_connector_types(state: &AppState) -> anyhow::Result<()> {
    if state.config.disabled_connector_types.is_empty() {
        return Ok(());
    }
    let Some(pool) = state.pg.as_deref() else {
        tracing::error!(
            "LAKEHOUSE_DISABLED_CONNECTOR_TYPES is set but no application database pool is \
             configured; refusing to start"
        );
        anyhow::bail!(
            "LAKEHOUSE_DISABLED_CONNECTOR_TYPES is set but the application database is \
             unavailable, so the connector type names cannot be checked; refusing to start"
        );
    };
    let types = match lakehouse_store::connector_type::list_connector_types(pool).await {
        Ok(types) => types,
        Err(err) => {
            tracing::error!(
                error = ?err,
                "failed to read connector_type to validate LAKEHOUSE_DISABLED_CONNECTOR_TYPES"
            );
            anyhow::bail!(
                "LAKEHOUSE_DISABLED_CONNECTOR_TYPES could not be checked because the \
                 application database could not be read; refusing to start"
            );
        }
    };
    let valid: Vec<String> = types.into_iter().map(|row| row.name).collect();
    let unknown: Vec<String> = state
        .config
        .disabled_connector_types
        .iter()
        .filter(|name| !valid.iter().any(|known| known == *name))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        tracing::error!(
            unknown = ?unknown,
            valid = ?valid,
            "LAKEHOUSE_DISABLED_CONNECTOR_TYPES names unknown connector type(s); refusing to start"
        );
        anyhow::bail!(
            "LAKEHOUSE_DISABLED_CONNECTOR_TYPES has unknown connector type(s): {}; \
             valid connector types are: {}",
            unknown.join(", "),
            valid.join(", ")
        );
    }
    Ok(())
}

/// How often [`spawn_database_retry`] re-checks an unreachable application
/// database (`OPS-4` decision 2). 60 s: long enough that a Postgres
/// restarting under compose is back before the second or third attempt,
/// short enough that an operator watching the log sees a fresh error every
/// minute instead of one line they scroll past. A constant, not an env
/// knob: nothing measured suggests another value, and a knob here would be
/// a way to silence the loud degrade.
const DATABASE_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The fixed line the start-up path and the retry loop log when the
/// database ANSWERED and its schema is not this build's version (`OPS-4`
/// decision 1, `SEC-78` decision 4) — the cause is in the logged error,
/// this line is the one an operator greps for.
///
/// It names the service that applies the migrations, because the API does
/// not apply them any more: it refuses to serve on a database whose schema
/// is behind this build, and the `lakehouse-db-migrate` service is what
/// brings it up to date.
pub const DATABASE_SCHEMA_MISMATCH: &str = "the application database is not at this build's schema version; run the \
     lakehouse-db-migrate service before lakehouse-api";

/// What the start-up migration step decided (`OPS-4`).
#[derive(Debug)]
pub enum DatabaseStartup {
    /// The database answered and its schema is at this build's version.
    Ready,
    /// The database answered and its schema is BEHIND this build's
    /// version: the migrations this build embeds are pending. The API
    /// refuses to serve (fail closed) — the `lakehouse-db-migrate` service
    /// applies them, with the owner's role.
    Pending(Vec<i64>),
    /// The database could not be reached at all; the error is kept for the
    /// log. Serve the Phase 1 routes and retry (decision 2).
    Unreachable(lakehouse_store::StoreError),
}

/// Why the start path refuses to serve.
///
/// The two reasons are kept apart because the operator reads two
/// different sentences: one about the schema, one about the role.
#[derive(Debug)]
pub enum StartPathRefusal {
    /// The database's schema version could not be read.
    Schema(lakehouse_store::StoreError),
    /// The role the console connects as may switch the append-only
    /// triggers off.
    Role(db_roles::RuntimeRoleRefusal),
}

impl std::fmt::Display for StartPathRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Schema(_) => f.write_str(DATABASE_SCHEMA_MISMATCH),
            Self::Role(refusal) => write!(f, "{refusal}"),
        }
    }
}

/// The start path's check, on the console's own connection.
///
/// Two things, in this order:
///
/// 1. the database's schema is at this build's version (`SEC-78` decision
///    4 — the API never migrates; the `lakehouse-db-migrate` service
///    applies the migrations, with the owner's role);
/// 2. the role the console connects as owns no table and is not a
///    superuser (`SEC-78` decision 5 — either one can switch the
///    audit trail's append-only triggers off).
///
/// The role check runs only when the schema is at this build's version:
/// a database that is behind is refused for that reason alone, and the
/// operator does not need a second sentence.
///
/// # Errors
///
/// Returns [`StartPathRefusal::Role`] when the role may change the audit
/// trail, and [`StartPathRefusal::Schema`] when the schema version could
/// not be read.
pub async fn check_start_path(pool: &sqlx::PgPool) -> Result<DatabaseStartup, StartPathRefusal> {
    let startup = check_database_schema(pool)
        .await
        .map_err(StartPathRefusal::Schema)?;
    if let DatabaseStartup::Ready = startup {
        db_roles::check_runtime_role(pool)
            .await
            .map_err(StartPathRefusal::Role)?;
    }
    Ok(startup)
}

/// `OPS-4`: bring the application database up to this build's schema
/// version before serving, or decide how to serve without it.
///
/// `SEC-78` decision 4: the API does not MIGRATE any more. It reads the
/// migration bookkeeping and refuses to serve on a database whose schema
/// is behind this build; the `lakehouse-db-migrate` service applies the
/// migrations, with the owner's role, before this process starts.
///
/// * **No pool at all** (a `DATABASE_URL` that did not parse): every Phase
///   2 route answers `503`; log it as an error, since a deployment that
///   lost its database configuration has no working login either.
/// * **A reachable database that refuses this build's schema**
///   (a pending migration, or a bookkeeping table that cannot be read):
///   refuse to start, non-zero exit, error logged (decision 1). PRs #106
///   and #199 showed what serving anyway costs: sqlx stops at the first
///   mismatch, every newer route answers `500`, and the process looks
///   healthy. Failing closed is the only honest option — compose restarts
///   it and the log says why every time.
/// * **An unreachable database**: keep the Phase 1 routes serving and
///   retry loudly (decision 2). This is the pre-`OPS-4` behaviour, minus
///   the silence: `spawn_database_retry` logs an error every
///   [`DATABASE_RETRY_INTERVAL`] until a connection succeeds, and
///   `GET /health` reports the database as unavailable meanwhile.
/// * **A role that may switch the append-only triggers off**
///   (`SEC-78` decision 5): refuse to start, non-zero exit, with the
///   fixed sentence [`db_roles::RUNTIME_ROLE_REFUSAL`].
///
/// # Errors
/// Returns the refusal of decision 1 (the schema is not at this build's
/// version) or of `SEC-78` decision 5 (the role is a superuser or owns
/// the tables); nothing else in this function fails.
async fn bring_database_up(state: &AppState) -> anyhow::Result<()> {
    let Some(pool) = state.pg.as_deref() else {
        tracing::error!(
            "no Postgres pool is configured (DATABASE_URL did not parse); the application \
             database is unavailable and every Phase 2 route answers 503"
        );
        return Ok(());
    };
    match check_start_path(pool).await {
        Ok(DatabaseStartup::Ready) => {
            state.mark_database_ready();
            tracing::info!(
                "the database is at this build's schema version and the console's role may serve"
            );
            Ok(())
        }
        Ok(DatabaseStartup::Unreachable(err)) => {
            tracing::error!(
                error = ?err,
                "application database is unreachable; serving Phase 1 routes only and \
                 retrying every {} s until it answers",
                DATABASE_RETRY_INTERVAL.as_secs()
            );
            spawn_database_retry(state.clone());
            Ok(())
        }
        Ok(DatabaseStartup::Pending(versions)) => {
            tracing::error!(
                pending = ?versions,
                "{DATABASE_SCHEMA_MISMATCH}; refusing to start"
            );
            anyhow::bail!("{DATABASE_SCHEMA_MISMATCH}; refusing to start")
        }
        Err(StartPathRefusal::Schema(err)) => {
            tracing::error!(
                error = ?err,
                "failed to read the application database's schema version"
            );
            anyhow::bail!("{DATABASE_SCHEMA_MISMATCH}; refusing to start")
        }
        // `SEC-78` decision 5: the console connects as a role that owns
        // no table and is not a superuser, because either one can switch
        // off the audit trail's append-only triggers. This check lives
        // here, in the start path, and NOT in `AppState` or the router:
        // the route tests build the state as the test superuser and must
        // keep working.
        Err(StartPathRefusal::Role(refusal)) => {
            log_role_refusal(&refusal);
            anyhow::bail!("{refusal}");
        }
    }
}

/// The start-up schema check (`SEC-78` decision 4): is the database at
/// this build's schema version?
///
/// The API never migrates; it reads the migration bookkeeping and reports
/// what is pending. The `migrate` subcommand applies the migrations, with
/// the owner's role.
///
/// # Errors
///
/// Returns [`lakehouse_store::StoreError`] if the check could not be read
/// and the failure is not an unreachable database.
pub async fn check_database_schema(
    pool: &sqlx::PgPool,
) -> Result<DatabaseStartup, lakehouse_store::StoreError> {
    migration_outcome(lakehouse_store::pending_migration_versions(pool).await)
}

/// The decision [`bring_database_up`] takes from one schema check,
/// split from the I/O so a unit test can drive both outcomes without a
/// database (and so no library code ever calls `process::exit`): the
/// caller's `?` is what turns the refusal into a non-zero exit.
/// # Errors
///
/// Returns `lakehouse_store::StoreError` if the check failed and the failure is not
/// classified as an unreachable database.
fn migration_outcome(
    result: Result<Vec<i64>, lakehouse_store::StoreError>,
) -> Result<DatabaseStartup, lakehouse_store::StoreError> {
    match result {
        Ok(pending) if pending.is_empty() => Ok(DatabaseStartup::Ready),
        Ok(pending) => Ok(DatabaseStartup::Pending(pending)),
        Err(err) if is_unreachable_database(&err) => Ok(DatabaseStartup::Unreachable(err)),
        Err(err) => Err(err),
    }
}

/// Whether `err` is Postgres saying it could not be reached at all, rather
/// than answering and refusing this build's migrations (`OPS-4`).
///
/// Walks the source chain because `lakehouse_store::migrate` wraps a
/// connect failure twice (`StoreError::Migration` -> `MigrateError::
/// Execute` -> `sqlx::Error`). The class itself is
/// [`upstream_error::class_of_sqlx`] (AGENTS.md rule 4): that is this
/// crate's one definition of "unreachable Postgres" — an I/O failure, a
/// closed or exhausted pool — and it reads types, never error text.
fn is_unreachable_database(err: &lakehouse_store::StoreError) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(error) = current {
        if let Some(sqlx_err) = error.downcast_ref::<sqlx::Error>() {
            return upstream_error::class_of_sqlx(sqlx_err) == upstream_error::Class::Unavailable;
        }
        current = error.source();
    }
    false
}

/// `OPS-4` decision 2: keep saying so, every [`DATABASE_RETRY_INTERVAL`],
/// until the database answers.
///
/// A retry that reaches a database whose schema is NOT at this build's
/// version stops instead of retrying forever: a schema mismatch does not
/// heal by waiting, and a task spawned after start-up cannot refuse a
/// start that already happened. It logs the same fixed line the start-up
/// path refuses with, and `/health` keeps reporting the database
/// unavailable — the honest state, without pretending a restart loop is
/// the answer. The same goes for the role check (`SEC-78` decision 5): a
/// role that may switch the append-only triggers off does not become a
/// safer one by waiting.
fn spawn_database_retry(state: AppState) {
    tokio::spawn(async move {
        let Some(pool) = state.pg.clone() else {
            return;
        };
        loop {
            tokio::time::sleep(DATABASE_RETRY_INTERVAL).await;
            match check_start_path(&pool).await {
                Ok(DatabaseStartup::Ready) => {
                    state.mark_database_ready();
                    tracing::info!(
                        "application database is reachable again; the schema is at this \
                         build's version and GET /health reports it usable"
                    );
                    return;
                }
                Ok(DatabaseStartup::Unreachable(err)) => {
                    tracing::error!(
                        error = ?err,
                        "application database is still unreachable; Phase 2 routes stay \
                         unavailable; retrying in {} s",
                        DATABASE_RETRY_INTERVAL.as_secs()
                    );
                }
                Ok(DatabaseStartup::Pending(versions)) => {
                    tracing::error!(
                        pending = ?versions,
                        "{DATABASE_SCHEMA_MISMATCH}; Phase 2 routes stay unavailable"
                    );
                    return;
                }
                Err(StartPathRefusal::Schema(err)) => {
                    tracing::error!(
                        error = ?err,
                        "failed to read the application database's schema version; \
                         Phase 2 routes stay unavailable"
                    );
                    return;
                }
                Err(StartPathRefusal::Role(refusal)) => {
                    log_role_refusal(&refusal);
                    return;
                }
            }
        }
    });
}

/// `SRC-12` decisions 4, 9: the start-up pass over the managed credential
/// files. Fails the start (fail closed) when the key is missing or
/// malformed. A store directory that does not exist is only a warning: a
/// development run outside Docker has no `/run/secrets`, and no managed file
/// can exist there to protect. Logs file names, never contents.
/// # Errors
///
/// Returns an error if the keyring is missing or invalid, or if checking or sealing
/// managed credential files encounters an unrecoverable error.
async fn seal_connector_secrets_at_startup(state: &AppState) -> anyhow::Result<()> {
    let store = &state.connector_secret_store;
    store.keyring().context(
        "CONNECTOR_SECRETS_KEY must be set to 32 random bytes in base64 \
         (generate one with: openssl rand -base64 32)",
    )?;
    match store.startup_pass().await {
        Ok(report) => {
            for name in &report.sealed {
                tracing::info!(file = %name, "sealed a plain managed credential file");
            }
            for name in &report.leftovers_removed {
                tracing::info!(file = %name, "removed a leftover credential temporary or backup file");
            }
            for name in &report.unreadable {
                tracing::error!(
                    file = %name,
                    "a managed credential file cannot be opened with the configured key \
                     and was left as it is"
                );
            }
        }
        Err(connector_secret_store::SecretStoreError::Io(std::io::ErrorKind::NotFound)) => {
            tracing::warn!(
                "the connector credential directory does not exist; no managed credential \
                 file was checked"
            );
        }
        Err(err) => return Err(anyhow::Error::msg(err.to_string())),
    }
    Ok(())
}

/// `lakehouse-api rotate-secrets-key` (`SRC-12` decision 5): with the NEW key
/// in `CONNECTOR_SECRETS_KEY` and the OLD one in
/// `CONNECTOR_SECRETS_KEY_PREVIOUS`, re-seal every managed credential file
/// with the new key. Prints file names and counts, never a key or a value;
/// exits non-zero when a file could not be moved, so the old key is not
/// removed while a file still needs it.
/// # Errors
///
/// Returns an error if resealing credential files fails or if any files could
/// not be resealed.
async fn rotate_secrets_key(config: &Config) -> anyhow::Result<()> {
    let keyring = secret_crypto::Keyring::from_values(
        config.connector_secrets_key.as_deref(),
        config.connector_secrets_key_previous.as_deref(),
    )
    .map(std::sync::Arc::new);
    let store =
        connector_secret_store::ConnectorSecretStore::new(&config.connector_secrets_dir, keyring);
    let report = store
        .reseal_all()
        .await
        .map_err(|err| anyhow::Error::msg(err.to_string()))?;
    for name in &report.resealed {
        println!("resealed {name}");
    }
    for name in &report.sealed {
        println!("sealed {name} (it was plain)");
    }
    for name in &report.leftovers_removed {
        println!("removed leftover {name}");
    }
    for name in &report.unreadable {
        println!("FAILED {name}: not opened by the current or the previous key");
    }
    println!(
        "{} resealed, {} sealed from plain, {} already under the current key, {} failed",
        report.resealed.len(),
        report.sealed.len(),
        report.unchanged,
        report.unreadable.len()
    );
    if report.unreadable.is_empty() {
        println!(
            "done: remove CONNECTOR_SECRETS_KEY_PREVIOUS from the environment of the API and the \
             orchestrator and restart them"
        );
        Ok(())
    } else {
        anyhow::bail!("some files were not re-sealed; keep CONNECTOR_SECRETS_KEY_PREVIOUS set")
    }
}

/// How often `lakehouse-api migrate` retries the database connection, and
/// how long it waits between two attempts (`SEC-78` decision 3).
///
/// 30 attempts 2 s apart is about a minute. The Postgres image restarts
/// once after `pg_isready` first succeeds, so the first connection of a
/// deploy can be refused for a moment; the same is true of the
/// `openfga-db-init` service.
const MIGRATE_CONNECT_ATTEMPTS: u32 = 30;
const MIGRATE_CONNECT_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// The fixed sentences the `migrate` command exits with.
///
/// The upstream error text never reaches them (`AGENTS.md` rule 4): it goes
/// to the log under a reference id, and the message the operator reads is
/// one of these two.
const MIGRATE_CONTEXT: upstream_error::Context = upstream_error::Context::new(
    "database migration",
    "the database migration failed.",
    "the database is unreachable.",
);

/// `lakehouse-api migrate` (`SEC-78` decision 2): the one place that sets
/// the database up.
///
/// It connects with the OWNER's URL (`DATABASE_URL`, which in compose is
/// the owner's), waits for the database to accept a connection, runs the
/// migrations, sets the console's own database role and the source reader
/// role up (`ops-145`), and exits. The
/// server never does this: it only reads the database
/// ([`bring_database_up`]), so it never holds the owner's password.
///
/// The pool this command uses never logs a statement: the one statement
/// that carries the console role's password is a statement whose TEXT the
/// server builds, and `sqlx` logs a statement's text at the DEBUG level by
/// default (`RUST_LOG=debug` would put the password in the log).
///
/// # Errors
///
/// Returns an error if the role's password is not configured, if the
/// database cannot be reached, or if a migration or a grant fails. Every
/// one of them exits non-zero with a fixed sentence.
async fn migrate_database(config: &Config) -> anyhow::Result<()> {
    let Some(password) = config.db_app_password.as_ref() else {
        anyhow::bail!(
            "LAKEHOUSE_DB_APP_PASSWORD must be set to run the migrate command; it is the \
             password of the console's own database role"
        );
    };
    let Some(reader_password) = config.db_source_reader_password.as_ref() else {
        anyhow::bail!(
            "LAKEHOUSE_DB_SOURCE_READER_PASSWORD must be set to run the migrate command; it is \
             the password of the source reader role"
        );
    };
    // The pool that NEVER logs a statement: this command runs the statements
    // whose TEXT carries a role's password, and `sqlx` logs a statement's
    // text at the DEBUG level.
    let pool = match lakehouse_store::connect_lazy_without_statement_logging(&config.database_url) {
        Ok(pool) => pool,
        Err(err) => {
            anyhow::bail!("{}", store_failure(&err));
        }
    };
    connect_with_retry(&pool).await?;
    if let Err(err) = lakehouse_store::migrate(&pool).await {
        anyhow::bail!("{}", store_failure(&err));
    }
    if let Err(err) = db_roles::setup_app_role(&pool, password).await {
        return Err(role_setup_failure(&err, CONSOLE_ROLE));
    }
    if let Err(err) = db_roles::setup_source_reader_role(
        &pool,
        db_roles::SOURCE_READER_ROLE_NAME,
        reader_password,
        &config.source_reader_schemas,
    )
    .await
    {
        return Err(role_setup_failure(&err, SOURCE_READER_ROLE));
    }
    tracing::info!("the database is migrated and the database roles are set up");
    Ok(())
}

/// The name of the console's database role, as an operator reads it in a
/// failure message (`ops-145`: the source reader has its own name).
const CONSOLE_ROLE: &str = "the console's database role";

/// The name of the source reader role, as an operator reads it in a failure
/// message.
const SOURCE_READER_ROLE: &str = "the source reader role";

/// The error the `migrate` command exits with when a role could not be set
/// up. `role` is one of the two names above.
///
/// A statement that did not carry a password reports its upstream text to
/// the log under a reference id. A statement that DID carry the password
/// logs only its SQLSTATE: the server's own message for a refused statement
/// can quote the statement, and that statement holds the password.
fn role_setup_failure(err: &db_roles::RoleSetupError, role: &str) -> anyhow::Error {
    match err {
        db_roles::RoleSetupError::Refused(upstream) => {
            let failure = upstream_error::report_sqlx(&MIGRATE_CONTEXT, upstream);
            anyhow::anyhow!("{failure}")
        }
        db_roles::RoleSetupError::PasswordRefused { sqlstate } => {
            tracing::error!(sqlstate = ?sqlstate, "{role}'s password could not be set");
            anyhow::anyhow!("{role}'s password could not be set")
        }
        db_roles::RoleSetupError::ConsoleSchema => anyhow::anyhow!("{err}"),
    }
}

/// The message a store failure is reported as.
///
/// The upstream text goes to the log under a reference id; the operator
/// reads the fixed sentence and the reference (`AGENTS.md` principle 4).
fn store_failure(err: &lakehouse_store::StoreError) -> String {
    match upstream_error::store(&MIGRATE_CONTEXT, err) {
        upstream_error::Reported::Own(text) => text,
        upstream_error::Reported::Upstream(failure) => failure.to_string(),
    }
}

/// Log why the start path refuses the console's database role.
///
/// The refusal's own text is the fixed sentence the operator reads; the
/// upstream error, when there is one, is what the log gets.
fn log_role_refusal(refusal: &db_roles::RuntimeRoleRefusal) {
    if let Some(err) = refusal.upstream() {
        tracing::error!(error = %err, "{refusal}");
    } else {
        tracing::error!("{refusal}");
    }
}

/// Wait for the database to accept a connection.
///
/// The Postgres image restarts once after `pg_isready` first succeeds, so
/// the first connection of a deploy can be refused; the command retries
/// for about a minute before it gives up.
///
/// # Errors
///
/// Returns an error with the fixed sentence when the database still
/// refuses the connection after the last attempt.
async fn connect_with_retry(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    for attempt in 1..=MIGRATE_CONNECT_ATTEMPTS {
        match sqlx::query("SELECT 1").execute(pool).await {
            Ok(_) => return Ok(()),
            Err(err) if attempt == MIGRATE_CONNECT_ATTEMPTS => {
                let failure = upstream_error::report_sqlx(&MIGRATE_CONTEXT, &err);
                anyhow::bail!("{failure}");
            }
            Err(err) => {
                tracing::warn!(
                    attempt,
                    error = %err,
                    "the database is not accepting connections yet; retrying"
                );
                tokio::time::sleep(MIGRATE_CONNECT_DELAY).await;
            }
        }
    }
    Ok(())
}

/// Idempotently seed exactly one bootstrap admin account from
/// `AUTH_BOOTSTRAP_EMAIL`/`AUTH_BOOTSTRAP_PASSWORD`
/// ([`Config::auth_bootstrap_email`]/[`Config::auth_bootstrap_password`]),
/// so a fresh deployment has a way in before any other account exists.
///
/// # Idempotent by construction, not by a pre-check
///
/// This does not check "does the bootstrap admin already exist" before
/// inserting — it just tries the insert and treats the natural outcome of
/// re-running it (the bootstrap e-mail already taken) as "already seeded,
/// nothing to do", logged at `info`. ADM-11 adds a second path to that
/// same outcome: the username is the lowercased bootstrap e-mail (D12),
/// so a re-run now trips the username side of [`lakehouse_store::StoreError::FieldConflict`]
/// from [`lakehouse_store::identity::create_user`] before the insert even
/// reaches the e-mail unique index's [`lakehouse_store::StoreError::Conflict`].
/// Both mean "already seeded" and both are handled the same way. Every
/// other failure logs at `error` and leaves the process to boot anyway —
/// a broken bootstrap-admin seed must not stop [`run`] from serving the
/// rest of the API.
///
/// # What happens when the env vars are absent
///
/// Logs a `tracing::warn!` naming exactly which two variables to set and
/// returns, seeding nothing. Never a hardcoded fallback credential — an
/// unset bootstrap admin means "no way in yet", not "log in with a value
/// nobody typed".
///
/// The created identity is `must_change_password = true` (see
/// `0019_auth.sql`/[`lakehouse_auth::password`]'s doc comments): it can log
/// in, but [`crate::routes::auth::change_password`] refuses to let it stay
/// on that credential without proving a fresh password client-side.
async fn bootstrap_admin(state: &AppState) {
    let (Some(email), Some(password)) = (
        state.config.auth_bootstrap_email.clone(),
        state.config.auth_bootstrap_password.clone(),
    ) else {
        tracing::warn!(
            "no bootstrap admin configured: set AUTH_BOOTSTRAP_EMAIL and \
             AUTH_BOOTSTRAP_PASSWORD to create one on next startup"
        );
        return;
    };
    let Some(pool) = state.pg.as_deref() else {
        tracing::warn!("cannot seed bootstrap admin: no Postgres pool is configured");
        return;
    };

    let input = lakehouse_store::identity::InviteUserInput {
        name: "Bootstrap Admin".to_owned(),
        // ADM-11 D12: the username is the lowercased bootstrap e-mail —
        // the local login accepts the same string for either field.
        username: email.to_lowercase(),
        email: Some(email),
        roles: vec!["Platform Admin".to_owned()],
        tenants: Vec::new(),
    };
    let user = match lakehouse_store::identity::create_user(pool, &input).await {
        Ok(user) => user,
        Err(
            lakehouse_store::StoreError::Conflict | lakehouse_store::StoreError::FieldConflict(_),
        ) => {
            tracing::info!("bootstrap admin already exists; nothing to seed");
            return;
        }
        Err(err) => {
            tracing::error!(%err, "failed to seed bootstrap admin");
            return;
        }
    };

    let Ok(user_id) = user.id.parse() else {
        tracing::error!("bootstrap admin was created but its id did not parse as a UUID");
        return;
    };
    let password = lakehouse_auth::Secret::new(password);
    if let Err(err) =
        lakehouse_auth::password::create_local_identity(pool, user_id, &password, true).await
    {
        tracing::error!(%err, "bootstrap admin user was created but its password identity was not");
        return;
    }
    tracing::info!("bootstrap admin seeded; must_change_password = true");
}

/// Fixed name of the service identity [`bootstrap_agent_run_service`]
/// provisions. Unique (`service_identity_name_unique`), so a second boot
/// finds the same row instead of erroring or creating a duplicate — the
/// same idempotency shape [`bootstrap_admin`] uses for its own fixture
/// (`app_user.email` unique) and `tests/parity.rs`'s harness fixture uses
/// for its own (`PARITY_SERVICE_IDENTITY_NAME`).
const AGENT_RUN_SERVICE_IDENTITY_NAME: &str = "agent-run-scheduler";

/// Fixed name of the service identity
/// [`bootstrap_pipeline_run_service`] provisions — same
/// `<domain>-run-scheduler` shape as [`AGENT_RUN_SERVICE_IDENTITY_NAME`]
/// (WS4 item G3).
const PIPELINE_RUN_SERVICE_IDENTITY_NAME: &str = "authored-pipeline-scheduler";

/// Fixed name of the service identity [`bootstrap_alerts_run_service`]
/// provisions — same `<domain>-run-scheduler` shape as
/// [`AGENT_RUN_SERVICE_IDENTITY_NAME`].
const ALERTS_RUN_SERVICE_IDENTITY_NAME: &str = "alerts-run-scheduler";

/// Fixed name of the service identity
/// [`bootstrap_lakehouse_maintenance_service`] provisions — same
/// `<domain>-<role>` naming as the other service identities above, though
/// this one is not a `-run-scheduler`: it authenticates a read of the
/// maintenance policy list, not a scheduled run trigger.
const LAKEHOUSE_MAINTENANCE_SERVICE_IDENTITY_NAME: &str = "lakehouse-maintenance-policy-reader";

/// Fixed name of the service identity [`bootstrap_ingest_run_service`]
/// provisions — same `<domain>-<role>` naming as
/// [`LAKEHOUSE_MAINTENANCE_SERVICE_IDENTITY_NAME`]: this identity reads,
/// it does not run a schedule trigger itself (the ingest job is triggered
/// per-connector by `POST /api/connectors/{id}/ingest/run`, which a human
/// or `agent:manage`/`connector:manage` principal calls — not this
/// identity).
const INGEST_SERVICE_IDENTITY_NAME: &str = "ingest-run-service";

/// Fixed name of the service identity [`bootstrap_gold_export_service`]
/// provisions — same `<domain>-run-scheduler` shape as
/// [`AGENT_RUN_SERVICE_IDENTITY_NAME`] (gold-publish-per-mart plan T1:
/// `dagster/dispar_orchestrate/gold_export.py`'s nightly schedule could
/// authenticate nowhere, so it got `401` at `auth_gate` every night).
const GOLD_EXPORT_SERVICE_IDENTITY_NAME: &str = "gold-export-scheduler";

/// Idempotently seed the ONE service identity + credential that lets
/// Dagster's digital-employee schedule factory
/// (`dagster/dispar_orchestrate/agent_runs.py`) authenticate against
/// `POST /api/agents/employees/{id}/run`, from
/// [`Config::agent_run_token`].
///
/// # Why this exists at all
///
/// `POST /api/agents/employees/{id}/run`'s [`crate::policy::POLICY_TABLE`]
/// entry is `Policy::RequiresAuth` — a FLOOR, not a ceiling (see that
/// table's own doc comment on `/api/alerts/run`/`/api/gold/export/{mart}`
/// for the same shape): `crate::policy::auth_gate` demands a real,
/// authenticated [`lakehouse_auth::Principal`] BEFORE
/// `routes::agents::check_employee_run_auth`'s own `x-run-token` check
/// ever runs. A compose stack that sets `AGENT_RUN_TOKEN` for Dagster to
/// send as `x-run-token` but never mints Dagster a credential to
/// authenticate WITH still gets 401 at the `auth_gate` layer, before the
/// route's own token check is reached — exactly the gap
/// `gold_export_job` (commit `f8bccc8`) and `agent_run_job` (commit
/// `1c299db`) were left deliberately unscheduled over. This function
/// closes it: it seeds Dagster a real [`lakehouse_auth::Principal`] that
/// authenticates via `Authorization: Bearer <AGENT_RUN_TOKEN>` (opaque —
/// routed to [`lakehouse_auth::service_token::ServiceTokenAuthenticator`]
/// by `crate::auth`'s bearer-shape dispatch), scoped to EXACTLY
/// `agent:manage` — nothing broader, never `*:*`.
///
/// Reusing [`Config::agent_run_token`] (rather than minting a second,
/// bootstrap-only secret) is deliberate: it is already the exact value
/// `routes::agents::check_employee_run_auth` matches against `x-run-token`,
/// already threaded to both `lakehouse-api` and
/// `dagster-code-location` in compose, and already documented in
/// `docs/CONFIGURATION.md` — one env var, one meaning ("the credential Dagster's
/// scheduled agent runs use"), satisfied twice (as the bearer credential
/// AND as the `x-run-token` header), matching
/// `routes::agents::check_employee_run_auth`'s own preference for the
/// token branch (`RunAuth::Token`, `trigger = "schedule"`) whenever both
/// are present and match.
///
/// # Idempotent by construction, not by a pre-check
///
/// Same shape as [`bootstrap_admin`]: this tries
/// [`lakehouse_store::identity::create_service_identity`] and treats its
/// natural failure mode on a re-run
/// (`service_identity.name` already taken, surfaced as
/// [`lakehouse_store::StoreError::Conflict`]) as "already seeded", looking
/// up the existing identity's id instead of erroring. The credential side
/// is idempotent for a different, complementary reason:
/// [`lakehouse_auth::service_token::ensure_service_credential`] inserts
/// with `ON CONFLICT (token_hash) DO NOTHING`, so re-hashing and
/// re-inserting the SAME configured token on every restart is a no-op —
/// the existing credential is never duplicated, revoked, or replaced. If
/// `AGENT_RUN_TOKEN` is rotated to a new value, the old credential row is
/// left untouched (so an in-flight caller using the old token is not
/// abruptly cut off mid-restart) and a second, additional credential is
/// seeded for the new value — exactly how a human rotating their own
/// password keeps their old session alive until it naturally expires.
///
/// # What happens when `AGENT_RUN_TOKEN` is absent
///
/// Logs a `tracing::warn!` and returns, seeding NOTHING — no identity, no
/// credential — same posture as [`bootstrap_admin`] when its own two env
/// vars are unset. Scheduled digital employees simply cannot run yet,
/// which is the existing, safe, documented (`gold_export_job`-precedent)
/// posture this task is closing, not weakening.
///
/// The body below delegates to [`bootstrap_service_run_identity`], the
/// shared core [`bootstrap_alerts_run_service`] also calls (WS0 item 11) —
/// this function's own signature and behavior are unchanged by that
/// extraction, so every existing test that calls it directly keeps
/// passing unmodified.
async fn bootstrap_agent_run_service(state: &AppState) {
    bootstrap_service_run_identity(
        state,
        state.config.agent_run_token.clone(),
        AGENT_RUN_SERVICE_IDENTITY_NAME,
        // ONLY `agent:manage` — never `*:*`. This identity must not be
        // able to do anything beyond running a digital employee.
        // `routes::agents::run_employee` DOES check this permission.
        vec!["agent:manage".to_owned()],
        "AGENT_RUN_TOKEN",
    )
    .await;
}

/// Idempotently seed the ONE service identity + credential that lets
/// Dagster's authored-pipeline schedule factory
/// (`dagster/dispar_orchestrate/authored_factory.py`, Phase E) authenticate
/// against `lakehouse-api`, from [`Config::pipeline_run_token`] — the exact
/// same `auth_gate`-floor problem [`bootstrap_agent_run_service`]/
/// [`bootstrap_alerts_run_service`]/[`bootstrap_lakehouse_maintenance_service`]/
/// [`bootstrap_ingest_run_service`] solve for their own callers, reusing
/// the identical mechanism rather than a fifth, near-duplicate
/// implementation (WS4 item G3; Baseline dependency 7 — the generalized
/// [`bootstrap_service_run_identity`] core is reused, not redefined).
///
/// # Why this identity is scoped to `pipeline:read` AND `pipeline:write`
///
/// `authored_factory.py`'s job is not read-only: it both lists authored
/// pipeline definitions (`GET /api/pipelines?engine=authored`, gated by
/// `Policy::RequiresPermission("pipeline:read")` — `policy.rs`) AND, once
/// Phase E lands, triggers/updates the authored jobs it builds from them
/// (`POST /api/pipelines/{id}/trigger`, `POST /api/pipelines/{id}/status`,
/// gated by `pipeline:write`). A service identity's `scopes` column is an
/// array, not a single value — `0002_seed_identity.sql` already seeds
/// other identities with several tokens (e.g. `ARRAY['query:read',
/// 'catalog:read']`) — so there is no need to pick one permission that
/// covers both: this identity is scoped to exactly `pipeline:read` and
/// `pipeline:write`, nothing broader, never `*:*`, never
/// `catalog:write`/`connector:manage`, which this caller never touches. A
/// leaked `PIPELINE_RUN_TOKEN` lets its holder operate authored pipelines,
/// and nothing else.
///
/// A previous version of this comment claimed `pipeline:write` alone was
/// "the smallest single permission covering both" reads and writes. That
/// was false: `PermissionSet::has` (`lakehouse-auth/src/permissions.rs`)
/// matches resource AND action exactly, so `pipeline:write` never
/// satisfies a `pipeline:read` check. The scheduler got a 403 on the one
/// route it exists to call (`GET /api/pipelines`), `_fetch_authored_
/// pipelines` degraded honestly to an empty list, and no authored pipeline
/// ever ran — silently, with no error surfaced anywhere (WS4 item G3
/// follow-up fix).
///
/// # What happens when `PIPELINE_RUN_TOKEN` is absent
///
/// Logs a `tracing::warn!` and returns, seeding NOTHING — no identity, no
/// credential — same posture as every other `bootstrap_*_run_service`
/// above when its own token is unset. Phase E's schedule factory simply
/// cannot authenticate yet, which is the existing, safe, documented
/// posture this task follows, not a new one.
async fn bootstrap_pipeline_run_service(state: &AppState) {
    bootstrap_service_run_identity(
        state,
        state.config.pipeline_run_token.clone(),
        PIPELINE_RUN_SERVICE_IDENTITY_NAME,
        // `pipeline:read` AND `pipeline:write` — never `*:*`. See this
        // function's own doc comment for why both are needed (the
        // scheduler both lists and triggers authored pipelines) and why
        // an array of two scopes, not one permission, is the correct fix.
        vec!["pipeline:read".to_owned(), "pipeline:write".to_owned()],
        "PIPELINE_RUN_TOKEN",
    )
    .await;
}

/// Lets `dagster/dispar_orchestrate/alerts_run.py`'s scheduled trigger
/// authenticate against `POST /api/alerts/run`'s `Policy::RequiresAuth`
/// floor, from [`Config::agent_run_token`]'s sibling,
/// `Config::alerts_run_token` — the exact same `auth_gate`-floor problem
/// [`bootstrap_agent_run_service`] solves for digital-employee runs,
/// reusing the identical mechanism rather than a second, near-duplicate
/// implementation.
///
/// # Why this identity gets NO scopes
///
/// Unlike the agent-run identity, this one is seeded with an EMPTY scope
/// list. `POST`/`GET /api/alerts/run` is `Policy::RequiresAuth`
/// (`policy::POLICY_TABLE`) — any authenticated principal clears that
/// floor — and `routes::alerts::run`'s handler body checks no permission
/// at all: `routes::alerts::check_run_token` only compares the
/// `x-run-token` header (or falls back to requiring a
/// `PrincipalId::Service` principal) once `ALERTS_RUN_TOKEN` is set, which
/// it is here. The `x-run-token` check is what actually gates this route;
/// authenticating at all is enough to clear the floor. Granting this
/// identity `alert:write` (the permission `POST`/`PUT`/`DELETE
/// /api/alerts` require) would be strictly more privilege than the route
/// it authenticates for ever inspects — a leaked `ALERTS_RUN_TOKEN` would
/// then also let its holder create, edit, or delete alert rules, not just
/// trigger a run. An empty [`lakehouse_auth::PermissionSet`] still
/// authenticates (`verify_service_token` builds it from
/// `service_identity.scopes` regardless of whether that array is empty)
/// and satisfies `RequiresAuth`; it simply satisfies no
/// `RequiresPermission` check, which this route never performs.
async fn bootstrap_alerts_run_service(state: &AppState) {
    bootstrap_service_run_identity(
        state,
        state.config.alerts_run_token.clone(),
        ALERTS_RUN_SERVICE_IDENTITY_NAME,
        Vec::new(),
        "ALERTS_RUN_TOKEN",
    )
    .await;
}

/// Lets `dagster/dispar_orchestrate/maintenance.py`'s maintenance job
/// authenticate against `GET /api/lakehouse/maintenance-policies`'s
/// `Policy::RequiresAuth` floor, from
/// [`Config::lakehouse_maintenance_token`] — the exact same `auth_gate`-
/// floor problem [`bootstrap_agent_run_service`]/
/// [`bootstrap_alerts_run_service`] solve for their own callers, reusing
/// the identical mechanism rather than a third, near-duplicate
/// implementation.
///
/// # Why this identity gets NO scopes
///
/// `GET /api/lakehouse/maintenance-policies` is `Policy::RequiresAuth`
/// (`policy::POLICY_TABLE`) — any authenticated principal clears that
/// floor — and its handler, `routes::lakehouse::list_maintenance_policies`,
/// checks no permission at all: it returns the maintenance policy list to
/// any caller who authenticates. The policy list itself carries no secret.
/// Granting this identity `catalog:read` would be strictly more privilege
/// than the route it authenticates for ever inspects — a leaked
/// `LAKEHOUSE_MAINTENANCE_TOKEN` would then also let its holder read the
/// whole Iceberg catalog, not just the maintenance policy list. An empty
/// [`lakehouse_auth::PermissionSet`] still authenticates
/// (`verify_service_token` builds it from `service_identity.scopes`
/// regardless of whether that array is empty) and satisfies
/// `RequiresAuth`; it simply satisfies no `RequiresPermission` check,
/// which this route never performs.
async fn bootstrap_lakehouse_maintenance_service(state: &AppState) {
    bootstrap_service_run_identity(
        state,
        state.config.lakehouse_maintenance_token.clone(),
        LAKEHOUSE_MAINTENANCE_SERVICE_IDENTITY_NAME,
        Vec::new(),
        "LAKEHOUSE_MAINTENANCE_TOKEN",
    )
    .await;
}

/// Lets `dagster/dispar_orchestrate`'s ingest schedule factory
/// authenticate against `GET /api/connectors/ingestible`'s
/// `Policy::RequiresPermission("ingest:read")` and a CDC connector's
/// `dial` read (the change-capture applier's), from
/// [`Config::ingest_service_token`] — the exact same `auth_gate`-floor
/// problem [`bootstrap_agent_run_service`]/[`bootstrap_alerts_run_service`]/
/// [`bootstrap_lakehouse_maintenance_service`] solve for their own
/// callers, reusing the identical mechanism rather than a fourth,
/// near-duplicate implementation.
///
/// # Why this identity is scoped to `ingest:read` ONLY (WS3 plan review X7)
///
/// This caller reads connector rows (`GET /api/connectors/ingestible`,
/// `routes::connectors::list_ingestible`) and a CDC connector's `dial`
/// (the applier's) — it never creates, updates, or
/// deletes a connector.
/// `connector:manage` would be a STRICTLY BROADER grant than this caller
/// ever needs: a leaked `INGEST_SERVICE_TOKEN` would then also let its
/// holder create, edit, or delete connectors, not just list and read the
/// ones already there. `ingest:read` is exactly what
/// `routes::connectors::list_ingestible` (and every other route this
/// identity calls) checks — nothing broader, never `connector:manage`,
/// never `*:*`.
async fn bootstrap_ingest_run_service(state: &AppState) {
    bootstrap_service_run_identity(
        state,
        state.config.ingest_service_token.clone(),
        INGEST_SERVICE_IDENTITY_NAME,
        vec!["ingest:read".to_owned()],
        "INGEST_SERVICE_TOKEN",
    )
    .await;
}

/// Lets `dagster/dispar_orchestrate/gold_export.py`'s nightly
/// `gold_export_schedule` authenticate against `POST /api/gold/export/{mart}`'s
/// `Policy::RequiresAuth` floor, from [`Config::gold_export_run_token`] —
/// the exact same `auth_gate`-floor problem
/// [`bootstrap_agent_run_service`]/[`bootstrap_alerts_run_service`]/
/// [`bootstrap_lakehouse_maintenance_service`]/[`bootstrap_ingest_run_service`]
/// solve for their own callers, reusing the identical mechanism rather
/// than a fifth, near-duplicate implementation (gold-publish-per-mart
/// plan T1: the schedule's nightly run reached the router and got `401`
/// at `auth_gate`, every night, because no identity existed for it).
///
/// # Why this identity gets exactly one scope
///
/// `POST /api/gold/export/{mart}` is `Policy::RequiresAuth`
/// (`policy::POLICY_TABLE`) — a FLOOR, not a ceiling: `auth_gate` demands
/// a real, authenticated [`lakehouse_auth::Principal`] before the handler
/// (and `routes::gold::check_export_token`'s own gate) ever runs. The
/// caller sends the ONE configured value two ways
/// (`gold_export.py::_headers`, same shape as `alerts_run.py`):
/// `Authorization: Bearer <GOLD_EXPORT_RUN_TOKEN>` clears the floor, and
/// `x-run-token: <GOLD_EXPORT_RUN_TOKEN>` satisfies
/// `check_export_token`'s token branch — which is what actually gates the
/// export. The write route inspects no permission, so it needs no scope.
///
/// SEC-66 made the Gold GETs permission-gated (`gold:read`), and this same
/// schedule calls `GET /api/gold/publications` to learn which marts are
/// switched on. A principal with no scopes authenticates but would now be
/// refused at `auth_gate`, so this identity is seeded with exactly
/// `gold:read` — the narrowest grant the GETs require. It deliberately
/// does NOT get `gold:export`: a leaked `GOLD_EXPORT_RUN_TOKEN` would
/// then also pass every permission check keyed to `gold:export` (e.g.
/// the per-mart publication toggle, whose UI decision is "who may switch
/// publishing on", not "may the scheduler flip it"). Migration
/// `0153_sec66_read_permissions.sql` grants the same single scope to the
/// identity on an existing deployment, where this bootstrap reuses rather
/// than rewrites the row.
///
/// # What happens when `GOLD_EXPORT_RUN_TOKEN` is absent
///
/// Logs a `tracing::warn!` and returns, seeding NOTHING — no identity, no
/// credential — same posture as every other `bootstrap_*_run_service`
/// when its own token is unset. The schedule is still registered
/// (`gold_export.py`, `DefaultScheduleStatus::RUNNING` posture) and its
/// nightly run still fails loudly (`401`/`503`), which is the honest,
/// visible failure mode, not a silent one.
async fn bootstrap_gold_export_service(state: &AppState) {
    bootstrap_service_run_identity(
        state,
        state.config.gold_export_run_token.clone(),
        GOLD_EXPORT_SERVICE_IDENTITY_NAME,
        vec!["gold:read".to_owned()],
        "GOLD_EXPORT_RUN_TOKEN",
    )
    .await;
}

/// Idempotently seed ONE service identity + credential that lets a
/// Dagster job authenticate against a token-guarded, `RequiresAuth`
/// route — the shared core [`bootstrap_agent_run_service`],
/// [`bootstrap_alerts_run_service`],
/// [`bootstrap_lakehouse_maintenance_service`], and
/// [`bootstrap_ingest_run_service`] all call. See
/// [`bootstrap_agent_run_service`]'s doc comment for the full "why this
/// exists at all" rationale — every caller hits the identical `auth_gate`
/// floor problem, on `POST /api/agents/employees/{id}/run`,
/// `POST /api/alerts/run`, and
/// `GET /api/lakehouse/maintenance-policies` respectively.
///
/// `identity_name` must be a fixed, unique `service_identity.name` (its
/// own `UNIQUE` constraint is what makes this idempotent across restarts,
/// same as [`bootstrap_admin`]'s `app_user.email` unique constraint).
/// `scopes` should be the narrowest set the caller's route needs — never
/// `*:*`; empty when the route checks no permission (see
/// [`bootstrap_alerts_run_service`]'s doc comment for why that is the
/// right choice there). `token` is `None` when the caller's own token env
/// var is unset, in which case this seeds nothing at all (see
/// [`bootstrap_agent_run_service`]'s doc comment, "What happens when ...
/// is absent").
///
/// Idempotency and rotation behavior are identical for every caller: see
/// [`bootstrap_agent_run_service`]'s doc comment section "Idempotent by
/// construction, not by a pre-check".
async fn bootstrap_service_run_identity(
    state: &AppState,
    token: Option<String>,
    identity_name: &'static str,
    scopes: Vec<String>,
    missing_token_env_var: &str,
) {
    let Some(token) = token else {
        tracing::warn!(
            "no {identity_name} service credential configured: set {missing_token_env_var} to \
             let its Dagster schedule authenticate (the schedule stays inert until then)"
        );
        return;
    };
    let Some(pool) = state.pg.as_deref() else {
        tracing::warn!(
            "cannot seed {identity_name} service identity: no Postgres pool is configured"
        );
        return;
    };

    let environment = if state.config.is_dev {
        "development"
    } else {
        "production"
    };
    let input = lakehouse_store::identity::CreateServiceIdentityInput {
        name: identity_name.to_owned(),
        scopes,
        environment: environment.to_owned(),
    };
    let service_identity_id =
        match lakehouse_store::identity::create_service_identity(pool, &input).await {
            Ok(identity) => {
                let Ok(id) = identity.id.parse() else {
                    tracing::error!(
                        "{identity_name} service identity was created but its id did not parse \
                         as a UUID"
                    );
                    return;
                };
                id
            }
            Err(lakehouse_store::StoreError::Conflict) => {
                tracing::info!("{identity_name} service identity already exists; reusing it");
                let Some(id) = find_service_identity_id_by_name(pool, identity_name).await else {
                    tracing::error!(
                        "{identity_name} service identity name is taken but its id could not be \
                         resolved"
                    );
                    return;
                };
                id
            }
            Err(err) => {
                tracing::error!(%err, "failed to seed {identity_name} service identity");
                return;
            }
        };

    let token = lakehouse_auth::Secret::new(token);
    if let Err(err) =
        lakehouse_auth::service_token::ensure_service_credential(pool, service_identity_id, &token)
            .await
    {
        tracing::error!(%err, "{identity_name} service identity was seeded but its credential was not");
        return;
    }
    tracing::info!("{identity_name} service credential seeded");
}

/// Look up an existing `service_identity.id` by its unique `name`. Called
/// from the [`bootstrap_service_run_identity`] Conflict branch shared by
/// [`bootstrap_agent_run_service`], [`bootstrap_alerts_run_service`], and
/// [`bootstrap_lakehouse_maintenance_service`], where a row with this name
/// is already known to exist — `None` there means the row vanished between
/// the failed insert and this lookup (logged by the caller as an error,
/// not a panic).
async fn find_service_identity_id_by_name(pool: &sqlx::PgPool, name: &str) -> Option<uuid::Uuid> {
    let row: Option<(uuid::Uuid,)> =
        sqlx::query_as("SELECT id FROM service_identity WHERE name = $1")
            .bind(name)
            .fetch_optional(pool)
            .await
            .ok()?;
    row.map(|(id,)| id)
}

/// Resolves once ctrl-c is received, so `axum::serve` can shut down
/// gracefully.
async fn shutdown_signal() {
    // `unwrap`/`expect` are denied outside tests; a failure to install the
    // ctrl-c handler is logged and treated as "never shuts down early"
    // rather than panicking the process.
    if let Err(err) = tokio::signal::ctrl_c().await {
        tracing::error!(%err, "failed to install ctrl-c handler");
        std::future::pending::<()>().await;
    }
}

/// Spawn the background task that writes the summary rows of the closed
/// audit-compaction windows (`SEC-75`, plan `adm-130`, decision 3).
///
/// The trail records the first failure of a source, a principal and a
/// route per window and counts the rest; when the window has closed, one
/// summary row says how many failures came after it. This task runs every
/// minute (missed ticks skipped), like [`spawn_auth_cleanup`] runs every
/// hour. An error, or storage that is not configured, is logged and never
/// takes the process down. Without a Postgres pool, logs once and spawns
/// nothing.
fn spawn_audit_compaction(state: &AppState) {
    if state.pg.is_none() {
        tracing::warn!("no Postgres pool configured; audit-compaction sweep will not run");
        return;
    }
    let state = state.clone();

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            match audit_compaction::sweep(&state).await {
                Ok(counts) if counts.summaries > 0 || counts.deleted > 0 => tracing::info!(
                    summaries = counts.summaries,
                    deleted = counts.deleted,
                    "audit compaction sweep complete",
                ),
                Ok(_) => {}
                Err(err) => tracing::warn!(%err, "audit compaction sweep failed"),
            }
        }
    });
}

/// Spawn the background task that periodically purges expired sessions,
/// revoked service credentials, and stale throttle rows (SEC-5). Runs
/// once at start and then every hour via `tokio::time::interval` (missed
/// ticks skipped). Logs counts at `info` and an error at `warn`; an error
/// never takes the process down. Without a Postgres pool, logs once and
/// spawns nothing.
fn spawn_auth_cleanup(state: &AppState) {
    let Some(pool) = state.pg.clone() else {
        tracing::warn!("no Postgres pool configured; auth-cleanup background task will not run");
        return;
    };
    // `ADM-8`: how long the records are kept and how wide the throttle
    // window is may come from the console's saved settings, so they are
    // resolved on every sweep rather than read once at start-up.
    let state = state.clone();

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(3600));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let run = || async {
            let sign_in = crate::runtime_settings::sign_in(&state).await;
            let retention = time::Duration::days(i64::from(sign_in.retention_days));
            let throttle_window = time::Duration::seconds(i64::from(sign_in.failure_window_secs));
            match lakehouse_auth::cleanup::purge(&pool, retention, throttle_window).await {
                Ok(counts) => {
                    tracing::info!(
                        session_rows = counts.sessions,
                        service_credential_rows = counts.service_credentials,
                        throttle_rows = counts.throttle_entries,
                        "auth cleanup purge complete",
                    );
                }
                Err(err) => {
                    tracing::warn!(%err, "auth cleanup purge failed");
                }
            }
        };

        // Run once at start before entering the hourly loop.
        run().await;

        loop {
            interval.tick().await;
            run().await;
        }
    });
}

/// Spawn the hourly sweep of abandoned chunked-upload sessions (`DATA-17`
/// decision 8): sessions older than `UPLOAD_SESSION_TTL_HOURS` are aborted in
/// storage and removed (`upload_sweep`). The first tick is immediate, so a
/// restart after a long outage clears what expired meanwhile; missed ticks
/// are skipped. An error, or storage that is not configured, is logged and
/// never takes the process down. Without a Postgres pool, logs once and
/// spawns nothing.
fn spawn_upload_session_sweep(state: &AppState) {
    let Some(pool) = state.pg.clone() else {
        tracing::warn!("no Postgres pool configured; upload-session sweep will not run");
        return;
    };
    let config = state.config.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(3600));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let store = match upload_store::UploadStore::connect(&config).await {
                Ok(store) => store,
                Err(err) => {
                    tracing::warn!(%err, "upload-session sweep skipped: storage is not usable");
                    continue;
                }
            };
            match upload_sweep::sweep_stale_sessions(&pool, &store, config.upload_session_ttl_hours)
                .await
            {
                Ok(done) if done.removed > 0 || done.failed > 0 => tracing::info!(
                    removed = done.removed,
                    failed = done.failed,
                    "upload-session sweep complete"
                ),
                Ok(_) => {}
                Err(err) => tracing::warn!(%err, "upload-session sweep failed"),
            }
        }
    });
}

/// Spawn the background task that removes dashboards and charts that have been
/// in the trash for more than 30 days (`BI-18` part C, part 2). Runs once at
/// start and then every hour, like [`spawn_auth_cleanup`] (missed ticks
/// skipped), on the API's own runtime: the dashboards live in `ClickHouse`, so
/// no Postgres pool is needed for them and every replica may run it (the
/// removal is idempotent). Reports (`BI-18` part D) live in Postgres and are
/// swept from it, by one `DELETE` of the rows past 30 days, when there is a
/// pool.
///
/// Fail closed: `lakehouse_bi::trash::purge_expired` reads the expired ids
/// before it writes anything, so a sweep that cannot read deletes nothing; the
/// error is logged under a reference and the next tick tries again. An error
/// never takes the process down.
fn spawn_trash_sweep(state: &AppState) {
    let ch = state.clickhouse.clone();
    let pg = state.pg.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(3600));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            // BI-18 part D (T1): reports in the trash go after the same 30
            // days. A failure is logged and the next tick tries again.
            if let Some(pg) = pg.as_deref() {
                match lakehouse_store::dashboard_reports::purge_expired(
                    pg,
                    lakehouse_bi::trash::RETENTION_DAYS,
                )
                .await
                {
                    Ok(0) => {}
                    Ok(reports) => {
                        tracing::info!(reports, "dashboard trash sweep removed expired reports");
                    }
                    Err(err) => {
                        tracing::warn!(%err, "expired reports were not removed; the next sweep retries");
                    }
                }
            }
            match lakehouse_bi::trash::purge_expired(&ch).await {
                Ok(purged) if purged.boards + purged.charts > 0 => {
                    // BI-19 B1 review R8: a dashboard removed for good takes its
                    // permission rules and mark with it (migration 0103 says so).
                    // The ids are tombstoned by now, so a failure here is logged
                    // and cannot be retried; the leftover rows name an id that
                    // no dashboard has any more.
                    if let Some(pg) = pg.as_deref() {
                        for id in &purged.board_ids {
                            if let Err(err) =
                                lakehouse_store::dashboard_access::delete_item(pg, "board", id)
                                    .await
                            {
                                tracing::warn!(%err, "permission rules of a purged dashboard were not removed");
                            }
                            // BI-19 part E (D15) and the part A review note: a purged
                            // dashboard's comments (and, with them, their mentions) and
                            // its public-link row go too. `board_id` has no foreign key.
                            if let Err(err) =
                                lakehouse_store::dashboard_comments::delete_for_board(pg, id).await
                            {
                                tracing::warn!(%err, "comments of a purged dashboard were not removed");
                            }
                            if let Err(err) = lakehouse_store::public_links::delete(pg, id).await {
                                tracing::warn!(%err, "public link of a purged dashboard was not removed");
                            }
                        }
                    }
                    tracing::info!(
                        boards = purged.boards,
                        charts = purged.charts,
                        "dashboard trash sweep removed expired items",
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    let _logged = upstream_error::report_ch(&upstream_error::DATABASE, &err);
                    tracing::warn!("dashboard trash sweep could not run; nothing was deleted");
                }
            }
        }
    });
}

/// Spawn the daily job that removes connector run log lines and attempts older
/// than [`lakehouse_store::connector_run::LOG_RETENTION_DAYS`] days (`SRC-11`
/// decisions D5 and D6). It runs once at start (the first tick is immediate)
/// and then every 24 hours, missed ticks skipped. Only the lines and the
/// attempts go: the run rows and every per-table result stay. An error is
/// logged at `warn` and never takes the process down; the next pass removes
/// what this one missed. Without a Postgres pool, logs once and spawns
/// nothing.
fn spawn_run_log_cleanup(state: &AppState) {
    let Some(pool) = state.pg.clone() else {
        tracing::warn!("no Postgres pool configured; run-log cleanup background task will not run");
        return;
    };
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_hours(24));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let cutoff = time::OffsetDateTime::now_utc()
                - time::Duration::days(lakehouse_store::connector_run::LOG_RETENTION_DAYS);
            match lakehouse_store::connector_run::purge_older_than(&pool, cutoff).await {
                Ok(purged) => {
                    tracing::info!(
                        log_lines = purged.lines,
                        attempts = purged.attempts,
                        "connector run-log cleanup complete",
                    );
                }
                Err(err) => {
                    tracing::warn!(%err, "connector run-log cleanup failed");
                }
            }
        }
    });
}

/// The boot warning's text: what a deployment without `CATALOG_TENANT_ID`
/// gives up, and what to set.
///
/// A constant, not a literal in the call, so the test can read the words
/// an operator reads (`SEC-50` D7).
///
/// `SEC-50` slice 2 T9 (`SEC-50` D7): the warning names EVERY path that
/// reads the shared catalog and needs the setting — Query Studio's
/// `SHOW`-family statements, the `Dagster`-job half of `GET /api/pipelines`,
/// the authored pipelines and the Gold export (`SEC-50`'s first slice), and
/// now the dashboards (tiles, rows, downloads, SQL sources), the embeds, the
/// public links, the alerts and digests, the reports, and the PDF and
/// `PNG` chart images (`SEC-50` slice 2). Nothing is named as merely
/// "later" any more: with the setting unset, every one of them is refused
/// for a caller who does not own the shared catalog.
const CATALOG_TENANT_UNCONFIGURED_WARNING: &str = "CATALOG_TENANT_ID is not set: on a deployment with more than one tenant, \
     the shared catalog and the Dagster-job half of GET /api/pipelines are \
     refused for every principal without the unrestricted grant, and so is \
     every path that reads that same shared catalog: the authored pipelines \
     and the Gold export, the dashboards (tiles, rows, downloads and SQL \
     sources), the embeds, the public links, the alerts and digests, the \
     reports, and the PDF and chart-image exports. Set it to the id of the \
     tenant that owns this deployment's shared catalog to restore access for \
     that tenant's members (docs/OPERATIONS.md).";

/// Log ONCE at boot when this deployment refuses the shared catalog and
/// `Dagster`-job list to tenant-scoped callers because nobody has said who
/// owns them.
///
/// At boot, not per request: the condition cannot change between requests
/// without a restart (it reads `Config`), and a per-request warning on a
/// read-heavy route would bury the one line an operator needs to see. The
/// tenant COUNT is deliberately not consulted here — that needs the pool,
/// which may not be reachable yet at this point in startup, and the route
/// itself already treats a single-tenant deployment as never refused. So
/// this says what is configured, never what will happen to a given request.
///
/// `SEC-50` D7: the boot warning names every path that reads the
/// shared catalog and needs the setting, so an operator reads what the
/// setting is for and not only that it is missing.
///
/// `SEC-50` slice 2 T9 (`SEC-50` D7): it names every path that reads the
/// shared catalog — the `SEC-20` surfaces, `SEC-50`'s first slice, and
/// every site `SEC-50` slice 2 gated (dashboards, embeds, public links,
/// alerts and digests, reports, PDF and chart images). The old
/// "gated in `SEC-50`'s next slice" wording is gone with the slice.
fn warn_if_catalog_tenant_unconfigured(config: &config::Config) {
    if config.catalog_tenant_id.is_none() {
        tracing::warn!("{CATALOG_TENANT_UNCONFIGURED_WARNING}");
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use axum::body::to_bytes;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;

    /// `SEC-50` D7: the boot warning names every path that reads the shared
    /// catalog, so an operator reads what the setting is for and not only
    /// that it is missing.
    ///
    /// `SEC-50` slice 2 T9: the list is now the whole set — the `SEC-20`
    /// surfaces, slice 1's two paths, and every site slice 2 gated. The old
    /// split into "gated today" and "later" is gone, because nothing named
    /// here is served to a caller who does not own the shared catalog.
    #[test]
    fn the_boot_warning_names_every_path_that_is_gated() {
        for path in [
            "shared catalog",
            "Dagster-job",
            "authored pipelines",
            "Gold export",
            "dashboards",
            "embeds",
            "public links",
            "alerts",
            "reports",
            "chart-image",
        ] {
            assert!(
                CATALOG_TENANT_UNCONFIGURED_WARNING.contains(path),
                "the boot warning must name {path:?}: {CATALOG_TENANT_UNCONFIGURED_WARNING}"
            );
        }
    }

    /// The warning no longer defers any path to a later slice: `SEC-50`
    /// slice 2 gated every one of them, and a warning that still said
    /// "gated next slice" would be about a slice that has shipped.
    ///
    /// (This test replaces `the_boot_warning_says_the_paths_that_are_not_gated_yet_follow_later`,
    /// whose purpose was "nothing is named as refused that is still served".
    /// That purpose is kept as "every path is named" above; the deferral
    /// sentence itself is what the slice removed.)
    #[test]
    fn the_boot_warning_no_longer_defers_a_path_to_a_later_slice() {
        assert!(
            !CATALOG_TENANT_UNCONFIGURED_WARNING.contains("next slice"),
            "SEC-50 slice 2 gated every path the warning names: \
             {CATALOG_TENANT_UNCONFIGURED_WARNING}"
        );
    }

    /// The warning is about a deployment that has NOT said who owns the
    /// shared catalog, and it says what to set.
    #[test]
    fn the_boot_warning_names_the_setting_and_what_to_set_it_to() {
        assert!(
            CATALOG_TENANT_UNCONFIGURED_WARNING.contains("CATALOG_TENANT_ID"),
            "{CATALOG_TENANT_UNCONFIGURED_WARNING}"
        );
        assert!(
            CATALOG_TENANT_UNCONFIGURED_WARNING.contains("docs/OPERATIONS.md"),
            "{CATALOG_TENANT_UNCONFIGURED_WARNING}"
        );
    }

    /// `OPS-4` decision 2: with no pool the body names the database as
    /// unavailable, so an operator reads "up but degraded" instead of a
    /// green check over a database nothing can use. The status code stays
    /// `200`: the Phase 1 routes answer, and the ops gates poll this
    /// endpoint for a `200` to decide the API is up.
    ///
    /// `DATABASE_URL` is set to something `connect_lazy` rejects, which is
    /// the only way `AppState::pg` is `None` — see
    /// `app_state_degrades_to_no_pool_on_malformed_database_url`.
    #[tokio::test]
    async fn health_reports_the_database_unavailable_with_no_pool() {
        let mut env = std::collections::HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        let cfg = Config::from_map(&env).unwrap();
        let app = routes::router(AppState::new(cfg));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "ok");
        assert_eq!(body["database"], "unavailable");
    }

    /// The other half of the same answer: once the start-up step confirmed
    /// the schema (`mark_database_ready`), `/health` says so — otherwise
    /// the field could be a constant `unavailable` and nobody would know.
    #[tokio::test]
    async fn health_reports_the_database_ok_once_the_startup_step_confirmed_it() {
        // `SEC-37` (PR #238 merge of `main`): `DATABASE_URL` has no default
        // any more, so the test names a throwaway DSN for its lazy pool
        // (`connect_lazy` does no I/O), as `route_policy_tests` does.
        let env = std::collections::HashMap::from([(
            "DATABASE_URL".to_owned(),
            "postgres://test:test@127.0.0.1:5432/test".to_owned(),
        )]);
        let cfg = Config::from_map(&env).unwrap();
        let state = AppState::new(cfg);
        assert!(
            state.pg.is_some(),
            "a parsable DATABASE_URL gives a lazy pool"
        );
        state.mark_database_ready();
        let app = routes::router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["database"], "ok");
    }

    /// `OPS-4` decision 1: a database that ANSWERED and refused this
    /// build's migrations makes the start-up step an error, which `run`'s
    /// `?` turns into a non-zero exit — the point of the fix (PRs #106 and
    /// #199 served a mismatched schema and answered `500` on every newer
    /// route).
    ///
    /// A `MigrateError` cannot be built variant by variant outside `sqlx`
    /// (`#[non_exhaustive]`), but `From<sqlx::Error>` is public, and
    /// `Protocol` is a non-connection failure — exactly the shape a
    /// migration whose statement failed comes back in.
    #[test]
    fn a_migration_that_fails_against_a_reachable_database_refuses_to_start() {
        let refused = lakehouse_store::StoreError::Migration(sqlx::migrate::MigrateError::from(
            sqlx::Error::Protocol("migration 0042 failed".to_owned()),
        ));

        let outcome = migration_outcome(Err(refused));

        assert!(
            outcome.is_err(),
            "a refused migration must stop start-up, not serve a schema the code cannot use"
        );
    }

    /// `OPS-4` decision 2: an unreachable database degrades instead — and
    /// the real shape `migrate` returns wraps the connect error twice, so
    /// the classifier has to follow `source` to find it.
    #[test]
    fn an_unreachable_database_degrades_instead_of_refusing_to_start() {
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        let direct = lakehouse_store::StoreError::Database(sqlx::Error::Io(io));
        assert!(matches!(
            migration_outcome(Err(direct)),
            Ok(DatabaseStartup::Unreachable(_))
        ));

        let io = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        let wrapped = lakehouse_store::StoreError::Migration(sqlx::migrate::MigrateError::from(
            sqlx::Error::Io(io),
        ));
        assert!(
            matches!(
                migration_outcome(Err(wrapped)),
                Ok(DatabaseStartup::Unreachable(_))
            ),
            "the connect error is two `source` hops down: StoreError -> MigrateError -> sqlx::Error"
        );
    }

    /// `SEC-78` decision 4: a database whose schema is BEHIND this build
    /// is a refusal, not a degradation — the `migrate` command applies the
    /// missing migrations with the owner's role, and the API serves
    /// nothing until it has run.
    #[test]
    fn a_pending_migration_refuses_to_start() {
        let outcome = migration_outcome(Ok(vec![142, 148]));
        assert!(
            matches!(outcome, Ok(DatabaseStartup::Pending(ref versions)) if versions == &[142, 148]),
            "the pending versions are what the operator needs to see: {outcome:?}"
        );

        let outcome = migration_outcome(Ok(vec![]));
        assert!(
            matches!(outcome, Ok(DatabaseStartup::Ready)),
            "a database at this build's version is ready: {outcome:?}"
        );
    }

    /// Build a fresh router for a registration test. Each test gets its own
    /// `Router` (routers aren't `Clone`-shared across `oneshot` calls here)
    /// so tests can run concurrently without interfering.
    fn test_router() -> axum::Router {
        let cfg = Config::from_map(&std::collections::HashMap::new()).unwrap();
        routes::router(AppState::new(cfg))
    }

    async fn get(app: axum::Router, uri: &str) -> axum::http::Response<axum::body::Body> {
        app.oneshot(
            Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    }

    async fn post(app: axum::Router, uri: &str) -> axum::http::Response<axum::body::Body> {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    }

    /// Registration tests: no live `ClickHouse`/`Dagster` is required to
    /// prove a route is *mounted* — a 503 (data-layer error) or 200 both
    /// prove that, a 404 does not. These intentionally don't assert
    /// response bodies; behavior-level fidelity is the parity harness's
    /// job (see `rust/tests/parity`).
    #[tokio::test]
    async fn catalog_list_route_is_registered() {
        let resp = get(test_router(), "/api/catalog").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn catalog_detail_route_is_registered() {
        let resp = get(test_router(), "/api/catalog/some-slug").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn overview_get_route_is_registered() {
        let resp = get(test_router(), "/api/overview").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn overview_post_route_is_registered() {
        let resp = post(test_router(), "/api/overview").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn ops_kind_route_is_registered() {
        let resp = get(test_router(), "/api/ops/workloads").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn governance_kind_route_is_registered() {
        let resp = get(test_router(), "/api/governance/quality").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn governance_lineage_route_is_registered() {
        let resp = get(test_router(), "/api/governance/lineage").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn storage_route_is_registered() {
        let resp = get(test_router(), "/api/storage").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// The routing subtlety this task calls out explicitly: axum must match
    /// the static `/api/governance/lineage` segment before the
    /// `/api/governance/{kind}` capture, so a request for `lineage` reaches
    /// [`routes::governance::lineage`] and never the `{kind}` dispatch
    /// (which would otherwise treat `"lineage"` as an unrecognized kind and
    /// reply `400 {"error": "unknown kind: lineage"}`).
    ///
    /// This holds regardless of `ClickHouse` availability: the `{kind}`
    /// dispatch's unknown-kind branch never touches the network and always
    /// replies 400 with that exact message; the `lineage` handler never
    /// produces a 400 or that message under any failure mode (network
    /// failures there 503, not 400). So this check is a reliable proxy for
    /// "did the router send this to the right handler" even without a live
    /// `ClickHouse`.
    #[tokio::test]
    async fn query_run_route_is_registered() {
        let resp = post(test_router(), "/api/query/run").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn query_estimate_route_is_registered() {
        let resp = post(test_router(), "/api/query/estimate").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pipelines_list_route_is_registered() {
        let resp = get(test_router(), "/api/pipelines").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pipelines_runs_route_is_registered() {
        let resp = get(test_router(), "/api/pipelines/refresh_lakehouse/runs").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pipelines_trigger_route_is_registered() {
        let resp = post(test_router(), "/api/pipelines/refresh_lakehouse/trigger").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_get_route_is_registered() {
        let resp = get(test_router(), "/api/dashboard").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_specs_route_is_registered() {
        let resp = get(test_router(), "/api/dashboard/specs").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_specs_preview_route_is_registered() {
        let resp = post(test_router(), "/api/dashboard/specs/preview").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_boards_route_is_registered() {
        let resp = get(test_router(), "/api/dashboard/boards").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_fields_route_is_registered() {
        let resp = get(test_router(), "/api/dashboard/fields").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_records_route_is_registered() {
        let resp = get(test_router(), "/api/dashboard/records").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_values_route_is_registered() {
        let resp = get(test_router(), "/api/dashboard/values").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_export_route_is_registered() {
        let resp = get(test_router(), "/api/dashboard/export").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn dashboard_embed_info_route_is_registered() {
        let resp = get(test_router(), "/api/dashboard/embed-info").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn embed_data_route_is_registered() {
        let resp = post(test_router(), "/api/embed/data").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn public_dashboard_route_is_registered() {
        let resp = get(test_router(), "/api/public/dashboard/some-token").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// The three old agent endpoints ran a model's SQL straight on
    /// `ClickHouse` with no masking or row filter (`SEC-9`, `SEC-11`). They
    /// are gone: the console's natural-language box asks `/api/ai/chat`
    /// instead. Since `SEC-72` (`DEC-19`), a path no route matched answers
    /// 404 `No such address.` for every caller, signed in or not, so "no
    /// longer mounted" is asserted as "answers exactly like a path that
    /// never existed". A still-mounted route would answer 401 here
    /// (`RequiresAuth`, no credentials).
    #[tokio::test]
    async fn removed_agent_endpoints_answer_like_an_unknown_path() {
        let unknown = post(test_router(), "/api/never-existed").await.status();
        assert_ne!(
            unknown,
            StatusCode::UNAUTHORIZED,
            "an unmounted path must not reach the auth check"
        );
        for leaf in ["ask", "query", "text-to-sql"] {
            let uri = format!("/api/agent/{leaf}");
            let resp = post(test_router(), &uri).await;
            assert_eq!(resp.status(), unknown, "still mounted: {uri}");
        }
    }

    #[tokio::test]
    async fn ai_chat_route_is_registered() {
        let resp = post(test_router(), "/api/ai/chat").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn ai_sessions_route_is_registered() {
        let resp = get(test_router(), "/api/ai/sessions").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn ai_build_status_route_is_registered() {
        let resp = get(test_router(), "/api/ai/build-status").await;
        assert_ne!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// The final tally: all 29 route paths listed below must be
    /// mounted and reachable (concrete path segments substituted for
    /// captures so the request actually resolves to a handler, not just
    /// "some path"). A tripwire against silently dropping a route during a
    /// future refactor of `routes::router` — every path here must yield a
    /// non-404 status, and the list itself must have exactly 29 entries.
    #[tokio::test]
    async fn router_exposes_all_twenty_nine_route_paths() {
        const EXPECTED_PATHS: [&str; 29] = [
            "/api/catalog",
            "/api/catalog/query",
            "/api/catalog/some-id",
            "/api/overview",
            "/api/ops/workloads",
            "/api/governance/lineage",
            "/api/governance/quality",
            "/api/storage",
            "/api/alerts",
            "/api/alerts/run",
            "/api/query/run",
            "/api/query/estimate",
            "/api/pipelines",
            "/api/pipelines/refresh_lakehouse/runs",
            "/api/pipelines/refresh_lakehouse/trigger",
            "/api/dashboard",
            "/api/dashboard/specs",
            "/api/dashboard/specs/preview",
            "/api/dashboard/boards",
            "/api/dashboard/fields",
            "/api/dashboard/records",
            "/api/dashboard/values",
            "/api/dashboard/export",
            "/api/dashboard/embed-info",
            "/api/embed/data",
            "/api/public/dashboard/some-token",
            "/api/ai/chat",
            "/api/ai/sessions",
            "/api/ai/build-status",
        ];
        assert_eq!(EXPECTED_PATHS.len(), 29);
        for uri in EXPECTED_PATHS {
            // GET is enough to prove a path is mounted: axum returns 405
            // Method Not Allowed (not 404) for a registered path hit with
            // the wrong verb, so this still distinguishes "unmounted" from
            // "mounted but wrong method" for the POST-only routes.
            let resp = get(test_router(), uri).await;
            assert_ne!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "path not mounted: {uri}"
            );
        }
    }

    #[tokio::test]
    async fn governance_lineage_route_does_not_fall_through_to_kind_dispatch() {
        let resp = get(test_router(), "/api/governance/lineage").await;
        assert_ne!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("unknown kind"),
            "lineage route fell through to the {{kind}} dispatch: {text}"
        );
    }

    /// `bootstrap_agent_run_service` needs a real, migrated Postgres — the
    /// HTTP-level `tests/*.rs` harness (`common::spin_up_with_env`) can't
    /// call it directly, since it is a private function of this `bin`
    /// crate (see `tests/security_regressions.rs`'s
    /// `create_bootstrap_admin`, which reimplements `bootstrap_admin`'s
    /// shape for the exact same reason). These tests exercise the REAL
    /// function instead, against a fresh per-test database on the same
    /// `lakehouse-test-support` testcontainer every other Postgres-backed
    /// test in this workspace uses.
    mod agent_run_service_bootstrap {
        use std::collections::HashMap;

        use sqlx::postgres::PgPoolOptions;
        use uuid::Uuid;

        // Force-links `lakehouse-test-support` so its `#[ctor]` Postgres
        // testcontainer bootstrap actually runs for this test binary — see
        // `tests/common/mod.rs`'s identical comment.
        use lakehouse_test_support as _;

        use super::*;

        /// Same shape as `tests/common::spin_up_with_env`, trimmed to just
        /// what these tests need: a fresh, migrated database and the
        /// resulting [`AppState`], with `overrides` merged into the config
        /// env map.
        async fn fresh_state(overrides: &HashMap<String, String>) -> AppState {
            let base_url = lakehouse_test_support::database_url();
            let admin_pool = PgPoolOptions::new()
                .max_connections(1)
                .connect(&base_url)
                .await
                .expect("connect to the test-support admin database");
            let db_name = format!("lakehouse_api_main_test_{}", Uuid::new_v4().simple());
            // safe: `db_name` is this helper's own prefix plus a lowercase-hex
            // UUID; no caller text reaches the statement.
            sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"CREATE DATABASE "{db_name}""#
            )))
            .execute(&admin_pool)
            .await
            .expect("create a fresh per-test database");
            admin_pool.close().await;

            let (base, _old_db) = base_url
                .rsplit_once('/')
                .expect("a postgres:// URL with a path");
            let db_url = format!("{base}/{db_name}");

            let pool = PgPoolOptions::new()
                .max_connections(5)
                .connect(&db_url)
                .await
                .expect("connect to the fresh per-test database");
            lakehouse_store::migrate(&pool)
                .await
                .expect("apply migrations to the fresh per-test database");

            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), db_url);
            for (k, v) in overrides {
                env.insert(k.clone(), v.clone());
            }
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        async fn identity_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) =
                sqlx::query_as("SELECT count(*) FROM service_identity WHERE name = $1")
                    .bind(AGENT_RUN_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("count service_identity rows");
            count
        }

        async fn credential_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM service_credential sc \
                 JOIN service_identity si ON si.id = sc.service_identity_id \
                 WHERE si.name = $1",
            )
            .bind(AGENT_RUN_SERVICE_IDENTITY_NAME)
            .fetch_one(pool)
            .await
            .expect("count service_credential rows");
            count
        }

        /// With `AGENT_RUN_TOKEN` set, boot seeds exactly one identity
        /// (scoped `agent:manage`) and one matching credential.
        #[tokio::test]
        async fn creates_identity_and_credential_when_token_is_set() {
            let mut overrides = HashMap::new();
            overrides.insert("AGENT_RUN_TOKEN".to_owned(), "unit-test-token".to_owned());
            let state = fresh_state(&overrides).await;

            bootstrap_agent_run_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(identity_row_count(pool).await, 1);
            assert_eq!(credential_row_count(pool).await, 1);

            let (scopes,): (Vec<String>,) =
                sqlx::query_as("SELECT scopes FROM service_identity WHERE name = $1")
                    .bind(AGENT_RUN_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("read the seeded identity's scopes");
            assert_eq!(scopes, vec!["agent:manage".to_owned()]);
        }

        /// Running the bootstrap twice (a process restart) does not
        /// duplicate the identity or the credential, and does not
        /// invalidate the credential already seeded — restarting with the
        /// SAME `AGENT_RUN_TOKEN` must be a no-op the second time.
        #[tokio::test]
        async fn is_idempotent_across_two_runs() {
            let mut overrides = HashMap::new();
            overrides.insert("AGENT_RUN_TOKEN".to_owned(), "unit-test-token".to_owned());
            let state = fresh_state(&overrides).await;

            bootstrap_agent_run_service(&state).await;
            bootstrap_agent_run_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(
                identity_row_count(pool).await,
                1,
                "a second boot must not duplicate the service identity"
            );
            assert_eq!(
                credential_row_count(pool).await,
                1,
                "a second boot with the same token must not duplicate the credential"
            );

            // The ORIGINAL token still authenticates after the second boot
            // — proves the existing credential was reused, not replaced
            // with a fresh (and therefore different) hash.
            let principal = lakehouse_auth::service_token::verify_service_token(
                pool,
                &lakehouse_auth::Secret::new("unit-test-token".to_owned()),
            )
            .await
            .expect("the original token must still authenticate after a second boot");
            assert!(principal.permissions.has("agent:manage"));
        }

        /// With `AGENT_RUN_TOKEN` unset, bootstrap creates nothing at all —
        /// no identity, no credential — same posture as `bootstrap_admin`
        /// when its own env vars are unset.
        #[tokio::test]
        async fn creates_nothing_when_token_is_unset() {
            let state = fresh_state(&HashMap::new()).await;

            bootstrap_agent_run_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(identity_row_count(pool).await, 0);
            assert_eq!(credential_row_count(pool).await, 0);
        }

        async fn alerts_identity_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) =
                sqlx::query_as("SELECT count(*) FROM service_identity WHERE name = $1")
                    .bind(ALERTS_RUN_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("count service_identity rows");
            count
        }

        async fn alerts_credential_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM service_credential sc \
                 JOIN service_identity si ON si.id = sc.service_identity_id \
                 WHERE si.name = $1",
            )
            .bind(ALERTS_RUN_SERVICE_IDENTITY_NAME)
            .fetch_one(pool)
            .await
            .expect("count service_credential rows");
            count
        }

        /// With `ALERTS_RUN_TOKEN` set, boot seeds exactly one identity
        /// (no scopes — see [`bootstrap_alerts_run_service`]'s doc comment
        /// for why) and one matching credential; the token authenticates a
        /// real principal that nonetheless does NOT hold `alert:write` —
        /// proving [`bootstrap_service_run_identity`] behaves identically
        /// for this caller while honoring B9's narrower scope decision.
        #[tokio::test]
        async fn bootstrap_alerts_run_service_seeds_identity_and_credential() {
            let mut overrides = HashMap::new();
            overrides.insert(
                "ALERTS_RUN_TOKEN".to_owned(),
                "unit-test-alerts-token".to_owned(),
            );
            let state = fresh_state(&overrides).await;

            bootstrap_alerts_run_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(alerts_identity_row_count(pool).await, 1);
            assert_eq!(alerts_credential_row_count(pool).await, 1);

            let (scopes,): (Vec<String>,) =
                sqlx::query_as("SELECT scopes FROM service_identity WHERE name = $1")
                    .bind(ALERTS_RUN_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("read the seeded identity's scopes");
            assert_eq!(scopes, Vec::<String>::new());

            let principal = lakehouse_auth::service_token::verify_service_token(
                pool,
                &lakehouse_auth::Secret::new("unit-test-alerts-token".to_owned()),
            )
            .await
            .expect("the configured token must authenticate a real service principal");
            assert!(!principal.permissions.has("alert:write"));
        }

        /// With `ALERTS_RUN_TOKEN` unset, bootstrap creates nothing at all —
        /// no identity, no credential — same posture as
        /// [`bootstrap_agent_run_service`] when its own token is unset.
        #[tokio::test]
        async fn bootstrap_alerts_run_service_creates_nothing_when_token_is_unset() {
            let state = fresh_state(&HashMap::new()).await;

            bootstrap_alerts_run_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(alerts_identity_row_count(pool).await, 0);
            assert_eq!(alerts_credential_row_count(pool).await, 0);
        }

        async fn lakehouse_maintenance_identity_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) =
                sqlx::query_as("SELECT count(*) FROM service_identity WHERE name = $1")
                    .bind(LAKEHOUSE_MAINTENANCE_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("count service_identity rows");
            count
        }

        async fn lakehouse_maintenance_credential_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM service_credential sc \
                 JOIN service_identity si ON si.id = sc.service_identity_id \
                 WHERE si.name = $1",
            )
            .bind(LAKEHOUSE_MAINTENANCE_SERVICE_IDENTITY_NAME)
            .fetch_one(pool)
            .await
            .expect("count service_credential rows");
            count
        }

        /// With `LAKEHOUSE_MAINTENANCE_TOKEN` set, boot seeds exactly one
        /// identity (no scopes — see
        /// [`bootstrap_lakehouse_maintenance_service`]'s doc comment for
        /// why) and one matching credential; the token authenticates a
        /// real principal that nonetheless does NOT hold `catalog:read`.
        #[tokio::test]
        async fn bootstrap_lakehouse_maintenance_service_seeds_identity_and_credential() {
            let mut overrides = HashMap::new();
            overrides.insert(
                "LAKEHOUSE_MAINTENANCE_TOKEN".to_owned(),
                "unit-test-lakehouse-maintenance-token".to_owned(),
            );
            let state = fresh_state(&overrides).await;

            bootstrap_lakehouse_maintenance_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(lakehouse_maintenance_identity_row_count(pool).await, 1);
            assert_eq!(lakehouse_maintenance_credential_row_count(pool).await, 1);

            let (scopes,): (Vec<String>,) =
                sqlx::query_as("SELECT scopes FROM service_identity WHERE name = $1")
                    .bind(LAKEHOUSE_MAINTENANCE_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("read the seeded identity's scopes");
            assert_eq!(scopes, Vec::<String>::new());

            let principal = lakehouse_auth::service_token::verify_service_token(
                pool,
                &lakehouse_auth::Secret::new("unit-test-lakehouse-maintenance-token".to_owned()),
            )
            .await
            .expect("the configured token must authenticate a real service principal");
            assert!(!principal.permissions.has("catalog:read"));
        }

        /// With `LAKEHOUSE_MAINTENANCE_TOKEN` unset, bootstrap creates
        /// nothing at all — no identity, no credential — same posture as
        /// [`bootstrap_alerts_run_service`] when its own token is unset.
        #[tokio::test]
        async fn bootstrap_lakehouse_maintenance_service_creates_nothing_when_token_is_unset() {
            let state = fresh_state(&HashMap::new()).await;

            bootstrap_lakehouse_maintenance_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(lakehouse_maintenance_identity_row_count(pool).await, 0);
            assert_eq!(lakehouse_maintenance_credential_row_count(pool).await, 0);
        }

        async fn ingest_identity_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) =
                sqlx::query_as("SELECT count(*) FROM service_identity WHERE name = $1")
                    .bind(INGEST_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("count service_identity rows");
            count
        }

        async fn ingest_credential_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM service_credential sc \
                 JOIN service_identity si ON si.id = sc.service_identity_id \
                 WHERE si.name = $1",
            )
            .bind(INGEST_SERVICE_IDENTITY_NAME)
            .fetch_one(pool)
            .await
            .expect("count service_credential rows");
            count
        }

        /// With `INGEST_SERVICE_TOKEN` set, boot seeds exactly one identity
        /// scoped to `ingest:read` ONLY (WS3 plan review X7) and one
        /// matching credential; the token authenticates a real principal
        /// that holds `ingest:read` but NOT `connector:manage` — proving
        /// [`bootstrap_service_run_identity`] behaves identically for this
        /// caller while honoring X7's narrower scope decision.
        #[tokio::test]
        async fn bootstrap_ingest_run_service_seeds_identity_and_credential() {
            let mut overrides = HashMap::new();
            overrides.insert(
                "INGEST_SERVICE_TOKEN".to_owned(),
                "unit-test-ingest-token".to_owned(),
            );
            let state = fresh_state(&overrides).await;

            bootstrap_ingest_run_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(ingest_identity_row_count(pool).await, 1);
            assert_eq!(ingest_credential_row_count(pool).await, 1);

            let (scopes,): (Vec<String>,) =
                sqlx::query_as("SELECT scopes FROM service_identity WHERE name = $1")
                    .bind(INGEST_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("read the seeded identity's scopes");
            assert_eq!(scopes, vec!["ingest:read".to_owned()]);

            let principal = lakehouse_auth::service_token::verify_service_token(
                pool,
                &lakehouse_auth::Secret::new("unit-test-ingest-token".to_owned()),
            )
            .await
            .expect("the configured token must authenticate a real service principal");
            assert!(principal.permissions.has("ingest:read"));
            assert!(!principal.permissions.has("connector:manage"));
        }

        /// With `INGEST_SERVICE_TOKEN` unset, bootstrap creates nothing at
        /// all — no identity, no credential — same posture as
        /// [`bootstrap_lakehouse_maintenance_service`] when its own token
        /// is unset.
        #[tokio::test]
        async fn bootstrap_ingest_run_service_creates_nothing_when_token_is_unset() {
            let state = fresh_state(&HashMap::new()).await;

            bootstrap_ingest_run_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(ingest_identity_row_count(pool).await, 0);
            assert_eq!(ingest_credential_row_count(pool).await, 0);
        }

        async fn pipeline_run_identity_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) =
                sqlx::query_as("SELECT count(*) FROM service_identity WHERE name = $1")
                    .bind(PIPELINE_RUN_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("count service_identity rows");
            count
        }

        async fn pipeline_run_credential_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM service_credential sc \
                 JOIN service_identity si ON si.id = sc.service_identity_id \
                 WHERE si.name = $1",
            )
            .bind(PIPELINE_RUN_SERVICE_IDENTITY_NAME)
            .fetch_one(pool)
            .await
            .expect("count service_credential rows");
            count
        }

        /// With `PIPELINE_RUN_TOKEN` set, boot seeds exactly one identity
        /// scoped to `pipeline:read` AND `pipeline:write` (WS4 item G3) and
        /// one matching credential; the token authenticates a real
        /// principal that holds both `pipeline:read` (the list route the
        /// scheduler calls) and `pipeline:write` (the trigger route) but
        /// NOT `catalog:write`/`connector:manage` — proving
        /// [`bootstrap_service_run_identity`] behaves identically for this
        /// caller while honoring this task's minimal-but-sufficient scope
        /// decision. A test that only checked what the identity lacks
        /// would not have caught the identity also lacking `pipeline:read`
        /// (the bug this test guards against).
        #[tokio::test]
        async fn bootstrap_pipeline_run_service_seeds_identity_and_credential() {
            let mut overrides = HashMap::new();
            overrides.insert(
                "PIPELINE_RUN_TOKEN".to_owned(),
                "unit-test-pipeline-run-token".to_owned(),
            );
            let state = fresh_state(&overrides).await;

            bootstrap_pipeline_run_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(pipeline_run_identity_row_count(pool).await, 1);
            assert_eq!(pipeline_run_credential_row_count(pool).await, 1);

            let (scopes,): (Vec<String>,) =
                sqlx::query_as("SELECT scopes FROM service_identity WHERE name = $1")
                    .bind(PIPELINE_RUN_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("read the seeded identity's scopes");
            assert_eq!(
                scopes,
                vec!["pipeline:read".to_owned(), "pipeline:write".to_owned()]
            );

            let principal = lakehouse_auth::service_token::verify_service_token(
                pool,
                &lakehouse_auth::Secret::new("unit-test-pipeline-run-token".to_owned()),
            )
            .await
            .expect("the configured token must authenticate a real service principal");
            assert!(principal.permissions.has("pipeline:write"));
            assert!(principal.permissions.has("pipeline:read"));
            assert!(!principal.permissions.has("catalog:write"));
            assert!(!principal.permissions.has("connector:manage"));
        }

        /// Running the bootstrap twice (a process restart) does not
        /// duplicate the identity or the credential — same idempotency
        /// shape every other `bootstrap_*_run_service` proves for itself.
        #[tokio::test]
        async fn bootstrap_pipeline_run_service_is_idempotent_across_two_runs() {
            let mut overrides = HashMap::new();
            overrides.insert(
                "PIPELINE_RUN_TOKEN".to_owned(),
                "unit-test-pipeline-run-token".to_owned(),
            );
            let state = fresh_state(&overrides).await;

            bootstrap_pipeline_run_service(&state).await;
            bootstrap_pipeline_run_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(
                pipeline_run_identity_row_count(pool).await,
                1,
                "a second boot must not duplicate the service identity"
            );
            assert_eq!(
                pipeline_run_credential_row_count(pool).await,
                1,
                "a second boot with the same token must not duplicate the credential"
            );
        }

        /// With `PIPELINE_RUN_TOKEN` unset, bootstrap creates nothing at
        /// all — no identity, no credential — same posture as
        /// [`bootstrap_ingest_run_service`] when its own token is unset.
        #[tokio::test]
        async fn bootstrap_pipeline_run_service_creates_nothing_when_token_is_unset() {
            let state = fresh_state(&HashMap::new()).await;

            bootstrap_pipeline_run_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(pipeline_run_identity_row_count(pool).await, 0);
            assert_eq!(pipeline_run_credential_row_count(pool).await, 0);
        }

        async fn gold_export_identity_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) =
                sqlx::query_as("SELECT count(*) FROM service_identity WHERE name = $1")
                    .bind(GOLD_EXPORT_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("count service_identity rows");
            count
        }

        async fn gold_export_credential_row_count(pool: &sqlx::PgPool) -> i64 {
            let (count,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM service_credential sc \
                 JOIN service_identity si ON si.id = sc.service_identity_id \
                 WHERE si.name = $1",
            )
            .bind(GOLD_EXPORT_SERVICE_IDENTITY_NAME)
            .fetch_one(pool)
            .await
            .expect("count service_credential rows");
            count
        }

        /// With `GOLD_EXPORT_RUN_TOKEN` set, boot seeds exactly one
        /// identity with only `gold:read` (see
        /// [`bootstrap_gold_export_service`]'s doc comment for why) and one
        /// matching credential; the token authenticates a real service
        /// principal that can read the scheduler's publication list but
        /// does NOT hold `gold:export` — the write route is gated by
        /// `check_export_token`'s token branch, not by that permission
        /// (gold-publish-per-mart plan T1; SEC-66 for the read scope).
        #[tokio::test]
        async fn bootstrap_gold_export_service_seeds_identity_and_credential() {
            let mut overrides = HashMap::new();
            overrides.insert(
                "GOLD_EXPORT_RUN_TOKEN".to_owned(),
                "unit-test-gold-export-token".to_owned(),
            );
            let state = fresh_state(&overrides).await;

            bootstrap_gold_export_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(gold_export_identity_row_count(pool).await, 1);
            assert_eq!(gold_export_credential_row_count(pool).await, 1);

            let (scopes,): (Vec<String>,) =
                sqlx::query_as("SELECT scopes FROM service_identity WHERE name = $1")
                    .bind(GOLD_EXPORT_SERVICE_IDENTITY_NAME)
                    .fetch_one(pool)
                    .await
                    .expect("read the seeded identity's scopes");
            assert_eq!(scopes, vec!["gold:read".to_owned()]);

            let principal = lakehouse_auth::service_token::verify_service_token(
                pool,
                &lakehouse_auth::Secret::new("unit-test-gold-export-token".to_owned()),
            )
            .await
            .expect("the configured token must authenticate a real service principal");
            assert!(principal.permissions.has("gold:read"));
            assert!(!principal.permissions.has("gold:export"));
        }

        /// Running the bootstrap twice (a process restart) does not
        /// duplicate the identity or the credential, and the original
        /// token still authenticates after the second boot — same
        /// idempotency shape every other `bootstrap_*_run_service` proves
        /// for itself.
        #[tokio::test]
        async fn bootstrap_gold_export_service_is_idempotent_across_two_runs() {
            let mut overrides = HashMap::new();
            overrides.insert(
                "GOLD_EXPORT_RUN_TOKEN".to_owned(),
                "unit-test-gold-export-token".to_owned(),
            );
            let state = fresh_state(&overrides).await;

            bootstrap_gold_export_service(&state).await;
            bootstrap_gold_export_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(
                gold_export_identity_row_count(pool).await,
                1,
                "a second boot must not duplicate the service identity"
            );
            assert_eq!(
                gold_export_credential_row_count(pool).await,
                1,
                "a second boot with the same token must not duplicate the credential"
            );

            let principal = lakehouse_auth::service_token::verify_service_token(
                pool,
                &lakehouse_auth::Secret::new("unit-test-gold-export-token".to_owned()),
            )
            .await
            .expect("the original token must still authenticate after a second boot");
            assert!(principal.permissions.has("gold:read"));
            assert!(!principal.permissions.has("gold:export"));
        }

        /// With `GOLD_EXPORT_RUN_TOKEN` unset, bootstrap creates nothing
        /// at all — no identity, no credential — same posture as
        /// [`bootstrap_alerts_run_service`] when its own token is unset.
        #[tokio::test]
        async fn bootstrap_gold_export_service_creates_nothing_when_token_is_unset() {
            let state = fresh_state(&HashMap::new()).await;

            bootstrap_gold_export_service(&state).await;

            let pool = state.pg.as_deref().expect("pg pool configured");
            assert_eq!(gold_export_identity_row_count(pool).await, 0);
            assert_eq!(gold_export_credential_row_count(pool).await, 0);
        }
    }
}
