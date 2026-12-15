//! Connector tools (T1.2 of the copilot-operations-handover plan):
//! `list_connectors`, `create_connector`, `test_connector`,
//! `delete_connector`.
//!
//! # Security — every guard is reused, never re-implemented
//!
//! Every function here dispatches straight to the real
//! `routes::connectors::{list,create,test_connection,delete}` handler
//! (via [`super::api_result_to_value`]) rather than re-implementing any
//! part of it, so:
//!
//! - `create_connector`'s legacy-field refusal
//!   (`routes::connectors::reject_legacy_secret_ref_fields`) is the SAME
//!   check `POST /api/connectors` runs — there is no second copy here that
//!   could drift or be bypassed. The tool cannot let a model choose a
//!   credential reference NAME at all (ADR 0002 Addendum 3): the schema
//!   (`routes::ai::registry::create_connector_schema`) only offers
//!   `credential: { source, primary, secondary? }`, the same shape the
//!   console sends, and the server derives the actual name from the
//!   connector's own generated id.
//! - `test_connector`'s real connectivity probe goes through
//!   `crate::connector_probe::probe` with the SAME SSRF guard
//!   (`connector_probe_allow_internal_hosts`) and the SAME
//!   `AllowlistedSecretResolver` the console route uses.
//! - The response types (`Connector`, `ConnectorDetail`,
//!   `ConnectorTestResult`) never serialize `host` or `secretRef` at
//!   all — see `lakehouse_store::connectors`'s module doc comment — so no
//!   redaction step is needed here for the tool output to stay credential-free.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use lakehouse_auth::Principal;
use lakehouse_core::ApiError;
use lakehouse_store::connectors::{self, ConnectorFilter};
use serde_json::{Map, Value, json};

use super::{api_result_to_value, arg_str};
use crate::error::ApiResult;
use crate::state::AppState;

/// The answer to a connector id or name that matches no connector the caller
/// may reach. It is the same for an unknown name and for another tenant's
/// connector, so it says nothing about which connectors exist (`AI-16`).
const NO_CONNECTOR: &str = "No connector has that id or name; call list_connectors to see yours.";

/// The answer to a name that more than one connector the caller may reach
/// carries (`AI-16`).
const SEVERAL_CONNECTORS: &str =
    "Several connectors have that name; call list_connectors and use the id.";

/// The connector id a tool call names, resolved from an id or a name (`AI-16`).
///
/// A connector with id `given` in the caller's tenants is the one named. Any
/// other `given` is looked up as a name: the connectors of each tenant the
/// caller belongs to are listed with the store's tenant-scoped query, never
/// the unscoped one, so a connector of another tenant is not found by its
/// name either. Exactly one match gives its id.
///
/// The tenant check the tool then makes (`ensure_connector_in_tenants`) still
/// runs on the id this returns.
///
/// # Errors
///
/// The tool-result JSON the model sees: the sign-in refusal with no principal,
/// a refusal from the tenant check or a failed read, the answer for no match,
/// or the answer for several matches.
pub(super) async fn resolve_connector_id(
    state: &AppState,
    principal: Option<&Principal>,
    given: &str,
) -> Result<String, Value> {
    let Some(caller) = principal else {
        return Err(api_result_to_value::<()>(Err(ApiError::unauthorized().into())).await);
    };
    match crate::routes::connectors::ensure_connector_in_tenants(state, Some(caller), given).await {
        Ok(()) => return Ok(given.to_owned()),
        Err(ApiError::NotFound(_)) => {}
        Err(err) => return Err(api_result_to_value::<()>(Err(err.into())).await),
    }
    match connectors_named(state, caller, given).await {
        Ok(ids) => only_named(&ids),
        Err(err) => Err(api_result_to_value::<()>(Err(err)).await),
    }
}

