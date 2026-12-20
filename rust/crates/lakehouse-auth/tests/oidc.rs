//! Tests for `lakehouse_auth::oidc` against a locally generated key and a
//! `wiremock` JWKS server — never a real identity provider.
//!
//! # What needs Postgres, and what doesn't
//!
//! Every failure path in [`lakehouse_auth::oidc::OidcAuthenticator::authenticate`]
//! that is decided during token validation (wrong `iss`/`aud`, expired,
//! `nbf` in the future, `alg: none`, a signature from the wrong key, an
//! unknown `kid`) never reaches a database query — [`validate_token`
//! ](lakehouse_auth::oidc) returns before [`resolve_principal`
//! ](lakehouse_auth::oidc) runs. Those tests build their `PgPool` with
//! [`lakehouse_store::connect_lazy`] (no I/O at construction — same
//! contract [`lakehouse_store`] itself documents) and run as plain
//! `#[tokio::test]`s, unconditionally, exactly like every other test in
//! this workspace.
//!
//! Anything that reaches a successful `authenticate` (a correctly signed
//! token, JWKS caching/rotation, JIT provisioning, role mapping) needs a
//! real `auth_identity`/`app_user`/`role` schema, so those tests follow the
//! same `#[sqlx::test(migrations = "../../migrations")]` pattern as
//! `tests/repository.rs` and `tests/session.rs` — see those files' doc
//! comments for how the backing Postgres is provided.

#![allow(clippy::unwrap_used, clippy::expect_used)]

// Force-links `lakehouse-test-support` so its `#[ctor]` Postgres
// testcontainer bootstrap actually runs for this test binary (an
// unreferenced dev-dependency's rlib member can otherwise be dropped
// by the linker before its ctor section is ever considered).
use lakehouse_test_support as _;

use std::collections::HashMap;
use std::time::Duration;

use base64::Engine;
use jsonwebtoken::jwk::{
    AlgorithmParameters, CommonParameters, Jwk, JwkSet, RSAKeyParameters, RSAKeyType,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use lakehouse_auth::oidc::{JwksClient, OidcAuthenticator};
use lakehouse_auth::{AuthError, Authenticator, Credential, OidcConfig, Secret, SignInNotice};
use rsa::RsaPrivateKey;
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use rsa::traits::PublicKeyParts;
use serde::Serialize;
use sqlx::PgPool;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ISSUER: &str = "https://issuer.example";
const CLIENT_ID: &str = "client-1";

/// A syntactically valid Postgres URL that is never actually connected to
/// in the tests that use it — see [`lazy_pool`].
const UNREACHABLE_DATABASE_URL: &str = "postgres://lakehouse:lakehouse@localhost:5432/lakehouse";

/// A `PgPool` for tests whose code path never reaches a query — every
/// failure decided inside token validation itself. `connect_lazy` performs
/// no I/O (see `lakehouse_store::connect_lazy`'s doc comment), so this
/// never blocks on, or requires, a live Postgres.
fn lazy_pool() -> PgPool {
    lakehouse_store::connect_lazy(UNREACHABLE_DATABASE_URL).expect("valid postgres URL")
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// A freshly generated RSA keypair plus the JWK describing its public half,
/// for signing test tokens without ever touching a real `IdP`.
struct TestKey {
    kid: String,
    encoding_key: EncodingKey,
    jwk: Jwk,
}

impl TestKey {
    fn generate(kid: &str) -> Self {
        // `rsa` 0.9 still requires a `rand_core` 0.6 `CryptoRngCore`, one
        // major behind this workspace's `rand` 0.10 (#9) — use `rsa`'s own
        // re-exported `OsRng` here rather than `rand::rng()`, which no
        // longer implements that trait.
        let mut rng = rsa::rand_core::OsRng;
        let private_key = RsaPrivateKey::new(&mut rng, 2048).expect("keygen");
        let public_key = private_key.to_public_key();
        let pem = private_key.to_pkcs1_pem(LineEnding::LF).expect("pkcs1 pem");
        let encoding_key = EncodingKey::from_rsa_pem(pem.as_bytes()).expect("encoding key");

        let jwk = Jwk {
            common: CommonParameters {
                key_id: Some(kid.to_owned()),
                ..Default::default()
            },
            algorithm: AlgorithmParameters::RSA(RSAKeyParameters {
                key_type: RSAKeyType::RSA,
                n: b64url(&public_key.n().to_bytes_be()),
                e: b64url(&public_key.e().to_bytes_be()),
            }),
        };

        Self {
            kid: kid.to_owned(),
            encoding_key,
            jwk,
        }
    }
}

#[derive(Serialize)]
struct Claims<'a> {
    sub: &'a str,
    iss: &'a str,
    aud: &'a str,
    exp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    nbf: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preferred_username: Option<&'a str>,
    /// The provider's `email_verified` claim (`SEC-65`). `None` is a token
    /// that did not carry it — the same as `Some(false)` for the link rule.
    #[serde(rename = "email_verified", skip_serializing_if = "Option::is_none")]
    email_verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    groups: Option<Vec<&'a str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nonce: Option<&'a str>,
    /// Entra ID's overage marker (`SEC-39`): names each claim whose values
    /// did not fit in the token, so the claim itself is absent. `None` for
    /// every ordinary test token.
    #[serde(rename = "_claim_names", skip_serializing_if = "Option::is_none")]
    claim_names: Option<HashMap<&'a str, &'a str>>,
}

impl<'a> Claims<'a> {
    fn valid(sub: &'a str) -> Self {
        Self {
            sub,
            iss: ISSUER,
            aud: CLIENT_ID,
            exp: now() + 3600,
            nbf: None,
            email: None,
            name: None,
            preferred_username: None,
            // `SEC-65` D1: a token that carries no `email_verified` claim
            // never joins an existing account by email.
            email_verified: None,
            groups: None,
            nonce: None,
            claim_names: None,
        }
    }
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn sign(claims: &Claims<'_>, key: &TestKey, alg: Algorithm) -> String {
    let mut header = Header::new(alg);
    header.kid = Some(key.kid.clone());
    encode(&header, claims, &key.encoding_key).expect("sign")
}

/// Build an authenticator pointed at `server`'s `/jwks` endpoint, caching
/// for `ttl`.
fn authenticator(server: &MockServer, pool: PgPool, ttl: Duration, jit: bool) -> OidcAuthenticator {
    let jwks_url = format!("{}/jwks", server.uri());
    let mut config = OidcConfig::new(ISSUER, CLIENT_ID, "test", jwks_url.clone());
    config.jit_provisioning = jit;
    let jwks = JwksClient::with_ttl(jwks_url, ttl);
    OidcAuthenticator::with_jwks_client(config, jwks, pool)
}

/// The same as [`authenticator`] with JIT on, but with this connection
/// marked as trusting its provider's emails (`SEC-65` D3): the tokens these
/// tests mint need no `email_verified` claim to join an account.
fn trusted_authenticator(server: &MockServer, pool: PgPool) -> OidcAuthenticator {
    let jwks_url = format!("{}/jwks", server.uri());
    let mut config = OidcConfig::new(ISSUER, CLIENT_ID, "test", jwks_url.clone());
    config.jit_provisioning = true;
    config.trust_email = true;
    let jwks = JwksClient::with_ttl(jwks_url, Duration::from_secs(300));
    OidcAuthenticator::with_jwks_client(config, jwks, pool)
}

/// Build an authenticator with no explicit key-set address: `issuer`'s
/// discovery document names it (`SEC-38`). `issuer` is a `wiremock`
/// server's own URI in these tests, so the discovery document (and the
/// key set it names) are the ones the mock serves.
fn discovering_authenticator(
    issuer: &str,
    pool: PgPool,
    ttl: Duration,
    jit: bool,
) -> OidcAuthenticator {
    let mut config = OidcConfig::with_discovery(issuer, CLIENT_ID, "test");
    config.jit_provisioning = jit;
    let jwks = JwksClient::discovering(issuer, ttl);
    OidcAuthenticator::with_jwks_client(config, jwks, pool)
}

async fn mount_jwks(server: &MockServer, keys: &[&TestKey]) {
    mount_jwks_at(server, "/jwks", keys).await;
}

/// Mount a key set at an arbitrary path, for the discovery tests whose
/// document names a `jwks_uri` other than `/jwks`.
async fn mount_jwks_at(server: &MockServer, jwks_path: &str, keys: &[&TestKey]) {
    let set = JwkSet {
        keys: keys.iter().map(|k| k.jwk.clone()).collect(),
    };
    Mock::given(method("GET"))
        .and(path(jwks_path.to_owned()))
        .respond_with(ResponseTemplate::new(200).set_body_json(&set))
        .mount(server)
        .await;
}

/// Mount an `OpenID Connect` Discovery 1.0 document at the path
/// [`DISCOVERY_PATH`](lakehouse_auth::oidc) names, claiming `issuer` and
/// pointing at `jwks_uri` (`SEC-38`).
async fn mount_discovery(server: &MockServer, issuer: &str, jwks_uri: &str) {
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": issuer,
            "jwks_uri": jwks_uri,
        })))
        .mount(server)
        .await;
}

