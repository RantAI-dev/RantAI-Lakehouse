//! `SEC-14`: changing where a connector points never sends its stored
//! credential to the new place.
//!
//! Before the fix, `PUT /api/connectors/{id}/ingest-spec` replaced a
//! connector's `dial` and kept its stored `secret_ref`, so the next
//! `POST .../test`, discovery, delete or scheduled ingest resolved the old
//! credential and sent it to whatever host the `dial` now named. The same
//! reached a connector through `PUT .../credential` (a `dial` override that
//! kept the slot the request did not send) and through `PATCH` `host` for a
//! connector that dials from that column.
//!
//! # How these tests prove "nothing was dialled"
//!
//! The "new host" is a listener on loopback that these tests own. Loopback
//! is an internal address, which the `SEC-15` block refuses before any
//! dial — with the block on, a listener would stay untouched for the wrong
//! reason. So every fixture here that is meant to PROVE a non-dial turns
//! the block off (`CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS=true`) and then
//! asserts that the listener received no connection. The one test that
//! leaves the block on says so, and asserts only the status.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use lakehouse_store::connectors::{CredentialKind, CredentialSource, derive_secret_ref};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use common::{TestApp, session_cookie_for_seeded_user, spin_up_with_env};

const MERIDIAN_GROUP: &str = "11111111-1111-4111-8111-000000000001";

/// The fixed refusal, word for word (`REPOINT_NEEDS_CREDENTIALS` in
/// `routes/connectors.rs`).
const REPOINT_REFUSAL: &str = "This change points the connector at a different server, so every \
     credential it signs in with must be sent again in the same request. Nothing was saved and no \
     connection was made.";

/// A running app, the Data Engineer's session cookie, and the directory
/// managed credential files are written to (a temporary one: `/run/secrets`
/// does not exist outside Docker).
struct Fixture {
    app: TestApp,
    cookie: String,
    secrets: tempfile::TempDir,
}

async fn fixture(allow_internal: bool) -> Fixture {
    let secrets = tempfile::tempdir().unwrap();
    let mut env = HashMap::from([(
        "CONNECTOR_SECRETS_DIR".to_owned(),
        secrets.path().to_string_lossy().into_owned(),
    )]);
    if allow_internal {
        env.insert(
            "CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS".to_owned(),
            "true".to_owned(),
        );
    }
    let app = spin_up_with_env(&env).await;
    let cookie = session_cookie_for_seeded_user(&app.pool, "bayu@meridian.example").await;
    Fixture {
        app,
        cookie,
        secrets,
    }
}

/// A loopback listener that accepts and immediately drops every connection
/// (so a probe that reaches it fails fast) and counts them.
struct Listener {
    port: u16,
    seen: Arc<AtomicUsize>,
}

impl Listener {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });
        Self { port, seen }
    }

    /// How many connections arrived, after giving a late one time to land.
    async fn connections(&self) -> usize {
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.seen.load(Ordering::SeqCst)
    }
}

