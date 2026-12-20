//! The life of a change-capture connector in `Kafka Connect` (`SRC-4` slice 2,
//! decision S2-e, ADR 0016): provision it, keep its pause state in step with
//! the registry, read its state, remove it.
//!
//! # The registry is the truth
//!
//! The registry row decides whether a connector is paused (`paused_at`). The
//! connector in `Kafka Connect` follows it: [`sync_pause_state`] reads the row
//! and pauses or resumes the worker's connector to match. It is called after
//! every change of the row that this API makes (a person's pause or resume,
//! an auto-disable, a schema-change pause or its approval) and by
//! [`provision`], so a call that failed once is healed by the next one. While
//! it has not run, the applier already skips a paused connector (it reads the
//! registry), so nothing is loaded; the worker only keeps reading the source
//! into Kafka, which retains it.
//!
//! # Nothing here fails a registry change
//!
//! Pausing and resuming in `Kafka Connect` is best effort after the registry
//! row changed: a worker that cannot be reached is logged (a class, never its
//! text) and the answer of the route that changed the row is unchanged. The
//! two routes that exist to start or stop capture ([`provision`], and a
//! person's pause and resume in `routes::connector_runs`) report the failure,
//! as a fixed sentence.
//!
//! # The password file comes before the worker (`SRC-72`)
//!
//! A connector's password reaches the worker as a file the worker reads when a
//! task starts. Writing the file needs only the store and the resolver, so a
//! save ([`provision`]), the start-up pass ([`reconcile_at_start`]) and a
//! person's Restart ([`restart_capture`]) write it before they talk to the
//! worker. On 2026-12-17 a restart of the staging host
//! left three files of ten because the pass stopped at the first source that
//! did not answer; the start-up pass now writes every file first.

use std::collections::BTreeMap;
use std::time::Duration;

use lakehouse_core::ApiError;
use lakehouse_store::cdc::{
    connect_connector_name, render_connect_config, render_mongodb_connect_config,
};
use lakehouse_store::connectors;
use lakehouse_store::ingest_spec::Dial;
use lakehouse_store::schema_change;
use sqlx::PgPool;

use crate::cdc_secrets::{CdcSecretError, CdcSecretStore, WriteOutcome};
use crate::kafka_connect::{ConnectError, ConnectState, KafkaConnectClient};
use crate::state::AppState;

fn pool(state: &AppState) -> Result<&PgPool, ApiError> {
    state.pg.as_deref().ok_or_else(|| {
        ApiError::Unavailable(
            "connector store unavailable: no Postgres pool is configured \
             (DATABASE_URL is missing or not a valid Postgres connection string)"
                .to_owned(),
        )
    })
}

fn secret_error(err: CdcSecretError) -> ApiError {
    match err {
        CdcSecretError::InvalidId | CdcSecretError::Unresolved => {
            ApiError::Unprocessable(err.to_string())
        }
        CdcSecretError::Io => ApiError::Unavailable(err.to_string()),
    }
}

/// What [`provision`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provisioned {
    /// The connector is created or updated in `Kafka Connect`.
    Started,
    /// `KAFKA_CONNECT_URL` is not set, or the connector is `MySQL` or `SQL Server`
    /// and `CDC_KAFKA_BOOTSTRAP` is not: nothing was started (fail closed).
    NotConfigured,
    /// The connector is not a change-capture connector, or it names no table
    /// yet: there is nothing to capture.
    NothingToCapture,
}