// ── Token-validation failure paths: no Postgres reachability needed ───────

#[tokio::test]
async fn wrong_issuer_is_rejected() {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, lazy_pool(), Duration::from_secs(300), true);

    let mut claims = Claims::valid("user-1");
    claims.iss = "https://not-the-configured-issuer.example";
    let token = sign(&claims, &key, Algorithm::RS256);
    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));
}

#[tokio::test]
async fn wrong_audience_is_rejected() {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, lazy_pool(), Duration::from_secs(300), true);

    let mut claims = Claims::valid("user-1");
    claims.aud = "some-other-client";
    let token = sign(&claims, &key, Algorithm::RS256);
    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));
}

#[tokio::test]
async fn an_expired_token_is_rejected() {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, lazy_pool(), Duration::from_secs(300), true);

    let mut claims = Claims::valid("user-1");
    claims.exp = now() - 3600;
    let token = sign(&claims, &key, Algorithm::RS256);
    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));
}

/// A token not-yet-valid (`nbf` in the future, beyond configured skew) is
/// rejected.
#[tokio::test]
async fn a_not_yet_valid_token_is_rejected() {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, lazy_pool(), Duration::from_secs(300), true);

    let mut claims = Claims::valid("user-1");
    claims.nbf = Some(now() + 3600);
    let token = sign(&claims, &key, Algorithm::RS256);
    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));
}

/// `alg: none` — a token with an unsigned/empty signature segment claiming
/// `alg: none` in its header must never validate. `Algorithm` (what
/// `jsonwebtoken` parses the header into) has no `none` variant at all, so
/// this is rejected at header-parsing time, before any key lookup.
#[tokio::test]
async fn alg_none_is_rejected() {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, lazy_pool(), Duration::from_secs(300), true);

    let header =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(
        r#"{{"sub":"user-1","iss":"{ISSUER}","aud":"{CLIENT_ID}","exp":9999999999}}"#
    ));
    let forged = format!("{header}.{payload}.");

    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(forged)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));
}

/// A token signed by a key that is NOT the one published in the JWKS (the
/// classic "attacker has their own keypair" case) must be rejected even
/// though its `kid` matches a real entry — the signature itself has to
/// verify, not just the `kid` lookup succeed.
#[tokio::test]
async fn a_signature_from_the_wrong_key_is_rejected() {
    let server = MockServer::start().await;
    let published_key = TestKey::generate("kid-1");
    let attacker_key = TestKey::generate("kid-1"); // same kid, different keypair
    mount_jwks(&server, &[&published_key]).await;
    let auth = authenticator(&server, lazy_pool(), Duration::from_secs(300), true);

    let token = sign(&Claims::valid("user-1"), &attacker_key, Algorithm::RS256);
    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));
}

