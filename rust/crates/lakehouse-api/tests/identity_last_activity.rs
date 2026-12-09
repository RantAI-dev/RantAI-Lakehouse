//! QA `LH-EXTRA-04` (ADM-23): the Users list's "Last activity" column must
//! show a real sign-in instead of "—".
//!
//! Before this, `app_user.last_activity_at` only ever held its insert-time
//! default (`0001_init.sql`) and nothing wrote it — no login, no session —
//! so `lakehouse-store` could not serve it honestly and serialised
//! `lastActivity: null` for every row. `lakehouse-auth`'s
//! `repository::load_principal_for_user` now moves the column when a
//! principal is built, which every sign-in path goes through; the
//! migration `0168_app_user_last_activity_on_sign_in.sql` makes it
//! nullable with no default.
//!
//! These tests run against Postgres via `lakehouse-test-support`'s
//! testcontainer, like every other file in this directory.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use common::{TestApp, spin_up};

const FAJAR_EMAIL: &str = "fajar@meridian.example";
const FAJAR_ID: &str = "33333333-3333-4333-8333-000000000006";
const PASSWORD: &str = "Co7rect!Passw0rd";

/// Seed a working `provider = 'local'` credential for the Platform Admin the
/// seed fixtures already create (`0002_seed_identity.sql`).
async fn seed_fajar_password(pool: &PgPool) {
    lakehouse_auth::password::create_local_identity(
        pool,
        Uuid::parse_str(FAJAR_ID).unwrap(),
        &lakehouse_auth::Secret::new(PASSWORD),
        false,
    )
    .await
    .expect("create Fajar's local identity");
}

/// `POST /api/auth/login`, answering the whole response so a test can read
/// both the status and the session cookie it sets.
async fn login(app: &TestApp, email: &str, password: &str) -> (StatusCode, String) {
    let response = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"email": "{email}", "password": "{password}"}}"#
                )))
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    let status = response.status();
    let cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("lh_session="))
        .map(|value| value.split(';').next().unwrap_or(value).to_owned());
    (
        status,
        cookie.expect("a successful sign-in sets the session cookie"),
    )
}

/// `GET /api/identity/users` as the signed-in administrator.
async fn list_users(app: &TestApp, cookie: &str) -> Vec<Value> {
    let response = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/identity/users")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("router never fails a request outright");
    assert_eq!(response.status(), StatusCode::OK, "GET /api/identity/users");
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).expect("JSON list of users")
}

/// The seeded `app_user.last_activity_at` value, read straight from the
/// column so the throttle is asserted against the stored fact rather than
/// the wire format.
async fn stored_last_activity(pool: &PgPool) -> Option<time::OffsetDateTime> {
    sqlx::query_scalar("SELECT last_activity_at FROM app_user WHERE id = $1::uuid")
        .bind(FAJAR_ID)
        .fetch_one(pool)
        .await
        .expect("read the seeded user's activity column")
}

#[tokio::test]
async fn a_successful_sign_in_records_last_activity_and_the_user_list_serves_it() {
    let app = spin_up().await;
    seed_fajar_password(&app.pool).await;

    // Before the sign-in the column is empty: nothing may be served yet.
    assert_eq!(
        stored_last_activity(&app.pool).await,
        None,
        "a seeded user who never signed in has no recorded activity"
    );

    let (status, cookie) = login(&app, FAJAR_EMAIL, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "the seeded password signs in");

    let stored = stored_last_activity(&app.pool)
        .await
        .expect("a successful sign-in writes app_user.last_activity_at");
    assert!(
        stored > time::OffsetDateTime::now_utc() - time::Duration::minutes(1),
        "the recorded activity is the sign-in just made, not an old default"
    );

    let users = list_users(&app, &cookie).await;
    let fajar = users
        .iter()
        .find(|user| user["id"] == FAJAR_ID)
        .expect("the signed-in administrator is in the directory");
    let served = fajar["lastActivity"]
        .as_str()
        .expect("the Users list serves the recorded sign-in, not null");
    assert!(
        served.ends_with('Z') && served.len() == 24,
        "the contract's timestamps are JavaScript `toISOString()` strings, got {served}"
    );
}

#[tokio::test]
async fn a_second_sign_in_inside_the_window_does_not_move_last_activity() {
    let app = spin_up().await;
    seed_fajar_password(&app.pool).await;

    let (status, _cookie) = login(&app, FAJAR_EMAIL, PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let first = stored_last_activity(&app.pool)
        .await
        .expect("the first sign-in records activity");
    assert!(
        first > time::OffsetDateTime::now_utc() - time::Duration::minutes(1),
        "the first sign-in records the moment it happened, not the seeded default"
    );

    let (status, _cookie) = login(&app, FAJAR_EMAIL, PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let second = stored_last_activity(&app.pool)
        .await
        .expect("the column keeps the first record");

    // ADM-23: the column moves at most once per five minutes per user, so a
    // request never costs a row update. Two `now()` values in two separate
    // statements differ, which is what makes this assertion able to fail.
    assert_eq!(
        first, second,
        "a second sign-in inside the throttle window must not write again"
    );
}