/// The ids of the connectors the caller may reach that are named `name`,
/// each listed once. One tenant-scoped listing per tenant of the caller.
async fn connectors_named(
    state: &AppState,
    caller: &Principal,
    name: &str,
) -> ApiResult<Vec<String>> {
    let pool = crate::routes::connectors::pool(state)?;
    let mut ids: Vec<String> = Vec::new();
    for tenant in &caller.tenant_ids {
        let filter = ConnectorFilter {
            tenant_id: Some(*tenant),
        };
        for connector in connectors::list_connectors(pool, &filter).await? {
            if same_name(&connector.name, name) && !ids.contains(&connector.id) {
                ids.push(connector.id);
            }
        }
    }
    Ok(ids)
}

/// Whether a stored connector `name` is the name a call gave: equal once both
/// are trimmed, ignoring ASCII case. An empty name matches nothing.
fn same_name(stored: &str, given: &str) -> bool {
    let given = given.trim();
    !given.is_empty() && stored.trim().eq_ignore_ascii_case(given)
}

/// The one id a name matched, or the answer for no match or for several.
fn only_named(ids: &[String]) -> Result<String, Value> {
    match ids {
        [only] => Ok(only.clone()),
        [] => Err(json!({ "error": NO_CONNECTOR })),
        _ => Err(json!({ "error": SEVERAL_CONNECTORS })),
    }
}

/// `headers: HeaderMap::new()` — no `X-Tenant` selection from the copilot
/// dispatcher today, so `tenant_scope::resolve` falls back to the
/// principal's own first tenant (or `None`/empty list if it belongs to
/// none), the same default an interactive caller gets by omitting the
/// header.
pub(super) async fn list_connectors(state: &AppState, principal: Option<&Principal>) -> Value {
    let extension = principal.cloned().map(Extension);
    api_result_to_value(
        crate::routes::connectors::list(State(state.clone()), extension, HeaderMap::new()).await,
    )
    .await
}

/// Builds the exact `POST /api/connectors` JSON body from the tool's args
/// (the schema's property names already match `CreateConnectorBody`'s
/// `camelCase` fields byte-for-byte: `name`, `type`, `direction`, `host`,
/// `credential`, ...) and calls the route handler directly — this is what
/// applies the legacy-field refusal without a second copy of that check.
///
/// `principal` is forwarded as `Option<Extension<Principal>>`, the same
/// re-wrapping `routes::ai::tools::queries::run_saved_query` already does
/// for `routes::query::run` (WS5 item D3): this internal call bypasses
/// axum's auth middleware, so `routes::connectors::create` (which now
/// writes a real `connector.create` `audit_event` under the real principal)
/// gets the SAME `Principal` the copilot dispatcher was handed for
/// `POST /api/ai/chat` / `POST /api/ai/tool`, and 401s honestly (see that
/// handler's doc comment) when there is none — e.g. a schedule-triggered
/// headless run, which has no interactive user to attribute this to.
pub(super) async fn create_connector(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    if let Some(refusal) = managed_credential_refusal(args) {
        return json!({ "error": refusal });
    }
    let body = match serde_json::to_vec(&Value::Object(args.clone())) {
        Ok(bytes) => bytes,
        // Serialising our own `Value` (infallible in practice): not an upstream error.
        Err(err) => return json!({ "error": err.to_string() }),
    };
    let extension = principal.cloned().map(Extension);
    api_result_to_value(
        crate::routes::connectors::create(
            State(state.clone()),
            extension,
            // No `X-Tenant` from a tool call: the connector lands in the
            // principal's first tenant, the same default `list` uses.
            axum::http::HeaderMap::new(),
            Bytes::from(body),
        )
        .await,
    )
    .await
}

/// ADR 0002 Addendum 4: a credential VALUE is typed by the user into the
/// console, never relayed through the copilot, whose conversation is
/// logged and replayed to a model. The tool schema only offers `env`/`file`,
/// but the args reach `routes::connectors::create` verbatim, so the same
/// rule is enforced here, server-side, rather than trusted to the schema.
fn managed_credential_refusal(args: &Map<String, Value>) -> Option<&'static str> {
    let credential = args.get("credential")?.as_object()?;
    let managed = credential.get("source").and_then(Value::as_str) == Some("managed");
    (managed || credential.contains_key("values")).then_some(
        "Kredensial managed (nilai password/secret) tidak bisa dibuat lewat copilot. \
         Buat connector dari halaman Connectors agar nilainya diketik langsung di console.",
    )
}