/// A `kid` this service has never seen (and the refetched JWKS still
/// doesn't contain) is rejected.
#[tokio::test]
async fn an_unknown_kid_is_rejected() {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    let unknown_key = TestKey::generate("kid-does-not-exist");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, lazy_pool(), Duration::from_secs(300), true);

    let token = sign(&Claims::valid("user-1"), &unknown_key, Algorithm::RS256);
    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));
}

/// A token whose header carries no `kid` at all is rejected rather than
/// guessing at a key.
#[tokio::test]
async fn a_missing_kid_is_rejected() {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, lazy_pool(), Duration::from_secs(300), true);

    let header = Header::new(Algorithm::RS256); // no `kid` set
    let token = encode(&header, &Claims::valid("user-1"), &key.encoding_key).unwrap();
    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));
}

/// A non-`Bearer` credential is rejected as unsupported, per the same
/// `Authenticator` contract every other implementor follows.
#[tokio::test]
async fn a_non_bearer_credential_is_unsupported() {
    let server = MockServer::start().await;
    let auth = authenticator(&server, lazy_pool(), Duration::from_secs(300), true);
    let err = auth
        .authenticate(&Credential::ServiceToken(Secret::new("whatever")))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::UnsupportedCredential));
}

// ── JWKS caching, rotation, identity resolution, JIT, role mapping ────────
// (every test below reaches a real database query and needs live Postgres)

const RINA: &str = "33333333-3333-4333-8333-000000000001";

#[sqlx::test(migrations = "../../migrations")]
async fn a_correctly_signed_token_validates(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool, Duration::from_secs(300), true);

    let token = sign(&Claims::valid("user-1"), &key, Algorithm::RS256);
    let credential = Credential::Bearer(Secret::new(token));
    let principal = auth.authenticate(&credential).await.unwrap();
    assert_eq!(principal.provider, "oidc:test");
    Ok(())
}

/// A token whose `nbf` is only slightly in the future (within the
/// configured clock-skew leeway) is accepted — this is what "small
/// configurable clock skew" means in practice.
#[sqlx::test(migrations = "../../migrations")]
async fn a_token_within_the_configured_clock_skew_is_accepted(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let jwks_url = format!("{}/jwks", server.uri());
    let mut config = OidcConfig::new(ISSUER, CLIENT_ID, "test", jwks_url.clone());
    config.clock_skew_seconds = 120;
    config.jit_provisioning = true;
    let jwks = JwksClient::with_ttl(jwks_url, Duration::from_secs(300));
    let auth = OidcAuthenticator::with_jwks_client(config, jwks, pool);

    let mut claims = Claims::valid("user-within-skew");
    claims.nbf = Some(now() + 30);
    let token = sign(&claims, &key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap();
    assert_eq!(principal.provider, "oidc:test");
    Ok(())
}

/// JWKS caching: two validations against the same `kid` within the cache
/// TTL must hit the network exactly once.
#[sqlx::test(migrations = "../../migrations")]
async fn a_second_validation_within_ttl_does_not_refetch_the_jwks(
    pool: PgPool,
) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool, Duration::from_secs(300), true);

    let token = sign(&Claims::valid("user-1"), &key, Algorithm::RS256);
    auth.authenticate(&Credential::Bearer(Secret::new(token.clone())))
        .await
        .unwrap();
    auth.authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "expected exactly one JWKS fetch across two validations of the same kid"
    );
    Ok(())
}

/// Key rotation: a `kid` the cache doesn't recognize triggers exactly one
/// refetch, and the newly rotated key is accepted immediately — no waiting
/// out the cache TTL.
#[sqlx::test(migrations = "../../migrations")]
async fn a_rotated_key_is_picked_up_on_first_use_without_waiting_out_the_ttl(
    pool: PgPool,
) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let old_key = TestKey::generate("kid-old");
    mount_jwks(&server, &[&old_key]).await;
    // Long TTL: if rotation relied on TTL expiry, this test would fail.
    let auth = authenticator(&server, pool, Duration::from_secs(3600), true);

    let old_token = sign(&Claims::valid("user-1"), &old_key, Algorithm::RS256);
    auth.authenticate(&Credential::Bearer(Secret::new(old_token)))
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    // Provider rotates: publish a JWKS with both the old and a new key
    // (typical rotation practice — old key stays valid briefly).
    server.reset().await;
    let new_key = TestKey::generate("kid-new");
    mount_jwks(&server, &[&old_key, &new_key]).await;

    let new_token = sign(&Claims::valid("user-1"), &new_key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(new_token)))
        .await
        .unwrap();
    assert_eq!(principal.provider, "oidc:test");
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "the unknown kid must trigger exactly one refetch against the new mock"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_unknown_subject_is_rejected_when_jit_is_off(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool, Duration::from_secs(300), false);

    let token = sign(&Claims::valid("brand-new-subject"), &key, Algorithm::RS256);
    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_unknown_subject_is_provisioned_and_linked_when_jit_is_on(
    pool: PgPool,
) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool.clone(), Duration::from_secs(300), true);

    let mut claims = Claims::valid("brand-new-subject");
    claims.email = Some("new.person@example.com");
    // `SEC-65` D1: an address is stored only when the provider confirmed it
    // (or the connection trusts its emails) — so this test says so.
    claims.email_verified = Some(true);
    claims.name = Some("New Person");
    let token = sign(&claims, &key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(token.clone())))
        .await
        .unwrap();
    assert_eq!(principal.display_name, "New Person");
    assert_eq!(principal.provider, "oidc:test");

    // A second login with the same subject finds the linked identity
    // rather than provisioning a duplicate account.
    let principal_again = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap();
    assert_eq!(principal_again.id, principal.id);

    let user_count: (i64,) = sqlx::query_as("SELECT count(*) FROM app_user WHERE email = $1")
        .bind("new.person@example.com")
        .fetch_one(&pool)
        .await?;
    assert_eq!(user_count.0, 1);
    Ok(())
}