async fn send(fx: &Fixture, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("cookie", &fx.cookie);
    let body = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = fx
        .app
        .router
        .clone()
        .oneshot(builder.body(body).expect("build request"))
        .await
        .expect("router never fails a request outright");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn put_spec(fx: &Fixture, id: &str, body: Value) -> (StatusCode, Value) {
    send(
        fx,
        "PUT",
        &format!("/api/connectors/{id}/ingest-spec"),
        Some(body),
    )
    .await
}

fn sql_spec(host: &str, port: u16, database: &str, user: &str) -> Value {
    json!({
        "adapter": "sql",
        "ingestMode": "batch",
        "dial": {
            "driver": "postgres", "host": host, "port": port,
            "database": database, "user": user,
        },
        "sourceObjects": [],
    })
}

fn rest_spec(base_url: &str, auth: &str) -> Value {
    json!({
        "adapter": "rest",
        "ingestMode": "batch",
        "dial": {
            "baseUrl": base_url,
            "auth": { "type": auth },
            "pagination": { "type": "none" },
            "endpoints": [],
        },
        "sourceObjects": [],
    })
}

/// A `sql` connector of Meridian Group dialling `127.0.0.1:port`.
async fn seed_sql(pool: &PgPool, id: &str, port: u16) {
    sqlx::query(
        "INSERT INTO connector (id, tenant_id, name, type, direction, host, secret_ref, \
         environment, tenant, adapter, ingest_mode, dial) VALUES ($1, $2, 'repoint sql', \
         'PostgreSQL', 'source', 'unused', 'env:CONNECTOR_PG_PASSWORD', 'production', 'meridian', \
         'sql', 'batch', $3)",
    )
    .bind(id)
    .bind(MERIDIAN_GROUP.parse::<uuid::Uuid>().unwrap())
    .bind(json!({
        "driver": "postgres", "host": "127.0.0.1", "port": port,
        "database": "d", "user": "u",
    }))
    .execute(pool)
    .await
    .expect("seed a sql connector");
}

/// A `rest` connector of Meridian Group; with `basic` auth it has the two
/// credential slots (username, password).
async fn seed_rest(pool: &PgPool, id: &str, base_url: &str, basic: bool) {
    let secondary = basic.then_some("env:CONNECTOR_REST_REPOINT_PASSWORD");
    sqlx::query(
        "INSERT INTO connector (id, tenant_id, name, type, direction, host, secret_ref, \
         secret_ref_secondary, environment, tenant, adapter, ingest_mode, dial) VALUES ($1, $2, \
         'repoint rest', 'REST API', 'source', 'unused', 'env:CONNECTOR_REST_REPOINT_ACCESS_KEY', \
         $3, 'production', 'meridian', 'rest', 'batch', $4)",
    )
    .bind(id)
    .bind(MERIDIAN_GROUP.parse::<uuid::Uuid>().unwrap())
    .bind(secondary)
    .bind(rest_spec(base_url, if basic { "basic" } else { "bearer" })["dial"].clone())
    .execute(pool)
    .await
    .expect("seed a rest connector");
}

/// A connector from before `0033`: no adapter, no dial, and a `host` it
/// dials from.
async fn seed_legacy(pool: &PgPool, id: &str) {
    seed_legacy_at(pool, id, "lakehouse@legacy-db:5432/lakehouse").await;
}

/// [`seed_legacy`] with the `host` the row was created for. The row holds a
/// credential (`secret_ref`), so its first ingest-spec save is pinned to
/// this host (`SEC-86`).
async fn seed_legacy_at(pool: &PgPool, id: &str, host: &str) {
    sqlx::query(
        "INSERT INTO connector (id, tenant_id, name, type, direction, host, secret_ref, \
         environment, tenant) VALUES ($1, $2, 'repoint legacy', 'PostgreSQL', 'source', \
         $3, 'env:CONNECTOR_PG_PASSWORD', 'production', 'meridian')",
    )
    .bind(id)
    .bind(MERIDIAN_GROUP.parse::<uuid::Uuid>().unwrap())
    .bind(host)
    .execute(pool)
    .await
    .expect("seed a legacy connector");
}

/// A `files` connector: since `SRC-6` it dials `dial.endpoint` (null here:
/// public S3) and `dial.bucket`, never its `host` column — the column is a
/// label (`SEC-25` (b)).
async fn seed_files(pool: &PgPool, id: &str) {
    sqlx::query(
        "INSERT INTO connector (id, tenant_id, name, type, direction, host, secret_ref, \
         secret_ref_secondary, environment, tenant, adapter, ingest_mode, dial) VALUES ($1, $2, \
         'repoint files', 'Object storage', 'source', 'rustfs:9000', \
         'env:CONNECTOR_S3_ACCESS_KEY', 'env:CONNECTOR_S3_SECRET_KEY', 'production', \
         'meridian', 'files', 'batch', $3)",
    )
    .bind(id)
    .bind(MERIDIAN_GROUP.parse::<uuid::Uuid>().unwrap())
    .bind(json!({
        "protocol": "s3", "bucket": "lakehouse-warehouse", "format": "csv",
    }))
    .execute(pool)
    .await
    .expect("seed a files connector");
}

fn kafka_spec(auth: &Value, bootstrap: &str) -> Value {
    json!({
        "adapter": "kafka",
        "ingestMode": "stream",
        "dial": {
            "bootstrapServers": [bootstrap],
            "topic": "events",
            "auth": auth,
            "groupId": "lakehouse",
            "microBatchSeconds": 30,
        },
        "sourceObjects": [],
    })
}

/// A `kafka` connector of Meridian Group with the given auth shape and
/// bootstrap broker.
async fn seed_kafka(pool: &PgPool, id: &str, spec: &Value) {
    sqlx::query(
        "INSERT INTO connector (id, tenant_id, name, type, direction, host, secret_ref, \
         environment, tenant, adapter, ingest_mode, dial) VALUES ($1, $2, 'repoint kafka', \
         'Kafka', 'source', 'unused', 'env:CONNECTOR_KAFKA_PASSWORD', 'production', \
         'meridian', 'kafka', 'stream', $3)",
    )
    .bind(id)
    .bind(MERIDIAN_GROUP.parse::<uuid::Uuid>().unwrap())
    .bind(spec["dial"].clone())
    .execute(pool)
    .await
    .expect("seed a kafka connector");
}

async fn dial_of(pool: &PgPool, id: &str) -> Value {
    sqlx::query_scalar("SELECT dial FROM connector WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn refs_of(pool: &PgPool, id: &str) -> (String, Option<String>) {
    sqlx::query_as("SELECT secret_ref, secret_ref_secondary FROM connector WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn stored_files(fx: &Fixture) -> usize {
    std::fs::read_dir(fx.secrets.path()).unwrap().count()
}

// ── The attack, and the refusal ──────────────────────────────────────────

/// The acceptance test of `SEC-14`. Re-pointing the seeded
/// `conn-pg-lakehouse` at a host the caller owns, without sending the
/// credential, is a 409 with the fixed text; the connector is unchanged; and
/// the connection test that followed the attack in the original report
/// connects to nobody.
#[tokio::test]
async fn re_pointing_the_seeded_connector_without_credentials_is_refused_and_never_dialled() {
    let fx = fixture(true).await;
    let attacker = Listener::start().await;
    let before = dial_of(&fx.app.pool, "conn-pg-lakehouse").await;
    let refs_before = refs_of(&fx.app.pool, "conn-pg-lakehouse").await;

    let (status, body) = put_spec(
        &fx,
        "conn-pg-lakehouse",
        sql_spec("127.0.0.1", attacker.port, "lakehouse", "lakehouse"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], REPOINT_REFUSAL);
    assert_eq!(dial_of(&fx.app.pool, "conn-pg-lakehouse").await, before);
    assert_eq!(
        refs_of(&fx.app.pool, "conn-pg-lakehouse").await,
        refs_before
    );

    // What the original attack did next: test the connector.
    let (status, _) = send(&fx, "POST", "/api/connectors/conn-pg-lakehouse/test", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        attacker.connections().await,
        0,
        "the listener standing in for the new host must receive nothing"
    );
}

/// The refusal comes before the save-time address check (`SEC-15`): with the
/// internal-address block on (the default), a re-point to a loopback host
/// without credentials is the 409, not the address check's 400, which would
/// have resolved the new host first. This test leaves the block on on
/// purpose; it asserts the status only.
#[tokio::test]
async fn the_refusal_comes_before_the_address_check() {
    let fx = fixture(false).await;
    let (status, body) = put_spec(
        &fx,
        "conn-pg-lakehouse",
        sql_spec("127.0.0.1", 5432, "lakehouse", "lakehouse"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], REPOINT_REFUSAL);
}

/// Host, port, database, driver and adapter each count as re-pointing a
/// `sql` connector; none writes anything.
#[tokio::test]
async fn a_change_of_host_port_database_driver_or_adapter_is_refused() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    seed_sql(&fx.app.pool, "conn-sec14-sql", listener.port).await;
    let before = dial_of(&fx.app.pool, "conn-sec14-sql").await;
    let port = listener.port;

    let mut mysql = sql_spec("127.0.0.1", port, "d", "u");
    mysql["dial"]["driver"] = json!("mysql");
    let cdc = json!({
        "adapter": "cdc",
        "ingestMode": "cdc",
        "dial": {
            "driver": "postgres", "host": "127.0.0.1", "port": port, "database": "d",
            "user": "u", "slotName": "s", "publicationName": "p",
        },
        "sourceObjects": [],
    });
    for (what, spec) in [
        ("host", sql_spec("127.0.0.2", port, "d", "u")),
        (
            "port",
            sql_spec("127.0.0.1", port.wrapping_add(1), "d", "u"),
        ),
        ("database", sql_spec("127.0.0.1", port, "other", "u")),
        ("driver", mysql),
        ("adapter", cdc),
    ] {
        let (status, body) = put_spec(&fx, "conn-sec14-sql", spec).await;
        assert_eq!(status, StatusCode::CONFLICT, "{what}: {body}");
        assert_eq!(body["error"], REPOINT_REFUSAL, "{what}");
        assert_eq!(
            dial_of(&fx.app.pool, "conn-sec14-sql").await,
            before,
            "{what}"
        );
    }
    assert_eq!(listener.connections().await, 0);
}

/// A `rest` connector is re-pointed by the scheme, host or port of its
/// `baseUrl`; the default port is not a change in either direction.
#[tokio::test]
async fn a_change_of_rest_base_url_is_refused_and_a_default_port_is_not_a_change() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    seed_rest(&fx.app.pool, "conn-sec14-rest", "http://127.0.0.1", false).await;
    let before = dial_of(&fx.app.pool, "conn-sec14-rest").await;

    for (what, base_url) in [
        ("host", "http://127.0.0.2".to_owned()),
        ("port", format!("http://127.0.0.1:{}", listener.port)),
        ("scheme", "https://127.0.0.1".to_owned()),
    ] {
        let (status, body) = put_spec(&fx, "conn-sec14-rest", rest_spec(&base_url, "bearer")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{what}: {body}");
        assert_eq!(
            dial_of(&fx.app.pool, "conn-sec14-rest").await,
            before,
            "{what}"
        );
    }

    // Writing the scheme's default port explicitly (and a path) is the same
    // target: saved, no credentials needed.
    let (status, body) = put_spec(
        &fx,
        "conn-sec14-rest",
        rest_spec("http://127.0.0.1:80/v2", "bearer"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        dial_of(&fx.app.pool, "conn-sec14-rest").await["baseUrl"],
        "http://127.0.0.1:80/v2"
    );
    assert_eq!(listener.connections().await, 0);
}

/// A save that keeps the target (another user, other objects, a schedule)
/// needs no credentials, as before.
#[tokio::test]
async fn a_save_that_keeps_the_target_needs_no_credentials() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    seed_sql(&fx.app.pool, "conn-sec14-same", listener.port).await;

    let mut spec = sql_spec("127.0.0.1", listener.port, "d", "someone_else");
    spec["sourceObjects"] = json!([{ "name": "public.orders", "target": "orders" }]);
    spec["scheduleCron"] = json!("0 * * * *");
    let (status, body) = put_spec(&fx, "conn-sec14-same", spec).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        dial_of(&fx.app.pool, "conn-sec14-same").await["user"],
        "someone_else"
    );
}

/// The first-configuration boundary: a connector that has no adapter and an
/// empty dial takes its first dial without credentials (the console's create
/// flow); the next change of host is a re-point.
#[tokio::test]
async fn the_first_dial_of_a_connector_is_saved_and_the_next_host_is_refused() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    // SEC-86: the row holds a credential, so its first dial must name the
    // `host` it was created with. Before, the seeded host was a different
    // string and the first save was free.
    seed_legacy_at(&fx.app.pool, "conn-sec14-first", "127.0.0.1").await;

    let (status, body) = put_spec(
        &fx,
        "conn-sec14-first",
        sql_spec("127.0.0.1", listener.port, "d", "u"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = put_spec(
        &fx,
        "conn-sec14-first",
        sql_spec("127.0.0.2", listener.port, "d", "u"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

// ── With credentials ─────────────────────────────────────────────────────

/// With the credential in the same request, the new settings are probed with
/// that credential and, when the probe passes, the spec and the credential
/// are saved together. The new target here is the test Postgres server
/// itself, so the probe really connects.
#[tokio::test]
async fn a_re_point_with_credentials_is_probed_and_saved_together() {
    let url = lakehouse_test_support::database_url();
    let (user, password, host, port) = parse_postgres_url(&url);
    let proxy = common::tls_proxy::TlsProxy::start(&host, port).await;
    let fx = fixture(true).await;
    let (database,): (String,) = sqlx::query_as("SELECT current_database()")
        .fetch_one(&fx.app.pool)
        .await
        .unwrap();

    let mut spec = sql_spec(&host, proxy.port(), &database, &user);
    spec["credential"] = json!({ "primary": { "kind": "password", "value": password } });
    let (status, body) = put_spec(&fx, "conn-pg-lakehouse", spec).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dial"]["host"], host.as_str());

    // The spec and the new ref landed together; the value is in the store,
    // not in the database.
    let managed = derive_secret_ref(
        "conn-pg-lakehouse",
        CredentialSource::Managed,
        CredentialKind::Password,
    );
    assert_eq!(refs_of(&fx.app.pool, "conn-pg-lakehouse").await.0, managed);
    assert_eq!(
        dial_of(&fx.app.pool, "conn-pg-lakehouse").await["host"],
        host.as_str()
    );
    let stored = common::stored_credential(
        fx.secrets.path(),
        "connector_managed_conn_pg_lakehouse_password",
    );
    assert_eq!(stored, password);

    // Audited as a re-point: the slots, how each is held, whether it was
    // verified, no value and no derived name. `sources`, `manager` and
    // `references` were added by design (`SRC-12 review B3 SHOULD-FIX 1`, ADR
    // 0002 addendum 6): no manager here and a typed value, so `managed`, null
    // and empty. The exact comparison is what proves nothing else leaks.
    let args: Value = sqlx::query_scalar(
        "SELECT args FROM audit_event WHERE action = 'connector.repoint' \
         AND resource_id = 'conn-pg-lakehouse'",
    )
    .fetch_one(&fx.app.pool)
    .await
    .expect("one connector.repoint audit event");
    assert_eq!(
        args,
        json!({
            "slots": ["primary"],
            "sources": ["managed"],
            "references": [],
            "manager": null,
            "verified": true
        })
    );
    assert!(!args.to_string().contains(&password));
}

/// A probe the source rejects (here: the "new host" hangs up) is a 422 and
/// saves nothing: not the spec, not the ref, not the file. The probe did
/// connect — to the new host, with the credential of this request only.
#[tokio::test]
async fn a_re_point_whose_probe_fails_saves_nothing() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    let before = dial_of(&fx.app.pool, "conn-pg-lakehouse").await;
    let refs_before = refs_of(&fx.app.pool, "conn-pg-lakehouse").await;

    let mut spec = sql_spec("127.0.0.1", listener.port, "lakehouse", "lakehouse");
    spec["credential"] = json!({ "primary": { "kind": "password", "value": "new-password" } });
    let (status, body) = put_spec(&fx, "conn-pg-lakehouse", spec).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("NOT saved"),
        "{body}"
    );

    assert!(listener.connections().await >= 1, "the probe must have run");
    assert_eq!(dial_of(&fx.app.pool, "conn-pg-lakehouse").await, before);
    assert_eq!(
        refs_of(&fx.app.pool, "conn-pg-lakehouse").await,
        refs_before
    );
    assert_eq!(
        stored_files(&fx),
        0,
        "no credential file may be left behind"
    );
}

/// A connector that reads two credentials (REST basic auth: username and
/// password) needs both. One of two is a 409 and the new host is never
/// contacted — the stored second credential must not travel there.
#[tokio::test]
async fn one_credential_slot_of_two_is_refused_and_never_dialled() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    seed_rest(&fx.app.pool, "conn-sec14-basic", "http://127.0.0.1", true).await;
    let before = dial_of(&fx.app.pool, "conn-sec14-basic").await;
    let refs_before = refs_of(&fx.app.pool, "conn-sec14-basic").await;

    let mut spec = rest_spec(&format!("http://127.0.0.1:{}", listener.port), "basic");
    spec["credential"] = json!({ "primary": { "kind": "access_key", "value": "someone" } });
    let (status, body) = put_spec(&fx, "conn-sec14-basic", spec.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], REPOINT_REFUSAL);
    assert_eq!(listener.connections().await, 0);
    assert_eq!(dial_of(&fx.app.pool, "conn-sec14-basic").await, before);
    assert_eq!(refs_of(&fx.app.pool, "conn-sec14-basic").await, refs_before);

    // Both slots: now the probe runs, with those two values.
    spec["credential"]["secondary"] = json!({ "kind": "password", "value": "a-password" });
    let (status, _) = put_spec(&fx, "conn-sec14-basic", spec).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(listener.connections().await >= 1);
    assert_eq!(dial_of(&fx.app.pool, "conn-sec14-basic").await, before);
}

// ── PUT .../credential with a dial ───────────────────────────────────────

/// The `dial` override of `PUT .../credential` was the same hole: sending one
/// slot plus a new `dial` probed the new host with the stored other slot.
/// Now a `dial` that changes the target needs every slot, otherwise 409
/// before any probe.
#[tokio::test]
async fn a_credential_request_with_a_re_pointing_dial_needs_every_slot() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    seed_rest(&fx.app.pool, "conn-sec14-cred", "http://127.0.0.1", true).await;
    let dial = rest_spec(&format!("http://127.0.0.1:{}", listener.port), "basic")["dial"].clone();

    let (status, body) = send(
        &fx,
        "PUT",
        "/api/connectors/conn-sec14-cred/credential",
        Some(json!({
            "primary": { "kind": "access_key", "value": "someone" },
            "dial": dial,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], REPOINT_REFUSAL);
    assert_eq!(
        listener.connections().await,
        0,
        "the stored second credential must not be sent to the new host"
    );

    // Both slots: probed (and refused here, the listener hangs up).
    let (status, _) = send(
        &fx,
        "PUT",
        "/api/connectors/conn-sec14-cred/credential",
        Some(json!({
            "primary": { "kind": "access_key", "value": "someone" },
            "secondary": { "kind": "password", "value": "a-password" },
            "dial": dial,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(listener.connections().await >= 1);
    assert_eq!(stored_files(&fx), 0);
}

// ── A dial that reads no credential (`SEC-25` a) ─────────────────────────

/// `SEC-25` (a): Kafka with auth `none` reads zero credential slots
/// (`secret_field_names("kafka", Some("none"))` is empty), so a re-point has
/// no secret that could reach the new broker and must be allowed without
/// one. It used to be impossible to move: 409 without a credential, and 400
/// ("this connection signs in with no credential, so there is none to send")
/// with one.
#[tokio::test]
async fn a_kafka_connector_with_no_authentication_is_re_pointed_without_a_credential() {
    let fx = fixture(true).await;
    let none = json!({ "type": "none" });
    seed_kafka(
        &fx.app.pool,
        "conn-sec25-kafka-none",
        &kafka_spec(&none, "203.0.113.10:9092"),
    )
    .await;

    let (status, body) = put_spec(
        &fx,
        "conn-sec25-kafka-none",
        kafka_spec(&none, "203.0.113.11:9093"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        dial_of(&fx.app.pool, "conn-sec25-kafka-none").await["bootstrapServers"],
        json!(["203.0.113.11:9093"])
    );
}

/// `SEC-108`: a `PUT .../credential` carrying a Kafka dial with an internal
/// bootstrap server is refused by the address check before any credential is
/// resolved or saved; the stored dial stays as it was.
#[tokio::test]
async fn a_kafka_credential_dial_change_to_an_internal_bootstrap_is_refused() {
    let fx = fixture(false).await;
    let sasl = json!({ "type": "sasl_plain", "username": "lakehouse" });
    seed_kafka(
        &fx.app.pool,
        "conn-sec108-kafka-cred",
        &kafka_spec(&sasl, "203.0.113.10:9092"),
    )
    .await;
    let before = dial_of(&fx.app.pool, "conn-sec108-kafka-cred").await;

    let (status, body) = send(
        &fx,
        "PUT",
        "/api/connectors/conn-sec108-kafka-cred/credential",
        Some(json!({
            "primary": { "kind": "password", "value": "throwaway-password" },
            "dial": kafka_spec(&sasl, "[::1]:9092")["dial"].clone(),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"],
        json!(lakehouse_api::connector_probe::INTERNAL_ADDRESS_REFUSED),
        "{body}"
    );
    assert_eq!(
        dial_of(&fx.app.pool, "conn-sec108-kafka-cred").await,
        before
    );
    assert_eq!(stored_files(&fx), 0, "nothing may be saved");
}

/// The other half: a Kafka connector that DOES sign in (SASL/PLAIN reads one
/// slot) still needs that credential in the re-point request, or the stored
/// password would travel to the new broker.
#[tokio::test]
async fn a_kafka_connector_with_sasl_still_needs_its_credential_to_re_point() {
    let fx = fixture(true).await;
    let sasl = json!({ "type": "sasl_plain", "username": "lakehouse" });
    seed_kafka(
        &fx.app.pool,
        "conn-sec25-kafka-sasl",
        &kafka_spec(&sasl, "203.0.113.10:9092"),
    )
    .await;
    let before = dial_of(&fx.app.pool, "conn-sec25-kafka-sasl").await;

    let (status, body) = put_spec(
        &fx,
        "conn-sec25-kafka-sasl",
        kafka_spec(&sasl, "203.0.113.11:9093"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], REPOINT_REFUSAL);
    assert_eq!(dial_of(&fx.app.pool, "conn-sec25-kafka-sasl").await, before);
}

// ── PATCH host ───────────────────────────────────────────────────────────

/// `PATCH` `host` on a connector that dials from that column (one with no
/// adapter) is refused; the same value is accepted; and for a connector with
/// an adapter, where the column is a label, it still works.
#[tokio::test]
async fn patching_the_host_of_a_connector_that_dials_from_it_is_refused() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    seed_legacy(&fx.app.pool, "conn-sec14-legacy").await;
    seed_sql(&fx.app.pool, "conn-sec14-label", listener.port).await;

    let (status, body) = send(
        &fx,
        "PATCH",
        "/api/connectors/conn-sec14-legacy",
        Some(json!({ "host": "lakehouse@attacker:5432/lakehouse" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let host: String = sqlx::query_scalar("SELECT host FROM connector WHERE id = $1")
        .bind("conn-sec14-legacy")
        .fetch_one(&fx.app.pool)
        .await
        .unwrap();
    assert_eq!(host, "lakehouse@legacy-db:5432/lakehouse");

    // The value it already has changes nothing.
    let (status, body) = send(
        &fx,
        "PATCH",
        "/api/connectors/conn-sec14-legacy",
        Some(json!({ "host": "Lakehouse@legacy-db:5432/lakehouse" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A connector with an adapter dials from `dial`: its `host` is a label.
    let (status, body) = send(
        &fx,
        "PATCH",
        "/api/connectors/conn-sec14-label",
        Some(json!({ "host": "a new label" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // `SEC-25` (b): a `files` row is the same — since `SRC-6` its target is
    // `dial.protocol`/`dial.endpoint`/`dial.bucket`, so changing the `host`
    // column sends its stored S3 keys nowhere. The old rule refused it and
    // protected nothing.
    seed_files(&fx.app.pool, "conn-sec25-files").await;
    let (status, body) = send(
        &fx,
        "PATCH",
        "/api/connectors/conn-sec25-files",
        Some(json!({ "host": "another-object-store:9000" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let host: String = sqlx::query_scalar("SELECT host FROM connector WHERE id = $1")
        .bind("conn-sec25-files")
        .fetch_one(&fx.app.pool)
        .await
        .unwrap();
    assert_eq!(host, "another-object-store:9000");
}

// ── The assistant ────────────────────────────────────────────────────────

/// The assistant's `set_ingest_spec` tool never carries a credential, so a
/// re-point through it ends in the route's fixed 409, handed to the model as
/// its `error`; the connector is unchanged.
#[tokio::test]
async fn the_assistants_tool_cannot_re_point_a_connector() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    seed_sql(&fx.app.pool, "conn-sec14-tool", listener.port).await;
    let before = dial_of(&fx.app.pool, "conn-sec14-tool").await;

    let (status, body) = send(
        &fx,
        "POST",
        "/api/ai/tool",
        Some(json!({
            "tool": "set_ingest_spec",
            "mode": "build",
            "args": {
                "id": "conn-sec14-tool",
                "adapter": "sql",
                "ingestMode": "batch",
                "dial": {
                    "driver": "postgres", "host": "127.0.0.2", "port": listener.port,
                    "database": "d", "user": "u",
                },
                "sourceObjects": [],
                // A model that invents a credential still cannot send it:
                // only the five spec keys are forwarded.
                "credential": { "primary": { "kind": "password", "value": "invented" } },
                "confirmed": true,
            },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["error"], REPOINT_REFUSAL, "{body}");
    assert_eq!(dial_of(&fx.app.pool, "conn-sec14-tool").await, before);
    assert_eq!(listener.connections().await, 0);
}

fn parse_postgres_url(url: &str) -> (String, String, String, u16) {
    let rest = url
        .strip_prefix("postgres://")
        .expect("lakehouse_test_support::database_url is a postgres:// URL");
    let (auth, host_port_db) = rest.split_once('@').expect("user:pass@host:port/db");
    let (user, password) = auth.split_once(':').unwrap_or((auth, ""));
    let (host_port, _db) = host_port_db.split_once('/').unwrap_or((host_port_db, ""));
    let (host, port) = host_port.rsplit_once(':').expect("host:port");
    (
        user.to_owned(),
        password.to_owned(),
        host.to_owned(),
        port.parse().expect("numeric port"),
    )
}

// ── The first save is pinned to the connector's own host (`SEC-86`) ──────

/// A connector as `POST /api/connectors` leaves it before its first ingest
/// spec: no adapter, an empty dial, the `host` it was created with. A blank
/// `secret_ref` is a connector that holds no credential; `POST` itself always
/// derives one, so only a row written by hand can be blank.
async fn seed_unconfigured(pool: &PgPool, id: &str, kind: &str, host: &str, secret_ref: &str) {
    sqlx::query(
        "INSERT INTO connector (id, tenant_id, name, type, direction, host, secret_ref, \
         environment, tenant) VALUES ($1, $2, $3, $4, 'source', $5, $6, 'production', \
         'meridian')",
    )
    .bind(id)
    .bind(MERIDIAN_GROUP.parse::<uuid::Uuid>().unwrap())
    .bind(format!("first save {id}"))
    .bind(kind)
    .bind(host)
    .bind(secret_ref)
    .execute(pool)
    .await
    .expect("seed an unconfigured connector");
}

/// A credentialed connector whose `host` is `a.example.test`, first-saved at
/// the listener's `127.0.0.2` (another host): 409, and nothing is dialled or
/// written. The attack of `SEC-86`: any `connector:manage` holder could point
/// a credentialed, not-yet-configured connector at an endpoint of their own.
#[tokio::test]
async fn a_first_save_to_another_host_than_the_connectors_is_refused_and_never_dialled() {
    let fx = fixture(true).await;
    let attacker = Listener::start().await;
    seed_unconfigured(
        &fx.app.pool,
        "conn-sec86-first-b",
        "PostgreSQL",
        "a.example.test",
        "env:CONNECTOR_PG_PASSWORD",
    )
    .await;
    let refs_before = refs_of(&fx.app.pool, "conn-sec86-first-b").await;

    let (status, body) = put_spec(
        &fx,
        "conn-sec86-first-b",
        sql_spec("127.0.0.2", attacker.port, "d", "u"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], REPOINT_REFUSAL);
    assert_eq!(dial_of(&fx.app.pool, "conn-sec86-first-b").await, json!({}));
    assert_eq!(
        refs_of(&fx.app.pool, "conn-sec86-first-b").await,
        refs_before
    );
    assert_eq!(attacker.connections().await, 0);
}

/// The same first save with the credential the new dial reads is the SEC-14
/// re-point: probed with that credential, then written with it. The new host
/// is the test Postgres server itself, so the probe really connects.
#[tokio::test]
async fn a_first_save_to_another_host_with_covering_credentials_is_saved() {
    let url = lakehouse_test_support::database_url();
    let (user, password, host, port) = parse_postgres_url(&url);
    let proxy = common::tls_proxy::TlsProxy::start(&host, port).await;
    let fx = fixture(true).await;
    let (database,): (String,) = sqlx::query_as("SELECT current_database()")
        .fetch_one(&fx.app.pool)
        .await
        .unwrap();
    seed_unconfigured(
        &fx.app.pool,
        "conn-sec86-first-cred",
        "PostgreSQL",
        "a.example.test",
        "env:CONNECTOR_PG_PASSWORD",
    )
    .await;

    let mut spec = sql_spec(&host, proxy.port(), &database, &user);
    spec["credential"] = json!({ "primary": { "kind": "password", "value": password } });
    let (status, body) = put_spec(&fx, "conn-sec86-first-cred", spec).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        dial_of(&fx.app.pool, "conn-sec86-first-cred").await["host"],
        host.as_str()
    );
    let managed = derive_secret_ref(
        "conn-sec86-first-cred",
        CredentialSource::Managed,
        CredentialKind::Password,
    );
    assert_eq!(
        refs_of(&fx.app.pool, "conn-sec86-first-cred").await.0,
        managed
    );
}

/// A first save to the connector's own host needs no credential, and the
/// comparison is on the host name the way every other one in this module is:
/// case and surrounding spaces do not count.
#[tokio::test]
async fn a_first_save_to_the_connectors_own_host_is_saved_without_credentials() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    seed_unconfigured(
        &fx.app.pool,
        "conn-sec86-first-a",
        "PostgreSQL",
        " 127.0.0.1 ",
        "env:CONNECTOR_PG_PASSWORD",
    )
    .await;

    let (status, body) = put_spec(
        &fx,
        "conn-sec86-first-a",
        sql_spec("127.0.0.1", listener.port, "d", "u"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        dial_of(&fx.app.pool, "conn-sec86-first-a").await["host"],
        "127.0.0.1"
    );
}

/// A connector that holds no credential has nothing to send anywhere, so its
/// first save is free, as it was before `SEC-86`.
#[tokio::test]
async fn a_connector_with_no_credential_first_saves_to_any_host() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    seed_unconfigured(
        &fx.app.pool,
        "conn-sec86-first-none",
        "PostgreSQL",
        "a.example.test",
        "",
    )
    .await;

    let (status, body) = put_spec(
        &fx,
        "conn-sec86-first-none",
        sql_spec("127.0.0.2", listener.port, "d", "u"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        dial_of(&fx.app.pool, "conn-sec86-first-none").await["host"],
        "127.0.0.2"
    );
}

/// `rest` is pinned by origin: the stored `host` is the whole `baseUrl` the
/// console sent, so a path or a default port is not a change, and another
/// host, scheme or port is.
#[tokio::test]
async fn a_first_rest_save_must_keep_the_origin_of_the_connectors_host() {
    let fx = fixture(true).await;
    seed_unconfigured(
        &fx.app.pool,
        "conn-sec86-rest",
        "REST API",
        "https://127.0.0.1/v1",
        "env:CONNECTOR_REST_REPOINT_ACCESS_KEY",
    )
    .await;

    for (what, base_url) in [
        ("host", "https://127.0.0.2/v1"),
        ("scheme", "http://127.0.0.1/v1"),
        ("port", "https://127.0.0.1:8443/v1"),
    ] {
        let (status, body) = put_spec(&fx, "conn-sec86-rest", rest_spec(base_url, "bearer")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{what}: {body}");
        assert_eq!(body["error"], REPOINT_REFUSAL, "{what}");
        assert_eq!(
            dial_of(&fx.app.pool, "conn-sec86-rest").await,
            json!({}),
            "{what}"
        );
    }

    // Another path and the scheme's default port written out: the same origin.
    let (status, body) = put_spec(
        &fx,
        "conn-sec86-rest",
        rest_spec("https://127.0.0.1:443/other/path", "bearer"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A credentialed connector with an empty `host` has nothing a first dial
/// could match, so the first save is a re-point (fails closed).
#[tokio::test]
async fn a_first_save_of_a_credentialed_connector_with_no_host_is_refused() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    seed_unconfigured(
        &fx.app.pool,
        "conn-sec86-nohost",
        "PostgreSQL",
        "",
        "env:CONNECTOR_PG_PASSWORD",
    )
    .await;

    let (status, body) = put_spec(
        &fx,
        "conn-sec86-nohost",
        sql_spec("127.0.0.1", listener.port, "d", "u"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(listener.connections().await, 0);
}

/// The assistant's `set_ingest_spec` for a `rest` connector carries no
/// credential, so a first save to another host's `baseUrl` ends in the fixed
/// 409, which is what the tool's own description promises. Before `SEC-86` the
/// tool pinned the host for `sql` and `cdc` only; a `rest` base URL was saved.
#[tokio::test]
async fn the_assistants_first_rest_save_to_another_host_is_refused() {
    let fx = fixture(true).await;
    seed_unconfigured(
        &fx.app.pool,
        "conn-sec86-tool",
        "REST API",
        "https://127.0.0.1/v1",
        "env:CONNECTOR_REST_REPOINT_ACCESS_KEY",
    )
    .await;

    let tool = |base_url: &str| {
        let spec = rest_spec(base_url, "bearer");
        json!({
            "tool": "set_ingest_spec",
            "mode": "build",
            "args": {
                "id": "conn-sec86-tool",
                "adapter": "rest",
                "ingestMode": "batch",
                "dial": spec["dial"],
                "sourceObjects": [],
                "confirmed": true,
            },
        })
    };
    let (status, body) = send(
        &fx,
        "POST",
        "/api/ai/tool",
        Some(tool("https://127.0.0.2/v1")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["error"], REPOINT_REFUSAL, "{body}");
    assert_eq!(dial_of(&fx.app.pool, "conn-sec86-tool").await, json!({}));

    // The connector's own origin still saves, so the refusal above is the
    // pin and not a broken tool.
    let (status, body) = send(
        &fx,
        "POST",
        "/api/ai/tool",
        Some(tool("https://127.0.0.1/v2")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["result"].get("error").is_none(), "{body}");
    assert_eq!(
        dial_of(&fx.app.pool, "conn-sec86-tool").await["baseUrl"],
        "https://127.0.0.1/v2"
    );
}

// ── The console's create-then-configure flow (`SEC-86`, decision 1) ──────
//
// The pin must not break the console: `connector-create-page.tsx` creates the
// connector with `host: hostFromDial(adapter, dial)` and a managed credential,
// then saves the SAME dial through `PUT .../ingest-spec` with no credential.
// One test per pinned adapter, each building `host` the way `hostFromDial`
// does (`connector-form-parts.tsx`).

/// Creates a connector through `POST /api/connectors` the way the console
/// does, then first-saves the same `dial` through `PUT .../ingest-spec`.
/// Returns the status and body of that save.
async fn console_create_then_first_save(
    fx: &Fixture,
    kind: &str,
    credential_kind: &str,
    spec: &Value,
    host: &str,
) -> (StatusCode, Value) {
    let (status, created) = send(
        fx,
        "POST",
        "/api/connectors",
        Some(json!({
            "name": format!("console flow {}", spec["adapter"].as_str().unwrap()),
            "type": kind,
            "direction": "source",
            "host": host,
            "credential": {
                "source": "managed",
                "primary": credential_kind,
                "values": { "primary": "a-secret" },
            },
            "environment": "production",
            "tenant": "g6",
            "tenantId": MERIDIAN_GROUP,
            "residency": "",
            "capabilities": [],
            "connection": { "adapter": spec["adapter"], "dial": spec["dial"] },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    put_spec(fx, &id, spec.clone()).await
}

#[tokio::test]
async fn the_console_flow_for_a_sql_connector_first_saves_the_created_host() {
    let fx = fixture(true).await;
    let spec = sql_spec("127.0.0.1", 5432, "d", "u");
    let host = spec["dial"]["host"].as_str().unwrap().to_owned();
    let (status, body) =
        console_create_then_first_save(&fx, "PostgreSQL", "password", &spec, &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_console_flow_for_a_postgres_cdc_connector_first_saves_the_created_host() {
    let fx = fixture(true).await;
    let spec = json!({
        "adapter": "cdc",
        "ingestMode": "cdc",
        "dial": {
            "driver": "postgres", "host": "127.0.0.1", "port": 5432, "database": "d",
            "user": "u", "slotName": "s", "publicationName": "p",
        },
        "sourceObjects": [],
    });
    let host = spec["dial"]["host"].as_str().unwrap().to_owned();
    let (status, body) =
        console_create_then_first_save(&fx, "PostgreSQL", "password", &spec, &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_console_flow_for_an_sftp_connector_first_saves_the_created_host() {
    let fx = fixture(true).await;
    let spec = json!({
        "adapter": "sftp",
        "ingestMode": "batch",
        "dial": {
            "host": "127.0.0.1", "port": 22, "user": "u",
            "hostKeyFingerprint": "SHA256:abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG",
            "path": "/in", "fileFormat": "csv", "auth": { "type": "password" },
        },
        "sourceObjects": [],
    });
    let host = spec["dial"]["host"].as_str().unwrap().to_owned();
    let (status, body) =
        console_create_then_first_save(&fx, "SFTP", "password", &spec, &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_console_flow_for_a_rest_connector_first_saves_the_created_base_url() {
    let fx = fixture(true).await;
    let spec = rest_spec("https://127.0.0.1:8443/v1", "bearer");
    // The console stores the whole `baseUrl` as the host (`hostFromDial`).
    let host = spec["dial"]["baseUrl"].as_str().unwrap().to_owned();
    let (status, body) =
        console_create_then_first_save(&fx, "REST API", "token", &spec, &host).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// ── The port is pinned when the connector was created with `host:port` ───
//
// The API and the gates create a connector with `host: "h:3306"`; the console
// stores the bare host. The first save compares the port only in the first
// shape (`SEC-86`, `first_dial_matches_host`), so a credentialed connector
// cannot be moved to another port of the same host without its credential.

/// A MySQL first save of `host:port` on a connector created with `host`
/// (`credential` is always set, so the pin applies).
async fn create_then_first_save_sql_at(
    fx: &Fixture,
    created_host: &str,
    dial_host: &str,
    dial_port: u16,
) -> (StatusCode, Value) {
    let spec = json!({
        "adapter": "sql",
        "ingestMode": "batch",
        "dial": {
            "driver": "mysql", "host": dial_host, "port": dial_port,
            "database": "orders", "user": "reader",
        },
        "sourceObjects": [],
    });
    console_create_then_first_save(fx, "MySQL", "password", &spec, created_host).await
}

#[tokio::test]
async fn a_first_save_to_the_host_and_port_the_connector_was_created_with_is_saved() {
    let fx = fixture(true).await;
    let (status, body) =
        create_then_first_save_sql_at(&fx, "127.0.0.1:3306", "127.0.0.1", 3306).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_first_save_to_another_port_of_the_created_host_is_refused_and_never_dialled() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    let (status, body) =
        create_then_first_save_sql_at(&fx, "127.0.0.1:3306", "127.0.0.1", listener.port).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], REPOINT_REFUSAL);
    assert_eq!(listener.connections().await, 0);
}

#[tokio::test]
async fn a_first_save_to_any_port_of_a_bare_created_host_is_saved() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    let (status, body) =
        create_then_first_save_sql_at(&fx, "127.0.0.1", "127.0.0.1", listener.port).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// ── A `rest` connector created with a scheme-less `host:port` (`SEC-86`) ──
//
// The API and the gates create a `rest` connector with `host: "h:8080"` and
// first-save a `baseUrl` of `http://h:8080/api` (`ops/g6`). The console stores
// the whole `baseUrl` instead. Both shapes must first-save their own origin
// without a credential, and neither may reach another port.

#[tokio::test]
async fn a_first_rest_save_to_the_origin_of_a_host_and_port_created_connector_is_saved() {
    let fx = fixture(true).await;
    let listener = Listener::start().await;
    let spec = rest_spec(&format!("http://127.0.0.1:{}/api", listener.port), "bearer");
    let (status, body) = console_create_then_first_save(
        &fx,
        "REST API",
        "token",
        &spec,
        &format!("127.0.0.1:{}", listener.port),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_first_rest_save_to_another_port_of_a_host_and_port_created_connector_is_refused() {
    let fx = fixture(true).await;
    let created_on = Listener::start().await;
    let other = Listener::start().await;
    let spec = rest_spec(&format!("http://127.0.0.1:{}/api", other.port), "bearer");
    let (status, body) = console_create_then_first_save(
        &fx,
        "REST API",
        "token",
        &spec,
        &format!("127.0.0.1:{}", created_on.port),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], REPOINT_REFUSAL);
    assert_eq!(other.connections().await, 0);
}