pub(super) async fn test_connector(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let given = arg_str(args, "id");
    if given.is_empty() {
        return json!({ "error": "id is required" });
    }
    let id = match resolve_connector_id(state, principal, &given).await {
        Ok(id) => id,
        Err(err) => return err,
    };
    // Called without the router, so without its tenant route layer: the
    // same rule, applied here.
    if let Err(err) =
        crate::routes::connectors::ensure_connector_in_tenants(state, principal, &id).await
    {
        return api_result_to_value::<()>(Err(err.into())).await;
    }
    let extension = principal.cloned().map(Extension);
    api_result_to_value(
        crate::routes::connectors::test_connection(State(state.clone()), extension, Path(id)).await,
    )
    .await
}

pub(super) async fn delete_connector(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let given = arg_str(args, "id");
    if given.is_empty() {
        return json!({ "error": "id is required" });
    }
    let id = match resolve_connector_id(state, principal, &given).await {
        Ok(id) => id,
        Err(err) => return err,
    };
    if let Err(err) =
        crate::routes::connectors::ensure_connector_in_tenants(state, principal, &id).await
    {
        return api_result_to_value::<()>(Err(err.into())).await;
    }
    let extension = principal.cloned().map(Extension);
    // `DeleteQuery::default()` is `force: false`: if CDC deprovisioning
    // fails, the registry row stays and the copilot reports the failure
    // rather than orphaning a replication slot. Forcing past a failed
    // deprovision is a deliberate human override (`?force=true` on the
    // console route), never something an agent decides on its own.
    match crate::routes::connectors::delete(
        State(state.clone()),
        extension,
        Path(id),
        Query(crate::routes::connectors::DeleteQuery::default()),
    )
    .await
    {
        Ok(_status) => json!({ "ok": true }),
        Err(err) => super::response_to_value(err.into_response()).await,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use lakehouse_auth::{PermissionSet, PrincipalId};
    use uuid::Uuid;

    use super::*;
    use crate::config::Config;

    fn state_without_pool() -> AppState {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        AppState::new(Config::from_map(&env).unwrap())
    }

    /// A logged-in human principal — used everywhere below a test needs
    /// to reach PAST the WS5 item D3 auth check and into the handler
    /// logic these tests actually exercise (raw-secret refusal, missing
    /// `id`, redaction) — a bare `None` would now 401 before any of that
    /// runs.
    fn fixture_user_principal() -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::from_u128(1)),
            tenant_ids: Vec::new(),
            display_name: "Rina Wijaya".to_owned(),
            permissions: PermissionSet::parse("connector:manage"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// A `create_connector` call that still names the removed `secretRef`
    /// field is refused by the SAME check `POST /api/connectors` runs
    /// (ADR 0002 Addendum 3) — this test proves the reuse, not just that
    /// some check exists.
    #[tokio::test]
    async fn create_connector_refuses_a_legacy_secret_ref_field() {
        let state = state_without_pool();
        let principal = fixture_user_principal();
        let mut args = Map::new();
        args.insert("name".to_owned(), json!("n"));
        args.insert("type".to_owned(), json!("PostgreSQL"));
        args.insert("direction".to_owned(), json!("source"));
        args.insert("host".to_owned(), json!("db:5432"));
        args.insert(
            "secretRef".to_owned(),
            json!("postgres://admin:hunter2@db.internal:5432/oms"),
        );
        args.insert("environment".to_owned(), json!("production"));
        args.insert("tenant".to_owned(), json!("t"));
        let result = create_connector(&state, Some(&principal), &args).await;
        let err = result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(err.contains("ADR 0002 Addendum 3"), "{result}");
    }

    /// A `credential` spec (the current shape) is NOT refused by the
    /// legacy-field check — it fails later (no Postgres pool in this test
    /// state), but never with that message.
    #[tokio::test]
    async fn create_connector_accepts_a_credential_spec() {
        let state = state_without_pool();
        let principal = fixture_user_principal();
        let mut args = Map::new();
        args.insert("name".to_owned(), json!("n"));
        args.insert("type".to_owned(), json!("PostgreSQL"));
        args.insert("direction".to_owned(), json!("source"));
        args.insert("host".to_owned(), json!("db:5432"));
        args.insert(
            "credential".to_owned(),
            json!({ "source": "env", "primary": "password" }),
        );
        args.insert("environment".to_owned(), json!("production"));
        args.insert("tenant".to_owned(), json!("t"));
        let result = create_connector(&state, Some(&principal), &args).await;
        let err = result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            !err.contains("ADR 0002 Addendum 3"),
            "must not be refused as a legacy secretRef field: {err}"
        );
    }

    /// No principal at all (e.g. a schedule-triggered headless run, which
    /// has no interactive user) is refused honestly rather than reaching
    /// any validation logic.
    #[tokio::test]
    async fn create_connector_without_a_principal_is_refused() {
        let state = state_without_pool();
        let result = create_connector(&state, None, &Map::new()).await;
        assert!(result.get("error").is_some(), "{result}");
    }

    /// Tool output never contains `host` or `secretRef`, matching the
    /// underlying `Connector`/`ConnectorDetail`/`ConnectorTestResult`
    /// response types, which have no such fields to serialize at all.
    #[tokio::test]
    async fn list_and_test_never_return_host_or_secret_ref() {
        let state = state_without_pool();
        let principal = fixture_user_principal();
        let list_result = list_connectors(&state, Some(&principal)).await;
        assert!(!list_result.to_string().contains("secretRef"));
        assert!(!list_result.to_string().contains("\"host\""));

        let mut args = Map::new();
        args.insert("id".to_owned(), json!("conn-x"));
        let test_result = test_connector(&state, Some(&principal), &args).await;
        assert!(!test_result.to_string().contains("secretRef"));
        assert!(!test_result.to_string().contains("\"host\""));
    }

    #[tokio::test]
    async fn test_connector_and_delete_connector_require_id() {
        let state = state_without_pool();
        let principal = fixture_user_principal();
        assert_eq!(
            test_connector(&state, Some(&principal), &Map::new()).await,
            json!({ "error": "id is required" })
        );
        assert_eq!(
            delete_connector(&state, Some(&principal), &Map::new()).await,
            json!({ "error": "id is required" })
        );
    }

    fn args(v: &Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    /// ADR 0002 Addendum 4: no credential value through the copilot, even
    /// though the tool schema never offers one.
    #[test]
    fn create_refuses_a_managed_credential_or_any_value() {
        let managed =
            args(&json!({ "credential": { "source": "managed", "primary": "password" } }));
        assert!(managed_credential_refusal(&managed).is_some());
        let values = args(&json!({
            "credential": { "source": "env", "primary": "password", "values": { "primary": "x" } }
        }));
        assert!(managed_credential_refusal(&values).is_some());
        let env = args(&json!({ "credential": { "source": "env", "primary": "password" } }));
        assert!(managed_credential_refusal(&env).is_none());
    }

    /// AI-16: a name matches a stored name after trimming and ignoring ASCII
    /// case, and an empty name matches nothing.
    #[test]
    fn a_name_matches_ignoring_surrounding_space_and_ascii_case() {
        assert!(same_name("zz-named", " ZZ-Named "));
        assert!(!same_name("zz-named", "zz-other"));
        assert!(!same_name("zz-named", "   "));
    }

    /// AI-16: one match gives its id; no match and several matches each give
    /// their own sentence, and neither names a connector.
    #[test]
    fn a_name_with_several_matches_is_refused_and_one_match_gives_its_id() {
        assert_eq!(only_named(&["conn-a".to_owned()]), Ok("conn-a".to_owned()));
        assert_eq!(only_named(&[]), Err(json!({ "error": NO_CONNECTOR })));
        assert_eq!(
            only_named(&["conn-a".to_owned(), "conn-b".to_owned()]),
            Err(json!({ "error": SEVERAL_CONNECTORS }))
        );
    }
}