/// A subject whose email already belongs to an existing local account links
/// to it instead of creating a duplicate.
#[sqlx::test(migrations = "../../migrations")]
async fn jit_links_to_an_existing_user_with_the_same_email(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool.clone(), Duration::from_secs(300), true);

    // Rina Wijaya (seeded, `0002_seed_identity.sql`) already has a `local`
    // identity under rina@meridian.example.
    let mut claims = Claims::valid("rina-oidc-subject");
    claims.email = Some("rina@meridian.example");
    // `SEC-65` D1/AC1: a confirmed email joins the existing account.
    claims.email_verified = Some(true);
    let token = sign(&claims, &key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap();

    let rina_id = uuid::Uuid::parse_str(RINA).unwrap();
    assert_eq!(principal.id.uuid(), rina_id);

    // One account: the join links her existing account, it never creates a
    // second one with the same address.
    let accounts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM app_user WHERE lower(email) = 'rina@meridian.example'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(accounts, 1, "a join never creates a second account");
    let identities: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_identity WHERE app_user_id = $1 AND provider = 'oidc:test'",
    )
    .bind(rina_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        identities, 1,
        "the provider identity is linked to her account"
    );
    Ok(())
}

// ── `SEC-65`: the email must be confirmed before it joins an account ─────

/// `SEC-65` D1/D2/AC2: an active account holds the address, and the token
/// does not confirm it (`email_verified: false`, and separately the claim
/// missing) — the sign-in is refused, no identity is written, and the
/// existing account is not touched. The refusal is audited with the
/// provider label and the subject, never the email.
#[sqlx::test(migrations = "../../migrations")]
async fn an_unconfirmed_email_is_refused_for_an_existing_account(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool.clone(), Duration::from_secs(300), true);

    // Rina Wijaya (seeded, `0002_seed_identity.sql`) is an active account
    // with a `local` identity under this address.
    let before: (String, Option<String>, String) =
        sqlx::query_as("SELECT name, email, status FROM app_user WHERE lower(email) = $1")
            .bind("rina@meridian.example")
            .fetch_one(&pool)
            .await?;

    // `false` and a missing claim are the same thing: not confirmed.
    for (subject, verified) in [
        ("unconfirmed-rina-false", Some(false)),
        ("unconfirmed-rina-absent", None),
    ] {
        let mut claims = Claims::valid(subject);
        claims.email = Some("rina@meridian.example");
        claims.email_verified = verified;
        let token = sign(&claims, &key, Algorithm::RS256);
        let err = auth
            .authenticate(&Credential::Bearer(Secret::new(token)))
            .await
            .expect_err("an unconfirmed email must not join an existing account");
        assert!(
            matches!(err, AuthError::EmailNotVerified),
            "expected EmailNotVerified for verified={verified:?}, got {err:?}"
        );

        // Nothing was linked: the subject has no `auth_identity` row.
        let identities: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM auth_identity WHERE provider = 'oidc:test' \
             AND external_subject = $1",
        )
        .bind(subject)
        .fetch_one(&pool)
        .await?;
        assert_eq!(identities, 0, "no identity row for {subject}");

        // The audit row holds the provider and the subject, never the email.
        let audit: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM audit_event WHERE action = 'auth.oidc.link_refused' \
             AND outcome = 'refused' AND args->>'provider' = 'oidc:test' \
             AND args->>'subject' = $1",
        )
        .bind(subject)
        .fetch_one(&pool)
        .await?;
        assert_eq!(audit.0, 1, "one refusal row for {subject}");

        // QA LH-SEC-2-06 (SEC-70): the refused link is nobody the product
        // signed in, so the row names what refused it and holds no principal.
        let (actor_label, principal_kind, principal_id): (
            Option<String>,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT actor_label, principal_kind, principal_id FROM audit_event \
             WHERE action = 'auth.oidc.link_refused' AND args->>'subject' = $1",
        )
        .bind(subject)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            actor_label.as_deref(),
            Some(lakehouse_store::audit::ACTOR_SINGLE_SIGN_ON),
            "the refusal names single sign-on as its cause"
        );
        assert_eq!(principal_kind, None, "no principal kind: nobody signed in");
        assert_eq!(principal_id, None, "no principal id: nobody signed in");
    }

    // The account's row is unchanged, and no second account appeared.
    let after: (String, Option<String>, String) =
        sqlx::query_as("SELECT name, email, status FROM app_user WHERE lower(email) = $1")
            .bind("rina@meridian.example")
            .fetch_one(&pool)
            .await?;
    assert_eq!(before, after, "the existing account was not changed");
    let accounts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM app_user WHERE lower(email) = 'rina@meridian.example'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(accounts, 1);

    let with_email: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event WHERE args::text LIKE '%rina@meridian.example%'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(with_email, 0, "the audit row never carries the email");
    Ok(())
}

/// `SEC-65` D3/AC3: a connection that trusts its provider's emails joins an
/// unconfirmed address to the existing account, exactly as a confirmed one
/// does.
#[sqlx::test(migrations = "../../migrations")]
async fn a_trusted_connection_joins_an_unconfirmed_email(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = trusted_authenticator(&server, pool.clone());

    let mut claims = Claims::valid("trusted-rina-subject");
    claims.email = Some("rina@meridian.example");
    // No `email_verified`: the trust switch is what allows the join.
    let token = sign(&claims, &key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .expect("a trusted connection joins on the email");
    assert_eq!(
        principal.id.uuid(),
        uuid::Uuid::parse_str(RINA).unwrap(),
        "joined to the existing account"
    );
    Ok(())
}

/// `SEC-65` D4/AC4: an unconfirmed email that no account has creates a new
/// account WITHOUT the email, and the username falls back as it does today
/// when there is no email at all (`sub@provider` here).
#[sqlx::test(migrations = "../../migrations")]
async fn an_unconfirmed_email_with_no_account_creates_one_without_the_email(
    pool: PgPool,
) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool.clone(), Duration::from_secs(300), true);

    let mut claims = Claims::valid("unconfirmed-new-subject");
    claims.email = Some("unconfirmed-new@example.com");
    claims.email_verified = Some(false);
    let token = sign(&claims, &key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .expect("an unconfirmed email with no account still provisions");

    let (username, email, name): (String, Option<String>, String) =
        sqlx::query_as("SELECT username, email, name FROM app_user WHERE id = $1")
            .bind(principal.id.uuid())
            .fetch_one(&pool)
            .await?;
    assert_eq!(email, None, "the unconfirmed address is not stored");
    assert_eq!(
        username, "unconfirmed-new-subject@test",
        "the username falls back to sub@provider when the email is not used"
    );
    assert_ne!(
        name, "unconfirmed-new@example.com",
        "nor is it the display name"
    );
    let holders: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM app_user WHERE lower(email) = 'unconfirmed-new@example.com'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(holders, 0);
    Ok(())
}

