//! Ingestion tools: read and set a connector's ingest spec, discover the
//! source's tables, run an ingest now, read its run history, and rotate a
//! connector's credential.
//!
//! The copilot could register a connector but not make it ingest anything:
//! the ingest spec, discovery, "run now" and credential rotation existed
//! only as console routes. Each tool here calls the SAME route handler the
//! console calls (the `tools::connectors` / `tools::queries` pattern), so
//! the dial validation, the SSRF check at `PUT` time, the derived-credential
//! rule (ADR 0002 Addendum 3) and the probe-before-rotate behaviour are the
//! console's own, not a second copy that could drift.

use std::fmt::Write as _;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::Uri;
use axum::response::IntoResponse;
use lakehouse_auth::Principal;
use lakehouse_store::connectors::{self, ConnectorDialInfo};
use serde_json::{Map, Value, json};

use super::connectors::resolve_connector_id;
use super::{api_result_to_value, arg_str, response_to_value};
use crate::error::ApiResult;
use crate::state::AppState;

/// The connector id argument, or the error the model sees when it is
/// missing.
fn connector_id(args: &Map<String, Value>) -> Result<String, Value> {
    let id = arg_str(args, "id");
    if id.is_empty() {
        Err(json!({ "error": "id is required: the connector id from list_connectors" }))
    } else {
        Ok(id)
    }
}