/// The tables a change-capture connector's source objects name.
pub(crate) fn table_names(source_objects: &serde_json::Value) -> Vec<String> {
    source_objects
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|object| object.get("name").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// What [`prepare`] leaves for the worker: everything a connector needs from
/// the registry and the secrets directory, with its password file already
/// written (`SRC-72`).
struct Prepared {
    id: String,
    name: String,
    config: BTreeMap<String, String>,
    written: WriteOutcome,
}

/// The answer of [`prepare`].
enum Preparation {
    /// The file is written; the connector is ready to be sent to the worker.
    Ready(Prepared),
    /// Nothing to send, for the reason [`Provisioned`] gives.
    Skipped(Provisioned),
}

/// The registry and secrets half of [`provision`]: read the row, render the
/// connector JSON and write its password file. It needs the store and the
/// resolver, never `Kafka Connect`, so the start-up pass can do it for every
/// connector before it talks to a worker that may be slow or not yet up
/// (`SRC-72`).
async fn prepare(state: &AppState, id: &str) -> Result<Preparation, ApiError> {
    let pool = pool(state)?;
    let info = connectors::get_connector_dial_info(pool, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    if info.adapter.as_deref() != Some("cdc") {
        return Ok(Preparation::Skipped(Provisioned::NothingToCapture));
    }
    let spec = connectors::get_ingest_spec(pool, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    let tables = table_names(&spec.source_objects);
    if tables.is_empty() {
        return Ok(Preparation::Skipped(Provisioned::NothingToCapture));
    }
    let parsed =
        Dial::parse("cdc", &info.dial).map_err(|err| ApiError::Unprocessable(err.to_string()))?;
    let table_refs: Vec<&str> = tables.iter().map(String::as_str).collect();
    let config = if let Some(mongo) = parsed.as_cdc_mongo() {
        // `SRC-4` slice 5: a `MongoDB` connector keeps no schema history (a document
        // has no schema to remember), so it needs no broker address of its own.
        render_mongodb_connect_config(id, mongo, &table_refs, &state.config.cdc_secrets_dir)
            .map_err(|err| ApiError::Unprocessable(err.to_string()))?
    } else {
        let Some(dial) = parsed.as_cdc() else {
            return Ok(Preparation::Skipped(Provisioned::NothingToCapture));
        };
        // `MySQL` and `SQL Server` keep their schema history in a Kafka topic and
        // cannot start without the broker's address: unset is the same fail-closed
        // answer as an unset `KAFKA_CONNECT_URL` (`SRC-4` decision S3-b).
        let bootstrap = state.config.cdc_kafka_bootstrap.as_deref();
        if bootstrap.is_none() && dial.driver != lakehouse_store::ingest_spec::SqlDriver::Postgres {
            return Ok(Preparation::Skipped(Provisioned::NotConfigured));
        }
        render_connect_config(
            id,
            dial,
            &table_refs,
            &state.config.cdc_secrets_dir,
            bootstrap,
        )
        .map_err(|err| ApiError::Unprocessable(err.to_string()))?
    };
    let name =
        connect_connector_name(id).map_err(|err| ApiError::Unprocessable(err.to_string()))?;

    // The file before the connector: a task that starts reads it at once.
    let written = CdcSecretStore::new(&state.config.cdc_secrets_dir)
        .materialise(
            state.connector_secret_resolver.as_ref(),
            id,
            &info.secret_ref,
        )
        .await
        .map_err(secret_error)?;
    Ok(Preparation::Ready(Prepared {
        id: id.to_owned(),
        name,
        config,
        written,
    }))
}

/// The worker half of [`provision`]: `PUT` the connector, then restart it when
/// its password file is new to it, or start it again if it is failed.
/// `restart_created` is false for a save (a connector just created has nothing
/// to restart) and true for the start-up pass: after a restart of the host the
/// file is `Created` while the worker has already started the task without it,
/// so that task must be started again (`SRC-72`).
async fn start_in_worker(
    client: &KafkaConnectClient,
    prepared: &Prepared,
    restart_created: bool,
) -> Result<(), ConnectError> {
    client.put_config(&prepared.name, &prepared.config).await?;
    let restart = match prepared.written {
        // The worker reads the password when a task starts; a rotated one needs
        // a restart.
        WriteOutcome::Changed => true,
        WriteOutcome::Created => restart_created,
        WriteOutcome::Unchanged => false,
    };
    if restart {
        match client.restart(&prepared.name).await {
            Ok(()) | Err(ConnectError::NotFound) => {}
            Err(err) => return Err(err),
        }
    } else {
        restart_if_failed(client, &prepared.id, &prepared.name).await;
    }
    Ok(())
}

/// Create or update connector `id` in `Kafka Connect` from its registry row:
/// write its password file, render the connector JSON, `PUT` it, restart it if
/// the password changed, and bring its pause state in line. Idempotent.
///
/// # Errors
///
/// 422 with a fixed sentence when the connector's settings cannot be rendered
/// or its credential does not resolve; 503 when the secrets directory or
/// `Kafka Connect` is not usable; 404 for an unknown connector.
pub async fn provision(state: &AppState, id: &str) -> Result<Provisioned, ApiError> {
    let Some(client) = KafkaConnectClient::from_config(&state.config) else {
        return Ok(Provisioned::NotConfigured);
    };
    let prepared = match prepare(state, id).await? {
        Preparation::Ready(prepared) => prepared,
        Preparation::Skipped(why) => return Ok(why),
    };
    start_in_worker(&client, &prepared, false).await?;
    sync_pause_state(state, id).await;
    Ok(Provisioned::Started)
}

/// `SRC-55` (QA `LH-SRC-4-03`, `-12`, 2026-12-14): after a save, start a failed
/// capture again. `Kafka Connect` ignores a configuration put again unchanged,
/// so without this a capture that failed on a source since fixed stays failed.
/// The save has held by now: a state that cannot be read or a restart that is
/// refused or times out is a warning in the log, never an error of the save.
async fn restart_if_failed(client: &KafkaConnectClient, id: &str, name: &str) {
    if !matches!(client.state(name).await, Ok(ConnectState::Failed)) {
        return;
    }
    if let Err(err) = client.restart_failed(name).await {
        tracing::warn!(connector_id = %id, error = %err, "the failed capture was not restarted after the save");
    }
}

/// Start connector `id`'s capture again, for a person (`SRC-55`). The
/// password file is written first (`SRC-72`): a capture whose file was lost
/// (the host restarted) fails at task start with a login error, and starting
/// only the failed parts would fail the same way. A file that was missing or
/// different restarts the connector and its tasks, as a save does; otherwise
/// only the failed parts are started again.
///
/// # Errors
///
/// 503 when `Kafka Connect` is not configured, cannot be reached or does not
/// answer in time, each with its own fixed sentence; 404 when the registry or
/// the worker has no such connector; 422 with a fixed sentence when the
/// connector's credential does not resolve (nothing is sent to the worker);
/// 503 when the secrets directory is not writable.
pub async fn restart_capture(state: &AppState, id: &str) -> Result<(), ApiError> {
    let Some(client) = KafkaConnectClient::from_config(&state.config) else {
        return Err(ApiError::Unavailable(
            crate::kafka_connect::NOT_CONFIGURED.to_owned(),
        ));
    };
    let name =
        connect_connector_name(id).map_err(|err| ApiError::Unprocessable(err.to_string()))?;
    let info = connectors::get_connector_dial_info(pool(state)?, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    let written = CdcSecretStore::new(&state.config.cdc_secrets_dir)
        .materialise(
            state.connector_secret_resolver.as_ref(),
            id,
            &info.secret_ref,
        )
        .await
        .map_err(secret_error)?;
    match written {
        WriteOutcome::Created | WriteOutcome::Changed => client.restart(&name).await?,
        WriteOutcome::Unchanged => client.restart_failed(&name).await?,
    }
    Ok(())
}

/// The error a save answers when the settings were stored but the connector
/// could not be started: the same status, a sentence that says the save held.
#[must_use]
pub fn after_save(err: ApiError) -> ApiError {
    const SAVED: &str = "The settings were saved, but change capture did not start";
    match err {
        ApiError::Unprocessable(why) => ApiError::Unprocessable(format!("{SAVED}: {why}")),
        ApiError::Unavailable(why) => ApiError::Unavailable(format!("{SAVED}: {why}")),
        other => other,
    }
}

/// Bring connector `id`'s state in `Kafka Connect` in line with the registry
/// row's pause: paused there when paused here, resumed otherwise. Best effort,
/// see the module docs; does nothing for a connector that is not
/// change-capture or when `Kafka Connect` is not configured.
pub async fn sync_pause_state(state: &AppState, id: &str) {
    let Some(client) = KafkaConnectClient::from_config(&state.config) else {
        return;
    };
    let Ok(pool) = pool(state) else {
        return;
    };
    let is_cdc = matches!(
        connectors::get_connector_dial_info(pool, id).await,
        Ok(Some(info)) if info.adapter.as_deref() == Some("cdc")
    );
    if !is_cdc {
        return;
    }
    let Ok(Some(paused)) = schema_change::is_paused(pool, id).await else {
        return;
    };
    let Ok(name) = connect_connector_name(id) else {
        return;
    };
    let outcome = if paused {
        client.pause(&name).await
    } else {
        client.resume(&name).await
    };
    match outcome {
        // Not created yet (nothing to capture so far): nothing to pause.
        Ok(()) | Err(ConnectError::NotFound) => {}
        Err(err) => tracing::warn!(
            connector_id = %id,
            paused,
            error = %err,
            "could not bring the Kafka Connect connector's pause in line with the registry"
        ),
    }
}

/// Whether connector `id` is a change-capture connector (`adapter = cdc`); a
/// route then also acts on its `Kafka Connect` connector, and otherwise does
/// only its registry work.
///
/// # Errors
///
/// 404 for an unknown connector; 503 as the store reports.
pub async fn is_change_capture(state: &AppState, id: &str) -> Result<bool, ApiError> {
    let info = connectors::get_connector_dial_info(pool(state)?, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    Ok(info.adapter.as_deref() == Some("cdc"))
}

/// Pause connector `id` in `Kafka Connect` for a person's pause, reporting a
/// failure (unlike [`sync_pause_state`]). A connector that is not created yet,
/// or no `Kafka Connect` configured, is success: there is nothing to pause.
///
/// # Errors
///
/// The class of the `Kafka Connect` failure, as an [`ApiError`].
pub async fn pause_in_connect(state: &AppState, id: &str) -> Result<(), ApiError> {
    let Some(client) = KafkaConnectClient::from_config(&state.config) else {
        return Ok(());
    };
    let name =
        connect_connector_name(id).map_err(|err| ApiError::Unprocessable(err.to_string()))?;
    match client.pause(&name).await {
        Ok(()) | Err(ConnectError::NotFound) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// [`pause_in_connect`]'s counterpart for a person's resume.
///
/// # Errors
///
/// The class of the `Kafka Connect` failure, as an [`ApiError`].
pub async fn resume_in_connect(state: &AppState, id: &str) -> Result<(), ApiError> {
    let Some(client) = KafkaConnectClient::from_config(&state.config) else {
        return Ok(());
    };
    let name =
        connect_connector_name(id).map_err(|err| ApiError::Unprocessable(err.to_string()))?;
    match client.resume(&name).await {
        Ok(()) | Err(ConnectError::NotFound) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Remove connector `id` from `Kafka Connect`, before its slot is dropped (the
/// slot cannot be dropped while the worker reads it). A connector that is not
/// there is success. Does nothing when `Kafka Connect` is not configured: then
/// none was ever started.
///
/// # Errors
///
/// The class of the `Kafka Connect` failure, as an [`ApiError`].
pub async fn remove_from_connect(state: &AppState, id: &str) -> Result<(), ApiError> {
    let Some(client) = KafkaConnectClient::from_config(&state.config) else {
        return Ok(());
    };
    let name =
        connect_connector_name(id).map_err(|err| ApiError::Unprocessable(err.to_string()))?;
    client.delete(&name).await?;
    Ok(())
}

/// Remove connector `id`'s password file. Best effort: the registry row is
/// gone already, and the file is memory only.
pub fn remove_secret(state: &AppState, id: &str) {
    if let Err(err) = CdcSecretStore::new(&state.config.cdc_secrets_dir).remove(id) {
        tracing::warn!(connector_id = %id, error = %err, "could not remove a change-capture password file");
    }
}

/// The fixed state words of `GET /api/connectors/{id}/change-capture`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureState {
    /// `Kafka Connect` is not configured on this deployment.
    NotConfigured,
    /// Configured, and the connector is not in the worker (never provisioned,
    /// or it names no table).
    NotCreated,
    /// The connector's state.
    State(ConnectState),
    /// `Kafka Connect` could not be asked right now.
    Unreachable,
}

/// Read connector `id`'s state in `Kafka Connect`.
///
/// # Errors
///
/// 404 for an unknown connector; 503/500 as the store reports.
pub async fn capture_state(state: &AppState, id: &str) -> Result<CaptureState, ApiError> {
    let Some(client) = KafkaConnectClient::from_config(&state.config) else {
        return Ok(CaptureState::NotConfigured);
    };
    let name =
        connect_connector_name(id).map_err(|err| ApiError::Unprocessable(err.to_string()))?;
    Ok(match client.state(&name).await {
        Ok(found) => CaptureState::State(found),
        Err(ConnectError::NotFound) => CaptureState::NotCreated,
        Err(_) => CaptureState::Unreachable,
    })
}

/// The failure trace of connector `id` in `Kafka Connect`, for matching against fixed patterns
/// only (never shown). `None` when `Kafka Connect` is not configured, cannot be asked, or nothing
/// failed.
pub async fn failure_trace(state: &AppState, id: &str) -> Option<String> {
    let client = KafkaConnectClient::from_config(&state.config)?;
    let name = connect_connector_name(id).ok()?;
    client.failure_trace(&name).await.ok().flatten()
}

/// The waits between the attempts of the start-up pass: 10 s, 20 s, 40 s, then
/// 60 s, until about ten minutes have passed (`SRC-72`: a cold boot of the
/// host takes longer than the minute the pass used to wait).
fn start_up_waits() -> Vec<Duration> {
    const BUDGET_SECS: u64 = 600;
    const LONGEST_SECS: u64 = 60;
    let mut waits = Vec::new();
    let mut next = 10;
    let mut total = 0;
    while total < BUDGET_SECS {
        waits.push(Duration::from_secs(next));
        total += next;
        next = (next * 2).min(LONGEST_SECS);
    }
    waits
}

/// At start, in two phases (`SRC-72`; on 2026-12-17 a host restart left three
/// password files of ten on staging, because one source that did not answer
/// ended the pass before the later connectors were reached):
///
/// 1. Write the password file of every change-capture connector again (`tmpfs`
///    empties on a restart). This needs the store and the resolver, not
///    `Kafka Connect`, and runs once. A connector whose credential does not
///    resolve is logged and skipped.
/// 2. Send each connector to the worker, and restart the ones whose file was
///    missing or different so the tasks read it. A connector the worker
///    refuses or does not answer for in time is logged with its id and the
///    pass goes on to the next; only a worker that cannot be reached retries
///    this phase, on a growing wait. Then each connector's pause is
///    brought in line.
///
/// Logs and gives up after the last wait (the next provisioning call heals
/// it). Without `KAFKA_CONNECT_URL` it writes nothing.
pub async fn reconcile_at_start(state: &AppState) {
    let Some(client) = KafkaConnectClient::from_config(&state.config) else {
        return;
    };
    reconcile_with(state, &client, &start_up_waits()).await;
}

/// [`reconcile_at_start`] with the client and the waits given, so a test does
/// not wait minutes. There is one attempt more than there are waits.
async fn reconcile_with(state: &AppState, client: &KafkaConnectClient, waits: &[Duration]) {
    let mut pending = None;
    let mut attempt = 0;
    loop {
        match reconcile_attempt(state, client, &mut pending).await {
            Ok(()) => return,
            Err(err) => {
                let Some(wait) = waits.get(attempt) else {
                    tracing::warn!(error = %err, "change-capture start-up pass gave up; saving a change-capture connector again heals it");
                    return;
                };
                attempt += 1;
                tracing::info!(attempt, error = %err, "change-capture start-up pass will retry");
                tokio::time::sleep(*wait).await;
            }
        }
    }
}

/// One attempt of the start-up pass. `pending` is `None` until the files phase
/// has run; afterwards it holds the connectors the worker has not taken yet,
/// so a retry does not write the files again or send a connector twice.
async fn reconcile_attempt(
    state: &AppState,
    client: &KafkaConnectClient,
    pending: &mut Option<Vec<Prepared>>,
) -> Result<(), ApiError> {
    if pending.is_none() {
        *pending = Some(write_password_files(state).await?);
    }
    let queue = pending.take().unwrap_or_default();
    let mut left = Vec::new();
    let mut worker_down = false;
    for prepared in queue {
        if worker_down {
            left.push(prepared);
            continue;
        }
        match start_in_worker(client, &prepared, true).await {
            Ok(()) => sync_pause_state(state, &prepared.id).await,
            // The worker is not up yet: this and the connectors after it wait
            // for the next attempt.
            Err(ConnectError::Unavailable) => {
                worker_down = true;
                left.push(prepared);
            }
            // This connector's own source or settings: the others go on.
            Err(err) => {
                tracing::warn!(connector_id = %prepared.id, error = %err, "change-capture connector not started");
            }
        }
    }
    *pending = Some(left);
    if worker_down {
        return Err(ConnectError::Unavailable.into());
    }
    Ok(())
}

/// The files phase of the start-up pass: [`prepare`] every change-capture
/// connector. Only a directory or store that is not usable retries; one
/// connector's own settings or credential are logged and skipped.
async fn write_password_files(state: &AppState) -> Result<Vec<Prepared>, ApiError> {
    let pool = pool(state)?;
    let ids: Vec<String> = connectors::list_ingestible_connectors(pool)
        .await?
        .into_iter()
        .filter(|c| c.adapter == "cdc")
        // `ADM-5` D12: a connector whose type is switched off does not load.
        .filter(|c| !state.config.is_connector_type_disabled(&c.kind))
        .map(|c| c.id)
        .collect();
    let mut ready = Vec::new();
    for id in ids {
        match prepare(state, &id).await {
            Ok(Preparation::Ready(prepared)) => ready.push(prepared),
            Ok(Preparation::Skipped(_)) => {}
            Err(err @ ApiError::Unavailable(_)) => return Err(err),
            Err(err) => {
                tracing::warn!(connector_id = %id, error = %err, "change-capture connector not started");
            }
        }
    }
    Ok(ready)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use serde_json::json;

    use super::*;

    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use lakehouse_core::secret::{EnvSecretResolver, SecretValue};
    use lakehouse_store::connectors::{
        CreateConnectorInput, CredentialKind, CredentialSource, CredentialSpec,
    };
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::config::Config;

    const PASSWORD: &str = "a-test-password";

    /// A state over the test database, pointed at `server` and `secrets`, whose
    /// resolver knows `TEST_CDC_PASSWORD`.
    fn state_for(
        pool: &sqlx::PgPool,
        server: &MockServer,
        secrets: &std::path::Path,
        passwords: &[(&str, &str)],
    ) -> AppState {
        let options = pool.connect_options();
        let database_url = format!(
            "postgres://{}:postgres@{}:{}/{}",
            options.get_username(),
            options.get_host(),
            options.get_port(),
            options.get_database().expect("a named test database"),
        );
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), database_url);
        env.insert("DAGSTER_URL".to_owned(), "http://127.0.0.1:1".to_owned());
        env.insert("KAFKA_CONNECT_URL".to_owned(), server.uri());
        env.insert(
            "CDC_SECRETS_DIR".to_owned(),
            secrets.to_str().unwrap().to_owned(),
        );
        let mut state = AppState::new(Config::from_map(&env).expect("a valid test Config"));
        state.connector_secret_resolver = Arc::new(EnvSecretResolver::with_map(
            passwords
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        ));
        state
    }

    /// A change-capture connector on a `PostgreSQL` source, with one table.
    async fn cdc_connector(pool: &sqlx::PgPool, name: &str, secret_ref: &str) -> String {
        let input = CreateConnectorInput {
            name: name.to_owned(),
            kind: "PostgreSQL".to_owned(),
            direction: "source".to_owned(),
            host: "db.example".to_owned(),
            credential: CredentialSpec {
                source: CredentialSource::Env,
                primary: CredentialKind::Password,
                secondary: None,
            },
            environment: "staging".to_owned(),
            tenant: "Meridian Group".to_owned(),
            residency: "in-region".to_owned(),
            capabilities: vec![],
            owner: None,
        };
        let id = connectors::create_connector(pool, &input)
            .await
            .expect("a connector")
            .0
            .id;
        sqlx::query(
            "UPDATE connector SET adapter = 'cdc', ingest_mode = 'cdc', \
             secret_ref = $4, dial = $2, source_objects = $3 WHERE id = $1",
        )
        .bind(&id)
        .bind(json!({
            "driver": "postgres", "host": "db.internal", "port": 5432, "database": "orders",
            "user": "app_reader", "slotName": "orders_slot", "publicationName": "orders_pub"
        }))
        .bind(json!([{ "name": "public.orders" }]))
        .bind(secret_ref)
        .execute(pool)
        .await
        .expect("a change-capture connector");
        id
    }

    /// The restarts that start the tasks again, not only the failed ones
    /// (`onlyFailed=false`), as the connector ids they name.
    async fn full_restarts(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| {
                r.url.path().ends_with("/restart")
                    && r.url.query() == Some("includeTasks=true&onlyFailed=false")
            })
            .map(|r| r.url.path().to_owned())
            .collect()
    }

    fn accepting_puts() -> Mock {
        Mock::given(method("PUT"))
            .and(path_regex(r"^/connectors/[^/]+/config$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
    }

    fn accepting_restarts() -> Mock {
        Mock::given(method("POST"))
            .and(path_regex(r"/restart$"))
            .respond_with(ResponseTemplate::new(202))
    }

    /// `SRC-72`: a source the worker takes too long to check (its `PUT` runs
    /// past the source-dial time) is that connector's problem. Every file is
    /// written, and the connectors on either side of it are still sent.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_slow_source_does_not_stop_the_other_connectors(pool: sqlx::PgPool) {
        let server = MockServer::start().await;
        let secrets = tempfile::tempdir().unwrap();
        let state = state_for(
            &pool,
            &server,
            secrets.path(),
            &[("TEST_CDC_PASSWORD", PASSWORD)],
        );
        let mut ids = Vec::new();
        for name in ["start pass one", "start pass two", "start pass three"] {
            ids.push(cdc_connector(&pool, name, "env:TEST_CDC_PASSWORD").await);
        }
        let slow = ids[1].clone();
        // Mounted first: wiremock tries the mocks in the order they were mounted.
        Mock::given(method("PUT"))
            .and(path(format!("/connectors/lakehouse-{slow}/config")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({}))
                    .set_delay(Duration::from_secs(3)),
            )
            .mount(&server)
            .await;
        accepting_puts().mount(&server).await;
        accepting_restarts().mount(&server).await;

        let client = KafkaConnectClient::with_timeouts(
            &server.uri(),
            Duration::from_secs(10),
            Duration::from_millis(300),
        )
        .expect("a client");
        reconcile_with(&state, &client, &[]).await;

        for id in &ids {
            assert!(
                secrets.path().join(id).exists(),
                "the password file of {id} is written"
            );
        }
        let puts: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PUT" && r.url.path().ends_with("/config"))
            .map(|r| r.url.path().to_owned())
            .collect();
        for id in &ids {
            assert!(
                puts.contains(&format!("/connectors/lakehouse-{id}/config")),
                "the connector {id} reached the worker"
            );
        }
        assert_eq!(
            full_restarts(&server).await.len(),
            2,
            "the two connectors the worker took are restarted; the slow one is not"
        );
    }

    /// `SRC-72`: the files are written before the first call to the worker, and
    /// a worker that is not up yet is waited for. The waits are the test's own.
    #[sqlx::test(migrations = "../../migrations")]
    async fn files_are_written_before_the_worker_is_called_and_a_slow_boot_is_waited_for(
        pool: sqlx::PgPool,
    ) {
        let server = MockServer::start().await;
        let secrets = tempfile::tempdir().unwrap();
        let state = state_for(
            &pool,
            &server,
            secrets.path(),
            &[("TEST_CDC_PASSWORD", PASSWORD)],
        );
        let id = cdc_connector(&pool, "start pass boot", "env:TEST_CDC_PASSWORD").await;
        let file = secrets.path().join(&id);

        let calls = Arc::new(AtomicUsize::new(0));
        let file_was_there = Arc::new(AtomicBool::new(true));
        let (seen_calls, seen_file, watched) =
            (calls.clone(), file_was_there.clone(), file.clone());
        Mock::given(method("PUT"))
            .and(path(format!("/connectors/lakehouse-{id}/config")))
            .respond_with(move |_: &wiremock::Request| {
                if !watched.exists() {
                    seen_file.store(false, Ordering::SeqCst);
                }
                // The worker is still starting: not ready for the first two.
                if seen_calls.fetch_add(1, Ordering::SeqCst) < 2 {
                    ResponseTemplate::new(503)
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({}))
                }
            })
            .mount(&server)
            .await;
        accepting_restarts().mount(&server).await;

        let client = KafkaConnectClient::from_config(&state.config).expect("a client");
        let waits = [Duration::from_millis(10); 3];
        reconcile_with(&state, &client, &waits).await;

        assert_eq!(calls.load(Ordering::SeqCst), 3, "two refusals, then taken");
        assert!(
            file_was_there.load(Ordering::SeqCst),
            "the file existed at every call to the worker"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), PASSWORD);
        assert_eq!(
            full_restarts(&server).await.len(),
            1,
            "the connector is restarted once, not once per attempt"
        );
    }

    /// `SRC-72`: a file that was missing restarts its connector (the worker
    /// may have started the task without it); a file that already held the
    /// same value does not. A connector whose credential does not resolve is
    /// skipped and the rest go on.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_missing_file_restarts_its_connector_and_a_present_one_does_not(pool: sqlx::PgPool) {
        let server = MockServer::start().await;
        let secrets = tempfile::tempdir().unwrap();
        let state = state_for(
            &pool,
            &server,
            secrets.path(),
            &[("TEST_CDC_PASSWORD", PASSWORD)],
        );
        let lost = cdc_connector(&pool, "start pass lost", "env:TEST_CDC_PASSWORD").await;
        let kept = cdc_connector(&pool, "start pass kept", "env:TEST_CDC_PASSWORD").await;
        let broken = cdc_connector(&pool, "start pass broken", "env:TEST_NO_SUCH_PASSWORD").await;
        CdcSecretStore::new(secrets.path())
            .write(&kept, &SecretValue::new(PASSWORD.to_owned()))
            .unwrap();
        accepting_puts().mount(&server).await;
        accepting_restarts().mount(&server).await;

        let client = KafkaConnectClient::from_config(&state.config).expect("a client");
        reconcile_with(&state, &client, &[]).await;

        assert_eq!(
            full_restarts(&server).await,
            [format!("/connectors/lakehouse-{lost}/restart")]
        );
        assert!(secrets.path().join(&lost).exists());
        assert!(!secrets.path().join(&broken).exists());
    }

    #[test]
    fn tables_are_the_source_object_names_in_order() {
        let objects = json!([
            {"name": "public.orders", "target": "a"},
            {"target": "no name"},
            {"name": "sales.items", "target": "b"},
        ]);
        assert_eq!(table_names(&objects), ["public.orders", "sales.items"]);
        assert_eq!(table_names(&json!({})), Vec::<String>::new());
        assert_eq!(table_names(&json!([])), Vec::<String>::new());
    }
}