/// `SEC-65` D5/AC5: a person already joined is found by
/// `(provider, external_subject)` before `provision_user` runs, so they sign
/// in even when the provider sends no `email_verified` claim.
#[sqlx::test(migrations = "../../migrations")]
async fn a_subject_already_joined_signs_in_without_an_email_verified_claim(
    pool: PgPool,
) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool.clone(), Duration::from_secs(300), true);

    let rina_id = uuid::Uuid::parse_str(RINA).unwrap();
    sqlx::query(
        "INSERT INTO auth_identity (provider, external_subject, app_user_id, password_hash) \
         VALUES ('oidc:test', 'joined-before-sec-65', $1, NULL)",
    )
    .bind(rina_id)
    .execute(&pool)
    .await?;

    let mut claims = Claims::valid("joined-before-sec-65");
    claims.email = Some("rina@meridian.example");
    claims.email_verified = None;
    let token = sign(&claims, &key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .expect("an existing join is unchanged by SEC-65");
    assert_eq!(principal.id.uuid(), rina_id);
    Ok(())
}

/// ADM-4 D4: a deactivated user cannot sign in through `OIDC`. The
/// identity provider says WHO the caller is; the ACCOUNT decides whether
/// they may act, and a deactivated one may not — on this path exactly as
/// on the password and the session paths.
#[sqlx::test(migrations = "../../migrations")]
async fn a_deactivated_user_is_refused_at_an_oidc_sign_in(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool.clone(), Duration::from_secs(300), false);

    // A user an administrator switched off, with an `OIDC` identity
    // already linked to them.
    let user_id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO app_user (id, name, username, email, status) \
         VALUES ($1, 'Switched Off', 'switched-off', 'switched-off@meridian.example', 'inactive')",
    )
    .bind(user_id)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_identity (provider, external_subject, app_user_id, password_hash) \
         VALUES ('oidc:test', 'switched-off-subject', $1, NULL)",
    )
    .bind(user_id)
    .execute(&pool)
    .await?;

    let token = sign(
        &Claims::valid("switched-off-subject"),
        &key,
        Algorithm::RS256,
    );
    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));
    // QA LH-ADM-16-03 (`ADM-28`): the refusal is audited with the target
    // account id and username, never the email or token.
    let (kind, resource_id, detail, args): (
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    ) = sqlx::query_as(
        "SELECT resource_kind, resource_id, detail, args::text \
             FROM audit_event WHERE action = 'auth.oidc.login' AND outcome = 'refused'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(kind.as_deref(), Some("user"));
    assert_eq!(resource_id.as_deref(), Some(user_id.to_string().as_str()));
    assert_eq!(
        detail.as_deref(),
        Some("Single sign-on refused: the account is deactivated.")
    );
    assert!(args.contains("switched-off"), "{args}");
    assert!(
        !args.contains("switched-off@meridian.example") && !args.contains("id_token"),
        "the audit row carries no email or token: {args}"
    );
    Ok(())
}

/// ADM-4 D4: a deactivated user is NOT re-provisioned by `JIT`. Signing
/// in through the identity provider with the email of a deactivated
/// account must not create a second, ACTIVE account with that email —
/// that would be a way around the deactivation with nothing but the
/// identity provider.
#[sqlx::test(migrations = "../../migrations")]
async fn a_deactivated_user_is_not_re_provisioned_by_jit(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool.clone(), Duration::from_secs(300), true);

    // `SEC-65` D2: the deactivated-account refusal comes FIRST and answers
    // exactly as it did before this task, whether the email was confirmed
    // or not — so the new refusal can never say "this account exists but is
    // switched off" by answering differently for a confirmed address.
    for (ordinal, verified) in [None, Some(true), Some(false)].into_iter().enumerate() {
        let username = format!("switched-off-jit-{ordinal}");
        let email = format!("{username}@meridian.example");
        sqlx::query(
            "INSERT INTO app_user (id, name, username, email, status) \
             VALUES ($1, 'Switched Off', $2, $3, 'inactive')",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(&username)
        .bind(&email)
        .execute(&pool)
        .await?;

        let subject = format!("brand-new-subject-for-a-deactivated-account-{ordinal}");
        let mut claims = Claims::valid(&subject);
        claims.email = Some(email.as_str());
        claims.email_verified = verified;
        let token = sign(&claims, &key, Algorithm::RS256);
        let err = auth
            .authenticate(&Credential::Bearer(Secret::new(token)))
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::InvalidCredentials),
            "a deactivated account answers InvalidCredentials for verified={verified:?}, \
             not {err:?}"
        );

        // No second account was created, and the deactivated one was neither
        // re-activated nor linked to.
        let users: Vec<(String, String)> =
            sqlx::query_as("SELECT email, status FROM app_user WHERE email = $1")
                .bind(&email)
                .fetch_all(&pool)
                .await?;
        assert_eq!(users.len(), 1, "no second account: {users:?}");
        assert_eq!(users[0].1, "inactive");
        let identities: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM auth_identity WHERE app_user_id IN \
             (SELECT id FROM app_user WHERE email = $1)",
        )
        .bind(&email)
        .fetch_one(&pool)
        .await?;
        assert_eq!(identities, 0, "no identity was linked to the account");
    }
    Ok(())
}