/// The connector the call names, by its id or its name, resolved to its id
/// (`AI-16`). The tenant check each tool makes runs on the id this returns.
async fn resolved_connector_id(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Result<String, Value> {
    let given = connector_id(args)?;
    resolve_connector_id(state, principal, &given).await
}

/// The text that stands in for the connector's host in a tool result.
const REDACTED_HOST: &str = "the connector's host";

/// The answer to a save that names a host the connector does not hold. This is
/// the route's own repoint refusal (`REPOINT_NEEDS_CREDENTIALS` in
/// `routes/connectors.rs`), word for word, so the assistant and the route give
/// one answer. It names no host, address or credential.
const DIFFERENT_HOST_REFUSAL: &str = "This change points the connector at a different server, \
     so every credential it signs in with must be sent again in the same request. Nothing was \
     saved and no connection was made.";

pub(super) async fn get_ingest_spec(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let id = match resolved_connector_id(state, principal, args).await {
        Ok(id) => id,
        Err(err) => return err,
    };
    // Before the row read: a caller outside the connector's tenant must get
    // the same answer for a connector it cannot see as for an unknown id.
    if let Err(err) =
        crate::routes::connectors::ensure_connector_in_tenants(state, principal, &id).await
    {
        return api_result_to_value::<()>(Err(err.into())).await;
    }
    let held = match stored_connector(state, &id).await {
        Ok(stored) => stored.as_ref().and_then(held_host),
        Err(err) => return api_result_to_value::<()>(Err(err)).await,
    };
    let result = api_result_to_value(
        crate::routes::connectors::ingest_spec_get(State(state.clone()), Path(id)).await,
    )
    .await;
    redact(result, held.as_deref())
}

pub(super) async fn set_ingest_spec(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let id = match resolved_connector_id(state, principal, args).await {
        Ok(id) => id,
        Err(err) => return err,
    };
    // Before the row read, as in `get_ingest_spec`: a stranger must not learn
    // the connector's host by saving a guessed one.
    if let Err(err) =
        crate::routes::connectors::ensure_connector_in_tenants(state, principal, &id).await
    {
        return api_result_to_value::<()>(Err(err.into())).await;
    }
    let stored = match stored_connector(state, &id).await {
        Ok(stored) => stored,
        Err(err) => return api_result_to_value::<()>(Err(err)).await,
    };
    let held = stored.as_ref().and_then(held_host);
    let mut body = Map::new();
    for key in [
        "adapter",
        "ingestMode",
        "dial",
        "sourceObjects",
        "scheduleCron",
    ] {
        if let Some(value) = args.get(key) {
            body.insert(key.to_owned(), value.clone());
        }
    }
    // Only `sql` and `cdc` dials carry a host. The assistant leaves the host
    // out, so it is filled from the connector; a different host is refused
    // here, before the route runs, so nothing is saved. A host already equal
    // to the connector's passes unchanged.
    let carries_host = matches!(arg_str(args, "adapter").as_str(), "sql" | "cdc");
    if let (Some(held), true) = (held.as_deref(), carries_host)
        && let Some(Value::Object(dial)) = body.get_mut("dial")
    {
        match dial.get("host").and_then(Value::as_str) {
            Some(asked) if !same_host(asked, held) => {
                return json!({ "error": DIFFERENT_HOST_REFUSAL });
            }
            None if !dial.contains_key("host") => {
                dial.insert("host".to_owned(), Value::String(held.to_owned()));
            }
            _ => {}
        }
    }
    let bytes = Bytes::from(Value::Object(body).to_string());
    // SEC-14: only the five keys above are forwarded, so the model can never
    // carry a `credential`, and no principal is passed because no credential
    // is. A save that changes where the connector points therefore ends in
    // the route's fixed 409, which `api_result_to_value` hands to the model
    // as its `error`; the change is made in the console.
    let result = api_result_to_value(
        crate::routes::connectors::ingest_spec_put(State(state.clone()), None, Path(id), bytes)
            .await,
    )
    .await;
    redact(result, held.as_deref())
}

/// Reads the connector row a save writes to. `None` means the id is unknown,
/// and the route then answers 404.
async fn stored_connector(state: &AppState, id: &str) -> ApiResult<Option<ConnectorDialInfo>> {
    let pool = crate::routes::connectors::pool(state)?;
    Ok(connectors::get_connector_dial_info(pool, id).await?)
}

/// The host the connector holds. Before any spec is saved (`adapter` is None)
/// that is the connector row's own `host`; after a save it is the saved
/// dial's host.
fn held_host(stored: &ConnectorDialInfo) -> Option<String> {
    let raw = if stored.adapter.is_none() {
        Some(stored.host.as_str())
    } else {
        stored.dial.get("host").and_then(Value::as_str)
    };
    raw.map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
}

/// Whether a host the model asked for names the connector's host. DNS names
/// are case-insensitive, so `PG-SRC.test` and `pg-src.test` are one host.
fn same_host(asked: &str, held: &str) -> bool {
    asked.trim().eq_ignore_ascii_case(held)
}

/// Removes the connector's host from a tool result. A saved dial holds the
/// host as its `host` field, and the route's error text may name it (the SSRF
/// refusal, the failed resolve), so the model gets neither the field nor the
/// host inside `error`. Other strings are left alone: a driver, a schema or a
/// table can share the host's spelling. Changes nothing when the connector
/// holds no host.
fn redact(mut result: Value, held: Option<&str>) -> Value {
    let Some(host) = held else {
        return result;
    };
    if let Some(dial) = result.get_mut("dial").and_then(Value::as_object_mut) {
        dial.remove("host");
    }
    if let Some(Value::String(error)) = result.get_mut("error") {
        *error = replace_ignore_ascii_case(error, host, REDACTED_HOST);
    }
    result
}

/// `text` with every ASCII case-insensitive occurrence of `needle` replaced
/// by `with`. `needle` must not be empty.
fn replace_ignore_ascii_case(text: &str, needle: &str, with: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = find_ignore_ascii_case(rest, needle) {
        out.push_str(&rest[..at]);
        out.push_str(with);
        rest = &rest[at + needle.len()..];
    }
    out.push_str(rest);
    out
}

/// The byte offset of the first ASCII case-insensitive match of `needle`.
/// A match starts and ends on a character boundary: `needle` is a whole
/// string, and a match begins on its first byte.
fn find_ignore_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

pub(super) async fn discover_source(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let id = match resolved_connector_id(state, principal, args).await {
        Ok(id) => id,
        Err(err) => return err,
    };
    // Before the row read and the dial, as in `get_ingest_spec`: the resolve
    // error names the host, so a stranger must get the unknown-id answer.
    if let Err(err) =
        crate::routes::connectors::ensure_connector_in_tenants(state, principal, &id).await
    {
        return api_result_to_value::<()>(Err(err.into())).await;
    }
    let held = match stored_connector(state, &id).await {
        Ok(stored) => stored.as_ref().and_then(held_host),
        Err(err) => return api_result_to_value::<()>(Err(err)).await,
    };
    let schema = arg_str(args, "schema");
    let uri: Uri = if schema.is_empty() {
        Uri::from_static("/")
    } else {
        match format!("/?schema={}", urlencode(&schema)).parse() {
            Ok(uri) => uri,
            Err(_) => return json!({ "error": "schema is not a valid name" }),
        }
    };
    let Ok(query) = Query::try_from_uri(&uri) else {
        return json!({ "error": "schema is not a valid name" });
    };
    let result = api_result_to_value(
        crate::routes::connectors::discover(State(state.clone()), Path(id), query).await,
    )
    .await;
    redact(result, held.as_deref())
}

pub(super) async fn run_ingest(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let id = match resolved_connector_id(state, principal, args).await {
        Ok(id) => id,
        Err(err) => return err,
    };
    // No tenant check before this call (AI-16): the tool reached the route for any connector id.
    if let Err(err) =
        crate::routes::connectors::ensure_connector_in_tenants(state, principal, &id).await
    {
        return api_result_to_value::<()>(Err(err.into())).await;
    }
    api_result_to_value(crate::routes::connectors::ingest_run(State(state.clone()), Path(id)).await)
        .await
}

pub(super) async fn list_ingest_runs(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let id = match resolved_connector_id(state, principal, args).await {
        Ok(id) => id,
        Err(err) => return err,
    };
    // No tenant check before this read (AI-16): the tool listed the runs of any connector id.
    if let Err(err) =
        crate::routes::connectors::ensure_connector_in_tenants(state, principal, &id).await
    {
        return api_result_to_value::<()>(Err(err.into())).await;
    }
    let Ok(uri) = format!("/?connectorId={}", urlencode(&id)).parse::<Uri>() else {
        return json!({ "error": "id is not a valid connector id" });
    };
    let Ok(query) = Query::try_from_uri(&uri) else {
        return json!({ "error": "id is not a valid connector id" });
    };
    response_to_value(
        crate::routes::governance::ingest_runs(State(state.clone()), query)
            .await
            .into_response(),
    )
    .await
}

pub(super) async fn rotate_connector_credential(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    // The route needs the acting principal for its audit event; a
    // scheduled run with no principal has nobody to rotate on behalf of.
    let Some(principal) = principal else {
        return json!({ "error": "rotating a credential needs a signed-in user" });
    };
    let id = match resolved_connector_id(state, Some(principal), args).await {
        Ok(id) => id,
        Err(err) => return err,
    };
    // No tenant check before this call (AI-16): the tool rotated the credential of any connector id.
    if let Err(err) =
        crate::routes::connectors::ensure_connector_in_tenants(state, Some(principal), &id).await
    {
        return api_result_to_value::<()>(Err(err.into())).await;
    }
    let mut body = Map::new();
    for key in ["slot", "source", "kind"] {
        if let Some(value) = args.get(key) {
            body.insert(key.to_owned(), value.clone());
        }
    }
    let bytes = Bytes::from(Value::Object(body).to_string());
    api_result_to_value(
        crate::routes::connectors::rotate_secret(
            State(state.clone()),
            Extension(principal.clone()),
            Path(id),
            bytes,
        )
        .await,
    )
    .await
}

/// Percent-encodes a query value: everything outside the unreserved set.
fn urlencode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_missing_connector_id_is_named_not_sent() {
        let err = connector_id(&Map::new()).unwrap_err();
        assert!(
            err["error"]
                .as_str()
                .unwrap_or_default()
                .contains("id is required")
        );
    }

    #[test]
    fn query_values_are_percent_encoded() {
        assert_eq!(urlencode("public"), "public");
        assert_eq!(urlencode("a b&c"), "a%20b%26c");
    }
}