/// A mapped `IdP` group grants its role's permissions on top of whatever the
/// user's locally-assigned roles already grant (union, not replacement) —
/// see `OidcAuthenticator::mapped_permissions`'s doc comment for why.
#[sqlx::test(migrations = "../../migrations")]
async fn a_mapped_group_grants_its_roles_permissions(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;

    let jwks_url = format!("{}/jwks", server.uri());
    let mut config = OidcConfig::new(ISSUER, CLIENT_ID, "test", jwks_url.clone());
    config.jit_provisioning = false;
    config
        .role_map
        .insert("lakehouse-admins".to_owned(), "Platform Admin".to_owned());
    // Link an OIDC identity to Rina (seeded, has a `local` identity already)
    // directly, so this test doesn't need JIT.
    sqlx::query(
        "INSERT INTO auth_identity (provider, external_subject, app_user_id, password_hash) \
         VALUES ('oidc:test', 'rina-oidc-subject-2', $1, NULL)",
    )
    .bind(uuid::Uuid::parse_str(RINA).unwrap())
    .execute(&pool)
    .await?;

    let jwks = JwksClient::with_ttl(jwks_url, Duration::from_secs(300));
    let auth = OidcAuthenticator::with_jwks_client(config, jwks, pool);

    let mut claims = Claims::valid("rina-oidc-subject-2");
    claims.groups = Some(vec!["lakehouse-admins"]);
    let token = sign(&claims, &key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap();

    // Rina's local roles (Analyst + Approver) never grant this; only the
    // mapped Platform Admin role does.
    assert!(principal.has("identity:write"));
    // Her local-only grants are still present (union, not replacement).
    assert!(principal.has("query:read"));
    Ok(())
}

/// An unmapped group is ignored, not fatal.
#[sqlx::test(migrations = "../../migrations")]
async fn an_unmapped_group_grants_nothing_extra(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;

    let jwks_url = format!("{}/jwks", server.uri());
    let mut config = OidcConfig::new(ISSUER, CLIENT_ID, "test", jwks_url.clone());
    config.jit_provisioning = false;
    config
        .role_map
        .insert("lakehouse-admins".to_owned(), "Platform Admin".to_owned());
    sqlx::query(
        "INSERT INTO auth_identity (provider, external_subject, app_user_id, password_hash) \
         VALUES ('oidc:test', 'rina-oidc-subject-3', $1, NULL)",
    )
    .bind(uuid::Uuid::parse_str(RINA).unwrap())
    .execute(&pool)
    .await?;

    let jwks = JwksClient::with_ttl(jwks_url, Duration::from_secs(300));
    let auth = OidcAuthenticator::with_jwks_client(config, jwks, pool);

    let mut claims = Claims::valid("rina-oidc-subject-3");
    claims.groups = Some(vec!["some-unrelated-group"]);
    let token = sign(&claims, &key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap();

    assert!(!principal.has("identity:write"));
    assert!(principal.has("query:read"));
    Ok(())
}

// ── `authenticate_with_nonce` ───────────────────────────────────────────────
//
// Builds on this file's existing `authenticator`/`sign`/`mount_jwks`
// harness rather than a second JWT-minting approach. The mismatched-nonce
// case is decided inside `validate_token`'s caller before `resolve_principal`
// ever runs (same reasoning as the token-validation-failure tests above), so
// it needs no Postgres and stays a plain `#[tokio::test]` with `lazy_pool`;
// the matching-nonce case reaches `resolve_principal` and therefore needs
// the real schema, like every other successful-`authenticate` test in this
// file.

/// Shared setup for both `authenticate_with_nonce` tests: an authenticator
/// plus the key it trusts, wired the same way every other test in this file
/// wires them.
async fn test_authenticator(pool: PgPool) -> (MockServer, OidcAuthenticator, TestKey) {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool, Duration::from_secs(300), true);
    (server, auth, key)
}

/// Sign a valid id token for `sub` carrying `nonce` as its `nonce` claim.
fn mint_test_id_token(key: &TestKey, sub: &str, nonce: &str) -> String {
    let mut claims = Claims::valid(sub);
    claims.nonce = Some(nonce);
    sign(&claims, key, Algorithm::RS256)
}

#[tokio::test]
async fn authenticate_with_nonce_rejects_a_token_whose_nonce_claim_does_not_match() {
    let (_server, auth, key) = test_authenticator(lazy_pool()).await;
    let token = mint_test_id_token(&key, "sub-1", "nonce-in-token");
    let err = auth
        .authenticate_with_nonce(&Secret::new(token), "nonce-expected-by-caller")
        .await
        .expect_err("a mismatched nonce must be rejected");
    assert!(matches!(err, AuthError::InvalidCredentials));
}

#[sqlx::test(migrations = "../../migrations")]
async fn authenticate_with_nonce_accepts_a_token_whose_nonce_claim_matches(
    pool: PgPool,
) -> sqlx::Result<()> {
    let (_server, auth, key) = test_authenticator(pool).await;
    let token = mint_test_id_token(&key, "user-1", "nonce-xyz");
    let login = auth
        .authenticate_with_nonce(&Secret::new(token), "nonce-xyz")
        .await
        .expect("a matching nonce must be accepted");
    // `oidc:test` — this file's existing config fixture (`authenticator`'s
    // `OidcConfig::new(ISSUER, CLIENT_ID, "test", ..)`), not `oidc:okta`.
    assert_eq!(login.principal.provider, "oidc:test");
    // This fixture's `OidcConfig` carries no `role_map`
    // (`authenticator`'s own construction), so there is nothing to map —
    // `mapped_role_names` must be empty, not fabricated.
    assert_eq!(login.mapped_role_names, [] as [std::string::String; 0]);
    // An ordinary token carries the groups claim (or none at all), so no
    // overage caveat applies (`SEC-39`).
    assert!(login.notice.is_none());
    Ok(())
}

/// `authenticate_with_nonce` must return the SAME mapped role names
/// `mapped_permissions` resolves internally (`0045_session_oidc_mapped_
/// roles.sql`'s whole reason for existing: `routes::auth::oidc_callback`
/// persists exactly this return value onto the new session row so the
/// mapped permissions survive past the login response). Mirrors `a_mapped_
/// group_grants_its_roles_permissions`'s fixture, but through the nonce
/// path and asserting on the role-name list rather than only the merged
/// principal's permissions.
#[sqlx::test(migrations = "../../migrations")]
async fn authenticate_with_nonce_returns_the_mapped_role_names(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;

    let jwks_url = format!("{}/jwks", server.uri());
    let mut config = OidcConfig::new(ISSUER, CLIENT_ID, "test", jwks_url.clone());
    config.jit_provisioning = false;
    config
        .role_map
        .insert("lakehouse-admins".to_owned(), "Platform Admin".to_owned());
    sqlx::query(
        "INSERT INTO auth_identity (provider, external_subject, app_user_id, password_hash) \
         VALUES ('oidc:test', 'rina-oidc-subject-4', $1, NULL)",
    )
    .bind(uuid::Uuid::parse_str(RINA).unwrap())
    .execute(&pool)
    .await?;

    let jwks = JwksClient::with_ttl(jwks_url, Duration::from_secs(300));
    let auth = OidcAuthenticator::with_jwks_client(config, jwks, pool);

    let mut claims = Claims::valid("rina-oidc-subject-4");
    claims.groups = Some(vec!["lakehouse-admins"]);
    claims.nonce = Some("nonce-role-names");
    let token = sign(&claims, &key, Algorithm::RS256);

    let login = auth
        .authenticate_with_nonce(&Secret::new(token), "nonce-role-names")
        .await
        .expect("a matching nonce must be accepted");
    assert_eq!(login.mapped_role_names, vec!["Platform Admin".to_owned()]);
    assert!(login.principal.has("identity:write"));
    Ok(())
}

/// `SEC-39`: a token carrying `_claim_names` instead of `groups` — the
/// marker Entra ID sends for a user in more groups than the claim can hold
/// — still signs in (decision 2), maps no role, and comes back with the
/// `GroupOverage` notice the console shows. Same fixture as
/// `authenticate_with_nonce_returns_the_mapped_role_names`, with the group
/// list replaced by the marker.
#[sqlx::test(migrations = "../../migrations")]
async fn authenticate_with_nonce_reports_a_group_overage_and_maps_no_role(
    pool: PgPool,
) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;

    let jwks_url = format!("{}/jwks", server.uri());
    let mut config = OidcConfig::new(ISSUER, CLIENT_ID, "test", jwks_url.clone());
    config.jit_provisioning = false;
    config
        .role_map
        .insert("lakehouse-admins".to_owned(), "Platform Admin".to_owned());
    sqlx::query(
        "INSERT INTO auth_identity (provider, external_subject, app_user_id, password_hash) \
         VALUES ('oidc:test', 'rina-oidc-subject-5', $1, NULL)",
    )
    .bind(uuid::Uuid::parse_str(RINA).unwrap())
    .execute(&pool)
    .await?;

    let jwks = JwksClient::with_ttl(jwks_url, Duration::from_secs(300));
    let auth = OidcAuthenticator::with_jwks_client(config, jwks, pool);

    let mut claims = Claims::valid("rina-oidc-subject-5");
    claims.groups = None;
    claims.claim_names = Some(HashMap::from([("groups", "src1")]));
    claims.nonce = Some("nonce-overage");
    let token = sign(&claims, &key, Algorithm::RS256);

    let login = auth
        .authenticate_with_nonce(&Secret::new(token), "nonce-overage")
        .await
        .expect("an overage does not refuse the sign-in");
    assert_eq!(login.notice, Some(SignInNotice::GroupOverage));
    assert!(
        login.mapped_role_names.is_empty(),
        "an overage marker carries no group list, so no role can map"
    );
    assert!(!login.principal.has("identity:write"));
    Ok(())
}

// ── `SEC-38`: the key set's address comes from discovery ───────────────────
//
// Every test here uses the mock server itself as the configured issuer, so
// the discovery document lives at `{server}/.well-known/openid-
// configuration` — the address this change reads when `OIDC_JWKS_URL` is
// unset. The token's `iss` is the same server URI, because the configured
// issuer must still match the token exactly.

/// `ADM-12` D10: the same cached read returns the two endpoints a browser
/// sign-in needs, whichever key-set address the config names. The key set
/// here is explicit, so the only request is the discovery read.
#[tokio::test]
async fn discovery_endpoints_returns_the_authorize_and_token_addresses() {
    let server = MockServer::start().await;
    let issuer = server.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "jwks_uri": format!("{issuer}/jwks"),
        })))
        .mount(&server)
        .await;
    let config = OidcConfig::new(issuer.clone(), CLIENT_ID, "test", format!("{issuer}/jwks"));
    let auth = OidcAuthenticator::with_jwks_client(
        config,
        JwksClient::new(format!("{issuer}/jwks")),
        lazy_pool(),
    );

    let endpoints = auth
        .discovery_endpoints()
        .await
        .expect("a document naming all three endpoints");
    assert_eq!(
        endpoints.authorization_endpoint,
        format!("{issuer}/authorize")
    );
    assert_eq!(endpoints.token_endpoint, format!("{issuer}/token"));
    assert_eq!(endpoints.jwks_uri, format!("{issuer}/jwks"));

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "one discovery read, no key-set fetch: {requests:?}"
    );
}

/// `ADM-12` D10: a thin document (one naming only the key set) is refused
/// when the sign-in endpoints are asked for, and still serves the
/// bearer-token path that needs no more than the key set (`SEC-38`).
#[sqlx::test(migrations = "../../migrations")]
async fn a_document_with_no_sign_in_endpoints_is_refused_only_where_they_are_needed(
    pool: PgPool,
) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    let issuer = server.uri();
    mount_jwks_at(&server, "/keys", &[&key]).await;
    mount_discovery(&server, &issuer, &format!("{issuer}/keys")).await;

    let auth = discovering_authenticator(&issuer, pool, Duration::from_secs(300), true);
    let err = auth.discovery_endpoints().await.unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));

    let mut claims = Claims::valid("user-1");
    claims.iss = &issuer;
    let token = sign(&claims, &key, Algorithm::RS256);
    auth.authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .expect("a thin discovery document must not break the bearer-token path");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_token_verifies_when_the_key_sets_address_comes_from_discovery(
    pool: PgPool,
) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    let issuer = server.uri();
    mount_jwks_at(&server, "/keys", &[&key]).await;
    mount_discovery(&server, &issuer, &format!("{issuer}/keys")).await;
    let auth = discovering_authenticator(&issuer, pool, Duration::from_secs(300), true);

    let mut claims = Claims::valid("user-1");
    claims.iss = &issuer;
    let token = sign(&claims, &key, Algorithm::RS256);

    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap();
    assert_eq!(principal.provider, "oidc:test");
    Ok(())
}

#[tokio::test]
async fn a_discovery_document_whose_issuer_is_not_the_configured_one_is_refused() {
    let server = MockServer::start().await;
    let issuer = server.uri();
    mount_discovery(
        &server,
        "https://not-the-configured-issuer.example",
        &format!("{issuer}/keys"),
    )
    .await;
    let auth = discovering_authenticator(&issuer, lazy_pool(), Duration::from_secs(300), true);

    let key = TestKey::generate("kid-1");
    let mut claims = Claims::valid("user-1");
    claims.iss = &issuer;
    let token = sign(&claims, &key, Algorithm::RS256);

    let err = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidCredentials));

    // The key set the untrusted document named is never fetched: the only
    // request made is for the discovery document itself.
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/.well-known/openid-configuration");
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_explicit_jwks_url_makes_no_discovery_request(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    let issuer = server.uri();
    mount_jwks(&server, &[&key]).await;
    // Mounted and usable, so a discovery request would succeed — the
    // client must not make one anyway (`SEC-38`, decision 1).
    mount_discovery(&server, &issuer, &format!("{issuer}/keys")).await;

    let mut claims = Claims::valid("user-1");
    claims.iss = &issuer;
    let token = sign(&claims, &key, Algorithm::RS256);

    let jwks_url = format!("{issuer}/jwks");
    let mut config = OidcConfig::new(&issuer, CLIENT_ID, "test", jwks_url.clone());
    config.jit_provisioning = true;
    let jwks = JwksClient::with_ttl(jwks_url, Duration::from_secs(300));
    let auth = OidcAuthenticator::with_jwks_client(config, jwks, pool);

    auth.authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/jwks");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_unknown_kid_re_reads_the_discovery_document(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let issuer = server.uri();
    let old_key = TestKey::generate("kid-old");
    mount_jwks_at(&server, "/keys", &[&old_key]).await;
    mount_discovery(&server, &issuer, &format!("{issuer}/keys")).await;
    // Long TTL: if the re-read relied on the address expiring, this test
    // would fail — the refresh must be the unknown `kid` itself.
    let auth = discovering_authenticator(&issuer, pool, Duration::from_secs(3600), true);

    let mut claims = Claims::valid("user-1");
    claims.iss = &issuer;
    let old_token = sign(&claims, &old_key, Algorithm::RS256);
    auth.authenticate(&Credential::Bearer(Secret::new(old_token)))
        .await
        .unwrap();
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        2,
        "first validation reads the discovery document, then the key set"
    );

    // The provider moves its keys: both documents change, and the token is
    // signed by a `kid` the cached set does not contain.
    server.reset().await;
    let new_key = TestKey::generate("kid-new");
    mount_jwks_at(&server, "/keys", &[&old_key, &new_key]).await;
    mount_discovery(&server, &issuer, &format!("{issuer}/keys")).await;

    let new_token = sign(&claims, &new_key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(new_token)))
        .await
        .unwrap();
    assert_eq!(principal.provider, "oidc:test");

    let paths: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.url.path().to_owned())
        .collect();
    assert!(
        paths
            .iter()
            .any(|path| path == "/.well-known/openid-configuration"),
        "an unknown kid must re-read the discovery document, got {paths:?}"
    );
    Ok(())
}

/// ADM-11 D10: JIT provisioning uses `preferred_username` when present and valid,
/// stores NULL for email when token has no email (never `.oidc.invalid`),
/// and resolves username clashes with `-2`, `-3`.
#[sqlx::test(migrations = "../../migrations")]
async fn jit_provisioning_with_preferred_username_and_no_email(pool: PgPool) -> sqlx::Result<()> {
    let server = MockServer::start().await;
    let key = TestKey::generate("kid-1");
    mount_jwks(&server, &[&key]).await;
    let auth = authenticator(&server, pool.clone(), Duration::from_secs(300), true);

    let mut claims = Claims::valid("user-pref-1");
    claims.preferred_username = Some("alice.w");
    claims.email = None;
    let token = sign(&claims, &key, Algorithm::RS256);
    let principal = auth
        .authenticate(&Credential::Bearer(Secret::new(token)))
        .await
        .unwrap();

    let user_row: (String, Option<String>) =
        sqlx::query_as("SELECT username, email FROM app_user WHERE id = $1")
            .bind(principal.id.uuid())
            .fetch_one(&pool)
            .await?;

    assert_eq!(user_row.0, "alice.w");
    assert_eq!(user_row.1, None, "email must be NULL, never .oidc.invalid");

    // Second user with same preferred_username gets tiebreaker -2
    let mut claims2 = Claims::valid("user-pref-2");
    claims2.preferred_username = Some("alice.w");
    claims2.email = None;
    let token2 = sign(&claims2, &key, Algorithm::RS256);
    let principal2 = auth
        .authenticate(&Credential::Bearer(Secret::new(token2)))
        .await
        .unwrap();

    let user_row2: (String, Option<String>) =
        sqlx::query_as("SELECT username, email FROM app_user WHERE id = $1")
            .bind(principal2.id.uuid())
            .fetch_one(&pool)
            .await?;

    assert_eq!(user_row2.0, "alice.w-2");
    assert_eq!(user_row2.1, None);

    Ok(())
}
