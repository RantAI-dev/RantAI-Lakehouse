//! `/api/connectors/*` — connector definitions (source/sink systems),
//! backed by Postgres (`lakehouse-store`).
//!
//! # Not a port
//!
//! Like `routes::identity`, this replaces an *in-browser* mock
//! (`src/services/mock/connectors.ts`) that never had a server side —
//! there is no TypeScript route handler this is bug-compatible with.
//! Status codes are chosen to be correct: 201 on create, 404 on a missing
//! id, 409 on a duplicate name, 400 on a malformed body or a body that
//! still names the removed `secretRef`/`secretRefSecondary` fields, 503
//! with no database pool.
//!
//! # Credentials
//!
//! See `lakehouse_store::connectors`'s module doc comment for the full
//! decision record. The short version: no endpoint here ever returns a
//! `host` — [`lakehouse_store::connectors::Connector`] and
//! `ConnectorDetail` have no such field to serialize, and no `secretRef`
//! EXCEPT [`create`]'s response, once, at creation (ADR 0002 Addendum 3
//! — a user-created connector no longer chooses a ref at all, only a
//! source/kind; the server derives the name from the id it generates and
//! returns it so the operator knows what to provision).

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use lakehouse_auth::{Principal, PrincipalId};
use lakehouse_core::ApiError;
use lakehouse_core::secret::{SecretError, SecretValue};
use lakehouse_dagster::{DgConfiguredRun, map_run_status};
use lakehouse_store::PgPool;
use lakehouse_store::audit::NewAuditEvent;
use lakehouse_store::cdc::ConnectorSlug;
use lakehouse_store::connector_probe_result::{self, ConnectorProbeResult};
use lakehouse_store::connector_run;
use lakehouse_store::connector_type::{self, ConnectorType};
use lakehouse_store::connectors::{self, ConnectorDetail, ConnectorDialInfo, CreateConnectorInput};
use lakehouse_store::ingest_spec::{
    Dial, IngestSpecError, RestAuth, SERVICENOW_TABLE_RULE, SqlDriver,
};
use lakehouse_store::schema_change::{self, SchemaChangePolicy};
use lakehouse_store::uploads;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::audit_coverage;
use crate::connector_deprovision::{self, DeprovisionError, Deprovisioned, PgTarget};
use crate::connector_probe;
use crate::error::ApiResult;
use crate::json::ApiJson;
use crate::secret_manager::{SecretManagerKind, refs as manager_refs};
use crate::state::AppState;
use crate::upstream_error::orchestrator_unreachable;

/// Borrow the Postgres pool, or fail with a 503. Mirrors
/// `routes::identity::pool`/`routes::pipelines::pool`.
pub(super) fn pool(state: &AppState) -> Result<&PgPool, ApiError> {
    state.pg.as_deref().ok_or_else(|| {
        ApiError::Unavailable(
            "connector store unavailable: no Postgres pool is configured \
             (DATABASE_URL is missing or not a valid Postgres connection string)"
                .to_owned(),
        )
    })
}

pub(super) fn parse_body<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|err| ApiError::BadRequest(format!("invalid JSON: {err}")))
}

fn required(field: &str, value: &str) -> Result<String, ApiError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ApiError::BadRequest(format!("{field} is required")));
    }
    Ok(trimmed.to_owned())
}

/// `GET /api/connectors` — every connector visible to the caller's active
/// tenant.
///
/// # Tenant scoping
///
/// `tenant_scope::resolve` runs first, fail closed: a principal belonging
/// to zero tenants (`Ok(None)`) gets an EMPTY list, returned before the
/// store is ever queried — never "unscoped, show every tenant's
/// connectors." A connector whose own `tenant_id` column is `NULL`
/// (unassigned — `0042_tenant_provisioning.sql`) never matches a real
/// tenant filter (SQL `NULL = $1` is never `true`), so it is invisible to
/// every tenant-scoped caller, not merely the ones who happen not to ask
/// for it.
///
/// # Errors
///
/// 401 if unauthenticated (should not happen — this route requires
/// `connector:manage` in `POLICY_TABLE`, which already extracts a
/// principal before this handler runs; the check here only covers the
/// internal, non-HTTP call path `routes::ai::tools::connectors` uses).
/// 404 if `X-Tenant` names a tenant the caller does not belong to. 503 if
/// no pool is configured; 500 on a database failure.
pub async fn list(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
) -> ApiResult<ApiJson<Vec<ListedConnector>>> {
    let Some(Extension(principal)) = principal else {
        return Err(ApiError::unauthorized().into());
    };
    let Some(tenant_id) = crate::tenant_scope::resolve(&principal, &headers)? else {
        return Ok(ApiJson(Vec::new()));
    };
    let filter = connectors::ConnectorFilter {
        tenant_id: Some(tenant_id),
    };
    let connectors = connectors::list_connectors(pool(&state)?, &filter).await?;
    Ok(ApiJson(
        connectors
            .into_iter()
            .map(|connector| ListedConnector {
                switched_off: state.config.is_connector_type_disabled(&connector.kind),
                connector,
            })
            .collect(),
    ))
}

/// One item of `GET /api/connectors`: the public [`connectors::Connector`]
/// plus `switchedOff` (`ADM-5` D12). A connector whose type the operator
/// switched off stays listed and marked, so its existing Bronze tables remain
/// reachable in Data Explorer, but it does not load and cannot be run.
///
/// `switchedOff` lives on this API response shape rather than on the store's
/// `Connector` struct, which has no access to the installation configuration.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedConnector {
    /// The connector's public fields, flattened onto the same JSON object.
    #[serde(flatten)]
    pub connector: connectors::Connector,
    /// Whether the installation has switched this connector's type off.
    pub switched_off: bool,
}

/// The access rule of every `/api/connectors/{id}/*` route: the caller must
/// belong to the connector's tenant. `POLICY_TABLE` only says what a
/// caller may do to connectors in general; without this, `connector:manage`
/// in one tenant reached every tenant's connectors by id — read their
/// settings, change or replace their credentials, run them, delete them.
///
/// Refused with the same 404 an unknown id gets, so the answer is no
/// oracle for which connector ids exist in other tenants. A connector with
/// no tenant is refused too: `PUT .../tenant` (identity administration) is
/// how one is assigned.
///
/// Applied to the routes by [`require_connector_in_tenants`]; a caller
/// that invokes a connector handler without the router — the copilot's
/// tools (`routes::ai::tools::connectors`) — calls this first itself.
///
/// # Errors
///
/// 404 as above; 401 with no principal; 503 if no pool is configured; 500
/// on a database failure.
pub async fn ensure_connector_in_tenants(
    state: &AppState,
    principal: Option<&Principal>,
    id: &str,
) -> Result<(), ApiError> {
    let Some(principal) = principal else {
        return Err(ApiError::unauthorized());
    };
    if connectors::connector_in_tenants(pool(state)?, id, &principal.tenant_ids).await? {
        Ok(())
    } else {
        Err(ApiError::NotFound(format!("Connector {id} not found")))
    }
}

/// [`ensure_connector_in_tenants`] as the route layer of every
/// `/api/connectors/{id}/*` route (`routes::connectors_router`), so no
/// connector route can be added without it.
///
/// # Errors
///
/// As [`ensure_connector_in_tenants`].
pub async fn require_connector_in_tenants(
    State(state): State<AppState>,
    Path(params): Path<std::collections::HashMap<String, String>>,
    request: Request,
    next: Next,
) -> ApiResult<Response> {
    let Some(id) = params.get("id") else {
        return Err(ApiError::NotFound("Connector not found".to_owned()).into());
    };
    ensure_connector_in_tenants(&state, request.extensions().get::<Principal>(), id).await?;
    Ok(next.run(request).await)
}

/// `GET /api/connectors/ingestible`'s optional window: both bounds or
/// neither, RFC 3339.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestibleQuery {
    due_after: Option<String>,
    due_until: Option<String>,
}

/// `GET /api/connectors/ingestible` — the connectors that have an ingest
/// spec set (`adapter IS NOT NULL`), as an
/// [`connectors::IngestibleConnector`]. Gated on `ingest:read`
/// (`POLICY_TABLE`), a strictly narrower grant than the base
/// `/api/connectors` route's `connector:manage` — this is the route
/// `dagster/dispar_orchestrate/ingest_factory.py`'s `ingest:read`-scoped
/// service identity calls, from its schedule sensor and at run time
/// (`run_ingest`'s own re-fetch of its own connector).
///
/// # Who sees which rows (`SEC-16`)
///
/// A service principal ([`PrincipalId::Service`], the identity the
/// orchestrator holds) and an unrestricted (`*:*`) principal see every
/// tenant's rows: scheduled loads of every tenant depend on it. Any other
/// caller sees only the rows of the tenant [`crate::tenant_scope::resolve`]
/// gives, filtered in SQL, and a caller in no tenant gets `[]`. Before this
/// the route returned every tenant's hosts, usernames and secret names to
/// anyone holding `ingest:read`. The service check reads the principal's
/// kind, never its display name or provider.
///
/// With `?dueAfter=&dueUntil=`, only the batch connectors whose
/// `scheduleCron` fires in `(dueAfter, dueUntil]` — what the schedule
/// sensor launches. Evaluated here with the same `croner` evaluation the
/// console's `nextRunAt` comes from ([`crate::next_run`]), so the two
/// never disagree.
///
/// # Errors
///
/// 400 if only one bound is given or either is not RFC 3339; 503 if no
/// pool is configured; 500 on a database failure; 401 without a
/// principal; 404 if `X-Tenant` names a tenant the caller is not in.
pub async fn list_ingestible(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    Query(query): Query<IngestibleQuery>,
) -> ApiResult<ApiJson<Vec<connectors::IngestibleConnector>>> {
    let Some(Extension(principal)) = principal else {
        return Err(ApiError::unauthorized().into());
    };
    let window = due_window(&query)?;
    // SEC-16: only a service identity or an unrestricted principal reads
    // across tenants; everyone else is scoped like `list`, fail closed.
    let all = if matches!(principal.id, PrincipalId::Service(_))
        || crate::routes::catalog::is_unrestricted(&principal)
    {
        connectors::list_ingestible_connectors(pool(&state)?).await?
    } else if let Some(tenant_id) = crate::tenant_scope::resolve(&principal, &headers)? {
        connectors::list_ingestible_connectors_for_tenant(pool(&state)?, tenant_id).await?
    } else {
        Vec::new()
    };
    // `ADM-5` D12: a connector of a switched-off type does not load, so the
    // orchestrator's sensor and the replication metrics never see it here.
    let visible: Vec<_> = all
        .into_iter()
        .filter(|c| !state.config.is_connector_type_disabled(&c.kind))
        .collect();
    Ok(ApiJson(match window {
        Some((after, until)) => visible
            .into_iter()
            .filter(|c| is_due(c, after, until))
            .collect(),
        None => visible,
    }))
}

fn due_window(
    query: &IngestibleQuery,
) -> Result<Option<(time::OffsetDateTime, time::OffsetDateTime)>, ApiError> {
    let parse = |name: &str, value: &str| {
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).map_err(
            |err| ApiError::BadRequest(format!("{name} {value:?} is not an RFC 3339 time: {err}")),
        )
    };
    match (&query.due_after, &query.due_until) {
        (None, None) => Ok(None),
        (Some(after), Some(until)) => {
            Ok(Some((parse("dueAfter", after)?, parse("dueUntil", until)?)))
        }
        _ => Err(ApiError::BadRequest(
            "dueAfter and dueUntil go together: give both or neither".to_owned(),
        )),
    }
}

/// A `cdc` connector streams through `Kafka Connect` and is never
/// launched on a schedule, whatever its row says. A paused connector is never
/// due either (`SRC-8` F6): only this DUE list filters, the unfiltered list
/// the orchestrator reads for one connector still carries it.
fn is_due(
    connector: &connectors::IngestibleConnector,
    after: time::OffsetDateTime,
    until: time::OffsetDateTime,
) -> bool {
    connector.adapter != "cdc"
        && !connector.paused
        && connector
            .schedule_cron
            .as_deref()
            .is_some_and(|cron| crate::next_run::fires_between(cron, after, until))
}

/// `GET /api/connectors/types` — every row of `connector_type`
/// (migration `0035`), the reference table the creation wizard reads to
/// offer a type — including `supported = false` roadmap rows, listed
/// honestly rather than omitted (AGENTS.md rule 2).
///
/// # Gap fix
///
/// `lakehouse_store::connector_type::list_connector_types` and
/// `src/services/clients/connectors.ts`'s `listTypes` both already
/// existed with no HTTP surface between them (verified against
/// `policy.rs`/`routes/mod.rs` before this route existed — the
/// wizard's connector-type list 404d). Gated on `connector:manage`,
/// matching every other read-shaped `/api/connectors*` route
/// (`list`, `detail`) the creation wizard's caller already needs —
/// this is a small reference table feeding directly into
/// `POST /api/connectors`, which is `connector:manage`-gated, not the
/// narrower `ingest:read` scope minted only for the Dagster ingest
/// service identity.
///
/// # Errors
///
/// 503 if no pool is configured; 500 on a database failure.
pub async fn list_types(State(state): State<AppState>) -> ApiResult<ApiJson<Vec<ConnectorType>>> {
    let types = connector_type::list_connector_types(pool(&state)?).await?;
    Ok(ApiJson(
        types
            .into_iter()
            .filter(|t| !state.config.is_connector_type_disabled(&t.name))
            .collect(),
    ))
}

/// `GET /api/connectors/{id}` — one connector's detail.
///
/// # Errors
///
/// 404 if `id` is unknown; 503/500 as above.
pub async fn detail(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<ConnectorDetail>> {
    let detail = connectors::get_connector(pool(&state)?, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    Ok(ApiJson(detail))
}

/// The `PATCH /api/connectors/{id}` body. Mirrors `UpdateConnectorInput`
/// in `contracts/connectors.ts`. Every field is optional; an absent one is
/// left unchanged.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateConnectorBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    environment: Option<String>,
    #[serde(default)]
    residency: Option<String>,
    #[serde(default)]
    host: Option<String>,
    /// `SRC-8` D1: one of `apply_non_breaking | apply_all | ask_first | pause`.
    #[serde(default)]
    schema_change_policy: Option<String>,
}

/// Validate an [`UpdateConnectorBody`] into the store's input. Pure —
/// unit-tested below.
///
/// # Errors
///
/// 400 for a blank field, an unknown `direction`, or an update that
/// changes nothing.
fn update_input(body: UpdateConnectorBody) -> Result<connectors::UpdateConnectorInput, ApiError> {
    let non_blank = |field: &str, value: Option<String>| -> Result<Option<String>, ApiError> {
        value.map(|v| required(field, &v)).transpose()
    };
    let direction = non_blank("direction", body.direction)?;
    if let Some(direction) = &direction
        && !VALID_DIRECTIONS.contains(&direction.as_str())
    {
        return Err(ApiError::BadRequest(format!(
            "direction must be one of {VALID_DIRECTIONS:?}, got {direction:?}"
        )));
    }
    let schema_change_policy = non_blank("schemaChangePolicy", body.schema_change_policy)?;
    if let Some(policy) = &schema_change_policy
        && SchemaChangePolicy::parse(policy).is_none()
    {
        return Err(ApiError::BadRequest(
            "schemaChangePolicy must be one of apply_non_breaking, apply_all, ask_first, pause"
                .to_owned(),
        ));
    }
    let input = connectors::UpdateConnectorInput {
        name: non_blank("name", body.name)?,
        direction,
        environment: non_blank("environment", body.environment)?,
        residency: non_blank("residency", body.residency)?,
        host: non_blank("host", body.host)?,
        // `SRC-16` F3 (delivery review 2026-10-12): moving the policy from
        // `pause` to another lifts a schema-change pause, in the store's
        // transaction (`connectors::update_connector`). It was "only an
        // approval lifts it", which left a pause with nothing to approve
        // (F1) no way out. A table with a waiting change keeps waiting on
        // its own under the other policies (a breaking change waits under
        // every one), so nothing loads behind that change's back.
        schema_change_policy,
    };
    if input.is_empty() {
        return Err(ApiError::BadRequest("nothing to update".to_owned()));
    }
    Ok(input)
}

/// Fields `PATCH` deliberately does not take, each with the route that
/// does — refused with that pointer instead of `deny_unknown_fields`'
/// generic "unknown field".
fn reject_non_patchable_fields(body: &Bytes) -> Result<(), ApiError> {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) else {
        return Ok(()); // Malformed JSON is `parse_body`'s job to report.
    };
    let refusal = if map.contains_key("type") {
        Some(
            "a connector's type cannot be changed: it fixes the adapter, the connection shape \
             and the credential names — create a new connector instead",
        )
    } else if map.contains_key("tenant") || map.contains_key("tenantId") {
        Some("a connector's tenant is changed through PUT /api/connectors/{id}/tenant")
    } else if map.contains_key("credential") || map.contains_key("secretRef") {
        Some("a connector's credential is changed through PUT /api/connectors/{id}/credential")
    } else if map.contains_key("dial") {
        Some(
            "a connector's connection settings are changed through PUT /api/connectors/{id}/ingest-spec",
        )
    } else {
        None
    };
    refusal.map_or(Ok(()), |message| {
        Err(ApiError::BadRequest(message.to_owned()))
    })
}

/// The refusal for a `host` change on a connector that connects using its
/// `host` column (`SEC-14`, decision D4).
const HOST_CHANGE_NEEDS_CREDENTIALS: &str = "This connector connects using its host, so changing \
     the host would send its stored credential to a different server. Nothing was changed. Where \
     a connector points is changed through PUT /api/connectors/{id}/ingest-spec, together with \
     its credentials.";

/// One sentence for both doors that can hit the `connector_name_lower_unique`
/// index — create (`POST /api/connectors`) and rename (`PATCH
/// /api/connectors/{id}`) — so a duplicate that differs only in case is
/// refused with the same words whichever way it arrives (`AI-16`).
const NAME_IGNORES_CASE_CONFLICT: &str =
    "A connector with that name already exists (names ignore case).";

/// `ADM-5` D12: refuse a connector type the operator switched off, before
/// any row, credential or probe exists, or before Dagster is asked anything.
///
/// `ADM-5 Opus review fix (S5)`: `pub(super)` so the sibling
/// `connector_runs` routes (`resume`, `restart_capture`) call the same refusal.
pub(super) fn refuse_disabled_connector_type(state: &AppState, kind: &str) -> ApiResult<()> {
    if state.config.is_connector_type_disabled(kind) {
        return Err(ApiError::BadRequest(
            crate::modules::CONNECTOR_TYPE_SWITCHED_OFF_MESSAGE.to_owned(),
        )
        .into());
    }
    Ok(())
}

/// `SEC-14` (decision D4): the refusal for `PATCH` changing `host` on a
/// connector that dials from that column — only a row with no adapter (the
/// original `kind` dispatch reads `<user>@<host>:<port>/<database>` from
/// it). A `host` equal to the stored one (ignoring case and padding)
/// changes nothing and is accepted.
///
/// `SEC-25` (b): a `files` row used to be refused here too, on the reading
/// that its probe dials `<endpoint>|<bucket>` from `host`. Since `SRC-6` it
/// does not: a `files` connector's target is `dial.protocol`,
/// `dial.endpoint` (null for public S3) and `dial.bucket`
/// (`ingest_spec::TargetIdentity`), and its `host` column is a label. A
/// `host` change therefore sends no stored credential anywhere, and the
/// refusal protected nothing while blocking a harmless rename; the guarded
/// route for where a `files` connector points is `PUT
/// /api/connectors/{id}/ingest-spec` (a re-point there needs the slots it
/// reads).
fn host_change_refusal(stored: &ConnectorDialInfo, new_host: &str) -> Option<ApiError> {
    let dials_from_host = stored.adapter.is_none();
    (dials_from_host && !stored.host.trim().eq_ignore_ascii_case(new_host.trim()))
        .then(|| ApiError::Conflict(HOST_CHANGE_NEEDS_CREDENTIALS.to_owned()))
}

/// `PATCH /api/connectors/{id}` — edit a connector's name, direction,
/// environment, residency and connection-target label. The console's edit
/// page calls this alongside the ingest-spec, tenant and credential routes,
/// each of which owns its own part of a connector.
///
/// # Errors
///
/// 401 without a principal (see [`create`] on why it is `Option`); 400 per
/// [`update_input`] / [`reject_non_patchable_fields`]; 404 if `id` is
/// unknown; 409 if the new name is taken (names ignore case), or if `host`
/// changes on a connector that dials from it ([`host_change_refusal`],
/// `SEC-14`); 503/500 as every other route.
pub async fn update(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<connectors::Connector>> {
    let Some(Extension(principal)) = principal else {
        return Err(ApiError::unauthorized().into());
    };
    reject_non_patchable_fields(&body)?;
    let input = update_input(parse_body(&body)?)?;
    let fields: Vec<&str> = [
        ("name", input.name.is_some()),
        ("direction", input.direction.is_some()),
        ("environment", input.environment.is_some()),
        ("residency", input.residency.is_some()),
        ("host", input.host.is_some()),
        ("schemaChangePolicy", input.schema_change_policy.is_some()),
    ]
    .into_iter()
    .filter_map(|(field, changed)| changed.then_some(field))
    .collect();
    let stored = connectors::get_connector_dial_info(pool(&state)?, &id).await?;
    // `ADM-5` D12: a connector of a switched-off type cannot be edited.
    if let Some(stored) = &stored {
        refuse_disabled_connector_type(&state, &stored.kind)?;
    }
    // SEC-14: before anything is written — a connector that dials from
    // `host` would send its stored credential to the new one.
    if let Some(new_host) = input.host.as_deref()
        && let Some(stored) = stored.as_ref()
        && let Some(refusal) = host_change_refusal(stored, new_host)
    {
        return Err(refusal.into());
    }
    let updated = match connectors::update_connector(pool(&state)?, &id, &input).await {
        Ok(updated) => updated,
        Err(lakehouse_store::StoreError::NotFound) => {
            return Err(ApiError::NotFound(format!("Connector {id} not found")).into());
        }
        Err(lakehouse_store::StoreError::Conflict) => {
            return Err(ApiError::Conflict(NAME_IGNORES_CASE_CONFLICT.to_owned()).into());
        }
        Err(err) => return Err(ApiError::from(err).into()),
    };
    // Which fields changed, never their values: `host` is handled with the
    // same care as a credential-adjacent field everywhere in this module.
    let event = connector_audit_event(
        &principal,
        "connector.update",
        &id,
        json!({ "fields": fields }),
        "executed",
    );
    audit_coverage::record_best_effort(&state, event).await;
    Ok(ApiJson(updated))
}

/// What `POST /api/connectors` may carry for a credential, under the
/// operator's settings (`SRC-12` part B), and the rule that two slots never
/// name one credential.
///
/// # Errors
///
/// 400 for the `reference` source — it names a place in the secret manager
/// that the client chooses, while a new connector's credential names are
/// derived from its id, so a reference is set after creation, probe-first, by
/// `PUT …/credential` — for typed values when the operator turned typing off,
/// and for a primary and a secondary of the same kind.
fn check_create_credential(
    state: &AppState,
    credential: &CredentialSpecBody,
) -> Result<(), ApiError> {
    if credential.source == connectors::CredentialSource::Reference {
        return Err(ApiError::BadRequest(REFERENCE_AFTER_CREATE.to_owned()));
    }
    if credential.values.is_some() && !state.config.connector_typed_credentials {
        return Err(ApiError::BadRequest(TYPED_CREDENTIALS_OFF.to_owned()));
    }
    if credential.secondary == Some(credential.primary) {
        return Err(ApiError::BadRequest(
            "credential.primary and credential.secondary must be different kinds: both would \
             name the same credential"
                .to_owned(),
        ));
    }
    Ok(())
}

/// The `POST /api/connectors` body's `credential` field. Mirrors
/// `CreateConnectorInput["credential"]` in `contracts/connectors.ts`.
///
/// There is no `secretRef`/`secretRefSecondary` field anywhere on this
/// body (ADR 0002 Addendum 3): the client does not know the connector's
/// id yet (the server generates it in [`connectors::create_connector`]),
/// so it cannot name a reference itself. It chooses a source scheme and a
/// kind per slot instead, and the server derives the actual names —
/// returned once, in [`CreateConnectorResponse`].
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialSpecBody {
    source: connectors::CredentialSource,
    primary: connectors::CredentialKind,
    /// `None` for a connector type that needs only one credential (e.g.
    /// `PostgreSQL`). `Some` for e.g. an S3 connector's access-key/
    /// secret-key pair — without this, an API-created S3 connector's
    /// `/test` can never succeed, since `probe_s3` requires both.
    #[serde(default)]
    secondary: Option<connectors::CredentialKind>,
    /// The credential VALUES, write-only — accepted only with `source:
    /// "managed"` (ADR 0002 Addendum 4). Written to the managed store by
    /// [`create`], never persisted in Postgres, never echoed back.
    #[serde(default)]
    values: Option<CredentialValuesBody>,
}

/// A credential value as it arrives in a request body. Deserializes like a
/// plain string, but its `Debug` never prints the content — so a
/// `#[derive(Debug)]` on any body that holds one (every body here has one)
/// cannot leak it into a log line. Converted to a [`SecretValue`] at the
/// first use.
#[derive(Deserialize)]
#[serde(transparent)]
pub struct SecretInput(String);

impl std::fmt::Debug for SecretInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

impl SecretInput {
    pub(super) fn into_secret(self) -> SecretValue {
        SecretValue::new(self.0)
    }
}

/// What a refused `dial` answers (`SRC-41` D12).
///
/// `InvalidDial`'s `source` is a fixed sentence written in this repository —
/// one of `ingest_spec.rs`'s (`account is not in the form this vendor uses`,
/// `host must be a hostname`, …) or serde's field text about the caller's own
/// `dial` (``missing field `host` ``). Nothing has been dialled when it is
/// produced, so it holds no text from a source and no resolved address. It can
/// repeat a value the caller typed in the same request (a host that is not a
/// hostname), exactly as `resolve_checked`'s refusal does (`SEC-15`); that is
/// not changed here.
fn dial_refusal(err: &IngestSpecError) -> ApiError {
    match err {
        IngestSpecError::UnknownAdapter { .. } => ApiError::BadRequest(
            "The connection settings name a connector type this build does not know.".to_owned(),
        ),
        IngestSpecError::InvalidDial { source, .. } => {
            ApiError::BadRequest(format!("The connection settings are not valid: {source}"))
        }
    }
}

/// Check the `connection` a console create sends, before any row exists
/// (`SRC-41` D11): the same three checks the save runs, in the same order —
/// `Dial::parse`, then the OAuth addresses, then the address check — so a
/// refusal is a 400 and no connector is created. The settings themselves are
/// still stored by the second call, which checks again.
///
/// # Errors
///
/// 400 from [`dial_refusal`] for a dial that does not parse or validate, and
/// the fixed texts of [`check_oauth_addresses`] and [`check_dial_ssrf`] for an
/// address the product will not dial.
async fn check_new_connection(
    state: &AppState,
    connection: &NewConnectionBody,
) -> Result<(), ApiError> {
    let dial =
        Dial::parse(&connection.adapter, &connection.dial).map_err(|err| dial_refusal(&err))?;
    check_oauth_addresses(
        &dial,
        &state.config.connector_internal_hosts(),
        state.config.oauth_settings(),
    )
    .await?;
    check_dial_ssrf(
        &dial,
        &state.config.connector_internal_hosts(),
        state.config.oauth_settings(),
    )
    .await
}

/// `credential.values` on `POST /api/connectors`: one value per slot the
/// connector declares. `deny_unknown_fields` so a misspelled slot is an
/// error, not a silently unset credential.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialValuesBody {
    primary: SecretInput,
    #[serde(default)]
    secondary: Option<SecretInput>,
}

/// The `POST /api/connectors` body. Mirrors `CreateConnectorInput`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateConnectorBody {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    direction: String,
    host: String,
    credential: CredentialSpecBody,
    environment: String,
    /// The tenant's display name. Ignored when a tenant id resolves (the
    /// stored name then comes from the tenant row itself); required only
    /// for a caller that belongs to no tenant at all.
    #[serde(default)]
    tenant: String,
    /// The tenant this connector belongs to — must be one the caller is a
    /// member of. Absent: the caller's active tenant (`X-Tenant`, else
    /// their first), the same one `GET /api/connectors` lists — so a
    /// connector is visible to the person who just created it.
    #[serde(default)]
    tenant_id: Option<Uuid>,
    #[serde(default)]
    residency: String,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    owner: Option<String>,
    /// The connection settings the console sends with the create, so they are
    /// checked before the row exists (`SRC-41` D11). Absent for the assistant
    /// (`create_connector` offers no such field), whose calls are unchanged.
    #[serde(default)]
    connection: Option<NewConnectionBody>,
}

/// `connection` of `POST /api/connectors`: what the second call
/// (`PUT .../ingest-spec`) would store, sent early so a refused dial creates
/// nothing. Checked by [`check_new_connection`]; nothing is stored from here.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewConnectionBody {
    /// The adapter the `dial` is parsed as (`sql`, `saas`, …).
    adapter: String,
    /// The dial itself, the same object `PUT .../ingest-spec` takes.
    #[serde(default)]
    dial: Value,
}

/// `BI-44` slice 2's one connector-source gate. `full` mode is left exactly
/// as it was; a `bi-only` install refuses, with a 400 carrying the honest
/// `supported: false` reason, any source the active engine cannot read in
/// place. This runs before SSRF checks and before any credential is stored,
/// so a refused source leaves nothing behind.
fn refuse_unsupported_in_place_source(state: &AppState, source_type: &str) -> Result<(), ApiError> {
    if !state.config.is_bi_only() {
        return Ok(());
    }
    let support = crate::in_place::source_support(state.config.query_engine, source_type);
    if support.supported {
        return Ok(());
    }
    let reason = support
        .reason
        .unwrap_or_else(|| "the active engine does not support this source in place".to_owned());
    Err(ApiError::BadRequest(format!(
        "source type {source_type:?} is not supported in place by the installed engine: {reason}"
    )))
}

/// The `POST /api/connectors` response: the created
/// [`connectors::Connector`] plus its credential reference NAMES. For an
/// `env`/`file` source those are what an operator must provision; for a
/// `managed` source with values the API already stored them
/// (`credential_stored`), and the names are informational only. Mirrors
/// `CreateConnectorResponse` in `contracts/connectors.ts`.
///
/// # Returned ONCE (ADR 0002 Addendum 3)
///
/// This is the only place these names are ever handed back. No GET
/// response for this connector repeats them — `Connector`/`ConnectorDetail`
/// gain no field (the module doc comment's guarantees 1/2 still hold
/// exactly as written); this is a distinct, create-only response shape.
/// An operator who loses these names can still recover them: they are a
/// PURE function of the connector's own id
/// (`lakehouse_store::connectors::derive_secret_ref`), so re-deriving them
/// from `id` (visible on every GET) reproduces the identical string. Only
/// the VALUE behind the name is secret; the name itself is not sensitive,
/// which is why re-deriving it is safe even though this route does not
/// offer a "show me again" endpoint.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateConnectorResponse {
    #[serde(flatten)]
    connector: connectors::Connector,
    credential: connectors::ConnectorCredentialNames,
    /// Whether [`create`] stored the credential value(s) itself (`managed`
    /// source with `values`) — i.e. whether there is anything left for an
    /// operator to provision. Never the value.
    credential_stored: bool,
}

const VALID_DIRECTIONS: [&str; 3] = ["source", "sink", "bidirectional"];

/// Refuse a body that still names `secretRef`/`secretRefSecondary` — the
/// pre-ADR-0002-Addendum-3 shape — instead of silently ignoring those
/// fields (AGENTS.md principle 2: never silently drop what a caller sent).
/// [`CreateConnectorBody`] has no field to deserialize either name into,
/// so a caller sending them would otherwise get no error and no
/// indication their `secretRef` was never used.
///
/// Runs on the raw JSON, before [`CreateConnectorBody`] deserialization,
/// so the message can name the ADR and the new shape explicitly, rather
/// than a generic "unknown field" a `#[serde(deny_unknown_fields)]` would
/// produce (which also cannot single out these two names for a
/// specialized message without a second copy of the field list already
/// implied by the struct definition).
fn reject_legacy_secret_ref_fields(body: &Bytes) -> Result<(), ApiError> {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) else {
        return Ok(()); // Malformed JSON is `parse_body`'s job to report.
    };
    if map.contains_key("secretRef") || map.contains_key("secretRefSecondary") {
        return Err(ApiError::BadRequest(
            "secretRef/secretRefSecondary are no longer accepted here: a connector's credential \
             reference name is now assigned by the server, derived from its own id (ADR 0002 \
             Addendum 3, docs/adr/0002-secretref-resolution.md). Send `credential: { source, \
             primary, secondary? }` instead, and read the derived names off this route's \
             response"
                .to_owned(),
        ));
    }
    Ok(())
}

/// The `NewAuditEvent` [`create`]/[`test_connection`]/[`delete`] each
/// write — a pure, unit-tested helper (WS5 item D3), mirroring
/// `routes::query::query_run_audit_event`/`routes::agents::
/// decide_approval_audit_event`'s pattern: `resource_kind: "connector"`
/// paired with the connector's own id is this module's own choice, baked
/// in here rather than passed by each call site, since it is the pairing
/// `lakehouse_store::connectors::get_connector`'s own `LEFT JOIN`-free
/// lookup (`resource_kind = 'connector' AND resource_id = id`, confirmed
/// by reading that function before writing this) already expects.
///
/// `principal_kind` comes from [`Principal::kind_for_audit`], never
/// `Principal::provider` — same CHECK this crate's other audit sites
/// satisfy (see that method's doc comment).
pub(super) fn connector_audit_event(
    principal: &Principal,
    action: &str,
    connector_id: &str,
    args: Value,
    outcome: &str,
) -> NewAuditEvent {
    NewAuditEvent {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_kind: Some(principal.kind_for_audit().to_owned()),
        actor_label: Some(principal.display_name.clone()),
        action: action.to_owned(),
        resource_kind: Some("connector".to_owned()),
        resource_id: Some(connector_id.to_owned()),
        args: Some(args),
        outcome: outcome.to_owned(),
        detail: None,
        run_id: None,
        approval_id: None,
        session_id: None,
    }
}

/// The store create, with the one duplicate the constraint and the
/// `connector_name_lower_unique` index both raise — a name another
/// connector already holds, exactly or ignoring case (`AI-16`) — answered
/// by [`NAME_IGNORES_CASE_CONFLICT`]. Extracted for the same
/// `clippy::too_many_lines` reason as `connectors_routes`; every other
/// store error maps through `From<StoreError>` inside this helper, as
/// the call site's `?` did before the extraction.
///
/// # Errors
///
/// 409 on the duplicate name; every other [`lakehouse_store::StoreError`]
/// as its own status mapping.
async fn create_connector_or_name_conflict(
    pool: &PgPool,
    input: &CreateConnectorInput,
) -> Result<(connectors::Connector, connectors::ConnectorCredentialNames), ApiError> {
    match connectors::create_connector(pool, input).await {
        Ok(created) => Ok(created),
        Err(lakehouse_store::StoreError::Conflict) => {
            Err(ApiError::Conflict(NAME_IGNORES_CASE_CONFLICT.to_owned()))
        }
        Err(err) => Err(err.into()),
    }
}

/// `POST /api/connectors` — register a connector. Returns 201.
///
/// # Security
///
/// Requires an authenticated [`Principal`] holding `connector:manage`
/// (`crate::policy::POLICY_TABLE`, confirmed by reading it before writing
/// this) — this doc comment previously and incorrectly claimed the route
/// was unauthenticated (WS5 item D3 correction; the policy table has
/// required `connector:manage` for this route for some time, this
/// comment just never caught up).
///
/// `principal` is `Option<Extension<Principal>>`, not a bare
/// `Extension<Principal>`, even though the mounted route always supplies
/// one (`crate::policy::auth_gate` guarantees it for `connector:manage`):
/// `routes::ai::tools::connectors::create_connector` calls this handler
/// directly, bypassing that middleware, for the copilot's own
/// `create_connector` tool — matching `routes::query::run`'s own
/// `Option<Extension<Principal>>` + explicit refusal shape (WS5 item D1)
/// rather than mandating an extractor no internal caller can satisfy.
///
/// # Errors
///
/// 401 if no principal is present (see above); 400 on a malformed body, a
/// blank required field, an unrecognized `direction`, a body that still
/// names `secretRef`/`secretRefSecondary` (see
/// [`reject_legacy_secret_ref_fields`] — ADR 0002 Addendum 3 removed both
/// fields), or a `connection` the product refuses (a dial that does not parse
/// or validate, or an address it will not dial: `SRC-41` D11) — and in that
/// last case nothing is created; 409 if the name is taken (names ignore
/// case); 503/500 as above.
pub async fn create(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, ApiJson<CreateConnectorResponse>)> {
    let Some(Extension(principal)) = principal else {
        return Err(ApiError::unauthorized().into());
    };
    reject_legacy_secret_ref_fields(&body)?;
    let body: CreateConnectorBody = parse_body(&body)?;
    let kind = required("type", &body.kind)?;
    // `ADM-5` D12: a connector type the operator switched off is refused
    // before any row, credential or probe exists.
    refuse_disabled_connector_type(&state, &kind)?;
    let direction = required("direction", &body.direction)?;
    if !VALID_DIRECTIONS.contains(&direction.as_str()) {
        return Err(ApiError::BadRequest(format!(
            "direction must be one of {VALID_DIRECTIONS:?}, got {direction:?}"
        ))
        .into());
    }
    // `BI-44` slice 2: a `bi-only` install reads sources in place through ONE
    // engine. Refuse a source that engine cannot read BEFORE any row, secret
    // or probe exists, and say why. `full` mode is unchanged — it copies
    // data and its connector set is not narrowed by the query engine.
    refuse_unsupported_in_place_source(&state, &body.kind)?;
    // QA LH-SRC-3-11 (SRC-41 D11): the console sends the connection settings
    // with the create, so a refused dial creates nothing. The save that stores
    // them checks again.
    if let Some(connection) = &body.connection {
        check_new_connection(&state, connection).await?;
    }
    let source = body.credential.source;
    check_create_credential(&state, &body.credential)?;
    let values = credential_values(
        source,
        body.credential.secondary.is_some(),
        body.credential.values,
    )?;
    let (tenant_id, tenant_name) =
        resolve_create_tenant(&state, &principal, &headers, body.tenant_id, &body.tenant).await?;
    let input = CreateConnectorInput {
        name: required("name", &body.name)?,
        kind,
        direction,
        host: required("host", &body.host)?,
        credential: connectors::CredentialSpec {
            source,
            primary: body.credential.primary,
            secondary: body.credential.secondary,
        },
        environment: required("environment", &body.environment)?,
        tenant: tenant_name,
        residency: body.residency,
        capabilities: body.capabilities,
        owner: body.owner,
    };
    let (created, credential) = create_connector_or_name_conflict(pool(&state)?, &input).await?;

    // ADR 0002 Addendum 4: the row exists, so its id — and therefore the
    // managed file names — are known. Store the value(s) now. A connector
    // whose credential could not be stored is removed again rather than
    // left behind looking configured.
    let credential_stored = values.is_some();
    let finished = async {
        if let Some(values) = values {
            store_credential_values(&state, &credential, values).await?;
        }
        if let Some(tenant_id) = tenant_id {
            connectors::assign_tenant(pool(&state)?, &created.id, tenant_id).await?;
        }
        Ok::<(), ApiError>(())
    }
    .await;
    if let Err(err) = finished {
        remove_managed_credentials(
            &state,
            &created.id,
            Some(&credential.primary),
            credential.secondary.as_deref(),
        )
        .await;
        if let Err(rollback) = connectors::delete_connector(pool(&state)?, &created.id).await {
            tracing::error!(
                %rollback,
                connector_id = %created.id,
                "connector could not be finished (credential or tenant) and its row could \
                 not be removed either; delete it manually"
            );
        }
        return Err(err.into());
    }

    // WS5 item D3: best-effort, never turns a successful create into an
    // error — name/type/direction and where the credential lives, never a
    // credential reference name (not this row's business to repeat, even
    // though a name alone is not a secret value) and never a value.
    let event = connector_audit_event(
        &principal,
        "connector.create",
        &created.id,
        json!({
            "name": created.name,
            "type": created.kind,
            "direction": created.direction,
            "credentialSource": source,
            "credentialStored": credential_stored,
        }),
        "executed",
    );
    audit_coverage::record_best_effort(&state, event).await;
    Ok((
        StatusCode::CREATED,
        ApiJson(CreateConnectorResponse {
            connector: created,
            credential,
            credential_stored,
        }),
    ))
}

/// Which tenant a new connector belongs to, and the name stored with it.
///
/// Resolved BEFORE the row exists, so a tenant the caller may not use never
/// leaves a connector behind. Before this, every connector created through
/// the console had `tenant_id = NULL` and was invisible to `list`, including
/// to the person who created it.
///
/// An explicit `requested` tenant must be one of the caller's (else 404 —
/// the same no-discovery rule as `tenant_scope::resolve`); absent, the
/// caller's active tenant is used. The stored name comes from the tenant
/// row, not from what the client typed; `typed_name` is used only for a
/// caller that belongs to no tenant at all.
async fn resolve_create_tenant(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    requested: Option<Uuid>,
    typed_name: &str,
) -> Result<(Option<Uuid>, String), ApiError> {
    let tenant_id = match requested {
        Some(requested) if principal.in_tenant(requested) => Some(requested),
        Some(_) => return Err(ApiError::NotFound("tenant not found".to_owned())),
        None => crate::tenant_scope::resolve(principal, headers)?,
    };
    let name = match tenant_id {
        Some(tenant_id) => {
            lakehouse_store::identity::get_tenant(pool(state)?, &tenant_id.to_string())
                .await?
                .name
        }
        None => required("tenant", typed_name)?,
    };
    Ok((tenant_id, name))
}

/// The validated credential values [`create`] will store: the primary, and
/// the secondary when the connector declares a secondary slot.
struct CredentialValues {
    primary: SecretValue,
    secondary: Option<SecretValue>,
}

/// Validate `credential.values` against the rest of the credential spec,
/// BEFORE any row is created, so a bad value never leaves a connector
/// behind. Pure — unit-tested below.
///
/// # Errors
///
/// 400 if values are sent with an operator-provisioned source (`env`/
/// `file`: the API does not write those, so accepting a value would be a
/// silent drop), if a secondary value is sent for a connector with no
/// secondary slot or missing for one that has it (a pair stored half would
/// be reported as stored and never authenticate), or if a value fails
/// [`crate::connector_secret_store::validate_secret_value`].
fn credential_values(
    source: connectors::CredentialSource,
    has_secondary_slot: bool,
    values: Option<CredentialValuesBody>,
) -> Result<Option<CredentialValues>, ApiError> {
    let Some(values) = values else {
        return Ok(None);
    };
    if source != connectors::CredentialSource::Managed {
        return Err(ApiError::BadRequest(
            "credential.values is only accepted with credential.source \"managed\": an env/file \
             credential is provisioned by an operator, never through this API"
                .to_owned(),
        ));
    }
    if values.secondary.is_some() && !has_secondary_slot {
        return Err(ApiError::BadRequest(
            "credential.values.secondary was sent, but credential.secondary (its kind) was not"
                .to_owned(),
        ));
    }
    if values.secondary.is_none() && has_secondary_slot {
        return Err(ApiError::BadRequest(
            "credential.values.secondary is required: this credential has two parts, and both \
             are needed to authenticate"
                .to_owned(),
        ));
    }
    let primary = values.primary.into_secret();
    crate::connector_secret_store::validate_secret_value(primary.expose_secret())
        .map_err(|err| ApiError::BadRequest(format!("credential.values.primary: {err}")))?;
    let secondary = match values.secondary {
        Some(value) => {
            let value = value.into_secret();
            crate::connector_secret_store::validate_secret_value(value.expose_secret()).map_err(
                |err| ApiError::BadRequest(format!("credential.values.secondary: {err}")),
            )?;
            Some(value)
        }
        None => None,
    };
    Ok(Some(CredentialValues { primary, secondary }))
}

/// Map a store failure to the response a caller can act on. Every message
/// is already value-free (see `SecretStoreError`).
fn secret_store_error(err: &crate::connector_secret_store::SecretStoreError) -> ApiError {
    use crate::connector_secret_store::SecretStoreError;
    match err {
        SecretStoreError::InvalidValue(_) => ApiError::BadRequest(err.to_string()),
        SecretStoreError::NotManaged => ApiError::Internal(err.to_string()),
        // SRC-12 decision 12: a fixed text naming the setting, never a key.
        SecretStoreError::Io(_) | SecretStoreError::Key(_) => {
            ApiError::Unavailable(err.to_string()) // SEC-11 allowlisted: fixed sentences (SecretStoreError::Io/Key)
        }
    }
}

/// Write [`CredentialValues`] under the managed names [`create`] derived.
async fn store_credential_values(
    state: &AppState,
    names: &connectors::ConnectorCredentialNames,
    values: CredentialValues,
) -> Result<(), ApiError> {
    let store = &state.connector_secret_store;
    store
        .write(&names.primary, &values.primary)
        .await
        .map_err(|err| secret_store_error(&err))?;
    if let (Some(name), Some(value)) = (names.secondary.as_deref(), values.secondary.as_ref()) {
        store
            .write(name, value)
            .await
            .map_err(|err| secret_store_error(&err))?;
    }
    Ok(())
}

/// Delete whichever of `refs` are managed (ADR 0002 Addendum 4) — an
/// operator's `env:`/`file:` credential is never touched. Best-effort: a
/// failure is logged, never surfaced, because every caller runs this after
/// (or instead of) a change that has already succeeded or failed on its
/// own terms.
async fn remove_managed_credentials(
    state: &AppState,
    connector_id: &str,
    primary: Option<&str>,
    secondary: Option<&str>,
) {
    for secret_ref in [primary, secondary].into_iter().flatten() {
        if !connectors::is_managed_secret_ref(secret_ref) {
            continue;
        }
        if let Err(err) = state.connector_secret_store.remove(secret_ref).await {
            tracing::warn!(
                %err,
                connector_id = %connector_id,
                "failed to remove a managed connector credential file"
            );
        }
    }
}

/// `POST /api/connectors/{id}/test` — test a connector's connection.
///
/// Opens a REAL, bounded (5s, no retries) connectivity probe for
/// `PostgreSQL`, `MySQL`/`MariaDB`, SQL Server, REST and S3-compatible
/// object-storage connectors (an object-storage connector is tested at the
/// endpoint in its `dial`, `SRC-6`) — see `crate::connector_probe`'s module
/// doc comment for exactly what that does and does not cover. Oracle and a
/// `MongoDB` change-capture connector connect only from the orchestrator, so
/// their test runs there (`SRC-4` T1.1, slice 5): the
/// answer is `pending: true` at once, the job's result is recorded when it
/// posts (stored health, audit, probe history) and the console polls
/// `GET /api/connectors/{id}/discovery/test`. Every other connector gets an
/// honest `supported: false` result, never a fabricated latency or success:
/// `MongoDB`, Kafka and SFTP connect only from the orchestrator (`SRC-6` F3,
/// F4), and a stored `health` is left alone.
///
/// # Errors
///
/// 401 if no principal is present (see [`create`]'s doc comment on why
/// this is `Option`, not a bare `Extension`); 404 if `id` is unknown;
/// 503/500 as above.
pub async fn test_connection(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<connectors::ConnectorTestResult>> {
    // See `create`'s doc comment: `Option`, not a bare `Extension`, because
    // `routes::ai::tools::connectors::test_connector` calls this handler
    // directly, bypassing `crate::policy::auth_gate`.
    let Some(Extension(principal)) = principal else {
        return Err(ApiError::unauthorized().into());
    };
    let dial_info = connectors::get_connector_dial_info(pool(&state)?, &id).await?;
    let Some(dial_info) = dial_info else {
        return Err(ApiError::NotFound(format!("Connector {id} not found")).into());
    };
    // `BI-44` slice 2: a stored connector whose source the installed engine
    // cannot read in place is refused on test too, before any probe dial.
    refuse_unsupported_in_place_source(&state, &dial_info.kind)?;
    // `SRC-4` T1.1: a type only the orchestrator can dial (Oracle) is tested
    // there. The answer is "running", never a success this API has not seen.
    if connector_probe::is_tested_in_orchestrator(&dial_info) {
        let pending = start_orchestrator_test(&state, &principal, &id).await?;
        return Ok(ApiJson(pending));
    }
    // `SRC-4` slice 6 (S10-a): an Oracle change-capture connector is tested by
    // `Kafka Connect`, with the driver and encryption the connector uses.
    let is_oracle_cdc = crate::cdc_oracle::is_oracle_cdc(&dial_info);
    let oracle_tables = if is_oracle_cdc {
        // The checks never decide a test: a store error leaves the placeholder table.
        super::capture_lag::selected_tables(pool(&state)?, &id)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut outcome = if let Some(tested) =
        crate::cdc_oracle::test(&state, &dial_info, &id, &oracle_tables).await
    {
        tested
    } else {
        run_probe(&state, &dial_info, state.connector_secret_resolver.as_ref()).await
    };
    // `SRC-12` part C: a provider that rotates refresh tokens retired the one
    // the test just used; keep the new one or the test would sign the
    // connector out.
    if let Some(rotated) = outcome.rotated_refresh_token.take() {
        store_refresh_token(
            &state,
            &id,
            dial_info.secret_ref_secondary.as_deref(),
            rotated,
        )
        .await?;
    }
    // `SRC-4` Amendment 11 (S11-a): once Kafka Connect's validation passed, the
    // orchestrator reads Oracle's setup facts (a second, unencrypted, dictionary-only
    // session: the owner-signed `SEC-14` exception). The answer says so and is
    // `pending`: the checks arrive by `GET .../discovery/test`, and the console waits for
    // them. A launch that fails leaves the test as it was, with no checks.
    let mut setup_pending = false;
    if is_oracle_cdc && outcome.ok {
        match super::connector_discovery::launch_test(&state, &id).await {
            Ok(()) => {
                outcome.message.push(' ');
                outcome
                    .message
                    .push_str(crate::cdc_oracle::UNENCRYPTED_SETUP_READ);
                setup_pending = true;
            }
            Err(err) => {
                tracing::warn!(?err, connector_id = %id, "the Oracle setup read was not launched");
            }
        }
    }
    // `SRC-4` slice 4 (S4-f): a change-capture source is also asked what it must
    // have switched on. Only after the test passed (there is nothing to read from
    // a source that cannot be reached), and never part of `ok`.
    let setup_checks = if outcome.ok {
        change_capture_setup_checks(&state, &dial_info, &id).await?
    } else {
        Vec::new()
    };
    let mut result = record_test_outcome(&state, &principal, &id, &outcome).await?;
    result.setup_checks = setup_checks;
    // A passed answer that still waits for its setup checks (see above): `pending` with `ok`.
    result.pending = setup_pending;
    Ok(ApiJson(result))
}

/// The setup checks of change-capture connector `id` (empty for any other
/// connector), for the tables its spec selects.
///
/// # Errors
///
/// 404 if the connector is gone; 503/500 as the store reports.
async fn change_capture_setup_checks(
    state: &AppState,
    info: &ConnectorDialInfo,
    id: &str,
) -> Result<Vec<connectors::SetupCheck>, ApiError> {
    if info.adapter.as_deref() != Some("cdc") {
        return Ok(Vec::new());
    }
    // Slice 4 review SHOULD-FIX 9: the checks never change the outcome of a test, so a
    // store error here is logged (class only) and answers no checks, not a 500.
    let tables = match super::capture_lag::selected_tables(pool(state)?, id).await {
        Ok(tables) => tables,
        Err(err) => {
            tracing::warn!(?err, connector_id = %id, "the tables for the setup checks could not be read");
            return Ok(Vec::new());
        }
    };
    Ok(crate::cdc_setup_probe::setup_checks(
        info,
        state.connector_secret_resolver.as_ref(),
        &state.config.connector_internal_hosts(),
        state.config.connector_tls_ca(),
        &tables,
    )
    .await)
}

/// Record a finished connection test the way every test is recorded: the stored
/// health and the probe history (`connectors::record_test_result`) and one
/// audit event. Shared by [`test_connection`] (a test the API ran itself) and
/// by the discovery result route (a test the orchestrator ran for Oracle,
/// `SRC-4` T1.1), so both answer with the same fixed `Outcome` sentences and
/// leave the same traces.
///
/// # Errors
///
/// 404 if the connector is gone; 503/500 as the store reports.
pub(super) async fn record_test_outcome(
    state: &AppState,
    principal: &Principal,
    id: &str,
    outcome: &connector_probe::Outcome,
) -> Result<connectors::ConnectorTestResult, ApiError> {
    match connectors::record_test_result(
        pool(state)?,
        id,
        outcome.ok,
        outcome.supported,
        outcome.latency_ms,
        &outcome.message,
    )
    .await
    {
        Ok(result) => {
            // WS5 item D3: `supported`/`ok` only — never `outcome.message`,
            // which `connector_probe::probe`'s own result may carry a raw
            // upstream probe error verbatim (host, credentials-adjacent
            // detail). Best-effort: a failed audit write never turns a
            // completed test into an error response.
            let event = connector_audit_event(
                principal,
                "connector.test",
                id,
                json!({ "supported": result.supported, "ok": result.ok }),
                "executed",
            );
            audit_coverage::record_best_effort(state, event).await;
            Ok(result)
        }
        Err(lakehouse_store::StoreError::NotFound) => {
            Err(ApiError::NotFound(format!("Connector {id} not found")))
        }
        Err(err) => Err(ApiError::from(err)),
    }
}

/// The fixed sentence a launched Oracle test answers with: it ran nowhere yet,
/// so it claims nothing about the connection (AGENTS.md principle 2).
const ORCHESTRATOR_TEST_RUNNING: &str = "The connection test is running in the orchestrator. \
     Read its result from GET /api/connectors/{id}/discovery/test, and from the probe history.";

/// Launch the orchestrator's connection test for `id` (`SRC-4` T1.1) and answer
/// at once with a pending result. The result is recorded when the job posts it
/// (`routes::connector_discovery::report_result`); until then the stored health
/// is not touched.
///
/// # Errors
///
/// 422/503 with the fixed texts of the discovery launch when the orchestrator
/// refuses or cannot be reached; 503/500 as the store reports.
async fn start_orchestrator_test(
    state: &AppState,
    principal: &Principal,
    id: &str,
) -> Result<connectors::ConnectorTestResult, ApiError> {
    super::connector_discovery::launch_test(state, id).await?;
    let event = connector_audit_event(
        principal,
        "connector.test",
        id,
        json!({ "supported": true, "pending": true }),
        "executed",
    );
    audit_coverage::record_best_effort(state, event).await;
    Ok(connectors::ConnectorTestResult::pending(
        ORCHESTRATOR_TEST_RUNNING,
    ))
}

/// `?limit=` query for `GET /api/connectors/{id}/probe-history`.
#[derive(Debug, Deserialize)]
pub struct ProbeHistoryQuery {
    limit: Option<i64>,
}

/// The default number of history rows returned when `?limit=` is absent.
const DEFAULT_PROBE_HISTORY_LIMIT: i64 = 50;

/// The accepted range for `?limit=` -- matches
/// [`lakehouse_store::connector_probe_result`]'s own per-connector cap of
/// 200 rows: asking for more than this table could ever hold for one
/// connector is refused rather than silently clamped, so a caller relying
/// on an out-of-range `limit` learns that immediately instead of quietly
/// getting fewer rows than it asked for.
const PROBE_HISTORY_LIMIT_RANGE: std::ops::RangeInclusive<i64> = 1..=200;

/// `GET /api/connectors/{id}/probe-history` — the connector's most recent
/// connectivity-probe results, newest first. See
/// `lakehouse_store::connector_probe_result`'s module doc comment: this is
/// history distinct from `connector.health`/`lastTestAt` (current state,
/// unchanged by this route), and only ever contains SUPPORTED probes.
///
/// # Errors
///
/// 400 if `limit` is present and outside `1..=200` (never silently
/// clamped — a caller relying on an out-of-range value should learn that,
/// not get a quietly-truncated result); 404 if `id` is unknown; 503/500 as
/// every other connector route.
pub async fn probe_history(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<ProbeHistoryQuery>,
) -> ApiResult<ApiJson<ProbeHistoryResponse>> {
    let limit = query.limit.unwrap_or(DEFAULT_PROBE_HISTORY_LIMIT);
    if !PROBE_HISTORY_LIMIT_RANGE.contains(&limit) {
        return Err(ApiError::BadRequest(format!(
            "limit must be between {} and {}, got {limit}",
            PROBE_HISTORY_LIMIT_RANGE.start(),
            PROBE_HISTORY_LIMIT_RANGE.end()
        ))
        .into());
    }
    let pool = pool(&state)?;
    // `get_connector` (rather than a bare existence check) so a 404 for an
    // unknown id matches every other `/api/connectors/{id}/*` route's
    // wording exactly -- see `detail`'s handler, above.
    connectors::get_connector(pool, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    let results = connector_probe_result::list_probe_results(pool, &id, limit).await?;
    Ok(ApiJson(ProbeHistoryResponse { results }))
}

/// The `GET /api/connectors/{id}/probe-history` response body. Mirrors
/// `ProbeHistoryResponse` in `contracts/connectors.ts`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeHistoryResponse {
    /// Newest first — see [`connector_probe_result::list_probe_results`].
    results: Vec<ConnectorProbeResult>,
}

/// The `PUT /api/connectors/{id}/secret` body. Mirrors
/// `RotateConnectorSecretRequest` in `contracts/connectors.ts`.
///
/// No `newSecretRef` free-text field any more (ADR 0002 Addendum 3): the
/// caller cannot name a ref, only a source scheme and a kind for the slot
/// being rotated — the server derives the new ref from the CONNECTOR'S
/// OWN id (`id` is a path parameter here, already fixed by the time this
/// body is read), the same way [`connectors::create_connector`] does.
/// Since a derived name always begins `CONNECTOR_CONN_`/`connector_conn_`
/// (every id begins `conn-`), a rotation can never target a reserved,
/// deployment-owned pattern (`CONNECTOR_PG_*`, `CONNECTOR_S3_*`) —
/// structurally, not by a runtime check — closing the same exfiltration
/// path a free-text `newSecretRef` would have reopened after `create`'s
/// own equivalent fix.
///
/// `deny_unknown_fields`: a caller-supplied field this shape does not
/// name (e.g. a lingering `newSecretRef`, or a typo) fails the request
/// rather than being silently ignored — this route's whole point is
/// precise control over which slot gets rewritten, so a misspelled or
/// stale field should never silently no-op.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RotateSecretBody {
    /// Which of the connector's two credential slots to rotate.
    slot: connectors::SecretSlot,
    /// `env:` or `file:` — see [`connectors::derive_secret_ref`].
    source: connectors::CredentialSource,
    /// The suffix the derived name ends in.
    kind: connectors::CredentialKind,
}

/// The `PUT /api/connectors/{id}/secret` response body.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateSecretResponse {
    /// Always `true` — this route either rotates the slot or returns an
    /// error; there is no partial/pending state to report.
    rotated: bool,
    /// Echoes back which slot was rotated.
    slot: connectors::SecretSlot,
}

/// `PUT /api/connectors/{id}/secret` — rotate one of a connector's two
/// credential REFERENCE NAMES (never a credential value), PROBE-FIRST.
///
/// # Why probe before swap
///
/// The candidate credential reference (derived from this connector's own
/// id, per [`RotateSecretBody`]'s doc comment) must already be
/// provisioned (an env var, a secret-manager path) — this route never
/// carries or accepts a secret value itself. Writing a derived name
/// straight onto the connector row without checking it first would let a
/// not-yet-provisioned ref silently break every future dial of this
/// connector, discovered only the next time something tries to use it. So
/// this handler builds an in-memory COPY of the connector's dial info
/// with the derived ref swapped into the requested slot, runs a REAL
/// connectivity probe against that copy using the SAME
/// [`crate::connector_probe::probe`], the same
/// [`AppState::connector_secret_resolver`], and the same
/// `connector_probe_allow_internal_hosts` flag [`test_connection`]
/// uses — nothing is written to the database until that probe reports
/// `supported: true, ok: true`.
///
/// Using the SAME allowlisted resolver as `POST .../test` is deliberate,
/// not incidental: every derived name already matches
/// [`crate::state::CONNECTOR_ALLOWED_SECRET_REF_PATTERNS`] (ADR 0002
/// Addendum 3), so this only ever fails as an honest "not provisioned
/// yet" — never a resolver refusal, since a derived name can never be one
/// of the reserved, deployment-owned patterns (`RotateSecretBody`'s doc
/// comment explains why that is structural, not a runtime check).
///
/// # Why the probe result is never persisted as history
///
/// [`connectors::record_test_result`] (and the
/// [`connector_probe_result`] history row it writes) exist to record
/// what happened when the connector's CURRENT, in-use credential was
/// dialed. The probe this handler runs dials a credential the connector
/// is NOT using yet — recording that as connector history would make
/// `GET .../probe-history` show a "successful test" against a ref the
/// connector had never actually been configured with at the time,
/// which is not what that endpoint promises its readers. So this
/// handler calls [`crate::connector_probe::probe`] directly and never
/// [`connectors::record_test_result`]; `connector.health`/`lastTestAt`
/// and the probe-history table are both left exactly as they were.
///
/// # Errors
///
/// 400 on a malformed body, or one that still names a field this shape
/// does not have (`deny_unknown_fields`, e.g. a lingering `newSecretRef`);
/// 404 if `id` is unknown; 422 if the connector's type is either unsupported by
/// this build's probe (a rotation can never be verified, so it is never
/// applied) or the probe genuinely fails against the candidate credential;
/// 409 if the connector's current ref in that slot changed between this
/// handler's read and its write (someone else rotated it first — reload and
/// retry); 503/500 as every other connector route.
pub async fn rotate_secret(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<RotateSecretResponse>> {
    let body: RotateSecretBody = parse_body(&body)?;
    if body.source == connectors::CredentialSource::Reference {
        return Err(ApiError::BadRequest(REFERENCE_AFTER_CREATE.to_owned()).into());
    }
    // Derived from THIS connector's own id -- see `RotateSecretBody`'s doc
    // comment for why this can never target a reserved, deployment-owned
    // pattern.
    let new_secret_ref = connectors::derive_secret_ref(&id, body.source, body.kind);

    let dial_info = connectors::get_connector_dial_info(pool(&state)?, &id).await?;
    let Some(dial_info) = dial_info else {
        return Err(ApiError::NotFound(format!("Connector {id} not found")).into());
    };

    // The value read here, BEFORE the probe, is what `swap_secret_ref`
    // compares against at write time — closing the race between this
    // read and that write, not just between two callers of this route.
    let expected_old = match body.slot {
        connectors::SecretSlot::Primary => Some(dial_info.secret_ref.clone()),
        connectors::SecretSlot::Secondary => dial_info.secret_ref_secondary.clone(),
    };
    let other = match body.slot {
        connectors::SecretSlot::Primary => dial_info.secret_ref_secondary.as_deref(),
        connectors::SecretSlot::Secondary => Some(dial_info.secret_ref.as_str()),
    };
    if other == Some(new_secret_ref.as_str()) {
        return Err(ApiError::BadRequest(
            "that kind is already the connector's other credential: both slots would name the \
             same one"
                .to_owned(),
        )
        .into());
    }

    let mut candidate = dial_info.clone();
    match body.slot {
        connectors::SecretSlot::Primary => candidate.secret_ref = new_secret_ref.clone(),
        connectors::SecretSlot::Secondary => {
            candidate.secret_ref_secondary = Some(new_secret_ref.clone());
        }
    }

    let mut outcome = run_probe(&state, &candidate, state.connector_secret_resolver.as_ref()).await;
    let rotated = outcome.rotated_refresh_token.take();

    if !outcome.supported {
        // 422, not 409: nothing about this connector's STATE conflicts
        // with the request. The connector cannot be tested (a type this
        // build cannot probe, or no saved connection settings), so a
        // rotation is never applied unverified, and `outcome.message` says
        // which (`SRC-82` review SHOULD-FIX 2). `test_connection` reports
        // the identical `supported: false` case as 200 (it is that route's
        // whole successful, honest response shape); here it must fail the
        // request instead, since the caller asked for a WRITE this handler
        // cannot safely perform.
        return Err(ApiError::Unprocessable(format!(
            "connector {id} cannot be tested, so a secret rotation cannot be verified and \
             was NOT applied: {}",
            outcome.message
        ))
        .into());
    }
    if !outcome.ok {
        return Err(refused_rotation(
            &state,
            &id,
            body.slot,
            dial_info.secret_ref_secondary.as_deref(),
            rotated,
            outcome.message,
        )
        .await
        .into());
    }

    match connectors::swap_secret_ref(
        pool(&state)?,
        &id,
        body.slot,
        expected_old.as_deref(),
        &new_secret_ref,
    )
    .await
    {
        Ok(()) => {}
        Err(lakehouse_store::StoreError::NotFound) => {
            return Err(ApiError::NotFound(format!("Connector {id} not found")).into());
        }
        Err(lakehouse_store::StoreError::Conflict) => {
            return Err(ApiError::Conflict(
                "the secret ref changed since it was read; reload and retry".to_owned(),
            )
            .into());
        }
        Err(err) => return Err(ApiError::from(err).into()),
    }
    // `SRC-12` part C: the probe used the stored refresh token; if the
    // provider rotated it, the new one is stored now (the slot may have just
    // been swapped).
    let secondary_now = match body.slot {
        connectors::SecretSlot::Secondary => Some(new_secret_ref.as_str()),
        connectors::SecretSlot::Primary => dial_info.secret_ref_secondary.as_deref(),
    };
    keep_rotated(&state, &id, rotated, secondary_now).await?;
    // Rotating away from a credential lakehouse stored (e.g. to an
    // operator's `env:` one) leaves its file unused; a password must not
    // outlive the only reference to it.
    if expected_old.as_deref() != Some(new_secret_ref.as_str()) {
        remove_managed_credentials(&state, &id, expected_old.as_deref(), None).await;
    }

    // Matches this file's established audit convention (`create`,
    // `test_connection`, `delete`): only a SUCCESSFUL mutation is
    // audited here, best-effort, never turning a completed rotation into
    // an error response. A refused attempt (bad body, unsupported type,
    // failed probe, stale expected_old) is reported to the caller via
    // its error response alone, exactly as every other refusal on this
    // file's routes is -- none of `create`/`test_connection`/`delete`
    // record a refusal either.
    //
    // `args` names the slot and that the probe succeeded — NEVER the old
    // or new ref name (WS5 item D3's rule for this whole file: a
    // reference name is not this row's business to repeat, even though
    // it is not itself a credential value).
    let event = connector_audit_event(
        &principal,
        "connector.secret_rotate",
        &id,
        json!({ "slot": body.slot.as_str(), "probeOk": true }),
        "executed",
    );
    audit_coverage::record_best_effort(&state, event).await;

    Ok(ApiJson(RotateSecretResponse {
        rotated: true,
        slot: body.slot,
    }))
}

/// One slot's new credential in a `PUT /api/connectors/{id}/credential`
/// body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CredentialSlotBody {
    /// The suffix the managed name ends in. Required with `value`; a
    /// `reference` is not derived from it and ignores it.
    #[serde(default)]
    kind: Option<connectors::CredentialKind>,
    /// The credential itself. Write-only; see [`SecretInput`]. Exactly one of
    /// `value` and `reference` is sent.
    #[serde(default)]
    value: Option<SecretInput>,
    /// A reference to a secret in the installation's secret manager
    /// (`vault:…`, `aws-sm:…`, `gcp-sm:…`, `azure-kv:…`; `SRC-12` part B). It
    /// names a place, never a value: the API reads it once, tests the
    /// connection with what it read, and stores only the reference.
    #[serde(default)]
    reference: Option<String>,
}

/// The `PUT /api/connectors/{id}/credential` body. Mirrors
/// `SetConnectorCredentialRequest` in `contracts/connectors.ts`.
///
/// Unlike [`RotateSecretBody`], this carries credential VALUES — the write
/// path ADR 0002 Addendum 4 adds for a user who has no access to the
/// host's environment. The refs are still never caller-chosen: each is
/// derived from the connector's own id with
/// [`connectors::CredentialSource::Managed`].
///
/// Both slots in ONE request, not one request per slot: an S3 connector's
/// access key and secret key only work as a pair, so they must be probed
/// together — changing them one at a time would probe the new access key
/// against the old secret key and always fail.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetCredentialBody {
    #[serde(default)]
    primary: Option<CredentialSlotBody>,
    #[serde(default)]
    secondary: Option<CredentialSlotBody>,
    /// The connection settings this credential is for, when the same edit
    /// changes them — e.g. REST bearer to basic auth, where the new
    /// username/password only work with the new settings. The probe tests
    /// the credential with these instead of the saved ones. Only the probe
    /// uses them: saving them is still `PUT .../ingest-spec`'s job.
    #[serde(default)]
    dial: Option<Value>,
}

/// The `PUT /api/connectors/{id}/credential` response body. Never carries
/// a value or a ref.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetCredentialResponse {
    /// Always `true` — a refused request is an error response instead.
    saved: bool,
    /// Which slot(s) were set.
    slots: Vec<connectors::SecretSlot>,
    /// Whether a real probe dialed the source with the new credential(s)
    /// before they were saved. `false` only for a connector type this
    /// build cannot probe (see [`set_credential`]'s doc comment).
    verified: bool,
    /// The probe's own classified message — safe to show (see
    /// `connector_probe`'s module doc comment).
    message: String,
}

/// What a slot's new credential is.
enum Provided {
    /// A value the user typed: written, sealed, to the managed store.
    Typed(SecretValue),
    /// A reference to a secret in the secret manager: nothing is written. The
    /// value read from the manager before the probe (`resolved`) is held only
    /// for that probe and for the request, and is never stored or audited.
    Reference { resolved: Option<SecretValue> },
}

/// One slot a [`set_credential`] request changes, validated.
struct SlotChange {
    slot: connectors::SecretSlot,
    /// The managed name derived from the connector's id for a typed value,
    /// or the reference itself.
    new_ref: String,
    provided: Provided,
    old_ref: Option<String>,
}

impl SlotChange {
    /// What the probe resolves `new_ref` to: the typed value, or what the
    /// secret manager returned.
    fn candidate_value(&self) -> Option<&SecretValue> {
        match &self.provided {
            Provided::Typed(value) => Some(value),
            Provided::Reference { resolved } => resolved.as_ref(),
        }
    }

    /// The value to write to the managed store; `None` for a reference.
    fn value_to_store(&self) -> Option<&SecretValue> {
        match &self.provided {
            Provided::Typed(value) => Some(value),
            Provided::Reference { .. } => None,
        }
    }

    fn is_reference(&self) -> bool {
        matches!(self.provided, Provided::Reference { .. })
    }
}

/// What a user may do with a credential on this installation (`SRC-12` part
/// B, decision 2), from the operator's settings.
#[derive(Debug, Clone, Copy)]
struct CredentialPolicy<'a> {
    /// The installation's secret manager; `None` means a reference is
    /// refused.
    manager: Option<SecretManagerKind>,
    /// Whether typing a value is allowed (`CONNECTOR_TYPED_CREDENTIALS`).
    typed_allowed: bool,
    /// `SRC-12 review B1 BLOCKER 1`: the reference prefixes the operator
    /// allows (`SECRET_MANAGER_ALLOWED_PREFIXES`). None, no reference.
    prefixes: &'a [String],
    /// The connector's tenant id, to expand `{tenant}` in a prefix; `None`
    /// when the connector has no tenant (then such a prefix allows nothing).
    tenant: Option<&'a str>,
}

impl<'a> CredentialPolicy<'a> {
    fn of(state: &'a AppState, tenant: Option<&'a str>) -> Self {
        Self {
            manager: state.config.secret_manager.kind,
            typed_allowed: state.config.connector_typed_credentials,
            prefixes: &state.config.secret_manager.allowed_prefixes,
            tenant,
        }
    }
}

#[cfg(test)]
impl Default for CredentialPolicy<'_> {
    /// No secret manager, typing allowed: how every installation was before
    /// part B, and what the older tests assume.
    fn default() -> Self {
        Self {
            manager: None,
            typed_allowed: true,
            prefixes: &[],
            tenant: None,
        }
    }
}

/// The refusals of the credential policy, one text each so the console and
/// the assistant show the same words.
const TYPED_CREDENTIALS_OFF: &str = "Typing a credential is turned off on this installation. \
     Reference a secret in the secret manager instead.";
const NO_SECRET_MANAGER: &str = "No secret manager is set up on this installation, so a secret \
     cannot be referenced. Type the credential, or ask an operator to set one up.";
const REFERENCE_AFTER_CREATE: &str = "A reference to a secret is set after the connector exists, \
     with PUT /api/connectors/{id}/credential: it is read and the connection tested before it is \
     saved.";

/// What `GET /api/connectors/credential-settings` answers (`SRC-12` part B):
/// what the credential form may offer. Nothing here is an address, a sign-in
/// or a secret.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialSettingsResponse {
    /// The installation's secret manager (`vault`, `aws`, `gcp`, `azure`), or
    /// `null` when the operator set none up.
    secret_manager: Option<&'static str>,
    /// `false` when the operator turned typing a credential off.
    typed_credentials: bool,
    /// This product's OAuth callback address, to enter in the provider's app
    /// settings (`CONNECTOR_OAUTH_REDIRECT_URI`); `null` when the operator has
    /// not set it, in which case signing in is refused (`SRC-12` part C).
    oauth_callback_url: Option<String>,
}

/// `GET /api/connectors/credential-settings` — what this installation offers
/// for a connector's credential: its secret manager, if any, and whether a
/// value may be typed (`SRC-12` decision 2). Read by the credential form and
/// the connector page.
///
/// # Errors
///
/// None of its own; the policy table already requires `connector:manage`.
pub async fn credential_settings(
    State(state): State<AppState>,
) -> ApiResult<ApiJson<CredentialSettingsResponse>> {
    Ok(ApiJson(CredentialSettingsResponse {
        secret_manager: state
            .config
            .secret_manager
            .kind
            .map(SecretManagerKind::as_str),
        typed_credentials: state.config.connector_typed_credentials,
        oauth_callback_url: state.config.connector_oauth_redirect_uri.clone(),
    }))
}

/// The refusal for a change of where a connector points that does not
/// carry the connector's credentials (`SEC-14`, decisions D2 and D3). One
/// fixed text for every route that can re-point, so the console and the
/// assistant show the same thing; it names no host, address or credential.
const REPOINT_NEEDS_CREDENTIALS: &str = "This change points the connector at a different server, \
     so every credential it signs in with must be sent again in the same request. Nothing was \
     saved and no connection was made.";

/// How many credential slots (0, 1 or 2) a connector of `adapter` with this
/// `dial` reads: the length of its `secret_field_names` entry, which is what
/// the ingest job resolves. `Kafka` without authentication reads none.
fn credential_slots_read(adapter: &str, dial: &Dial) -> usize {
    lakehouse_store::ingest_spec::secret_field_names(adapter, dial.secret_map_auth_type())
        .map_or(0, <[&str]>::len)
}

/// Whether the credentials a request carries cover every slot a connector
/// reads (`required` from [`credential_slots_read`]): the primary for one or
/// two slots, the secondary for two.
fn slots_cover(required: usize, primary: bool, secondary: bool) -> bool {
    (required == 0 || primary) && (required < 2 || secondary)
}

/// Whether a connector can have a second credential: an S3-shaped `files`
/// connector (access key + secret key) or a `rest` one (basic auth's
/// username + password, an `OAuth2` client id + secret) or a `saas` one (a
/// browser sign-in's client secret + refresh token, `SRC-3`; a vendor's
/// integration credential may fill one slot or two). Every other adapter
/// reads exactly one (`secret_field_names`). A pre-WS3 row with no adapter
/// keeps whatever slots it already has.
fn has_secondary_slot(dial_info: &ConnectorDialInfo) -> bool {
    match dial_info.adapter.as_deref() {
        Some("files" | "rest" | "saas") => true,
        Some(_) => false,
        None => dial_info.secret_ref_secondary.is_some(),
    }
}

/// [`slot_changes_with`] under the policy every installation had before part B
/// (typing allowed, no secret manager); the tests of the typed path use it.
#[cfg(test)]
fn slot_changes(
    id: &str,
    dial_info: &ConnectorDialInfo,
    body: SetCredentialBody,
) -> Result<Vec<SlotChange>, ApiError> {
    slot_changes_with(id, dial_info, body, CredentialPolicy::default())
}

/// Validate a [`SetCredentialBody`] into one [`SlotChange`] per slot sent.
/// A typed value gets its managed ref derived from THIS connector's id; a
/// reference is checked against the grammar of the installation's secret
/// manager (`policy`) and is its own ref.
///
/// # Errors
///
/// 400 for a secondary credential on a connector that reads only one, for
/// a slot that would end up naming the same credential as the other slot
/// (one would overwrite the other's file), for an unusable value, for typing
/// when the operator turned it off, for a reference when no secret manager is
/// set up or one that does not fit it, and for a slot that sends both a value
/// and a reference or neither.
fn slot_changes_with(
    id: &str,
    dial_info: &ConnectorDialInfo,
    body: SetCredentialBody,
    policy: CredentialPolicy<'_>,
) -> Result<Vec<SlotChange>, ApiError> {
    if body.secondary.is_some() && !has_secondary_slot(dial_info) {
        return Err(ApiError::BadRequest(
            "this connector authenticates with one credential; there is no secondary one to set"
                .to_owned(),
        ));
    }
    let mut changes = Vec::new();
    for (slot, input) in [
        (connectors::SecretSlot::Primary, body.primary),
        (connectors::SecretSlot::Secondary, body.secondary),
    ] {
        let Some(input) = input else { continue };
        let (new_ref, provided) = match (input.value, input.reference) {
            (Some(value), None) => {
                if !policy.typed_allowed {
                    return Err(ApiError::BadRequest(TYPED_CREDENTIALS_OFF.to_owned()));
                }
                let kind = input.kind.ok_or_else(|| {
                    ApiError::BadRequest(format!(
                        "{}: kind is required with a value",
                        slot.as_str()
                    ))
                })?;
                let value = value.into_secret();
                crate::connector_secret_store::validate_secret_value(value.expose_secret())
                    .map_err(|err| ApiError::BadRequest(format!("{}: {err}", slot.as_str())))?;
                (
                    connectors::derive_secret_ref(id, connectors::CredentialSource::Managed, kind),
                    Provided::Typed(value),
                )
            }
            (None, Some(reference)) => {
                let manager = policy
                    .manager
                    .ok_or_else(|| ApiError::BadRequest(NO_SECRET_MANAGER.to_owned()))?;
                // The same grammar the resolver applies when it reads; a
                // reference that fits no manager shape never reaches it.
                manager_refs::parse(manager, &reference).map_err(|_| {
                    ApiError::BadRequest(format!(
                        "{}: not a valid {} reference",
                        slot.as_str(),
                        manager.as_str()
                    ))
                })?;
                // `SRC-12 review B1 BLOCKER 1`: fail closed. A user must not
                // be able to make the product read any secret its manager
                // identity can read (the connection test would carry it to a
                // host the user chose), so only the operator's prefixes pass.
                if policy.prefixes.is_empty() {
                    return Err(ApiError::BadRequest(
                        manager_refs::NO_PREFIXES_TEXT.to_owned(),
                    ));
                }
                let tenant = policy.tenant.map_or(
                    manager_refs::TenantMatch::NoTenant,
                    manager_refs::TenantMatch::Exact,
                );
                if !manager_refs::reference_allowed(&reference, policy.prefixes, tenant) {
                    return Err(ApiError::BadRequest(
                        manager_refs::OUTSIDE_PREFIXES_TEXT.to_owned(),
                    ));
                }
                (reference, Provided::Reference { resolved: None })
            }
            _ => {
                return Err(ApiError::BadRequest(format!(
                    "{}: send either a value (with its kind) or a reference, not both and not \
                     neither",
                    slot.as_str()
                )));
            }
        };
        let old_ref = match slot {
            connectors::SecretSlot::Primary => Some(dial_info.secret_ref.clone()),
            connectors::SecretSlot::Secondary => dial_info.secret_ref_secondary.clone(),
        };
        changes.push(SlotChange {
            slot,
            new_ref,
            provided,
            old_ref,
        });
    }
    // What each slot names once this change applies: both slots naming the
    // same file would make one credential overwrite the other.
    let after = |slot: connectors::SecretSlot, current: Option<&str>| {
        changes
            .iter()
            .find(|c| c.slot == slot)
            .map(|c| c.new_ref.clone())
            .or_else(|| current.map(str::to_owned))
    };
    let primary = after(connectors::SecretSlot::Primary, Some(&dial_info.secret_ref));
    let secondary = after(
        connectors::SecretSlot::Secondary,
        dial_info.secret_ref_secondary.as_deref(),
    );
    if primary.is_some() && primary == secondary {
        return Err(ApiError::BadRequest(
            "primary and secondary must be different kinds of credential: both would name the \
             same one"
                .to_owned(),
        ));
    }
    Ok(changes)
}

/// Read each reference of `changes` from the secret manager, once, so the
/// probe can test the connection with what it returns and a reference to
/// nothing, or one the product may not read, is refused before anything is
/// saved (`SRC-12` decision 2). `not_saved` starts the message ("the
/// credential was NOT saved").
///
/// # Errors
///
/// 422 with the fixed text of the failure (the manager cannot be reached, the
/// product may not sign in or read, the secret does not exist, is not a single
/// text); never a manager's own words. 400 when the allowlist or the grammar
/// refuses the reference, which the earlier validation makes unreachable
/// unless the settings changed under it.
async fn resolve_references(
    state: &AppState,
    changes: &mut [SlotChange],
    not_saved: &str,
) -> Result<(), ApiError> {
    for change in changes.iter_mut() {
        let Provided::Reference { resolved } = &mut change.provided else {
            continue;
        };
        match state
            .connector_secret_resolver
            .resolve_dyn(&change.new_ref)
            .await
        {
            Ok(value) => *resolved = Some(value),
            Err(SecretError::Failed { failure, .. }) => {
                return Err(ApiError::Unprocessable(format!("{not_saved}: {failure}")));
            }
            Err(_) => {
                return Err(ApiError::BadRequest(
                    "that reference is not one this installation can read".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

/// The probe's resolver for `changes`: each slot's new ref answers from
/// memory (a typed value, or what the manager returned), every other ref goes
/// to the allowlisted resolver.
fn candidate_resolver(
    state: &AppState,
    changes: &[SlotChange],
) -> crate::connector_secret_store::CandidateSecretResolver {
    crate::connector_secret_store::CandidateSecretResolver::new(
        changes
            .iter()
            .filter_map(|c| {
                c.candidate_value()
                    .map(|value| (c.new_ref.clone(), value.clone()))
            })
            .collect(),
        state.connector_secret_resolver.clone(),
    )
}

/// The audit details of a credential change: the slots, how each is held,
/// the secret manager for a reference, and whether a probe verified it.
///
/// A REFERENCE is audited as it is: it names a place (a path, a secret name, a
/// version id), never a credential, and who pointed which connector at which
/// secret is what an auditor asks. A typed value is never audited, and neither
/// is anything a manager returned (`SRC-12` decision 11). A managed name
/// derived from the connector's id stays out, as before.
fn credential_audit_details(
    manager: Option<SecretManagerKind>,
    changes: &[SlotChange],
    verified: bool,
) -> Value {
    json!({
        "slots": changes.iter().map(|c| c.slot.as_str()).collect::<Vec<_>>(),
        "sources": changes
            .iter()
            .map(|c| if c.is_reference() { "reference" } else { "managed" })
            .collect::<Vec<_>>(),
        "references": changes
            .iter()
            .filter(|c| c.is_reference())
            .map(|c| c.new_ref.as_str())
            .collect::<Vec<_>>(),
        "manager": manager.map(SecretManagerKind::as_str),
        "verified": verified,
    })
}

/// The connector as the probe should see it: each changed slot naming its
/// new managed ref, and — when the same edit changes the connection
/// settings — those settings instead of the saved ones.
///
/// # Errors
///
/// 400 for settings sent to a connector that has none to replace, or that
/// do not parse as its adapter's shape; 409 ([`REPOINT_NEEDS_CREDENTIALS`])
/// for settings that change the connector's target identity when `changes`
/// does not carry every credential slot they read (`SEC-14`).
fn candidate_dial_info(
    dial_info: &ConnectorDialInfo,
    changes: &[SlotChange],
    pending_dial: Option<Value>,
) -> Result<ConnectorDialInfo, ApiError> {
    let mut candidate = dial_info.clone();
    for change in changes {
        match change.slot {
            connectors::SecretSlot::Primary => candidate.secret_ref.clone_from(&change.new_ref),
            connectors::SecretSlot::Secondary => {
                candidate.secret_ref_secondary = Some(change.new_ref.clone());
            }
        }
    }
    if let Some(dial) = pending_dial {
        let adapter = dial_info.adapter.as_deref().ok_or_else(|| {
            ApiError::BadRequest(
                "dial was sent, but this connector has no connection settings to replace"
                    .to_owned(),
            )
        })?;
        let parsed = Dial::parse(adapter, &dial)
            .map_err(|err| ApiError::BadRequest(format!("dial: {err}")))?;
        // SEC-14: settings that move the connector to another target are
        // tested with the credentials of THIS request only. A slot left out
        // would be resolved from the stored ref and sent to the new target,
        // so every slot the new settings read must be in the request.
        // Refused before the probe, hence before any lookup or connection.
        if dial_info.is_repoint_to(&parsed) {
            let has = |slot: connectors::SecretSlot| changes.iter().any(|c| c.slot == slot);
            if !slots_cover(
                credential_slots_read(adapter, &parsed),
                has(connectors::SecretSlot::Primary),
                has(connectors::SecretSlot::Secondary),
            ) {
                return Err(ApiError::Conflict(REPOINT_NEEDS_CREDENTIALS.to_owned()));
            }
        }
        candidate.dial = dial;
    }
    Ok(candidate)
}

/// Map a failed [`connectors::swap_secret_refs`] to the caller's response.
fn swap_error(id: &str, err: lakehouse_store::StoreError) -> ApiError {
    match err {
        lakehouse_store::StoreError::NotFound => {
            ApiError::NotFound(format!("Connector {id} not found"))
        }
        lakehouse_store::StoreError::Conflict => ApiError::Conflict(
            "the connector's credential changed since it was read; reload and retry".to_owned(),
        ),
        err => ApiError::from(err),
    }
}

/// Put `changes` in place all or nothing (ADR 0002 Addendum 4): the new
/// values are written aside, put in place with the files they replace
/// kept, and the refs of every slot whose kind changed are swapped in ONE
/// transaction. If that fails, the files go back exactly as they were, so
/// a pair can never be left half-changed.
///
/// # Errors
///
/// A store failure (400/503), or the swap's 404/409; nothing changed.
async fn replace_credentials(
    state: &AppState,
    id: &str,
    changes: &[SlotChange],
) -> Result<(), ApiError> {
    let swaps: Vec<connectors::SecretRefSwap<'_>> = changes
        .iter()
        .filter(|c| c.old_ref.as_deref() != Some(c.new_ref.as_str()))
        .map(|c| connectors::SecretRefSwap {
            slot: c.slot,
            expected_old: c.old_ref.as_deref(),
            new_ref: &c.new_ref,
        })
        .collect();
    publish_credentials(state, id, changes, async {
        if swaps.is_empty() {
            return Ok(());
        }
        connectors::swap_secret_refs(pool(state)?, id, &swaps)
            .await
            .map_err(|err| swap_error(id, err))
    })
    .await
}

/// Seal `token` as this connector's refresh-token credential (`SRC-12` part C):
/// the managed `…_token` file of the secondary slot, replacing whatever the slot
/// held. The one place a refresh token is written, for the sign-in callback, the
/// orchestrator's rotation report and a connection test that was rotated.
/// `current_secondary_ref` is what the slot names now (the swap's expected old
/// value); the slot is moved to the managed name when it named something else.
///
/// # Errors
///
/// As [`replace_credentials`]: a store failure (400/503, fixed texts) or a
/// 404/409 from the swap; nothing changed.
pub(super) async fn store_refresh_token(
    state: &AppState,
    id: &str,
    current_secondary_ref: Option<&str>,
    token: SecretValue,
) -> Result<(), ApiError> {
    let change = SlotChange {
        slot: connectors::SecretSlot::Secondary,
        new_ref: connectors::derive_secret_ref(
            id,
            connectors::CredentialSource::Managed,
            connectors::CredentialKind::Token,
        ),
        provided: Provided::Typed(token),
        old_ref: current_secondary_ref.map(str::to_owned),
    };
    replace_credentials(state, id, std::slice::from_ref(&change)).await
}

/// Probe `info` with the installation's address and `OAuth2` settings. The one
/// call the three routes that test a connector share.
async fn run_probe(
    state: &AppState,
    info: &ConnectorDialInfo,
    resolver: &dyn lakehouse_core::secret::DynSecretResolver,
) -> crate::connector_probe::Outcome {
    crate::connector_probe::probe_with(
        info,
        resolver,
        &state.config.connector_internal_hosts(),
        state.config.oauth_settings(),
        state.config.connector_tls_ca(),
    )
    .await
}

/// Store the refresh token a provider rotated during a probe, if it did
/// (`SRC-12` part C). The rotated token replaces one the provider has already
/// retired, so dropping it would sign the connector out; a failure here is an
/// error, not a log line.
///
/// # Errors
///
/// As [`store_refresh_token`].
async fn keep_rotated(
    state: &AppState,
    id: &str,
    rotated: Option<SecretValue>,
    current_secondary_ref: Option<&str>,
) -> Result<(), ApiError> {
    match rotated {
        Some(token) => store_refresh_token(state, id, current_secondary_ref, token).await,
        None => Ok(()),
    }
}

/// The 422 for a rotation whose candidate credential the source rejected.
///
/// `SRC-12` part C: the token request may have succeeded (and rotated the
/// refresh token) before the source rejected the candidate. The stored token is
/// retired either way, so the new one is kept, unless it came from the
/// candidate's own, unsaved, refresh token (a `Secondary` rotation). If keeping
/// it fails, that failure is returned instead: the connector is signed out and
/// the person must hear it.
async fn refused_rotation(
    state: &AppState,
    id: &str,
    slot: connectors::SecretSlot,
    current_secondary_ref: Option<&str>,
    rotated: Option<SecretValue>,
    message: String,
) -> ApiError {
    if slot == connectors::SecretSlot::Primary
        && let Err(err) = keep_rotated(state, id, rotated, current_secondary_ref).await
    {
        return err;
    }
    // The probe's own classified message is already safe to surface (see
    // `connector_probe`'s module doc comment: never raw upstream `Display`
    // text). 422: the candidate credential itself does not work.
    ApiError::Unprocessable(message)
}

/// Delete the managed refresh-token file named by `secondary_ref` (sign out).
/// An operator's or a secret manager's reference is left where it is. Holds the
/// store's change lock, like every other change to a credential file.
pub(super) async fn remove_refresh_token(state: &AppState, id: &str, secondary_ref: Option<&str>) {
    let _serialized = state.connector_secret_store.lock().await;
    remove_managed_credentials(state, id, secondary_ref, None).await;
}

/// The part of [`replace_credentials`] every credential change shares
/// (`SEC-14` extracts it so the ingest-spec re-point reuses it): write the
/// new values aside, put them in place keeping the files they replace, then
/// run `write` — the database write that makes the change real. If `write`
/// fails the files go back exactly as they were; if it succeeds the backups
/// are dropped and any managed file a slot no longer names is removed.
///
/// `write` is awaited only after the values are in place and while the
/// store's change lock is held, so it must not itself take that lock.
///
/// # Errors
///
/// A store failure (400/503) staging or publishing the values, or whatever
/// `write` returns; in every case nothing changed.
async fn publish_credentials<T>(
    state: &AppState,
    id: &str,
    changes: &[SlotChange],
    write: impl std::future::Future<Output = Result<T, ApiError>>,
) -> Result<T, ApiError> {
    let store = &state.connector_secret_store;
    let _serialized = store.lock().await;
    // A reference writes no file: only typed values are staged.
    let typed: Vec<(String, SecretValue)> = changes
        .iter()
        .filter_map(|c| {
            c.value_to_store()
                .map(|value| (c.new_ref.clone(), value.clone()))
        })
        .collect();
    let written = if typed.is_empty() {
        write.await?
    } else {
        let staged = store
            .stage(&typed)
            .await
            .map_err(|err| secret_store_error(&err))?;
        let published = staged
            .publish()
            .await
            .map_err(|err| secret_store_error(&err))?;
        let written = match write.await {
            Ok(written) => written,
            Err(err) => {
                published.rollback().await;
                return Err(err);
            }
        };
        published.commit().await;
        written
    };
    // A slot whose kind changed no longer names its old managed file —
    // unless that file is now the OTHER slot's (the two swapped kinds).
    for change in changes {
        let Some(old_ref) = change.old_ref.as_deref() else {
            continue;
        };
        if changes.iter().all(|c| c.new_ref != old_ref) {
            remove_managed_credentials(state, id, Some(old_ref), None).await;
        }
    }
    Ok(written)
}

/// `PUT /api/connectors/{id}/credential` — the user supplies credential
/// values, and the API stores them as this connector's managed credentials
/// (ADR 0002 Addendum 4). Also how an operator-provisioned connector
/// (`env:`/`file:`) is switched to a managed one.
///
/// # Probe first, like `rotate_secret`
///
/// The candidate values are tested BEFORE anything is written: the probe
/// runs against an in-memory copy of the connector whose changed slots name
/// the managed refs, resolved by a [`CandidateSecretResolver`] that answers
/// those refs from memory and delegates every other ref to the usual
/// allowlisted resolver. A credential the source rejects is refused (422)
/// and never stored — the connector keeps dialing with whatever it had.
///
/// # One deliberate difference from `rotate_secret`
///
/// `rotate_secret` refuses a connector type this build cannot probe,
/// because the credential it would swap to already exists somewhere and
/// can be verified later. Here the user holds the ONLY copy of the value;
/// refusing an unprobeable type (Kafka, SFTP, `MongoDB`, Oracle, …) would
/// make its credential impossible to set at all. So an unsupported probe
/// saves the value with `verified: false` and says so — never a fabricated
/// success. Oracle used to answer "supported, misconfigured" and so was
/// refused here; it now answers `supported: false` like the others
/// (`SRC-6` F3).
///
/// # Errors
///
/// 400 on a malformed body, no slot at all, or an unusable value; 404 if
/// `id` is unknown; 422 if the probe dialed and the source rejected the
/// credential; 409 if a slot's ref changed between this handler's read and
/// its write, or ([`REPOINT_NEEDS_CREDENTIALS`], `SEC-14`) if `dial` moves
/// the connector to another target without every credential slot it reads
/// in the same request; 503 if the credential store is not mounted; 500 as
/// every other route.
///
/// [`CandidateSecretResolver`]: crate::connector_secret_store::CandidateSecretResolver
pub async fn set_credential(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<SetCredentialResponse>> {
    let mut body: SetCredentialBody = parse_body(&body)?;
    if body.primary.is_none() && body.secondary.is_none() {
        return Err(ApiError::BadRequest(
            "at least one of primary/secondary is required".to_owned(),
        )
        .into());
    }

    let dial_info = connectors::get_connector_dial_info(pool(&state)?, &id).await?;
    let Some(dial_info) = dial_info else {
        return Err(ApiError::NotFound(format!("Connector {id} not found")).into());
    };

    let pending_dial = body.dial.take();
    let changes_dial = pending_dial.is_some();
    let tenant = connectors::connector_tenant_id(pool(&state)?, &id)
        .await?
        .map(|tenant| tenant.to_string());
    let mut changes = slot_changes_with(
        &id,
        &dial_info,
        body,
        CredentialPolicy::of(&state, tenant.as_deref()),
    )?;
    let candidate = candidate_dial_info(&dial_info, &changes, pending_dial)?;
    // `SEC-108`: a `PUT .../credential` carrying a new `dial` is an endpoint
    // change, so it gets the same address check as a spec save before any
    // credential is resolved or a probe dials it.
    if changes_dial {
        let Some(adapter) = candidate.adapter.as_deref() else {
            return Err(ApiError::BadRequest(
                "dial was sent, but this connector has no connection settings to replace"
                    .to_owned(),
            )
            .into());
        };
        let parsed = Dial::parse(adapter, &candidate.dial)
            .map_err(|err| ApiError::BadRequest(format!("dial: {err}")))?;
        check_dial_ssrf(
            &parsed,
            &state.config.connector_internal_hosts(),
            state.config.oauth_settings(),
        )
        .await?;
    }
    // After the re-point rule, so a refused change makes no call to the
    // secret manager (SEC-14): "refused before any lookup or connection".
    resolve_references(&state, &mut changes, "the credential was NOT saved").await?;
    let resolver = candidate_resolver(&state, &changes);
    let mut outcome = run_probe(&state, &candidate, &resolver).await;
    if outcome.supported && !outcome.ok {
        // `SRC-12` part C: as in `rotate_secret`, a refresh token the provider
        // rotated during a rejected test is kept, unless it came from a
        // refresh token this request was only proposing.
        let proposes_a_refresh_token = changes
            .iter()
            .any(|c| c.slot == connectors::SecretSlot::Secondary);
        if !proposes_a_refresh_token {
            let rotated = outcome.rotated_refresh_token.take();
            keep_rotated(
                &state,
                &id,
                rotated,
                dial_info.secret_ref_secondary.as_deref(),
            )
            .await?;
        }
        return Err(ApiError::Unprocessable(format!(
            "the credential was NOT saved: {}",
            outcome.message
        ))
        .into());
    }

    replace_credentials(&state, &id, &changes).await?;
    // `SRC-12` part C: the probe used a refresh token; a provider that rotates
    // them retired it, so the new one replaces it, in the slot as it is now.
    let secondary_now = changes
        .iter()
        .find(|c| c.slot == connectors::SecretSlot::Secondary)
        .map(|c| c.new_ref.as_str())
        .or(dial_info.secret_ref_secondary.as_deref());
    keep_rotated(
        &state,
        &id,
        outcome.rotated_refresh_token.take(),
        secondary_now,
    )
    .await?;

    let slots: Vec<connectors::SecretSlot> = changes.iter().map(|c| c.slot).collect();
    // Same audit convention as `rotate_secret`: successful mutations only,
    // best-effort; the slots, how each is held and whether they were
    // verified — never a value, and a reference only as
    // `credential_audit_details` says.
    let event = connector_audit_event(
        &principal,
        "connector.credential_set",
        &id,
        credential_audit_details(
            state.config.secret_manager.kind,
            &changes,
            outcome.supported,
        ),
        "executed",
    );
    audit_coverage::record_best_effort(&state, event).await;

    Ok(ApiJson(SetCredentialResponse {
        saved: true,
        slots,
        verified: outcome.supported,
        message: outcome.message,
    }))
}

/// `?schema=` query of [`discover`]. Required only for a `sql`/`cdc` adapter
/// connector — see `crate::connector_discover::discover`'s doc comment.
#[derive(Debug, Deserialize)]
pub struct DiscoverQuery {
    /// The schema to list tables/columns from. Bound as a query
    /// parameter into each driver's discovery SQL, never interpolated —
    /// see `crate::connector_discover`'s module doc comment for why that
    /// is this task's central property.
    schema: Option<String>,
}

/// List a connector's source tables and columns, for a `sql`/`cdc` adapter
/// connector against the `?schema=` query parameter.
///
/// `SRC-13`: this is NO LONGER A ROUTE (`POST /api/connectors/{id}/discover` and its
/// policy row were removed when the console moved to `discovery/{kind}`, which lists
/// every type and previews columns on demand). The handler stays only because the
/// assistant's `discover_source` tool (`routes::ai::tools::ingest`) calls it in-process
/// with a schema; moving that tool to the new listing is the AI team's change, since it
/// alters the tool's answer shape and `tests/fixtures/tool_schemas.json`. Do not mount it again.
///
/// Every other adapter (`files`/`rest`/
/// `sheets`) or a connector with no ingest-spec adapter set yet answers
/// with an honest `supported: false` — see
/// `crate::connector_discover`'s module doc comment for exactly what is
/// and is not implemented.
///
/// # Errors
///
/// 404 if `id` is unknown; 422 if the connector's dial is invalid, its
/// resolved host is SSRF-blocked, its credential cannot be resolved, or
/// the discovery connection/query itself fails; 503/500 as every other
/// connector route.
pub async fn discover(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<DiscoverQuery>,
) -> ApiResult<ApiJson<crate::connector_discover::DiscoverResult>> {
    let dial_info = connectors::get_connector_dial_info(pool(&state)?, &id).await?;
    let Some(dial_info) = dial_info else {
        return Err(ApiError::NotFound(format!("Connector {id} not found")).into());
    };
    let result = crate::connector_discover::discover(
        &dial_info,
        query.schema.as_deref(),
        state.connector_secret_resolver.as_ref(),
        &state.config.connector_internal_hosts(),
        state.config.connector_tls_ca(),
    )
    .await?;
    Ok(ApiJson(result))
}

/// `?force=true` on `DELETE /api/connectors/{id}` — see [`delete`]'s doc
/// comment for what this overrides and why it exists at all.
#[derive(Debug, Default, Deserialize)]
pub struct DeleteQuery {
    /// Delete the registry row even if CDC deprovisioning failed.
    #[serde(default)]
    force: bool,
}

/// Derive the [`ConnectorSlug`] a `PostgreSQL` CDC connector's replication
/// slot/publication would be named after, from the connector's own
/// registry `id`.
///
/// There is no separate "Debezium slug" column: ADR 0007 never grew
/// dynamic per-connector provisioning (see `lakehouse_store::cdc`'s module
/// doc comment — "Callers"), so `connector.id`
/// (`connectors::slug_id`'s output, e.g. `"conn-orders-pg-abc123"`) is the
/// only identifier a real connector has, and it already uses exactly the
/// charset a slug needs MINUS the separator: lowercase ASCII alphanumerics
/// and `-`. Converting `-` to `_` maps it onto [`ConnectorSlug`]'s
/// allowed shape (`^[a-z0-9][a-z0-9_]{0,62}$`) losslessly and
/// deterministically — the same `id` always produces the same slug, so
/// deprovisioning a connector always targets the slot/publication that
/// connector's own id would have named if/when a real provisioning flow
/// existed to create them.
fn connector_slug_for_id(id: &str) -> Result<ConnectorSlug, ApiError> {
    ConnectorSlug::new(&id.replace('-', "_")).map_err(|err| {
        // `connector.id` is always `slug_id`-generated (see that
        // function's doc comment), so this should be unreachable in
        // practice; if it ever isn't, this is a 500 (a data-shape problem
        // this deployment has, not something the caller did wrong), not a
        // silent skip of deprovisioning.
        ApiError::Internal(format!(
            "connector id {id:?} does not map to a valid CDC slug: {err}"
        ))
    })
}

/// Decide WHETHER `id`'s connector should have a `Postgres` replication
/// slot/publication dropped at all, and if so, do it. This is the single
/// place that rule lives (WS3 plan review X4): [`delete`] calls this
/// unconditionally and carries no
/// `kind`-based condition of its own, so there is exactly one encoding of
/// the rule to keep correct, rather than two that could drift apart.
///
/// - `adapter = "cdc"` — the slot/publication names come from
///   `dial.slotName`/`dial.publicationName`, with **no fallback**:
///   [`lakehouse_store::ingest_spec::CdcDial`] requires both fields, so a
///   `cdc` connector always names its own slot/publication rather than one
///   guessed from its registry `id`.
/// - `adapter` is `sql` | `files` | `rest` | `sheets` — returns `Ok(None)`
///   (nothing to deprovision) unconditionally. These adapters never had a
///   replication slot to begin with, so deleting one of these connectors
///   must not attempt to drop a slot/publication merely because its `kind`
///   string happens to say "`PostgreSQL`" — the exact defect this task
///   fixes.
/// - `adapter IS NULL` **and** `kind` names Postgres — three-way rule
///   (`SEC-86`):
///   - a legacy-shaped host (`<user>@<host>:<port>/<database>`) is a
///     pre-`0033` row: it deprovisions with the pre-WS3 slug-derived
///     names, unchanged from before this task;
///   - a non-legacy host with an empty dial (`NULL` or `{}`) is a
///     connector this build created and never configured: no slot can
///     exist, so it returns `Ok(None)` and nothing is dialled;
///   - a non-legacy host with a non-empty dial is a data-integrity
///     problem, refused fail-closed.
///
///   Bounded EXACTLY to `adapter IS NULL`: the `Some(_)` arm above
///   always matches first once any connector has an `adapter` at all
///   (`sql` included).
/// - `adapter IS NULL` and `kind` does not name Postgres — `Ok(None)`.
///
/// `Ok(None)` means "there was nothing to deprovision"; [`delete`] treats
/// that exactly like a successful deprovision and proceeds to delete the
/// row.
///
/// # Errors
///
/// 500 with fixed text (never upstream error text): a `cdc` dial that does
/// not parse or names no slot/publication, a Postgres row whose host is
/// neither legacy-shaped nor backed by an empty dial, or an id that does not
/// map to a CDC slug — all data-integrity refusals. 409/500 as
/// [`deprovision_with_names`] itself returns for a refused clean-up dial or
/// a failed drop.
async fn deprovision_postgres_connector(
    state: &AppState,
    id: &str,
    dial_info: &ConnectorDialInfo,
    others: &[(String, connector_deprovision::CaptureNames)],
) -> Result<Option<Deprovisioned>, ApiError> {
    match dial_info.adapter.as_deref() {
        Some("cdc") => {
            let dial = Dial::parse("cdc", &dial_info.dial).map_err(|err| {
                // `AGENTS.md`'s known-gap note forbids adding another
                // `ApiError::Internal` that
                // carries upstream error text, so the parse failure is
                // logged server-side and the response gets fixed text only.
                // Failing closed here is still correct: a row marked
                // `adapter = 'cdc'` whose `dial` will not parse is a
                // data-integrity problem, not something to silently skip.
                tracing::error!(
                    connector_id = %id,
                    error = %err,
                    "adapter=cdc connector's dial column does not parse as a CDC dial; \
                     deprovisioning cannot determine its slot/publication names"
                );
                ApiError::Internal(format!(
                    "connector {id} is registered with adapter=cdc but its stored dial does not \
                     parse as a CDC dial; see the server log for the parse error"
                ))
            })?;
            // `SRC-4` slice 5: a `MongoDB` change stream keeps no server-side object
            // for this connector (the resume token lives in `Kafka Connect`'s offsets),
            // so there is nothing to drop; the worker's connector and the password file
            // are removed by the delete route, as for every change-capture connector.
            if dial.as_cdc_mongo().is_some() {
                return Ok(None);
            }
            let Some(cdc) = dial.as_cdc() else {
                // Unreachable in practice (`Dial::parse("cdc", ..)` only
                // ever returns `Dial::Cdc`), but matched honestly rather
                // than with `unwrap`/`expect` — see the parse arm above for
                // why the response carries fixed text.
                tracing::error!(
                    connector_id = %id,
                    "Dial::parse(\"cdc\", ..) returned a non-Cdc variant"
                );
                return Err(ApiError::Internal(format!(
                    "connector {id} is registered with adapter=cdc but its parsed dial is not a \
                     CDC dial"
                )));
            };
            // Replication slots and publications are Postgres objects.
            // A MySQL (binlog) or SQL Server (per-table CDC) source keeps
            // no server-side state for this connector to drop.
            if cdc.driver != SqlDriver::Postgres {
                return Ok(None);
            }
            // `Dial::parse` requires both names for PostgreSQL; a row without
            // them is a data-integrity problem, refused with fixed text.
            let (Some(slot_name), Some(publication_name)) =
                (cdc.slot_name.as_deref(), cdc.publication_name.as_deref())
            else {
                tracing::error!(
                    connector_id = %id,
                    "a PostgreSQL change-capture dial has no slot or publication name"
                );
                return Err(ApiError::Internal(format!(
                    "connector {id} is a PostgreSQL change-capture connector whose stored dial \
                     has no slot or publication name"
                )));
            };
            // The wizard stores `host` as a bare hostname; user, port and
            // database live only in `dial` (same as `connector_probe`).
            let target = PgHost {
                host: cdc.host.clone(),
                port: cdc.port,
                user: cdc.user.clone(),
                database: cdc.database.clone(),
            };
            deprovision_with_names(
                state,
                id,
                dial_info,
                &target,
                (slot_name, publication_name),
                others,
            )
            .await
            .map(Some)
        }
        None if dial_info.kind.to_lowercase().contains("postgres") => {
            // A pre-WS3 row: its only record of the target is the legacy
            // `<user>@<host>:<port>/<database>` host string.
            let Some(parsed) = connector_probe::parse_postgres_host(&dial_info.host) else {
                // `SEC-86`: a connector this build created holds its host in
                // the non-legacy shape and is only ever handed a slot by a
                // saved `cdc` dial, so a non-legacy host with an empty dial
                // is a connector that was never configured — no slot can
                // exist, and there is nothing to deprovision. Only a
                // non-empty dial on such a row is a data-integrity problem,
                // refused fail-closed below.
                if dial_info.dial.is_null() || dial_info.dial == serde_json::json!({}) {
                    tracing::info!(
                        connector_id = %id,
                        "deleting a connector that was never configured (SEC-86): its host is \
                         not in the legacy shape and its dial is empty, so no slot can exist \
                         and nothing is dialled"
                    );
                    return Ok(None);
                }
                return Err(ApiError::Internal(format!(
                    "connector {id} is registered as PostgreSQL but its host is not shaped \
                     \"<user>@<host>:<port>/<database>\", so CDC deprovisioning cannot even \
                     attempt to dial it"
                )));
            };
            let slug = connector_slug_for_id(id)?;
            let target = PgHost {
                host: parsed.host.to_owned(),
                port: parsed.port,
                user: parsed.user.to_owned(),
                database: parsed.database.to_owned(),
            };
            deprovision_with_names(
                state,
                id,
                dial_info,
                &target,
                (&format!("{slug}_slot"), &format!("{slug}_pub")),
                others,
            )
            .await
            .map(Some)
        }
        // `sql` | `files` | `rest` | `sheets` never had a replication slot
        // (the `Some(_)` half of this arm), and `adapter IS NULL` with a
        // non-Postgres `kind` never did either (the `None` half, falling
        // through from the guarded arm above) — both are "nothing to
        // deprovision" (WS3 plan review X4).
        Some(_) | None => Ok(None),
    }
}

/// Where a Postgres CDC source lives, resolved by
/// [`deprovision_postgres_connector`] from whichever record the connector
/// has: its parsed `dial` (every connector this build creates) or the
/// legacy host string (a pre-WS3 row).
struct PgHost {
    host: String,
    port: u16,
    user: String,
    database: String,
}

/// The shared body behind every [`deprovision_postgres_connector`] arm that
/// actually attempts a drop: resolve `dial_info`'s credential through the
/// same allowlisted resolver [`crate::connector_probe::probe`] uses for
/// `POST /api/connectors/{id}/test`, then drop
/// `slot_name`/`publication_name` on `target`.
async fn deprovision_with_names(
    state: &AppState,
    id: &str,
    dial_info: &ConnectorDialInfo,
    target: &PgHost,
    (slot_name, publication_name): (&str, &str),
    others: &[(String, connector_deprovision::CaptureNames)],
) -> Result<Deprovisioned, ApiError> {
    // SRC-51 (QA LH-SRC-4, 2026-11-27): never drop a slot or publication that
    // another registered connector on the same source still names.
    let own = connector_deprovision::CaptureNames {
        host: target.host.clone(),
        port: target.port,
        database: target.database.clone(),
        slot: slot_name.to_owned(),
        publication: publication_name.to_owned(),
    };
    let plan = connector_deprovision::plan_drops(&own, others);
    if let Some(other) = &plan.slot_kept_for {
        tracing::info!(connector_id = %id, slot = %slot_name, kept_for = %other,
            "keeping a replication slot another connector still uses");
    }
    if let Some(other) = &plan.publication_kept_for {
        tracing::info!(connector_id = %id, publication = %publication_name, kept_for = %other,
            "keeping a publication another connector still uses");
    }
    if !plan.drop_slot && !plan.drop_publication {
        // Nothing left to drop: the source is not dialled, so an unreachable
        // source cannot block this delete either.
        return Ok(Deprovisioned {
            publication: connector_deprovision::DropOutcome::Kept,
            slot: connector_deprovision::DropOutcome::Kept,
        });
    }
    // SEC-15: the clean-up dials the host a caller registered, so it gets the
    // same address check as a connection test, BEFORE the credential is
    // resolved, and dials the address the check approved. A refused target
    // is never dialled (feature page decision 7); `delete` turns the refusal
    // into a fixed 409, and `?force=true` removes the row without dialling.
    let approved = connector_probe::resolve_checked(
        &target.host,
        target.port,
        &state.config.connector_internal_hosts(),
    )
    .await
    .map_err(|message| {
        ApiError::Conflict(format!("the source database was not contacted: {message}"))
    })?;
    let password = state
        .connector_secret_resolver
        .resolve_dyn(&dial_info.secret_ref)
        .await
        .map_err(|err| {
            // The resolver's text is for the log, not the response.
            tracing::warn!(connector_id = %id, error = %err, "could not resolve a connector's credential to deprovision its CDC slot");
            ApiError::Internal(format!(
                "could not resolve connector {id}'s credential to deprovision its CDC slot"
            ))
        })?;
    let pg_target = PgTarget {
        host: approved.primary_host(),
        port: approved.primary().port(),
        user: target.user.clone(),
        password,
        database: target.database.clone(),
    };
    connector_deprovision::drop_planned(
        &pg_target,
        plan.drop_slot.then_some(slot_name),
        plan.drop_publication.then_some(publication_name),
        state.config.connector_tls_ca(),
    )
    .await
    .map_err(|err| {
        // SEC-15: `sqlx`'s own text stays in the log; the response gets
        // `DeprovisionError::summary`.
        tracing::warn!(connector_id = %id, error = %err, "CDC deprovisioning failed");
        ApiError::Internal(deprovision_error_message(
            id,
            slot_name,
            publication_name,
            &err,
        ))
    })
}

/// The slot and publication names every other registered `PostgreSQL`
/// change-capture connector uses (`SRC-51`).
///
/// A dial that parses always holds both names: `Dial::parse` refuses a
/// `PostgreSQL` change-capture dial without `slotName` or `publicationName`
/// (`lakehouse-store` `ingest_spec.rs`, `postgres_dial_refusal`), so the two
/// `?` below never skip one name of a pair. A connector whose dial does not
/// parse is skipped: it cannot be captured from (the same parse refuses it),
/// and its own delete reports the data problem.
async fn other_capture_names(
    state: &AppState,
    id: &str,
) -> Result<Vec<(String, connector_deprovision::CaptureNames)>, ApiError> {
    let all = connectors::list_ingestible_connectors(pool(state)?).await?;
    Ok(all
        .into_iter()
        .filter(|c| c.id != id && c.adapter == "cdc")
        .filter_map(|c| {
            let dial = Dial::parse("cdc", &c.dial).ok()?;
            let cdc = dial.as_cdc()?;
            if cdc.driver != SqlDriver::Postgres {
                return None;
            }
            Some((
                c.id,
                connector_deprovision::CaptureNames {
                    host: cdc.host.clone(),
                    port: cdc.port,
                    database: cdc.database.clone(),
                    slot: cdc.slot_name.clone()?,
                    publication: cdc.publication_name.clone()?,
                },
            ))
        })
        .collect())
}

/// Render a [`DeprovisionError`] into text safe to put in a 409/500 body or
/// a log line — never the credential [`deprovision_with_names`] resolved,
/// and (`SEC-15`) never the error's own `Display`, which carries `sqlx`'s
/// text: only the slot/publication names and
/// [`DeprovisionError::summary`]'s fixed sentence.
fn deprovision_error_message(
    id: &str,
    slot_name: &str,
    publication_name: &str,
    err: &DeprovisionError,
) -> String {
    format!(
        "deprovisioning connector {id}'s CDC replication slot ({slot_name:?}) and publication \
         ({publication_name:?}) failed: {}",
        err.summary()
    )
}

/// `SRC-4` slice 2 (S2-e): remove a change-capture connector from Kafka Connect
/// before its slot is dropped (the slot cannot be dropped while the worker reads
/// it). With `force` a worker that cannot do it is logged and the delete goes on.
///
/// # Errors
///
/// 409 with a fixed text when Kafka Connect did not remove it and `force` is not
/// set.
async fn remove_connect_connector(state: &AppState, id: &str, force: bool) -> Result<(), ApiError> {
    let Err(err) = crate::cdc_lifecycle::remove_from_connect(state, id).await else {
        return Ok(());
    };
    if force {
        tracing::error!(
            connector_id = %id,
            error = %err,
            "force-deleting connector despite Kafka Connect not removing its connector: \
             it may keep reading the source until removed by hand"
        );
        return Ok(());
    }
    // SRC-4 S2 review BLOCKER-1 (principle 4, SEC-11): Kafka Connect's error text is
    // logged for the operator and never put in the response body.
    tracing::error!(
        connector_id = %id,
        error = %err,
        "Kafka Connect did not remove the change-capture connector; delete refused"
    );
    Err(ApiError::Conflict(format!(
        "connector {id} was NOT deleted: Kafka Connect did not remove its \
         change-capture connector; the registry row is kept so the \
         connector stays visible. Retry once Kafka Connect is reachable, or pass \
         ?force=true to delete the row anyway (the connector will then have to be \
         removed from Kafka Connect by hand)."
    )))
}

/// `DELETE /api/connectors/{id}` — remove a connector registration.
///
/// # CDC deprovisioning happens FIRST, decided by `adapter` not `kind`
///
/// This calls [`deprovision_postgres_connector`] unconditionally, BEFORE
/// removing the registry row — that function is the single place deciding
/// whether there is anything to drop at all (WS3 plan review X4: an
/// `adapter = "cdc"` connector, or the bounded `adapter IS NULL` Postgres
/// case — a legacy-shaped host deprovisions, a non-legacy host with an
/// empty dial has nothing to drop (`SEC-86`), and a non-legacy host with
/// a non-empty dial is refused; never a `sql`/`files`/`rest`/`sheets`
/// connector, however its `kind` string reads). This fixes the exact gap
/// `lakehouse_store::connectors::delete_connector` used to describe:
/// silently deleting the row while the slot survived left it pinning WAL on
/// the customer's source database until disk filled, forever, with nothing
/// in the registry to show it. Deprovisioning is idempotent (an
/// already-absent slot/publication is success), so a connector that was
/// never fully provisioned, or was already cleaned up by a previous
/// attempt, still deletes cleanly.
///
/// - Deprovision succeeds, or there was nothing to deprovision -> the row
///   is deleted -> 204, same as before.
/// - Deprovision fails and `?force` is absent/false -> the row is KEPT and
///   this returns 409, naming the slot/publication in the message. This is
///   deliberate: the whole point is that an orphaned slot must stay
///   visible (as a connector row still in the registry) rather than
///   vanish along with the only record that it needs cleaning up.
/// - Deprovision fails and `?force=true` is given -> the row is deleted
///   anyway (204) and a `tracing::error!` names the slot, publication, and
///   host as a deliberately loud, greppable record of the orphan this
///   just created. `force` exists because a connector can end up pointing
///   at a decommissioned or now-unreachable host — deprovisioning can
///   never succeed there, and an operator who already knows that needs a
///   way to remove the row anyway rather than being stuck forever.
///
/// # The clean-up goes through the address check (`SEC-15`)
///
/// The clean-up dials the host the connector was registered with, so it runs
/// [`connector_probe::resolve_checked`] first and dials the address that
/// approved (feature page decision 7). A target the check refuses (an
/// internal address while the block is on, or a name that does not resolve)
/// is never dialled: without `force` the delete is a 409 carrying the fixed
/// refusal, with `?force=true` the row is removed and nothing is dialled.
/// The 409 text is a fixed sentence either way, never driver text.
///
/// # Pipelines that read from the connector block the delete
///
/// Checked first, before any deprovisioning: while a pipeline still names
/// this connector the delete is a 409 listing them, `force` or not.
///
/// # Errors
///
/// 401 if no principal is present (see [`create`]'s doc comment on why
/// this is `Option`, not a bare `Extension`); 404 if `id` is unknown; 409
/// if a pipeline still reads from it, or if CDC deprovisioning failed and
/// `force` was not given; 503/500 as above.
pub async fn delete(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
    Query(query): Query<DeleteQuery>,
) -> ApiResult<StatusCode> {
    let Some(Extension(principal)) = principal else {
        return Err(ApiError::unauthorized().into());
    };
    let dial_info = connectors::get_connector_dial_info(pool(&state)?, &id).await?;
    let Some(dial_info) = dial_info else {
        return Err(ApiError::NotFound(format!("Connector {id} not found")).into());
    };

    // Before anything irreversible: a pipeline still reading from this
    // connector would be left pointing at nothing (no foreign key guards
    // `pipeline_definition.connector_id`). `force` does not override this
    // — it exists for an unreachable CDC source, not for orphaning
    // pipelines.
    let dependents = connectors::dependent_pipelines(pool(&state)?, &id).await?;
    if !dependents.is_empty() {
        let names = dependents
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(ApiError::Conflict(format!(
            "connector {id} was NOT deleted: {} pipeline(s) still read from it ({names}). \
             Delete those pipelines or point them at another connector first.",
            dependents.len()
        ))
        .into());
    }

    // `SRC-4` slice 2 (S2-e): the worker's connector goes first, because the
    // slot cannot be dropped while the worker reads it.
    if dial_info.adapter.as_deref() == Some("cdc") {
        remove_connect_connector(&state, &id, query.force).await?;
    }

    let others = other_capture_names(&state, &id).await?;
    if let Err(err) = deprovision_postgres_connector(&state, &id, &dial_info, &others).await {
        if query.force {
            let slug = connector_slug_for_id(&id).ok();
            tracing::error!(
                connector_id = %id,
                slot = %slug.as_ref().map_or_else(|| "<unknown>".to_owned(), |s| format!("{s}_slot")),
                publication = %slug.as_ref().map_or_else(|| "<unknown>".to_owned(), |s| format!("{s}_pub")),
                host = %dial_info.host,
                error = %err,
                "force-deleting connector despite failed CDC deprovision: the replication \
                 slot/publication above may still exist on the source database and will \
                 keep pinning WAL until cleaned up manually"
            );
        } else {
            let slug_hint = connector_slug_for_id(&id).map_or_else(
                |_| "its CDC slot/publication".to_owned(),
                |s| format!("slot {s}_slot / publication {s}_pub"),
            );
            // SEC-15: `err` is a fixed sentence (a refusal of the target by
            // the address check, or a classified failure), never driver text.
            return Err(ApiError::Conflict(format!(
                "connector {id} was NOT deleted: dropping {slug_hint} did not complete ({err}); \
                 the registry row is kept deliberately so this orphaned slot stays visible \
                 instead of silently pinning WAL on the source database forever. Retry once the \
                 source is reachable, or pass ?force=true to delete the row anyway (the \
                 slot/publication will then have to be cleaned up manually)."
            ))
            .into());
        }
    }

    let deleted = connectors::delete_connector(pool(&state)?, &id).await?;
    if !deleted {
        return Err(ApiError::NotFound(format!("Connector {id} not found")).into());
    }
    if dial_info.adapter.as_deref() == Some("cdc") {
        // The password file is memory only and the row is gone: remove it now.
        crate::cdc_lifecycle::remove_secret(&state, &id);
    }
    // `SRC-12` part C, decision 8: an OAuth connector's refresh token is told
    // to the provider before the file goes. Best effort: the connector is gone
    // either way, and the audit event records what happened. The console says
    // beforehand whether the provider can be told (`GET .../oauth`).
    let revocation = super::connector_oauth::revoke_stored_token(&state, &dial_info).await;
    // ADR 0002 Addendum 4: a managed credential belongs to this connector
    // alone, so it goes with it. An operator's env/file credential is left
    // exactly where the operator put it.
    remove_managed_credentials(
        &state,
        &id,
        Some(&dial_info.secret_ref),
        dial_info.secret_ref_secondary.as_deref(),
    )
    .await;
    // Also every other name a managed credential of this connector could
    // have: a credential change that raced this delete may have written
    // one after the refs above were read. Every managed name is derived
    // from the id and a kind, so this list is complete.
    for kind in connectors::CredentialKind::ALL {
        let secret_ref =
            connectors::derive_secret_ref(&id, connectors::CredentialSource::Managed, kind);
        remove_managed_credentials(&state, &id, Some(&secret_ref), None).await;
    }
    // WS5 item D3: best-effort, after the row is already gone — a failed
    // audit write here must never resurrect the 404/409 branches above or
    // undo a delete that already succeeded.
    let delete_details = if revocation == super::connector_oauth::Revocation::NotApplicable {
        json!({})
    } else {
        json!({ "oauthRevocation": revocation })
    };
    let event = connector_audit_event(
        &principal,
        "connector.delete",
        &id,
        delete_details,
        "executed",
    );
    audit_coverage::record_best_effort(&state, event).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Body for `PUT /api/connectors/{id}/tenant`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignTenantBody {
    tenant_id: Uuid,
}

/// `PUT /api/connectors/{id}/tenant` — assign (or reassign) a connector to
/// a tenant.
///
/// # Why a distinct route, not a field on `POST`/an update body
///
/// A connector's tenant is a governance decision (who is allowed to see
/// and manage this row), made independently of whoever defined its dial
/// config, and worth its own explicit audit trail entry rather than being
/// folded into an unrelated create/update diff.
///
/// # Why this exists at all
///
/// `0042_tenant_provisioning.sql` backfills `tenant_id` on only the two
/// connector rows `0022_prune_connector_seed.sql` seeds — every connector a
/// real deployment creates afterward starts `tenant_id = NULL` and is
/// invisible to `GET /api/connectors`'s tenant-scoped read until
/// assigned. This route is how an operator closes that gap, rather than
/// leaving it disclosed only in a migration comment nobody reading the API
/// ever sees.
///
/// # Errors
///
/// 404 if either the connector id or the tenant id does not exist — the
/// same status for both, deliberately: this route must not become a
/// discovery oracle for which tenant ids exist (mirrors `tenant_scope::
/// resolve`'s own 404-not-403 rule). 400 for a malformed body. 503 if no
/// pool is configured; 500 on any other database failure.
pub async fn assign_connector_tenant(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let AssignTenantBody { tenant_id } = parse_body(&body)?;
    let pool = pool(&state)?;
    if !lakehouse_store::identity::tenant_exists(pool, tenant_id).await? {
        return Err(ApiError::NotFound("tenant not found".to_owned()).into());
    }
    connectors::assign_tenant(pool, &id, tenant_id)
        .await
        .map_err(|err| match err {
            lakehouse_store::StoreError::NotFound => {
                ApiError::NotFound(format!("Connector {id} not found"))
            }
            other => other.into(),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/connectors/{id}/ingest-spec` — a connector's ingest
/// configuration.
///
/// Gated on `ingest:read`, not `connector:manage` — see `policy.rs`'s
/// `POLICY_TABLE` entry and `0033_connector_ingest_spec.sql`'s header
/// comment for why: a read-only caller (e.g. Phase G's ingest service
/// identity) must never be handed PUT-level `connector:manage` just to
/// read a `dial`.
///
/// # Errors
///
/// 404 if `id` is unknown; 503/500 as above.
pub async fn ingest_spec_get(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<IngestSpecResponse>> {
    let spec = connectors::get_ingest_spec(pool(&state)?, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    ingest_spec_response(&state, &id, spec).await
}

/// The answer to a read or a save of a connector's ingest spec: the spec with
/// `nextRunAt`, which is `null` while the connector is paused (`SRC-75` D6).
///
/// # Errors
///
/// 503/500 as the store reports, reading whether the connector is paused.
async fn ingest_spec_response(
    state: &AppState,
    id: &str,
    spec: connectors::IngestSpec,
) -> ApiResult<ApiJson<IngestSpecResponse>> {
    // An id that is gone by now reads as not paused: the spec was just read
    // or written, so the connector's own 404 is not this read's to give.
    let paused = schema_change::is_paused(pool(state)?, id)
        .await?
        .unwrap_or(false);
    Ok(ApiJson(IngestSpecResponse::new(
        spec,
        time::OffsetDateTime::now_utc(),
        paused,
    )))
}

/// A connector's ingest spec as the console reads it: the stored spec plus
/// when its schedule next fires. Mirrors `IngestSpec` in
/// `contracts/connectors.ts`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestSpecResponse {
    #[serde(flatten)]
    spec: connectors::IngestSpec,
    /// The next time the schedule sensor launches this connector (UTC,
    /// [`crate::next_run::next_run_at`]); `null` with no schedule, for
    /// `cdc`, which streams on its own, and while the connector is paused,
    /// because the schedule sensor skips a paused connector (`is_due`;
    /// `SRC-75` D6, QA `LH-SRC-3-09` finding 3).
    #[serde(with = "time::serde::rfc3339::option")]
    next_run_at: Option<time::OffsetDateTime>,
}

impl IngestSpecResponse {
    fn new(spec: connectors::IngestSpec, now: time::OffsetDateTime, paused: bool) -> Self {
        let next_run_at = spec
            .schedule_cron
            .as_deref()
            .filter(|_| !paused && spec.adapter.as_deref() != Some("cdc"))
            .and_then(|cron| crate::next_run::next_run_at(cron, now));
        Self { spec, next_run_at }
    }
}

/// The `PUT /api/connectors/{id}/ingest-spec` body. Mirrors
/// `IngestSpecInput` in `contracts/connectors.ts`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestSpecBody {
    adapter: String,
    ingest_mode: String,
    #[serde(default)]
    dial: serde_json::Value,
    #[serde(default)]
    source_objects: serde_json::Value,
    #[serde(default)]
    schedule_cron: Option<String>,
    /// The connector's credentials, sent again when this save changes where
    /// it points (`SEC-14`). Absent for any other save.
    #[serde(default)]
    credential: Option<IngestCredentialBody>,
}

/// `credential` on the `PUT /api/connectors/{id}/ingest-spec` body: the
/// same slots as `PUT .../credential` (without a `dial`, which is the spec
/// itself). Write-only values, never echoed back.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngestCredentialBody {
    #[serde(default)]
    primary: Option<CredentialSlotBody>,
    #[serde(default)]
    secondary: Option<CredentialSlotBody>,
}

/// A second, non-authoritative SSRF check on `dial`'s host, run at
/// `PUT .../ingest-spec` SAVE time, on a `PUT .../credential` that carries a
/// new `dial`, and before a load launches — see [`ingest_spec_put`]'s doc
/// comment for why this can only ever be advisory and what stays
/// authoritative.
///
/// Checks `sql`/`cdc` (`dial.host`/`dial.port` directly), `files` (only
/// when `dial.endpoint` is set — a `files` dial with no endpoint override
/// has no caller-supplied host to check), `rest` (`dial.baseUrl`,
/// parsed the same way [`connector_probe::probe_s3`] parses an S3
/// endpoint), `kafka` (every bootstrap server in every comma-separated
/// entry, including bracketed and bare IPv6 — `SEC-108`, QA
/// `LH-SEC-15-07`) and `saas` (the vendor table's API and token addresses,
/// built from `dial.account`) against
/// [`connector_probe::resolve_checked`], gated the SAME way
/// [`connector_probe::probe`] already is by
/// `&state.config.connector_internal_hosts()`. Never checks
/// `sheets`: its dial names a spreadsheet id, not a caller-chosen host —
/// every `sheets` connector targets Google's own fixed hosts.
///
/// # Errors
///
/// Returns `ApiError::BadRequest` with the fixed message
/// [`connector_probe::resolve_checked`] produces for `POST .../test`
/// ([`connector_probe::INTERNAL_ADDRESS_REFUSED`], which names no address or
/// setting: `SEC-15`, `SEC-99`) if a checked host resolves to a
/// private/internal address that `internal_hosts` does not permit, or does
/// not resolve. A malformed stored bootstrap list is refused with
/// [`dial_refusal`]'s fixed sentence rather than skipped.
async fn check_dial_ssrf(
    dial: &Dial,
    internal_hosts: &crate::internal_hosts::InternalHosts,
    oauth: crate::connector_oauth::OAuthSettings,
) -> Result<(), ApiError> {
    // `SRC-3` AD2: a `saas` dial dials the API host and the token host the
    // vendor table builds from `account`; both are checked, since they can
    // differ (a vendor's sign-in service is not its API).
    let saas_urls: Vec<String> = match dial {
        Dial::Saas(saas) => saas_dialled_urls(saas, oauth),
        _ => Vec::new(),
    };
    let kafka_endpoints: Vec<(String, u16)> = match dial {
        Dial::Kafka(kafka) => lakehouse_store::ingest_spec::kafka_bootstrap_host_ports(
            "kafka",
            &kafka.bootstrap_servers,
        )
        .map_err(|err| dial_refusal(&err))?,
        _ => Vec::new(),
    };
    let host_port: Option<(&str, u16)> = match dial {
        Dial::Sql(sql) => Some((sql.host.as_str(), sql.port)),
        Dial::Cdc(cdc) => Some((cdc.host.as_str(), cdc.port)),
        Dial::Files(files) => files
            .endpoint
            .as_deref()
            .and_then(connector_probe::parse_endpoint_host_port),
        Dial::Rest(rest) => connector_probe::parse_endpoint_host_port(&rest.base_url),
        // Tier 2 adapters (`mongodb`/`sftp`): the authoritative SSRF check
        // runs in Dagster (`ssrf_guard_mongo.py` / `ssrf_guard_sftp.py`)
        // at dial time, not in this save-time pre-check; this function
        // only fails fast on the common case (a caller pastes an
        // obviously-internal host for a `sql`/`cdc`/`files`/`rest`
        // connector and finds out immediately, at save time). `kafka` IS
        // checked here, every bootstrap server, because the wizard saves
        // it and the orchestrator dials it (`SEC-108`). `sheets` names a
        // spreadsheet id, not a caller-chosen host.
        // `SRC-4` S5-b: a `MongoDB` change-capture dial has a `hosts` list (one entry), checked
        // below, so it has no single `host_port`.
        Dial::Sheets(_)
        | Dial::Mongo(_)
        | Dial::CdcMongo(_)
        | Dial::Kafka(_)
        | Dial::Sftp(_)
        | Dial::Saas(_) => None,
    };
    // `SEC-108` (QA `LH-SEC-15-07`): every Kafka bootstrap broker is a
    // caller-supplied dial target, so every one goes through the same
    // `resolve_checked` guard as a REST or database dial, before the save or
    // the load.
    for (host, port) in &kafka_endpoints {
        connector_probe::resolve_checked(host, *port, internal_hosts)
            .await
            .map(|_approved| ())
            .map_err(ApiError::BadRequest)?;
    }
    // `SRC-4` S5-b: every entry of `hosts` is checked (`Dial::parse` allows exactly one, review
    // BLOCKER 1). `Dial::parse` has already refused an entry that is not `host:port` with a
    // numeric port, but a check that skips what it cannot read fails open (review
    // SHOULD-FIX 2), so such a seed is refused here with a fixed sentence.
    if let Dial::CdcMongo(mongo) = dial {
        for seed in &mongo.hosts {
            let Some((host, port)) = seed
                .rsplit_once(':')
                .and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?)))
            else {
                return Err(ApiError::BadRequest(
                    "a MongoDB change-capture host must be written host:port".to_owned(),
                ));
            };
            connector_probe::resolve_checked(host, port, internal_hosts)
                .await
                .map(|_approved| ())
                .map_err(ApiError::BadRequest)?;
        }
    }
    for url in &saas_urls {
        if let Some((host, port)) = connector_probe::parse_endpoint_host_port(url) {
            connector_probe::resolve_checked(host, port, internal_hosts)
                .await
                .map(|_approved| ())
                .map_err(ApiError::BadRequest)?;
        }
    }
    let Some((host, port)) = host_port else {
        return Ok(());
    };
    // The approved address is dropped on purpose: this is the advisory
    // save-time check, and nothing is dialled here.
    connector_probe::resolve_checked(host, port, internal_hosts)
        .await
        .map(|_approved| ())
        .map_err(ApiError::BadRequest)
}

/// The addresses a `saas` dial makes the product dial: the vendor's API base
/// and token endpoint, built from the vendor table and the account
/// (`SRC-3` AD2). Empty for a dial whose vendor or account no longer
/// validates ([`Dial::parse`] has refused both before this runs).
fn saas_dialled_urls(
    saas: &lakehouse_store::ingest_spec::SaasDial,
    oauth: crate::connector_oauth::OAuthSettings,
) -> Vec<String> {
    use lakehouse_store::saas_vendors::{SaasVendor, vendor};
    let Some(vendor) = vendor(&saas.vendor) else {
        return Vec::new();
    };
    let Ok(parts) = vendor.validate_account(&saas.account) else {
        return Vec::new();
    };
    // Slice 2 review SHOULD-FIX 5: the gate-only mock origin (a no-op unless the
    // gate-only switch is on), so the save-time check looks at what will be dialled.
    [vendor.api_base, vendor.oauth.token_url]
        .iter()
        .map(|template| {
            crate::connector_oauth::gate_rebase(
                oauth,
                vendor.id,
                &SaasVendor::render(template, &parts),
            )
        })
        .collect()
}

/// `SRC-12 review C1 BLOCKER 1`: refuse an `OAuth2` address the product will
/// never dial. The addresses of an `OAuth2` dial receive the client secret and
/// the refresh token, so they get the same two checks as `baseUrl`: `https` (or
/// the gate-only `http` switch) and the private-address refusal; the sign-in
/// address is only handed to the browser and gets the scheme check alone.
///
/// Run BEFORE the `SEC-14` re-point rule: an address that can never be valid
/// is a 400 with a fixed text whether the connector is new or being changed,
/// so the person is told the real problem and not that credentials are
/// missing. The check resolves the host but sends nothing to it, so it does
/// not weaken what the re-point rule protects (no credential reaches a new
/// place).
///
/// # Errors
///
/// 400 with the fixed text of the scheme or address check.
async fn check_oauth_addresses(
    dial: &Dial,
    internal_hosts: &crate::internal_hosts::InternalHosts,
    oauth: crate::connector_oauth::OAuthSettings,
) -> Result<(), ApiError> {
    // `SRC-12` part C: the addresses of an `OAuth2` dial receive the client
    // secret and the refresh token, so they get the same two checks as
    // `baseUrl`: `https` (or the gate-only `http` switch) and the private
    // address refusal. The sign-in address is only handed to the browser, so it
    // gets the scheme check alone.
    if let Dial::Rest(rest) = dial {
        let (sign_in, dialled): (Option<&str>, Vec<&str>) = match &rest.auth {
            RestAuth::Oauth2ClientCredentials { token_url } => (None, vec![token_url.as_str()]),
            RestAuth::Oauth2AuthorizationCode {
                authorize_url,
                token_url,
                revocation_url,
                ..
            } => (
                Some(authorize_url.as_str()),
                std::iter::once(token_url.as_str())
                    .chain(revocation_url.as_deref())
                    .collect(),
            ),
            RestAuth::ApiKey { .. } | RestAuth::Bearer | RestAuth::Basic => (None, Vec::new()),
        };
        if sign_in.is_some_and(|url| !crate::connector_oauth::scheme_allowed(url, oauth)) {
            return Err(ApiError::BadRequest(
                "auth.authorizeUrl must start with https://".to_owned(),
            ));
        }
        for url in dialled {
            crate::connector_oauth::check_address(url, internal_hosts, oauth)
                .await
                .map_err(ApiError::BadRequest)?;
        }
    }
    Ok(())
}

/// Refuse a spec whose `sourceObjects` land in a raw table name that uploaded
/// files have reserved (plan task T8, ADR 0014, decision 5, review finding
/// B4).
///
/// "Reserved" is [`lakehouse_store::uploads::table_claimed`]: a claim on the
/// name by an upload of ANY tenant (raw table names are shared), whatever
/// became of the load that made it. A claim is made when a load into the table
/// is first requested and is never released, so a table whose load is still
/// running, whose load failed, or whose upload was deleted is refused like one
/// that loaded; a name whose claim belongs to a tenant that is gone too. A
/// table an upload has never asked for is not.
///
/// `target` is stored unvalidated server-side (the console checks it), so a
/// value that is not text is skipped here and left to whatever reads it
/// later; every distinct text target is asked about once. The pool is only
/// needed, and only required, when there is a target to ask about.
///
/// # Errors
///
/// 409 naming the first target an upload reserved; 503 if no pool is
/// configured; the store's fixed `database error` when the question cannot
/// be asked.
async fn refuse_uploaded_targets(state: &AppState, source_objects: &Value) -> Result<(), ApiError> {
    let targets: std::collections::BTreeSet<&str> = source_objects
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|object| object.get("target").and_then(Value::as_str))
        .collect();
    if targets.is_empty() {
        return Ok(());
    }
    let pool = pool(state)?;
    for target in targets {
        if uploads::table_claimed(pool, target).await? {
            return Err(ApiError::Conflict(format!(
                "The table {target} is reserved for uploaded files, so a connector cannot \
                 load into it. Choose another target."
            )));
        }
    }
    Ok(())
}

/// `PUT /api/connectors/{id}/ingest-spec` — set a connector's ingest
/// configuration.
///
/// Gated on `connector:manage`, not `ingest:read` — the write half of the
/// same split [`ingest_spec_get`]'s doc comment describes.
/// [`lakehouse_store::connectors::set_ingest_spec`] runs
/// `ingest_spec::Dial::parse` against `dial` BEFORE writing anything, so an
/// invalid `dial` (unknown field, missing required field, unsafe hostname)
/// never reaches the database.
///
/// # A second, non-authoritative SSRF check runs here too
///
/// Once `dial` parses, this handler ALSO extracts its host (see
/// [`check_dial_ssrf`]) and runs it through
/// [`connector_probe::resolve_checked`] — the SAME check [`connector_probe`]
/// runs before a real dial. This is deliberately NOT the authoritative
/// guard: DNS can change between this save and a later
/// `POST .../ingest/run`, so the check that actually matters stays at dial
/// time, inside `connector_probe` for a Rust-side probe and inside
/// Dagster's own `ssrf_guard.resolve_checked` for an ingestion job. This
/// save-time copy exists only to fail fast on the common case — a caller
/// pastes an obviously-internal host and finds out immediately, at save
/// time, rather than on the next scheduled run (WS3 plan judge review Z1).
///
/// # A connector may not take a table uploads have reserved
///
/// A `sourceObjects[].target` that is a raw table name an upload has claimed
/// is refused with a 409 ([`refuse_uploaded_targets`], ADR 0014, decision 5):
/// an upload may never load into a connector's table, and the other direction
/// would let a scheduled connector replace or append to what a person
/// uploaded.
///
/// # Changing where the connector points needs its credentials (`SEC-14`)
///
/// The connector keeps its stored credential, and every later test,
/// discovery, delete or scheduled ingest resolves it and sends it to
/// whatever `dial` names. So a save that changes the connector's target
/// identity ([`lakehouse_store::ingest_spec::is_repoint`]: adapter, host,
/// port, database, endpoint, bucket, base URL, brokers…) must carry every
/// credential slot the new `dial` reads, in `credential`. A dial that reads
/// none (`SEC-25`: Kafka with auth `none`, whose `secret_field_names` entry
/// is empty) has no secret that could travel, so such a re-point needs no
/// credential at all and is written with no swaps. A re-point that leaves
/// out a slot it reads is refused with a fixed 409
/// ([`REPOINT_NEEDS_CREDENTIALS`]) BEFORE the
/// save-time address check and before any connection: nothing is resolved,
/// dialled or written. With them the new settings are probed with those
/// credentials alone (a [`crate::connector_secret_store::CandidateSecretResolver`],
/// as `PUT .../credential` does), a failed probe is a 422, and otherwise the
/// credential files and the spec are written together
/// ([`publish_credentials`] around
/// [`lakehouse_store::connectors::repoint_ingest_spec`]): both or neither.
/// The first dial of a connector that has none yet is not a re-point when it
/// names the connector's own `host` (`sql`, `cdc`, `sftp`: the host name;
/// `rest`: the origin of the base URL), or when the connector holds no
/// credential. Otherwise it is one (`SEC-86`); `kafka`, `MongoDB`
/// change-capture, `files`, `sheets` and `saas` are not pinned on a first
/// save (`ingest_spec::first_dial_matches_host`).
///
/// The assistant's `set_ingest_spec` tool calls this handler with no
/// principal and never forwards a `credential`, so it reaches the 409 for a
/// re-point and cannot carry a secret (a re-point onto a dial that reads no
/// credential, `SEC-25`, saves nothing secret either).
///
/// # Errors
///
/// 404 if `id` is unknown; 400 if `dial` fails
/// `ingest_spec::Dial::parse` for `adapter`, or if [`check_dial_ssrf`]
/// refuses `dial`'s host (`StoreError::Validation` maps to
/// `ApiError::BadRequest`, never `Internal` — both messages are safe to
/// surface), or a credential value is unusable; 409 if a target is a table
/// name uploads have reserved, or the save re-points the connector without
/// every credential slot ([`REPOINT_NEEDS_CREDENTIALS`]); 401 if
/// credentials arrive without a principal; 422 if the probe dialled and the
/// source rejected the credentials, or if `excludedColumns` is set for a
/// source type that cannot list its columns or names a key or cursor column
/// (`SRC-11`; a malformed `excludedColumns` is a 400); 503/500 as above.
pub async fn ingest_spec_put(
    State(state): State<AppState>,
    principal: Option<Extension<Principal>>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<IngestSpecResponse>> {
    let saved = save_ingest_spec(&state, principal, &id, body).await?;
    // `SRC-4` slice 2 (S2-e): a saved change-capture connector is created or
    // updated in Kafka Connect. The spec is already stored; a failure here says
    // so, and saving again repeats the provisioning (it is idempotent).
    if saved.0.spec.adapter.as_deref() == Some("cdc") {
        crate::cdc_lifecycle::provision(&state, &id)
            .await
            .map_err(crate::cdc_lifecycle::after_save)?;
    }
    Ok(saved)
}

/// The fields every save of an ingest spec writes, by their wire names: what
/// the audit row of a save without a credential records in place of values.
const INGEST_SPEC_FIELDS: [&str; 5] = [
    "adapter",
    "ingestMode",
    "dial",
    "sourceObjects",
    "scheduleCron",
];

/// `GOV-1`: a save with no credential is on the audit trail like the one with
/// credentials, which writes its own row in [`save_with_credentials`]. The
/// row names the fields saved, never a value: the dial and the table names
/// stay out. The assistant's save has no principal; its tool call is audited
/// by the assistant's own gate. Best effort: the save already happened.
async fn record_spec_save(
    state: &AppState,
    principal: Option<&Extension<Principal>>,
    id: &str,
    repoint: bool,
) {
    let Some(Extension(principal)) = principal else {
        return;
    };
    let event = connector_audit_event(
        principal,
        if repoint {
            "connector.repoint"
        } else {
            "connector.update"
        },
        id,
        json!({ "fields": INGEST_SPEC_FIELDS }),
        "executed",
    );
    audit_coverage::record_best_effort(state, event).await;
}

/// `SRC-45` (QA `LH-SRC-6-41`): the console sends a Kafka connector's topic
/// in `dial.topic` and no source object, yet the loader reads its Bronze
/// table from the first object. The server gives the spec its target here,
/// so the console wizard, the topic picker and the assistant's
/// `set_ingest_spec` all save a loadable connector. Kept out of
/// [`save_ingest_spec`] so that handler stays under `clippy::too_many_lines`
/// (`PR #597 review 2 BLOCKER 1`, `SRC-45`) without an `allow`.
///
/// # Errors
/// `NotFound` when the connector does not exist, or a database error.
async fn fill_kafka_source_objects(
    state: &AppState,
    id: &str,
    body: &mut IngestSpecBody,
) -> ApiResult<()> {
    if body.adapter != "kafka" {
        return Ok(());
    }
    let detail = connectors::get_connector(pool(state)?, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    body.source_objects = lakehouse_store::ingest_spec::kafka_source_objects(
        &body.adapter,
        &body.dial,
        &detail.connector.name,
        &body.source_objects,
    );
    Ok(())
}

/// The table names a person types by hand, checked for shape at save: an
/// Oracle change-capture connector's as `SCHEMA.TABLE` in Oracle's spelling
/// (`SRC-4` slice 6, S10-c), and a `ServiceNow` table's by the loader's rule
/// (`SRC-64`, QA `SN-F3`).
///
/// # Errors
///
/// 400 for an Oracle table, 422 with [`SERVICENOW_TABLE_RULE`] for a
/// `ServiceNow` one; both are fixed texts.
fn check_typed_table_names(dial: &Dial, source_objects: &Value) -> Result<(), ApiError> {
    lakehouse_store::ingest_spec::validate_oracle_change_capture_tables(dial, source_objects)
        .map_err(|err| ApiError::BadRequest(err.to_string()))?; // SEC-11 allowlisted: InvalidOracleTable is fixed text
    if !lakehouse_store::ingest_spec::servicenow_table_names_are_valid(dial, source_objects) {
        return Err(ApiError::Unprocessable(SERVICENOW_TABLE_RULE.to_owned()));
    }
    Ok(())
}

/// The save behind [`ingest_spec_put`]; see its doc for the order of the answers.
async fn save_ingest_spec(
    state: &AppState,
    principal: Option<Extension<Principal>>,
    id: &str,
    body: Bytes,
) -> ApiResult<ApiJson<IngestSpecResponse>> {
    let state = state.clone();
    let id = id.to_owned();
    let mut body: IngestSpecBody = parse_body(&body)?;
    // Refused here rather than at the first tick: the schedule sensor
    // would otherwise skip a malformed cron without a word, forever.
    if let Some(problem) = body
        .schedule_cron
        .as_deref()
        .and_then(crate::next_run::ingest_cron_problem)
    {
        return Err(ApiError::BadRequest(problem).into());
    }
    // A load mode the ingest job cannot run is refused here too, rather
    // than surfacing as a rejected run later.
    lakehouse_store::ingest_spec::validate_load_modes(&body.adapter, &body.source_objects)
        .map_err(|err| ApiError::BadRequest(err.to_string()))?;
    // `SRC-47` (QA `LH-SRC-6-52`): a pattern where the files/SFTP loader
    // reads one exact object can only fail unclassified at run time; refused
    // here, at save time, with a fixed message.
    lakehouse_store::ingest_spec::validate_exact_object_names(&body.adapter, &body.source_objects)
        .map_err(|err| ApiError::BadRequest(err.to_string()))?;
    // `SRC-44` (QA `LH-SRC-6-41`): a Kafka connector saved as a batch, or a
    // stream on any other adapter, has no loader and would only fail at the
    // first run; refused here with a fixed sentence.
    lakehouse_store::ingest_spec::validate_ingest_mode(&body.adapter, &body.ingest_mode)
        .map_err(|err| ApiError::BadRequest(err.to_string()))?;
    fill_kafka_source_objects(&state, &id, &mut body).await?;
    refuse_uploaded_targets(&state, &body.source_objects).await?;
    // Parsed here, in the route, ahead of `set_ingest_spec`'s own (later,
    // authoritative-for-persistence) `Dial::parse` call: this handler
    // needs the typed `Dial` itself to extract a host for
    // `check_dial_ssrf`, which `set_ingest_spec` never returns.
    let dial = Dial::parse(&body.adapter, &body.dial).map_err(|err| dial_refusal(&err))?;
    check_typed_table_names(&dial, &body.source_objects)?;
    // `SRC-11` decisions D9 to D11: columns left out of a load. A malformed
    // list is a 400; a source that cannot list its columns, and a key or
    // cursor column, are well-formed requests the product refuses: 422, with
    // the fixed text of the error (it names only the object and a column the
    // request itself named).
    lakehouse_store::ingest_spec::validate_excluded_columns(&dial, &body.source_objects).map_err(
        |err| match err {
            lakehouse_store::ingest_spec::InvalidExcludedColumns::BadList { .. } => {
                ApiError::BadRequest(err.to_string()) // SEC-11 allowlisted: InvalidExcludedColumns is fixed text
            }
            _ => ApiError::Unprocessable(err.to_string()), // SEC-11 allowlisted: InvalidExcludedColumns is fixed text
        },
    )?;

    // `SRC-12 review C1 BLOCKER 1`: an OAuth address that can never be dialled
    // is invalid whatever else the save does, so it is refused first.
    check_oauth_addresses(
        &dial,
        &state.config.connector_internal_hosts(),
        state.config.oauth_settings(),
    )
    .await?;

    // SEC-14: decide whether this save re-points the connector BEFORE the
    // address check below, which resolves the new host. A re-point without
    // the credentials is refused here, so nothing is looked up or dialled.
    let stored = connectors::get_connector_dial_info(pool(&state)?, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    // `ADM-5 Opus review fix (S5)`: changing a switched-off connector's ingest
    // spec is a mutation of that connector type too; refuse it before parsing
    // dials or probing anything.
    refuse_disabled_connector_type(&state, &stored.kind)?;
    let repoint = stored.is_repoint_to(&dial);
    let required = credential_slots_read(&body.adapter, &dial);
    // `SEC-25` (a): a dial that reads NO credential slot (Kafka with auth
    // `none`, `secret_field_names` returns an empty list) needs none to be
    // re-pointed — there is no secret that could travel to the new host, so
    // `slots_cover(0, ..)` is true. The refusal used to be keyed on "a
    // credential object was sent", which made such a connector impossible to
    // move: 409 without one, and 400 ("there is none to send") with one.
    let covered = body
        .credential
        .as_ref()
        .map_or(required == 0, |credential| {
            slots_cover(
                required,
                credential.primary.is_some(),
                credential.secondary.is_some(),
            )
        });
    if repoint && !covered {
        return Err(ApiError::Conflict(REPOINT_NEEDS_CREDENTIALS.to_owned()).into());
    }

    let credential = body.credential;
    let input = connectors::IngestSpecInput {
        adapter: body.adapter,
        ingest_mode: body.ingest_mode,
        dial: body.dial,
        source_objects: body.source_objects,
        schedule_cron: body.schedule_cron,
    };
    let Some(credential) = credential else {
        check_dial_ssrf(
            &dial,
            &state.config.connector_internal_hosts(),
            state.config.oauth_settings(),
        )
        .await?;
        // `SEC-25` (a): the one no-credential re-point the product allows is
        // onto a dial that reads no slot, and it still has to go through
        // `repoint_ingest_spec`, because `set_ingest_spec` refuses every
        // change of target (that refusal is the defence in depth behind the
        // route's own check). No swaps: there is no slot to move, and the
        // store reads an empty `swaps` against zero fields as covering them.
        let saved = if repoint && required == 0 {
            connectors::repoint_ingest_spec(pool(&state)?, &id, &input, &[]).await
        } else {
            connectors::set_ingest_spec(pool(&state)?, &id, &input).await
        };
        return match saved {
            Ok(spec) => {
                record_spec_save(&state, principal.as_ref(), &id, repoint).await;
                ingest_spec_response(&state, &id, spec).await
            }
            Err(lakehouse_store::StoreError::NotFound) => {
                Err(ApiError::NotFound(format!("Connector {id} not found")).into())
            }
            // The stored target changed between the read above and the
            // store's own locked comparison: this save is now a re-point
            // without credentials.
            Err(lakehouse_store::StoreError::Conflict) => {
                Err(ApiError::Conflict(REPOINT_NEEDS_CREDENTIALS.to_owned()).into())
            }
            Err(err) => Err(ApiError::from(err).into()),
        };
    };
    save_with_credentials(&state, principal, &id, stored, &dial, input, credential).await
}

/// The credential-carrying half of [`ingest_spec_put`]: probe the new
/// settings with the request's credentials alone, then write the credential
/// files and the spec together.
///
/// # Errors
///
/// 401 without a principal (the audit event needs one); 400 for an unusable
/// credential value, a slot the connector does not read, or a refused
/// address; 422 when the probe dialled and the source rejected the
/// credentials; 409/404/503/500 from the write.
async fn save_with_credentials(
    state: &AppState,
    principal: Option<Extension<Principal>>,
    id: &str,
    stored: ConnectorDialInfo,
    dial: &Dial,
    input: connectors::IngestSpecInput,
    credential: IngestCredentialBody,
) -> ApiResult<ApiJson<IngestSpecResponse>> {
    let Some(Extension(principal)) = principal else {
        return Err(ApiError::unauthorized().into());
    };
    if credential_slots_read(&input.adapter, dial) == 0 {
        return Err(ApiError::BadRequest(
            "this connection signs in with no credential, so there is none to send".to_owned(),
        )
        .into());
    }
    // Judged on `stored` BEFORE it is moved into `after` below: the first-dial
    // pin (`SEC-86`) needs the connector's own `host` and refs.
    let repoint = stored.is_repoint_to(dial);

    // The connector as it will be once saved, so the slot rules (which
    // adapters have a second credential) are those of the NEW adapter.
    let mut after = stored;
    after.adapter = Some(input.adapter.clone());
    after.dial = input.dial.clone();
    let tenant = connectors::connector_tenant_id(pool(state)?, id)
        .await?
        .map(|tenant| tenant.to_string());
    let mut changes = slot_changes_with(
        id,
        &after,
        SetCredentialBody {
            primary: credential.primary,
            secondary: credential.secondary,
            dial: None,
        },
        CredentialPolicy::of(state, tenant.as_deref()),
    )?;
    let candidate = candidate_dial_info(&after, &changes, None)?;

    check_dial_ssrf(
        dial,
        &state.config.connector_internal_hosts(),
        state.config.oauth_settings(),
    )
    .await?;
    // Only after the address is approved: a refused target makes no call to
    // the secret manager.
    resolve_references(state, &mut changes, "the change was NOT saved").await?;
    let resolver = candidate_resolver(state, &changes);
    // `probe`, not `probe_with`: this save-time test has always run with the
    // default `OAuth2` settings, and this change is about the TLS CA only.
    // (`SEC-14` part B, D5.)
    let outcome = crate::connector_probe::probe(
        &candidate,
        &resolver,
        &state.config.connector_internal_hosts(),
        state.config.connector_tls_ca(),
    )
    .await;
    if outcome.supported && !outcome.ok {
        return Err(ApiError::Unprocessable(format!(
            "the change was NOT saved: {}",
            outcome.message
        ))
        .into());
    }

    // Every slot sent is a swap, including one whose ref name stays the same
    // (its file is replaced): the store counts the slots to know the
    // credentials were supplied, and the swap still checks nobody changed
    // the ref since it was read.
    let swaps: Vec<connectors::SecretRefSwap<'_>> = changes
        .iter()
        .map(|c| connectors::SecretRefSwap {
            slot: c.slot,
            expected_old: c.old_ref.as_deref(),
            new_ref: &c.new_ref,
        })
        .collect();
    let spec = publish_credentials(state, id, &changes, async {
        match connectors::repoint_ingest_spec(pool(state)?, id, &input, &swaps).await {
            Ok(spec) => Ok(spec),
            Err(lakehouse_store::StoreError::NotFound) => {
                Err(ApiError::NotFound(format!("Connector {id} not found")))
            }
            Err(lakehouse_store::StoreError::Conflict) => Err(ApiError::Conflict(
                "the connector changed since it was read; reload and retry".to_owned(),
            )),
            Err(err) => Err(ApiError::from(err)),
        }
    })
    .await?;

    // The same details as `connector.credential_set`: never a value, a
    // reference only as `credential_audit_details` says.
    let event = connector_audit_event(
        &principal,
        if repoint {
            "connector.repoint"
        } else {
            "connector.credential_set"
        },
        id,
        credential_audit_details(
            state.config.secret_manager.kind,
            &changes,
            outcome.supported,
        ),
        "executed",
    );
    audit_coverage::record_best_effort(state, event).await;
    ingest_spec_response(state, id, spec).await
}

/// `POST /api/connectors/{id}/ingest/run`'s response for a `cdc`-adapter
/// connector: `supported: false` with the REAL reason, never a fabricated
/// "snapshot started" response, and never a launch (ADR 0008).
///
/// `ADR 0008` (`docs/adr/0008-initial-snapshot-backfill.md`) explicitly
/// declines to build a signal-table/incremental-snapshot mechanism.
/// `Debezium`'s own default `snapshot.mode=initial` already performs the
/// initial-snapshot-then-stream sequence automatically when the connector is
/// created on `Kafka Connect` (ADR 0016; `SRC-4` slice 2 removed the fixed
/// `debezium-server` service this text used to name), and the applier job
/// writes what it captures to Bronze. So there is nothing a route can
/// trigger: the trigger already happened, when the connector was provisioned.
fn cdc_ingest_run_unsupported_reason() -> &'static str {
    "CDC ingestion has no separate trigger: Debezium's own \
     snapshot.mode=initial (ADR 0008) runs the initial snapshot \
     automatically when the connector is created on Kafka Connect, and the \
     applier then writes the table and its changes to Bronze. To stop or \
     restart capture, pause or resume the connector; there is nothing this \
     route can trigger."
}

/// `POST /api/connectors/{id}/ingest/run` — launch this connector's
/// static `ingest_job` now, or (for a `cdc`-adapter connector) report the
/// honest reason there is nothing to launch.
///
/// Gated on `connector:manage` (`POLICY_TABLE`) — a MUTATING action, not
/// `ingest:read`: the `ingest:read`-scoped Dagster ingest-schedule-factory
/// identity (`main::bootstrap_ingest_run_service`) is a READER, it never
/// calls this route itself.
///
/// # Distinguishing a `Dagster` launch failure from a transport failure
/// (WS3 plan review Z9)
///
/// [`lakehouse_dagster::DgClient::launch_run_with_config`] returns
/// `Ok(LaunchOutcome { run_id: None, failure: Some(_) })`, NOT `Err`,
/// for a GraphQL-level launch failure (a bad job name, a
/// `RunConfigValidationInvalid`) — exactly the branching
/// `routes::pipelines::trigger` already proves out: `Err` is reserved
/// for transport failures and malformed GraphQL responses. This
/// handler branches the identical way: `outcome.failure` present
/// becomes a 422 with the fixed body string `"Dagster did not accept
/// the ingest run"` (F2.7: Dagster's own text was logged at the
/// dagster crate boundary), except that a job the orchestrator has not
/// loaded yet (`outcome.job_not_loaded`) is a 503 with a stable code
/// (`PR #105 CI fix`); `Err(err)` becomes a retryable 503 or a 502,
/// see below.
///
/// # Errors
///
/// 404 if `id` is unknown or has no ingest spec set (`adapter IS NULL`),
/// or the body names a table the connector does not load; 400 for a body that
/// is not `{object, action}` together (see below); 409 if the connector is
/// paused (`SRC-8`, [`CONNECTOR_PAUSED`]), if a run for this connector is still
/// queued or running (see [`connector_runs`]), or if the table named waits
/// for a schema decision; 422 if `Dagster` reports a launch-time failure; 503
/// or 502 on a `Dagster` call, as below; 503/500 as above for the database
/// pool.
///
/// Two `503` answers carry a stable `code` beside the fixed `error`
/// sentence and a `Retry-After`, so a client retries on the code and never
/// on text (`PR #105 CI fix`; the G6 gates used to match `Dagster`'s own
/// `PipelineNotFoundError` text, which `SEC-11` rightly removed):
///
/// - `orchestrator_job_not_loaded`: the launch result is `Dagster`'s typed
///   "job not found" (or an unreachable user-code server), i.e. the code
///   location is still loading. It was a `422` before; `503` is the
///   route's status for "backing service not ready", the console treats
///   any non-2xx the same, and nothing else depends on the `422`.
/// - `orchestrator_unreachable`: `Dagster` could not be reached, or answered
///   `5xx`, on the run list or the launch — the two failures that mean the
///   same request will work shortly (`PR #105 review SHOULD-FIX 5` narrowed
///   this code to them; a GraphQL error, an unreadable body or a `4xx` is a
///   `502` with no code, because repeating the request unchanged gets the
///   same answer).
///
/// Every other launch failure stays the generic `422` with a reference id
/// and no code, and a `Dagster` answer this service cannot use is the `502`
/// above.
///
/// # A run of one table (`SRC-10` decision 5)
///
/// An optional JSON body `{"object": "<source object name>", "action":
/// "refresh_keep" | "refresh_remove" | "clear"}` (unknown fields refused; both
/// or neither) runs ONE table. The 409s above are answered first; a `cdc` or
/// stream connector answers `supported: false` as before. The run config gets
/// `object` and `action` beside `connector_id`, and an audit event
/// `connector.ingest.<action>` names the table and the action, never row data.
/// An empty body behaves exactly as it always did, and its run is audited as
/// `connector.ingest.run`, naming only the run (`GOV-1`).
pub async fn ingest_run_request(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    // `SRC-10` decision 5: an empty body is the run of every table, exactly as
    // before; a body names ONE table and what to do with it.
    let request = parse_ingest_run_body(&body)?;
    launch_ingest(&state, &id, request, Some(&principal)).await
}

/// [`ingest_run_request`] for a caller inside the API that has no request body
/// and no principal of its own (the assistant's tools): the run of every table,
/// as before `SRC-10`.
///
/// # Errors
///
/// As [`ingest_run_request`] with an empty body.
pub async fn ingest_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<Value>> {
    launch_ingest(&state, &id, None, None).await
}

/// The runs of this connector that stand between it and a launch, decided
/// only: every refusal is an error, and the overdue runs that may be stopped
/// are returned for the caller to stop immediately before the launch
/// (`review round 1, R3`). One run at a time per connector. Bronze is
/// append-only, so a second run started while the first is still going copies
/// every table into Bronze a second time — a double click was enough to do it.
/// Checked against `Dagster`'s own run list, so a run started by the schedule
/// counts too. Not a lock: two requests in the same instant can both pass,
/// which the console's disabled button covers.
///
/// QA `TC-1702` (`SRC-39`): a run that never finishes used to hold this 409
/// for days. A run the orchestrator launched and did not start, past the
/// start limit, and a run going past the run limit, each plus a grace, no
/// longer hold the connector: such a run is cancelled in the orchestrator (or
/// recorded as `timed_out` for a run that was going) and the launch goes on
/// (D10). The grace lets the orchestrator's own run monitoring act first.
///
/// `review round 1, R1`: a run still waiting in the orchestrator's queue is
/// not judged by the start limit, because the monitoring never ends a queued
/// run; it holds the connector until it has waited longer than a run may run.
/// A `STARTING` run holds the connector and is left to the monitoring.
///
/// `may_stop` says whether this caller may stop an overdue run. It is false
/// for the assistant's `run_ingest`, which has no signed-in person
/// (`review round 1, R10`): stopping a run is a person's decision (the
/// assistant's own `cancel_pipeline_run` needs approval), so an overdue run is
/// the 409 there and nothing is cancelled.
///
/// # Errors
///
/// 409 naming the run that is still going, 503 when the orchestrator cannot
/// be asked for the run list.
#[allow(
    clippy::cast_precision_loss,
    reason = "Unix seconds to f64 to match DgConfiguredRun's wire shape; \
              a timestamp this size loses no meaningful precision"
)]
async fn runs_holding_the_lock(
    state: &AppState,
    connector_id: &str,
    may_stop: bool,
) -> Result<Vec<ConnectorIngestRun>, ApiError> {
    let recent = state
        .dagster
        .list_runs_for_job_with_config(INGEST_JOB, RECENT_INGEST_RUNS)
        .await
        .map_err(|err| orchestrator_unreachable(&err))?;
    let now = time::OffsetDateTime::now_utc();
    let limits = RunAgeLimits::from_config(&state.config);
    let active: Vec<ConnectorIngestRun> =
        connector_runs(&recent, connector_id, now.unix_timestamp() as f64, &limits)
            .into_iter()
            .filter(ConnectorIngestRun::is_active)
            .collect();
    if let Some(blocking) = active.iter().find(|run| run.overdue.is_none()) {
        return Err(ApiError::Conflict(format!(
            "a run for this connector is already {} (run {}); wait for it to finish before \
             starting another",
            blocking.status,
            blocking.run_id.get(..8).unwrap_or(&blocking.run_id),
        )));
    }
    if !may_stop && !active.is_empty() {
        return Err(ApiError::Conflict(OVERDUE_RUN_FOR_THE_ASSISTANT.to_owned()));
    }
    Ok(active)
}

/// Stop one run that is past its limit, so its connector can run again
/// (`SRC-39`, QA `TC-1702`, D10).
///
/// The route asks the orchestrator to cancel the run for good
/// (`MARK_AS_CANCELED_IMMEDIATELY`): a run that never started, and a running
/// run whose worker is gone, cannot be stopped cleanly. A running run's record
/// is then closed as `timed_out` (D11).
///
/// `review round 1, R2`: the cancel is asked for first, and only a cancel that
/// was accepted writes anything. An orchestrator that cannot be reached for it
/// is a retryable `503` and nothing is written — the run may still be going,
/// so launching now could load on top of a live run, which is the reason this
/// guard exists. A typed refusal is different: the run is not stopping, the
/// launch goes on as D10 decided (the alternative is a connector locked for
/// good), and no stop is claimed — no `info!` line and no `timed_out` record;
/// the record is left to the orchestrator's own report.
///
/// # Errors
///
/// 503/502 when the orchestrator cannot be reached for the cancel (nothing is
/// written), and the store's classified error when the run record cannot be
/// closed.
async fn stop_overdue_run(
    state: &AppState,
    connector_id: &str,
    run: &ConnectorIngestRun,
    now: time::OffsetDateTime,
) -> Result<(), ApiError> {
    // The error's text goes to the log only, never into an `ApiError`
    // (SEC-11).
    let outcome = state
        .dagster
        .cancel_run_now(&run.run_id)
        .await
        .map_err(|err| orchestrator_unreachable(&err))?;
    if let Some(failure) = outcome.failure {
        tracing::warn!(
            run_id = %run.run_id,
            failure = ?failure,
            "Dagster refused to cancel an overdue run; the launch goes on"
        );
        return Ok(());
    }
    if run.overdue == Some(Overdue::RanTooLong) {
        connector_run::end_timed_out_run(
            pool(state)?,
            connector_id,
            &run.run_id,
            i64::from(state.config.ingest_run_max_runtime_seconds),
            now,
        )
        .await?;
    }
    tracing::info!(
        connector_id,
        run_id = %run.run_id,
        "stopped an overdue run so the connector can run again"
    );
    Ok(())
}

/// The run config of one `ingest_job` launch.
///
/// `SRC-60` (QA `SF-F2`): the tables of a connector signed in through the
/// browser (`OAuth2` authorization code) are read one at a time. Each mapped
/// step refreshes the stored token on its first request, so two at once send
/// the same token and a provider that rotates it refuses the second.
/// `max_concurrent: 1` bounds this run's steps only. The schedule sensor builds
/// the same config (`ingest_factory.py::_ingest_run_config`): keep the two in
/// step.
fn ingest_run_config(op_config: &Value, dial: &Value) -> Value {
    let mut run_config = json!({"ops": {"run_ingest": {"config": op_config}}});
    let auth_type = dial.pointer("/auth/type").and_then(Value::as_str);
    if auth_type == Some(lakehouse_store::saas_vendors::OAUTH_AUTH_TYPE) {
        run_config["execution"] = json!({"config": {"multiprocess": {"max_concurrent": 1}}});
    }
    run_config
}

/// The run itself; see [`ingest_run_request`] for the order of the answers.
/// `principal` is the caller, for the audit event of a run of one table.
async fn launch_ingest(
    state: &AppState,
    id: &str,
    request: Option<(String, IngestAction)>,
    principal: Option<&Principal>,
) -> ApiResult<ApiJson<Value>> {
    let state = state.clone();
    let id = id.to_owned();
    // `ADM-5` D12: Run now is refused for a connector whose type the
    // operator switched off, before Dagster is asked anything. Unknown ids
    // stay a 404.
    let dial_info = connectors::get_connector_dial_info(pool(&state)?, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    refuse_disabled_connector_type(&state, &dial_info.kind)?;
    // `SRC-8` F6: a paused connector starts nothing, and this is answered
    // before Dagster is asked anything. Unknown ids stay a 404.
    match schema_change::is_paused(pool(&state)?, &id).await? {
        None => return Err(ApiError::NotFound(format!("Connector {id} not found")).into()),
        Some(true) => return Err(ApiError::Conflict(CONNECTOR_PAUSED.to_owned()).into()),
        Some(false) => {}
    }
    let spec = connectors::get_ingest_spec(pool(&state)?, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} not found")))?;
    let adapter = spec
        .adapter
        .ok_or_else(|| ApiError::NotFound(format!("Connector {id} has no ingest spec set")))?;

    if adapter == "cdc" {
        return Ok(ApiJson(json!({
            "supported": false,
            "reason": cdc_ingest_run_unsupported_reason(),
        })));
    }
    // `SRC-50` decision 1: a signed-out OAuth connector has no token to send,
    // so a run would only fail and be blamed on the provider. Refused before
    // any run is stopped or created.
    super::connector_oauth::require_signed_in(&state, &id).await?;
    // A stream connector (Kafka) has no per-table batch to refresh or clear: its
    // consumer owns the rows. Said honestly instead of ignoring the body.
    if request.is_some() && spec.ingest_mode.as_deref() == Some("stream") {
        return Ok(ApiJson(json!({
            "supported": false,
            "reason": STREAM_TABLE_ACTION_UNSUPPORTED,
        })));
    }
    // `SEC-108`: re-check a Kafka connector's bootstrap addresses before a
    // load is launched — DNS can change after the save, and a row written
    // before the save-time check existed is refused here (fail closed)
    // before the orchestrator dials anything or an earlier run is stopped.
    if adapter == "kafka" {
        let dial = Dial::parse(&adapter, &spec.dial).map_err(|err| dial_refusal(&err))?;
        check_dial_ssrf(
            &dial,
            &state.config.connector_internal_hosts(),
            state.config.oauth_settings(),
        )
        .await?;
    }

    // One run at a time per connector, unless a run is past its limit
    // (`SRC-39`, QA `TC-1702`). This decides only: the 409 for a run that is
    // still going, or the overdue runs to stop later (`review round 1, R3`).
    // The 409 comes before the body is judged, as it always did.
    // A person's route may stop a run; the assistant's `run_ingest` (no
    // principal) may not (`review round 1, R10`).
    let overdue = runs_holding_the_lock(&state, &id, principal.is_some()).await?;

    // The request's own refusals come next, and they have no side effect: a
    // body naming a table the connector does not load, or a table waiting for
    // a schema decision, is refused before any run is stopped. The guard used
    // to stop an overdue run for a request it then refused, which lost a run
    // for a typo (`review round 1, R3`).
    if let Some((object, _)) = &request {
        let selected = spec
            .source_objects
            .as_array()
            .into_iter()
            .flatten()
            .any(|entry| entry.get("name").and_then(Value::as_str) == Some(object.as_str()));
        if !selected {
            return Err(ApiError::NotFound(INGEST_OBJECT_NOT_SELECTED.to_owned()).into());
        }
        // `SRC-8` observation step: a table that waits for a schema decision
        // would load (or be emptied and loaded) past that decision.
        if schema_change::object_waits(pool(&state)?, &id, object).await? {
            return Err(ApiError::Conflict(INGEST_OBJECT_WAITS.to_owned()).into());
        }
    }

    // Mirrors `agent_runs.py`'s `_employee_run_config` shape: one static
    // job (`ingest_job`), the launched run's per-run input is this
    // connector's id, which `run_ingest`'s Dagster op re-fetches the
    // connector row by (`dagster/dispar_orchestrate/ingest_factory.py`). A run
    // of one table adds `object` and `action` beside it, under the same op
    // config key; `run_ingest`'s schema takes both as OPTIONAL fields.
    let mut op_config = json!({"connector_id": id});
    if let Some((object, action)) = &request {
        op_config["object"] = json!(object);
        op_config["action"] = json!(action.as_str());
    }
    let run_config = ingest_run_config(&op_config, &spec.dial);
    // The stop is the last thing before the launch, so every answer above is
    // free of side effects (`review round 1, R3`).
    let now = time::OffsetDateTime::now_utc();
    for run in &overdue {
        stop_overdue_run(&state, &id, run, now).await?;
    }
    // `SRC-11` review 1 SHOULD-FIX 1: a launch through this route is a
    // person's ("Run now", refresh, clear); the orchestrator's start report
    // reads this tag, and a run with no tag is recorded as `other`.
    match state
        .dagster
        .launch_run_with_config_and_tags(INGEST_JOB, &run_config, &[("lakehouse/trigger", "user")])
        .await
    {
        Ok(outcome) => {
            if let Some(failure) = outcome.failure {
                // `PR #105 CI fix` (SEC-11): "not loaded yet" is decided from
                // Dagster's typed result, never from its text, and answered
                // with a fixed sentence and a stable code the gates and the
                // console retry on.
                if outcome.job_not_loaded {
                    return Err(crate::upstream_error::job_not_loaded(&failure.as_str()).into());
                }
                // F2.7: the 422 body is the FIXED classified string; Dagster's
                // own `message` / `errors[].message` text was logged at the
                // dagster crate boundary.
                return Err(ApiError::Unprocessable(
                    "Dagster did not accept the ingest run".to_owned(),
                )
                .into());
            }
            if let Some(principal) = principal {
                // The table's name and the action, never a row or a count.
                // `GOV-1`: a run of every table is audited too, as
                // `connector.ingest.run`, naming the run and nothing else.
                // The assistant's run has no principal; its tool call is
                // audited by the assistant's own gate.
                let (action, args) = match &request {
                    Some((object, action)) => (
                        format!("connector.ingest.{}", action.as_str()),
                        json!({"object": object, "action": action.as_str(), "runId": outcome.run_id}),
                    ),
                    None => (
                        "connector.ingest.run".to_owned(),
                        json!({"runId": outcome.run_id}),
                    ),
                };
                let event = connector_audit_event(principal, &action, &id, args, "executed");
                audit_coverage::record_best_effort(&state, event).await;
            }
            Ok(ApiJson(json!({ "runId": outcome.run_id })))
        }
        Err(err) => Err(orchestrator_unreachable(&err).into()),
    }
}

/// What a run of one table does (`SRC-10` decision 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum IngestAction {
    /// Forget the table's cursor, then load by its mode.
    RefreshKeep,
    /// Empty the table, forget the cursor, then load.
    RefreshRemove,
    /// Empty the table, forget the cursor, load nothing.
    Clear,
}

impl IngestAction {
    /// The wire and run-config spelling.
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::RefreshKeep => "refresh_keep",
            Self::RefreshRemove => "refresh_remove",
            Self::Clear => "clear",
        }
    }
}

/// The optional body of `POST .../ingest/run`. Both fields or neither.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IngestRunBody {
    object: Option<String>,
    action: Option<IngestAction>,
}

/// The longest source object name accepted in a run body (as for a schema
/// observation).
const MAX_INGEST_OBJECT_LEN: usize = 256;

/// Fixed 400 text: `object` and `action` come together.
const INGEST_RUN_NEEDS_BOTH: &str =
    "a run of one table needs both \"object\" and \"action\", or neither";

/// Fixed 404 text: the connector does not load the table asked for. No name from
/// the request is repeated.
const INGEST_OBJECT_NOT_SELECTED: &str = "This connector does not load that table.";

/// Fixed 409 text for a caller that may not stop a run (the assistant's
/// `run_ingest`, which has no signed-in person): `review round 1, R10`.
const OVERDUE_RUN_FOR_THE_ASSISTANT: &str = "The earlier run for this connector has run too long \
     to wait for, and starting another one from here would load the same tables twice. It can be \
     replaced with \"Run now\" on the connector's page.";

/// Fixed 409 text: the table waits for a schema decision (`SRC-8`).
const INGEST_OBJECT_WAITS: &str = "This table is waiting for a schema decision, so it cannot be \
     refreshed or cleared yet. Approve or resolve the change first.";

/// Fixed `supported: false` reason for a stream connector.
const STREAM_TABLE_ACTION_UNSUPPORTED: &str = "A streaming connector reads its topic continuously \
     and has no per-table batch to refresh or clear.";

/// Read the body of `POST .../ingest/run`: an empty body (or `{}`) is the run of
/// every table, `None`.
///
/// # Errors
///
/// 400 for a body that is not the documented JSON, for one of `object` and
/// `action` without the other, and for a blank or oversize `object`.
fn parse_ingest_run_body(body: &Bytes) -> Result<Option<(String, IngestAction)>, ApiError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let parsed: IngestRunBody = parse_body(body)?;
    match (parsed.object, parsed.action) {
        (None, None) => Ok(None),
        (Some(object), Some(action)) => {
            if object.trim().is_empty()
                || object.len() > MAX_INGEST_OBJECT_LEN
                || object.chars().any(char::is_control)
            {
                return Err(ApiError::BadRequest(
                    "object must be a table name of at most 256 characters".to_owned(),
                ));
            }
            Ok(Some((object, action)))
        }
        _ => Err(ApiError::BadRequest(INGEST_RUN_NEEDS_BOTH.to_owned())),
    }
}

/// The 409 for a run of a paused connector (`SRC-8` F6). Fixed text: what
/// paused it is on the connector's page, not repeated here.
pub(super) const CONNECTOR_PAUSED: &str = "This connector is paused, so no run was started. \
     Resolve what paused it on the connector's page first.";

/// The one Dagster job every connector's ingest runs as
/// (`dagster/dispar_orchestrate/ingest_factory.py`).
pub(super) const INGEST_JOB: &str = "ingest_job";

/// How many of `ingest_job`'s most recent runs, across every connector,
/// are searched for one connector's runs.
const RECENT_INGEST_RUNS: u32 = 100;

/// How many of one connector's runs [`connector_runs`] keeps.
const CONNECTOR_RUN_HISTORY: usize = 20;

/// How long past its limit a run may be before the route stops holding the
/// connector for it (`SRC-39`, QA `TC-1702`, D10). The orchestrator's run
/// monitoring polls every 60 seconds, so five minutes is its turn to end the
/// run first; the route only steps in when that did not happen, because a
/// cancel from here is the less clean of the two. A run still waiting in the
/// queue is the exception: the monitoring never ends one, so it is judged by
/// the run limit instead of the start limit (`review round 1, R1`).
const OVERDUE_GRACE_SECONDS: f64 = 300.0;

/// Why a run no longer holds its connector's lock (`SRC-39`, QA `TC-1702`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overdue {
    /// A run that never started: one the orchestrator launched and did not
    /// start, past the start limit, or one still waiting in its queue past the
    /// run limit (`review round 1, R1`).
    NeverStarted,
    /// A running run past the run limit.
    RanTooLong,
}

/// How old a run may be before [`overdue`] calls it so: the two API settings
/// of `SRC-39` (D9), each plus [`OVERDUE_GRACE_SECONDS`].
#[derive(Debug, Clone, Copy)]
struct RunAgeLimits {
    start_seconds: f64,
    running_seconds: f64,
}

impl RunAgeLimits {
    /// The limits the route judges a run by.
    fn from_config(config: &crate::config::Config) -> Self {
        Self {
            start_seconds: f64::from(config.ingest_run_start_timeout_seconds)
                + OVERDUE_GRACE_SECONDS,
            running_seconds: f64::from(config.ingest_run_max_runtime_seconds)
                + OVERDUE_GRACE_SECONDS,
        }
    }
}

/// Whether `run` is past the limit that applies to its `Dagster` status
/// (`SRC-39`, QA `TC-1702`, D10), judged by the orchestrator's own status
/// word and its own times. A missing time, and every other status, is `None`:
/// a run nobody measured keeps the 409 (fail closed).
///
/// The start limit does not cover a run still waiting in the queue
/// (`review round 1, R1`): the orchestrator queues every run, and its run
/// monitoring reads only `NOT_STARTED`, `STARTING`, `STARTED` and `CANCELING`
/// (`dagster/_daemon/monitoring/run_monitoring.py`), so nothing there ever
/// ends a `QUEUED` run. Judging one by the start limit would have "Run now"
/// cancel a healthy run that is merely waiting behind other runs.
fn overdue(run: &DgConfiguredRun, now_unix: f64, limits: &RunAgeLimits) -> Option<Overdue> {
    match run.status.as_str() {
        // `review round 1, R1`: a run may wait in the queue longer than a run
        // may run. Until then it holds the connector (the 409 stays).
        "QUEUED" => run
            .creation_time
            .filter(|created| now_unix - created > limits.running_seconds)
            .map(|_| Overdue::NeverStarted),
        // A run the orchestrator took off the queue and did not start. Its
        // monitoring fails it `start_timeout_seconds` after the launch, so the
        // grace lets that happen first.
        "NOT_STARTED" => run
            .creation_time
            .filter(|created| now_unix - created > limits.start_seconds)
            .map(|_| Overdue::NeverStarted),
        "STARTED" | "MANAGED" => run
            .start_time
            .filter(|started| now_unix - started > limits.running_seconds)
            .map(|_| Overdue::RanTooLong),
        // `review round 1, R1`: a `STARTING` run is never overdue here. This
        // route measures it from `creationTime` and the orchestrator from the
        // launch time (`monitor_starting_run`), so a run that waited in the
        // queue and was taken a second ago would look overdue; the monitoring
        // ends it after the start limit, so the 409 stays. Every other status
        // is one nobody measured (`CANCELING`, a finished run), and it keeps
        // the 409 too (fail closed).
        _ => None,
    }
}

/// One `ingest_job` run of one connector, as far as the one-run-at-a-time
/// guard in [`ingest_run_request`] needs it. The run list the console shows
/// is the product's own record (`SRC-11`, `routes::connector_runs`); the old
/// `GET /api/connectors/{id}/ingest/runs` that returned this is gone
/// (`SRC-11 review 2 SHOULD-FIX 1`, plan D7).
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectorIngestRun {
    /// `Dagster`'s run id.
    pub run_id: String,
    /// `queued | running | completed | failed | cancelled | unknown`
    /// ([`map_run_status`], the vocabulary the pipelines pages use).
    pub status: &'static str,
    /// Why this run no longer holds the connector, `None` while it still
    /// does (`SRC-39`, QA `TC-1702`).
    overdue: Option<Overdue>,
}

impl ConnectorIngestRun {
    /// Whether the run has not finished yet.
    fn is_active(&self) -> bool {
        matches!(self.status, "queued" | "running")
    }
}

/// `connector_id`'s runs among `runs`, keeping `Dagster`'s newest-first
/// order. Every connector runs the same `ingest_job`; only the run config
/// (`ops.run_ingest.config.connector_id`) tells whose run it is. Each run is
/// judged against `limits` at `now_unix` (`SRC-39`, QA `TC-1702`).
fn connector_runs(
    runs: &[DgConfiguredRun],
    connector_id: &str,
    now_unix: f64,
    limits: &RunAgeLimits,
) -> Vec<ConnectorIngestRun> {
    runs.iter()
        .filter(|run| {
            run.run_config
                .pointer("/ops/run_ingest/config/connector_id")
                .and_then(Value::as_str)
                == Some(connector_id)
        })
        .take(CONNECTOR_RUN_HISTORY)
        .map(|run| ConnectorIngestRun {
            run_id: run.run_id.clone(),
            status: map_run_status(&run.status),
            overdue: overdue(run, now_unix, limits),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    #![allow(
        clippy::cast_precision_loss,
        reason = "test fixture times are real-world Unix seconds, cast to f64 to match \
                  DgConfiguredRun's wire shape; no meaningful precision is lost"
    )]

    use std::collections::HashMap;

    fn limits() -> RunAgeLimits {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        RunAgeLimits::from_config(&Config::from_map(&env).unwrap())
    }

    /// A run that is "going" started 60 seconds ago, not at a fixed time in
    /// September 2026: QA `TC-1702` (`SRC-39`) makes a run older than the
    /// limit overdue, so a fixed old start would say something else than the
    /// test's name. This does not weaken those tests: it makes the fixture
    /// say what they assert.
    fn dg_run(id: &str, status: &str, connector: &str) -> DgConfiguredRun {
        let started = time::OffsetDateTime::now_utc().unix_timestamp() as f64 - 60.0;
        DgConfiguredRun {
            run_id: id.to_owned(),
            status: status.to_owned(),
            start_time: Some(started),
            end_time: (status == "SUCCESS").then_some(started + 42.0),
            creation_time: Some(started),
            run_config: json!({ "ops": { "run_ingest": { "config": { "connector_id": connector } } } }),
        }
    }

    /// `SRC-60` (QA `SF-F2`): only a browser sign-in's run is launched with one
    /// step at a time; every other connector keeps its parallel steps.
    #[test]
    fn only_a_browser_sign_in_run_is_launched_with_one_step_at_a_time() {
        let op_config = json!({"connector_id": "conn-a"});
        let parallel = json!({"ops": {"run_ingest": {"config": {"connector_id": "conn-a"}}}});
        let serial = ingest_run_config(
            &op_config,
            &json!({"auth": {"type": "oauth2_authorization_code"}}),
        );
        assert_eq!(serial["ops"], parallel["ops"]);
        assert_eq!(
            serial["execution"],
            json!({"config": {"multiprocess": {"max_concurrent": 1}}})
        );
        for dial in [
            json!({"auth": {"type": "integration"}}),
            json!({"auth": {"type": "oauth2_client_credentials"}}),
            json!({"driver": "postgres"}),
        ] {
            assert_eq!(ingest_run_config(&op_config, &dial), parallel, "{dial}");
        }
    }

    /// QA `TC-1702` (`SRC-39`, D10): a run that started longer ago than the
    /// run limit plus its grace is overdue; a younger one is not.
    #[test]
    fn a_run_started_longer_ago_than_the_limit_is_overdue_and_a_younger_one_is_not() {
        let limits = limits();
        let now = 1_800_000_000.0;
        let mut old = dg_run("run-old", "STARTED", "conn-a");
        old.start_time = Some(now - limits.running_seconds - 1.0);
        assert_eq!(overdue(&old, now, &limits), Some(Overdue::RanTooLong));
        let mut managed = dg_run("run-managed", "MANAGED", "conn-a");
        managed.start_time = Some(now - limits.running_seconds - 1.0);
        assert_eq!(overdue(&managed, now, &limits), Some(Overdue::RanTooLong));
        let mut young = dg_run("run-young", "STARTED", "conn-a");
        young.start_time = Some(now - 60.0);
        assert_eq!(overdue(&young, now, &limits), None);
    }

    /// `review round 1, R4` (QA `TC-1702`): the five-minute grace of D10 is
    /// pinned on absolute numbers from the default config, not on times built
    /// from the limits themselves (which already hold the grace, so they
    /// would follow it to zero). The grace is the orchestrator's turn to act
    /// first; without it the route races the daemon at exactly the limit.
    #[test]
    fn a_run_inside_the_grace_after_its_limit_still_holds_the_connector() {
        let limits = limits();
        // The default settings plus the grace: 21600 + 300 and 600 + 300.
        assert_eq!(limits.running_seconds, 21_900.0);
        assert_eq!(limits.start_seconds, 900.0);
        let now = 1_800_000_000.0;
        let mut running = dg_run("run-r", "STARTED", "conn-a");
        running.start_time = Some(now - 21_600.0 - 299.0);
        assert_eq!(overdue(&running, now, &limits), None);
        running.start_time = Some(now - 21_600.0 - 301.0);
        assert_eq!(overdue(&running, now, &limits), Some(Overdue::RanTooLong));
        let mut launched = dg_run("run-n", "NOT_STARTED", "conn-a");
        launched.start_time = None;
        launched.creation_time = Some(now - 600.0 - 299.0);
        assert_eq!(overdue(&launched, now, &limits), None);
        launched.creation_time = Some(now - 600.0 - 301.0);
        assert_eq!(
            overdue(&launched, now, &limits),
            Some(Overdue::NeverStarted)
        );
    }

    /// A launched run that never started is overdue after the start limit;
    /// one inside the limit is not.
    #[test]
    fn a_run_that_never_started_is_overdue_after_the_start_limit() {
        let limits = limits();
        let now = 1_800_000_000.0;
        let mut run = dg_run("run-ns", "NOT_STARTED", "conn-a");
        run.start_time = None;
        run.creation_time = Some(now - limits.start_seconds - 1.0);
        assert_eq!(overdue(&run, now, &limits), Some(Overdue::NeverStarted));
        run.creation_time = Some(now - 60.0);
        assert_eq!(overdue(&run, now, &limits), None);
    }

    /// `review round 1, R1` (QA `TC-1702`): the orchestrator queues every run
    /// and its monitoring never ends a queued one, so a run that has waited in
    /// the queue for longer than the start limit is not overdue. Before the
    /// fix the route cancelled it, which "Run now" turned into a lost run.
    #[test]
    fn a_queued_run_is_not_overdue_after_the_start_limit() {
        let limits = limits();
        let now = 1_800_000_000.0;
        let mut run = dg_run("run-q", "QUEUED", "conn-a");
        run.start_time = None;
        run.creation_time = Some(now - limits.start_seconds - 1.0);
        assert_eq!(
            overdue(&run, now, &limits),
            None,
            "a queued run inside the run limit still holds the connector"
        );
        // A run may wait in the queue longer than a run may run; past that it
        // is overdue, as the last resort for a queue that never moves.
        run.creation_time = Some(now - limits.running_seconds - 1.0);
        assert_eq!(overdue(&run, now, &limits), Some(Overdue::NeverStarted));
    }

    /// `review round 1, R1`: a `STARTING` run is measured by the orchestrator
    /// from its launch, not by its creation time, so this route never calls it
    /// overdue — the monitoring ends it after the start limit.
    #[test]
    fn a_starting_run_is_not_judged_by_when_it_was_created() {
        let limits = limits();
        let now = 1_800_000_000.0;
        let mut run = dg_run("run-s", "STARTING", "conn-a");
        run.start_time = None;
        run.creation_time = Some(now - 20.0 * 60.0);
        assert_eq!(overdue(&run, now, &limits), None);
        run.creation_time = Some(now - limits.running_seconds - 1.0);
        assert_eq!(overdue(&run, now, &limits), None);
    }

    /// Fail closed: a run whose time the orchestrator did not give is never
    /// overdue, so the 409 stays.
    #[test]
    fn a_run_with_no_time_recorded_is_never_overdue() {
        let limits = limits();
        let now = 1_800_000_000.0;
        let mut queued = dg_run("run-q", "QUEUED", "conn-a");
        queued.creation_time = None;
        assert_eq!(overdue(&queued, now, &limits), None);
        let mut started = dg_run("run-s", "STARTED", "conn-a");
        started.start_time = None;
        assert_eq!(overdue(&started, now, &limits), None);
    }

    /// A finished run never holds the connector, however old it is.
    #[test]
    fn a_finished_run_is_never_overdue() {
        let limits = limits();
        let now = 1_800_000_000.0;
        for status in ["SUCCESS", "FAILURE", "CANCELED", "CANCELING"] {
            let mut run = dg_run("run-done", status, "conn-a");
            run.start_time = Some(now - limits.running_seconds - 10_000.0);
            run.creation_time = Some(now - limits.start_seconds - 10_000.0);
            assert_eq!(overdue(&run, now, &limits), None, "{status}");
        }
    }

    #[test]
    fn connector_runs_keeps_only_this_connectors_runs_newest_first() {
        let runs = [
            dg_run("run-3", "STARTED", "conn-a"),
            dg_run("run-2", "SUCCESS", "conn-b"),
            dg_run("run-1", "SUCCESS", "conn-a"),
        ];
        let mine = connector_runs(
            &runs,
            "conn-a",
            time::OffsetDateTime::now_utc().unix_timestamp() as f64,
            &limits(),
        );
        assert_eq!(
            mine.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
            ["run-3", "run-1"]
        );
        assert_eq!(mine[0].status, "running");
        assert!(mine[0].is_active());
        assert_eq!(mine[0].overdue, None, "a run 60 s old is not overdue");
        assert_eq!(mine[1].status, "completed");
        assert!(!mine[1].is_active());
    }

    #[test]
    fn connector_runs_ignores_a_run_without_a_connector_id() {
        let mut run = dg_run("run-1", "SUCCESS", "conn-a");
        run.run_config = json!({});
        assert_eq!(
            connector_runs(&[run], "conn-a", 1_800_000_000.0, &limits()),
            [] as [crate::routes::connectors::ConnectorIngestRun; 0]
        );
    }

    use axum::body::to_bytes;
    use axum::http::Request;
    use lakehouse_auth::PermissionSet;
    use lakehouse_auth::PrincipalId;
    use serde_json::Value;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::config::Config;

    fn state_without_pool() -> AppState {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        AppState::new(Config::from_map(&env).unwrap())
    }

    /// A logged-in human principal — `PrincipalId::User`. Mirrors
    /// `routes::query`/`routes::agents`'s own test fixture of the same
    /// name.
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

    /// A service-token principal — `PrincipalId::Service`.
    fn fixture_service_principal() -> Principal {
        Principal {
            id: PrincipalId::Service(Uuid::from_u128(2)),
            tenant_ids: Vec::new(),
            display_name: "dagster-orchestrator".to_owned(),
            permissions: PermissionSet::parse("connector:manage"),
            provider: "service".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// WS5 item D3, failing-test-first: `connector_audit_event` did not
    /// exist before this task; referencing it below failed to compile
    /// with `cannot find function connector_audit_event in this scope`
    /// (confirmed by checking out the pre-fix file and running this test
    /// before adding the helper).
    #[test]
    fn connector_create_audit_event_pairs_with_connector_resource_kind() {
        let principal = fixture_user_principal();
        let event = connector_audit_event(
            &principal,
            "connector.create",
            "conn-1",
            json!({ "name": "orders-cdc", "type": "postgres-cdc" }),
            "executed",
        );
        assert_eq!(event.principal_kind.as_deref(), Some("user"));
        assert_eq!(
            event.principal_id.as_deref(),
            Some(principal.id.uuid().to_string().as_str())
        );
        assert_eq!(event.resource_kind.as_deref(), Some("connector"));
        assert_eq!(event.resource_id.as_deref(), Some("conn-1"));
        assert_eq!(event.action, "connector.create");
        assert_eq!(event.outcome, "executed");
    }

    /// A service identity's connector action must record `principal_kind:
    /// "service"`, never `"user"`.
    #[test]
    fn connector_audit_event_records_a_service_identity_as_service_not_user() {
        let principal = fixture_service_principal();
        let event = connector_audit_event(
            &principal,
            "connector.test",
            "conn-1",
            json!({}),
            "executed",
        );
        assert_eq!(event.principal_kind.as_deref(), Some("service"));
    }

    /// The connector.test call site must only ever pass `supported`/`ok`
    /// into `args` — never the raw upstream probe error message
    /// `connector_probe::probe`'s own result may carry (a host,
    /// credentials-adjacent detail). This asserts the helper's own args
    /// shape stays exactly `{ "supported": .., "ok": .. }`, so a future
    /// edit that adds `result.message` to the call site is caught by
    /// re-reading this test's fixed shape, not by trusting the call site.
    #[test]
    fn connector_test_audit_event_never_carries_the_raw_probe_error() {
        let principal = fixture_user_principal();
        let raw_probe_message =
            "connection refused: password authentication failed for user \"root\" host=10.0.0.5";
        let event = connector_audit_event(
            &principal,
            "connector.test",
            "conn-1",
            json!({ "supported": true, "ok": false }),
            "executed",
        );
        let args_str = event.args.unwrap().to_string();
        assert!(
            !args_str.contains(raw_probe_message),
            "must never embed the raw upstream probe error text"
        );
        assert_eq!(args_str, r#"{"supported":true,"ok":false}"#);
    }

    #[tokio::test]
    async fn missing_pool_is_a_503_naming_database_url() {
        let state = state_without_pool();
        let err = pool(&state).expect_err("a malformed DATABASE_URL must yield no pool");
        assert_eq!(err.status(), 503);
        assert!(err.to_string().contains("DATABASE_URL"));
    }

    #[tokio::test]
    async fn every_database_backed_route_returns_503_without_a_pool() {
        let paths = ["/api/connectors", "/api/connectors/conn-x"];
        for path in paths {
            let app = crate::routes::router(state_without_pool());
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(body.get("error").is_some(), "{path}");
        }
    }

    #[test]
    fn create_body_rejects_unknown_direction() {
        let body = CreateConnectorBody {
            name: "n".to_owned(),
            kind: "REST API".to_owned(),
            direction: "sideways".to_owned(),
            host: "h".to_owned(),
            credential: CredentialSpecBody {
                source: connectors::CredentialSource::Env,
                primary: connectors::CredentialKind::Token,
                secondary: None,
                values: None,
            },
            environment: "production".to_owned(),
            tenant: "t".to_owned(),
            tenant_id: None,
            residency: String::new(),
            capabilities: vec![],
            owner: None,
            connection: None,
        };
        assert!(!VALID_DIRECTIONS.contains(&body.direction.as_str()));
    }

    /// `credential.secondary` must parse through the request body
    /// (camelCase, per the struct's `rename_all`) and reach
    /// `CreateConnectorInput` — otherwise an API-created S3 connector can
    /// never be tested, since `probe_s3` requires both refs.
    #[test]
    fn credential_secondary_round_trips_through_the_request_body() {
        let json = serde_json::json!({
            "name": "n",
            "type": "Object storage",
            "direction": "sink",
            "host": "http://rustfs:9000|bucket",
            "credential": { "source": "env", "primary": "access_key", "secondary": "secret_key" },
            "environment": "production",
            "tenant": "t",
        });
        let body: CreateConnectorBody = serde_json::from_value(json).unwrap();
        assert_eq!(
            body.credential.secondary,
            Some(connectors::CredentialKind::SecretKey)
        );
    }

    /// Absent `credential.secondary` (e.g. a `PostgreSQL` connector, which
    /// only ever needs one credential) must still parse.
    #[test]
    fn credential_secondary_is_optional() {
        let json = serde_json::json!({
            "name": "n",
            "type": "PostgreSQL",
            "direction": "bidirectional",
            "host": "u@host:5432/db",
            "credential": { "source": "env", "primary": "password" },
            "environment": "production",
            "tenant": "t",
        });
        let body: CreateConnectorBody = serde_json::from_value(json).unwrap();
        assert_eq!(body.credential.secondary, None);
    }

    /// The regression guard this check exists for (ADR 0002 Addendum 3):
    /// a body still naming the pre-addendum `secretRef`/`secretRefSecondary`
    /// fields is refused, citing the ADR, rather than silently ignored
    /// (`CreateConnectorBody` has no field to deserialize either name
    /// into, so without this check they would simply vanish).
    #[test]
    fn create_refuses_a_body_still_naming_legacy_secret_ref_fields() {
        let body = Bytes::from(
            serde_json::json!({
                "name": "n",
                "type": "PostgreSQL",
                "direction": "source",
                "host": "h",
                "secretRef": "env:MY_SECRET",
                "environment": "production",
                "tenant": "t",
            })
            .to_string(),
        );
        let err = reject_legacy_secret_ref_fields(&body).unwrap_err();
        assert!(err.to_string().contains("ADR 0002 Addendum 3"), "{err}");
    }

    /// Same refusal for the secondary field alone.
    #[test]
    fn create_refuses_a_body_still_naming_legacy_secret_ref_secondary_field() {
        let body = Bytes::from(
            serde_json::json!({
                "name": "n",
                "type": "Object storage",
                "direction": "sink",
                "host": "h",
                "credential": { "source": "env", "primary": "access_key" },
                "secretRefSecondary": "env:MY_SECRET_2",
                "environment": "production",
                "tenant": "t",
            })
            .to_string(),
        );
        assert!(reject_legacy_secret_ref_fields(&body).is_err());
    }

    /// An ordinary body with no legacy field passes this check.
    #[test]
    fn create_accepts_a_body_with_no_legacy_secret_ref_fields() {
        let body = Bytes::from(
            serde_json::json!({
                "name": "n",
                "type": "PostgreSQL",
                "direction": "source",
                "host": "h",
                "credential": { "source": "env", "primary": "password" },
                "environment": "production",
                "tenant": "t",
            })
            .to_string(),
        );
        assert!(reject_legacy_secret_ref_fields(&body).is_ok());
    }

    /// The allowlist must never admit one of the API's own secrets again.
    /// This is the regression guard for the finding itself: the previous
    /// list was `env:POSTGRES_PASSWORD` / `env:RUSTFS_ACCESS_KEY` /
    /// `env:RUSTFS_SECRET_KEY`, and a pattern wide enough to re-admit any of
    /// them would restore the exfiltration path no matter what the
    /// route-level check does.
    #[test]
    fn allowlist_never_admits_the_apis_own_secrets() {
        for forbidden in [
            "env:POSTGRES_PASSWORD",
            "env:RUSTFS_ACCESS_KEY",
            "env:RUSTFS_SECRET_KEY",
            "env:DATABASE_URL",
            "env:CH_PASSWORD",
        ] {
            assert!(
                !crate::state::CONNECTOR_ALLOWED_SECRET_REF_PATTERNS
                    .iter()
                    .any(|pattern| lakehouse_core::secret::pattern_matches(pattern, forbidden)),
                "{forbidden:?} is one of the API's own secrets and must never match a \
                 connector-resolvable pattern"
            );
        }
    }

    /// A [`ConnectorDialInfo`] fixture for [`deprovision_postgres_connector`]
    /// unit tests — `kind`/`adapter`/`dial` vary per test, everything else
    /// is filler.
    fn dial_info(kind: &str, adapter: Option<&str>, dial: serde_json::Value) -> ConnectorDialInfo {
        ConnectorDialInfo {
            kind: kind.to_owned(),
            // Deliberately shaped so `parse_postgres_host` succeeds and the
            // connect attempt fails fast and deterministically (nothing
            // listens on 127.0.0.1:1 — same trick
            // `connector_deprovision`'s own
            // `unreachable_host_surfaces_as_connect_error_not_a_hang` test
            // uses), rather than depending on DNS behavior for an
            // unresolvable hostname.
            host: "dialuser@127.0.0.1:1/db".to_owned(),
            secret_ref: "env:TEST_CONNECTOR_PASSWORD".to_owned(),
            secret_ref_secondary: None,
            adapter: adapter.map(str::to_owned),
            dial,
        }
    }

    /// A state whose `connector_secret_resolver` always resolves
    /// `env:TEST_CONNECTOR_PASSWORD`, without touching the real process
    /// environment or the production allowlist — these tests only need
    /// credential resolution to succeed deterministically so execution
    /// reaches the real dial attempt (and its slot/publication names),
    /// never a real database.
    fn state_with_stub_secret_resolver() -> AppState {
        // SEC-15: these tests are about which slot/publication names are
        // attempted, so they aim at a loopback port nothing listens on and
        // must be allowed to reach it; the refusal of an internal target is
        // covered by `deprovision_refuses_an_internal_target_before_anything_else`.
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        env.insert(
            "CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS".to_owned(),
            "true".to_owned(),
        );
        let mut state = AppState::new(Config::from_map(&env).unwrap());
        state.connector_secret_resolver = std::sync::Arc::new(
            lakehouse_core::secret::EnvSecretResolver::with_map(HashMap::from([(
                "TEST_CONNECTOR_PASSWORD".to_owned(),
                "unused-in-this-test".to_owned(),
            )])),
        );
        state
    }

    /// WS3 plan review X4: an `adapter = "cdc"`
    /// connector's slot/publication come from `dial`, with no fallback to a
    /// slug derived from its own `id` — even when `kind` does not say
    /// "`PostgreSQL`" at all, proving the dispatch is driven by `adapter`, not
    /// `kind`. The names embedded in the resulting error are exactly what
    /// was actually attempted, since the unreachable `127.0.0.1:1` target
    /// makes [`connector_deprovision::drop_slot_and_publication`] fail
    /// deterministically at the connect step, past both the adapter
    /// dispatch and the credential resolution.
    #[tokio::test]
    async fn deprovision_reads_slot_and_publication_from_dial_for_cdc_adapter() {
        let state = state_with_stub_secret_resolver();
        let info = dial_info(
            "Custom CDC System",
            Some("cdc"),
            serde_json::json!({
                "driver": "postgres",
                // A loopback port nothing listens on (the connect fails
                // fast), rather than a made-up name that no longer reaches
                // the dial now that the target is resolved first (SEC-15).
                "host": "127.0.0.1",
                "port": 1,
                "database": "oms",
                "user": "replicator",
                "slotName": "dial_supplied_slot",
                "publicationName": "dial_supplied_pub",
            }),
        );
        let err = deprovision_postgres_connector(&state, "conn-cdc-dial-wins", &info, &[])
            .await
            .expect_err("127.0.0.1:1 refuses every connection");
        let text = err.to_string();
        assert!(
            text.contains("dial_supplied_slot") && text.contains("dial_supplied_pub"),
            "expected the error to name dial's own slot/publication: {text}"
        );
        // SEC-15: the failure is a fixed, classified sentence, never the
        // driver's own text.
        assert!(text.contains("connection refused"), "{text}");
        assert!(!text.contains("os error"), "{text}");
        // The slug this connector's `id` would derive to must never appear
        // -- proves `dial` won with NO fallback, not merely that it was
        // tried first.
        assert!(
            !text.contains("conn_cdc_dial_wins"),
            "the slug-derived name must never appear once adapter=cdc: {text}"
        );
    }

    /// `SEC-15` (K4): with the internal-address block on (the default), the
    /// clean-up of a connector aimed at a loopback host is refused with the
    /// fixed message BEFORE the credential is resolved (this state's
    /// resolver resolves nothing, so a late check would answer with the
    /// credential error instead) and BEFORE anything is dialled. `localhost`
    /// is used so the test can also assert that the resolved address is not
    /// in the message.
    #[tokio::test]
    async fn deprovision_refuses_an_internal_target_before_anything_else() {
        let state = state_without_pool();
        let info = dial_info(
            "Custom CDC System",
            Some("cdc"),
            serde_json::json!({
                "driver": "postgres",
                "host": "localhost",
                "port": 1,
                "database": "oms",
                "user": "replicator",
                "slotName": "refused_slot",
                "publicationName": "refused_pub",
            }),
        );
        let err = deprovision_postgres_connector(&state, "conn-cdc-refused", &info, &[])
            .await
            .expect_err("a loopback target must be refused");
        let ApiError::Conflict(text) = err else {
            panic!("expected the refusal as a Conflict, got {err:?}");
        };
        assert!(
            text.contains(crate::connector_probe::INTERNAL_ADDRESS_REFUSED),
            "{text}"
        );
        // `SEC-99`: the refusal names neither the host nor a resolved address.
        assert!(!text.contains("localhost"), "{text}");
        for resolved in ["127.0.0.1", "::1"] {
            assert!(!text.contains(resolved), "no resolved address: {text}");
        }
    }

    /// The exact defect this rule fixes: a `sql`-adapter connector must never
    /// have `drop_slot`/`drop_publication` attempted, however its `kind`
    /// string reads. Proven here at the unit level (rather than needing an
    /// unreachable host to prove absence indirectly): `Ok(None)` with NO
    /// dial attempt means this returns immediately, before ever resolving a
    /// credential or touching the network.
    #[tokio::test]
    async fn deprovision_never_attempted_for_a_sql_adapter_even_when_kind_says_postgresql() {
        let state = state_with_stub_secret_resolver();
        let info = dial_info(
            "PostgreSQL",
            Some("sql"),
            serde_json::json!({
                "driver": "postgres",
                "host": "warehouse.example.internal",
                "port": 5432,
                "database": "oms",
                "user": "reader",
            }),
        );
        let result =
            deprovision_postgres_connector(&state, "conn-sql-never-deprovisioned", &info, &[])
                .await
                .expect("a sql-adapter connector must never even attempt a dial");
        assert!(result.is_none());
    }

    /// The bounded legacy fallback: `adapter IS NULL` (a pre-WS3 row) and
    /// `kind` names Postgres still falls back to the slug-derived names,
    /// unchanged from before this task — proven by the connector's own `id`
    /// slug appearing in the resulting error, since no `dial` exists to
    /// provide anything else.
    #[tokio::test]
    async fn deprovision_falls_back_to_slug_derivation_only_when_adapter_is_null_and_kind_is_postgres()
     {
        let state = state_with_stub_secret_resolver();
        let info = dial_info("PostgreSQL", None, serde_json::json!({}));
        let err = deprovision_postgres_connector(&state, "conn-legacy-null-adapter", &info, &[])
            .await
            .expect_err("127.0.0.1:1 refuses every connection");
        let text = err.to_string();
        assert!(
            text.contains("conn_legacy_null_adapter_slot")
                && text.contains("conn_legacy_null_adapter_pub"),
            "expected the legacy path to fall back to the id-derived slug: {text}"
        );
    }

    /// `adapter IS NULL` and `kind` does NOT name Postgres — nothing to
    /// deprovision, same as any other non-CDC case.
    #[tokio::test]
    async fn deprovision_is_a_no_op_for_a_null_adapter_non_postgres_connector() {
        let state = state_with_stub_secret_resolver();
        let info = dial_info("Object storage", None, serde_json::json!({}));
        let result = deprovision_postgres_connector(&state, "conn-s3-warehouse", &info, &[])
            .await
            .expect("a non-Postgres, null-adapter connector must never attempt a dial");
        assert!(result.is_none());
    }

    // ── `GET /api/connectors` tenant scoping ────────────────────────────

    fn principal_with_tenants(tenant_ids: &[Uuid]) -> Principal {
        Principal {
            tenant_ids: tenant_ids.to_vec(),
            ..fixture_user_principal()
        }
    }

    fn headers_with_x_tenant(tenant_id: Uuid) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-tenant",
            tenant_id
                .to_string()
                .parse()
                .expect("uuid renders as a valid header value"),
        );
        headers
    }

    /// A principal that belongs to zero tenants gets
    /// an EMPTY list — never `403`/`404`, and never every tenant's rows.
    /// `state_without_pool()` proves this is returned BEFORE the store is
    /// ever queried: reaching `pool(&state)?` here would 503, not 200 with
    /// an empty body.
    #[tokio::test]
    async fn list_with_a_tenantless_principal_returns_an_empty_list_before_touching_the_store() {
        let state = state_without_pool();
        let principal = principal_with_tenants(&[]);
        let result = list(
            State(state),
            Some(Extension(principal)),
            axum::http::HeaderMap::new(),
        )
        .await
        .expect("a tenantless principal must get Ok(empty list), not an error");
        assert!(
            result.0.is_empty(),
            "Ok(None) from tenant_scope::resolve must render as an empty list, never every \
             tenant's connectors"
        );
    }

    /// No `Extension<Principal>` at all (the internal, non-HTTP call path
    /// `routes::ai::tools::connectors` used to take before this task) is
    /// refused with 401, not a panic or an unscoped read.
    #[tokio::test]
    async fn list_with_no_principal_extension_is_unauthorized() {
        let state = state_without_pool();
        let err = list(State(state), None, axum::http::HeaderMap::new())
            .await
            .expect_err("no principal must be refused");
        assert_eq!(err.0.status(), 401);
    }

    /// `X-Tenant` naming a tenant the principal does not belong to is a
    /// 404 (via `tenant_scope::resolve`'s own contract), propagated
    /// through this route's own `?` rather than swallowed.
    #[tokio::test]
    async fn list_with_a_foreign_x_tenant_header_is_not_found() {
        let state = state_without_pool();
        let principal = principal_with_tenants(&[Uuid::from_u128(1)]);
        let headers = headers_with_x_tenant(Uuid::from_u128(2)); // not a member
        let err = list(State(state), Some(Extension(principal)), headers)
            .await
            .expect_err("a foreign X-Tenant must be refused");
        assert_eq!(err.0.status(), 404);
    }

    // ── PATCH validation (pure) ──────────────────────────────────────────

    fn update_body(json: serde_json::Value) -> UpdateConnectorBody {
        serde_json::from_value(json).expect("valid PATCH body")
    }

    #[test]
    fn update_input_keeps_only_the_fields_sent() {
        let input = update_input(update_body(
            json!({ "name": " renamed ", "residency": "id" }),
        ))
        .unwrap();
        assert_eq!(input.name.as_deref(), Some("renamed"));
        assert_eq!(input.residency.as_deref(), Some("id"));
        assert!(input.direction.is_none() && input.environment.is_none() && input.host.is_none());
    }

    #[test]
    fn update_input_refuses_blank_fields_bad_directions_and_empty_updates() {
        for body in [
            json!({ "name": "  " }),
            json!({ "direction": "sideways" }),
            json!({}),
        ] {
            assert!(update_input(update_body(body.clone())).is_err(), "{body}");
        }
    }

    /// `SRC-8` D1: the policy is a patchable field; the four values pass and
    /// anything else is refused (the column's CHECK is the second guard).
    #[test]
    fn update_input_takes_the_four_schema_change_policies_and_refuses_others() {
        for policy in ["apply_non_breaking", "apply_all", "ask_first", "pause"] {
            let input = update_input(update_body(json!({ "schemaChangePolicy": policy }))).unwrap();
            assert_eq!(input.schema_change_policy.as_deref(), Some(policy));
        }
        for bad in ["Pause", "apply-all", "", "  "] {
            assert!(
                update_input(update_body(json!({ "schemaChangePolicy": bad }))).is_err(),
                "{bad:?}"
            );
        }
    }

    /// Type, tenant, credential and dial each have their own route; naming
    /// one in a PATCH gets a pointer to it, not a silent drop.
    #[test]
    fn patch_refuses_fields_owned_by_other_routes_with_a_pointer() {
        for (body, route) in [
            (json!({ "type": "MySQL" }), "create a new connector"),
            (json!({ "tenantId": "x" }), "/tenant"),
            (json!({ "credential": {} }), "/credential"),
            (json!({ "dial": {} }), "/ingest-spec"),
        ] {
            let bytes = Bytes::from(serde_json::to_vec(&body).unwrap());
            let Err(ApiError::BadRequest(message)) = reject_non_patchable_fields(&bytes) else {
                panic!("{body} must be refused");
            };
            assert!(message.contains(route), "{message}");
        }
        let fine = Bytes::from(serde_json::to_vec(&json!({ "name": "n" })).unwrap());
        assert!(reject_non_patchable_fields(&fine).is_ok());
    }

    mod create_and_update_routes {
        use lakehouse_auth::{PermissionSet, PrincipalId};
        use lakehouse_store::identity::{self, CreateTenantInput};

        use super::super::*;
        use crate::config::Config;

        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database"),
            )
        }

        fn state_for(pool: &sqlx::PgPool) -> AppState {
            state_for_env(pool, &[])
        }

        fn state_for_env(pool: &sqlx::PgPool, overrides: &[(&str, &str)]) -> AppState {
            let mut env = std::collections::HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            for (key, value) in overrides {
                env.insert((*key).to_owned(), (*value).to_owned());
            }
            AppState::new(Config::from_map(&env).expect("a valid test Config"))
        }

        async fn seed_tenant(pool: &sqlx::PgPool, name: &str, slug: &str) -> uuid::Uuid {
            identity::create_tenant(
                pool,
                &CreateTenantInput {
                    name: name.to_owned(),
                    slug: slug.to_owned(),
                    plan: "Standard".to_owned(),
                    residency: "ID".to_owned(),
                },
            )
            .await
            .expect("create a test tenant")
            .id
            .parse()
            .expect("create_tenant returns a UUID-shaped id")
        }

        fn principal_in(tenant_ids: &[uuid::Uuid]) -> Extension<Principal> {
            Extension(Principal {
                id: PrincipalId::User(uuid::Uuid::nil()),
                tenant_ids: tenant_ids.to_vec(),
                display_name: "Creator".to_owned(),
                permissions: PermissionSet::parse("connector:manage"),
                provider: "local".to_owned(),
                must_change_password: false,
                role_names: Vec::new(),
            })
        }

        /// An operator-provisioned (`env`) credential, so these tests never
        /// touch the managed store's fixed `/run/secrets` directory.
        fn create_body(name: &str, tenant_id: Option<uuid::Uuid>) -> Bytes {
            let mut body = json!({
                "name": name, "type": "PostgreSQL", "direction": "source",
                "host": "db.internal",
                "credential": { "source": "env", "primary": "password" },
                "environment": "staging", "tenant": "typed by the user", "residency": "ID",
            });
            if let Some(tenant_id) = tenant_id {
                body["tenantId"] = json!(tenant_id.to_string());
            }
            Bytes::from(serde_json::to_vec(&body).expect("serialize"))
        }

        /// The bug this closes: a console-created connector used to have
        /// `tenant_id = NULL` and was invisible to everyone, its creator
        /// included. It now lands in the caller's active tenant, named
        /// after the tenant row — not whatever text was typed.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_lands_in_the_callers_active_tenant(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let tenant = seed_tenant(&pool, "Acme Co", "acme-create").await;

            let (status, ApiJson(created)) = create(
                State(state),
                Some(principal_in(&[tenant])),
                HeaderMap::new(),
                create_body("visible to its creator", None),
            )
            .await
            .expect("create should succeed");
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(created.connector.tenant, "Acme Co");

            let listed = connectors::list_connectors(
                &pool,
                &connectors::ConnectorFilter {
                    tenant_id: Some(tenant),
                },
            )
            .await
            .expect("list");
            assert!(listed.iter().any(|c| c.id == created.connector.id));
        }

        /// A tenant the caller does not belong to is refused as "not
        /// found", and no connector row is left behind.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_refuses_a_tenant_the_caller_is_not_in(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let mine = seed_tenant(&pool, "Mine", "mine").await;
            let theirs = seed_tenant(&pool, "Theirs", "theirs").await;

            let err = create(
                State(state),
                Some(principal_in(&[mine])),
                HeaderMap::new(),
                create_body("smuggled", Some(theirs)),
            )
            .await
            .expect_err("a foreign tenant must be refused");
            assert_eq!(err.0.status(), 404);
            let all = connectors::list_connectors(&pool, &connectors::ConnectorFilter::default())
                .await
                .expect("list");
            assert!(all.iter().all(|c| c.name != "smuggled"));
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn patch_renames_and_the_detail_reads_the_new_values_back(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let tenant = seed_tenant(&pool, "Acme Co", "acme-patch").await;
            let (_, ApiJson(created)) = create(
                State(state.clone()),
                Some(principal_in(&[tenant])),
                HeaderMap::new(),
                create_body("before rename", None),
            )
            .await
            .expect("create");
            let id = created.connector.id.clone();

            let ApiJson(updated) = update(
                State(state.clone()),
                Some(principal_in(&[tenant])),
                Path(id.clone()),
                Bytes::from_static(br#"{"name":"after rename","residency":"id-jakarta"}"#),
            )
            .await
            .expect("patch should succeed");
            assert_eq!(updated.name, "after rename");

            let ApiJson(detail) = super::super::detail(State(state), Path(id))
                .await
                .expect("detail");
            assert_eq!(detail.residency, "id-jakarta");
            assert_eq!(detail.tenant_id, Some(tenant.to_string()));
        }

        /// `ADM-5` D12: creating a connector of a switched-off type is
        /// refused with the fixed 400 message and leaves no row behind.
        #[sqlx::test(migrations = "../../migrations")]
        async fn create_refuses_a_switched_off_connector_type(pool: sqlx::PgPool) {
            let state = state_for_env(&pool, &[("LAKEHOUSE_DISABLED_CONNECTOR_TYPES", "Kafka")]);
            let tenant = seed_tenant(&pool, "Acme Co", "acme-kafka-off").await;
            let mut body: serde_json::Value =
                serde_json::from_slice(&create_body("kafka-off", None)).unwrap();
            body["type"] = json!("Kafka");
            let body = Bytes::from(serde_json::to_vec(&body).unwrap());

            let err = create(
                State(state),
                Some(principal_in(&[tenant])),
                HeaderMap::new(),
                body,
            )
            .await
            .expect_err("a switched-off connector type must be refused");
            assert_eq!(err.0.status(), 400);
            assert_eq!(
                err.0.to_string(),
                crate::modules::CONNECTOR_TYPE_SWITCHED_OFF_MESSAGE
            );
            let all = connectors::list_connectors(&pool, &connectors::ConnectorFilter::default())
                .await
                .unwrap();
            assert!(all.iter().all(|c| c.name != "kafka-off"));
        }

        /// `ADM-5` D12: updating an existing connector whose type is
        /// switched off is refused with the fixed 400 message.
        #[sqlx::test(migrations = "../../migrations")]
        async fn update_refuses_a_switched_off_connector_type(pool: sqlx::PgPool) {
            let state = state_for_env(&pool, &[("LAKEHOUSE_DISABLED_CONNECTOR_TYPES", "Kafka")]);
            let tenant = seed_tenant(&pool, "Acme Co", "acme-kafka-update-off").await;
            let (created, _) = connectors::create_connector(
                &pool,
                &connectors::CreateConnectorInput {
                    name: "kafka-existing".to_owned(),
                    kind: "Kafka".to_owned(),
                    direction: "source".to_owned(),
                    host: "kafka.invalid:9092".to_owned(),
                    credential: connectors::CredentialSpec {
                        source: connectors::CredentialSource::Env,
                        primary: connectors::CredentialKind::Password,
                        secondary: None,
                    },
                    environment: "production".to_owned(),
                    tenant: "Acme Co".to_owned(),
                    residency: "ID".to_owned(),
                    capabilities: Vec::new(),
                    owner: None,
                },
            )
            .await
            .expect("seed a Kafka connector");
            connectors::assign_tenant(&pool, &created.id, tenant)
                .await
                .expect("assign the tenant");

            let err = update(
                State(state),
                Some(principal_in(&[tenant])),
                Path(created.id.clone()),
                Bytes::from_static(br#"{"name":"renamed"}"#),
            )
            .await
            .expect_err("a switched-off connector type must not be editable");
            assert_eq!(err.0.status(), 400);
            assert_eq!(
                err.0.to_string(),
                crate::modules::CONNECTOR_TYPE_SWITCHED_OFF_MESSAGE
            );
            let ApiJson(detail) = super::super::detail(State(state_for(&pool)), Path(created.id))
                .await
                .expect("detail");
            assert_eq!(detail.connector.name, "kafka-existing");
        }

        /// `ADM-5` D12: the type picker drops switched-off types and keeps
        /// the rest, including unsupported roadmap types.
        #[sqlx::test(migrations = "../../migrations")]
        async fn list_types_drops_a_switched_off_connector_type(pool: sqlx::PgPool) {
            let state = state_for_env(&pool, &[("LAKEHOUSE_DISABLED_CONNECTOR_TYPES", "Kafka")]);
            let ApiJson(types) = super::super::list_types(State(state))
                .await
                .expect("list connector types");
            assert!(types.iter().all(|t| t.name != "Kafka"));
            assert!(types.iter().any(|t| t.name == "PostgreSQL"));
            assert!(types.iter().any(|t| t.name == "MongoDB"));
        }
    }

    /// `PUT /api/connectors/{id}/tenant` route tests.
    mod assign_tenant_route {
        use lakehouse_store::identity::{self, CreateTenantInput};

        use super::super::*;
        use crate::config::Config;

        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database"),
            )
        }

        fn state_for(pool: &sqlx::PgPool) -> AppState {
            let mut env = std::collections::HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        async fn seed_tenant(pool: &sqlx::PgPool, slug: &str) -> uuid::Uuid {
            let tenant = identity::create_tenant(
                pool,
                &CreateTenantInput {
                    name: "Acme Co".to_owned(),
                    slug: slug.to_owned(),
                    plan: "Standard".to_owned(),
                    residency: "US".to_owned(),
                },
            )
            .await
            .expect("create a test tenant");
            tenant
                .id
                .parse()
                .expect("create_tenant returns a UUID-shaped id")
        }

        /// A connector with `tenant_id = NULL` — `create_connector` never
        /// sets it, matching every connector a real deployment creates
        /// after `0042_tenant_provisioning.sql` (whose own backfill only
        /// touches the two seeded rows).
        async fn seed_connector_with_null_tenant(pool: &sqlx::PgPool, name: &str) -> String {
            let created = connectors::create_connector(
                pool,
                &connectors::CreateConnectorInput {
                    name: name.to_owned(),
                    kind: "PostgreSQL CDC".to_owned(),
                    direction: "source".to_owned(),
                    host: "db.internal:5432".to_owned(),
                    credential: connectors::CredentialSpec {
                        source: connectors::CredentialSource::Env,
                        primary: connectors::CredentialKind::Password,
                        secondary: None,
                    },
                    environment: "staging".to_owned(),
                    tenant: "Acme Co".to_owned(),
                    residency: "US".to_owned(),
                    capabilities: Vec::new(),
                    owner: None,
                },
            )
            .await
            .expect("create a test connector");
            let (connector, _credential_names) = created;
            connector.id
        }

        fn assign_body(tenant_id: uuid::Uuid) -> Bytes {
            Bytes::from(
                serde_json::to_vec(&json!({ "tenantId": tenant_id.to_string() }))
                    .expect("serialize"),
            )
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn assigns_and_is_then_visible_in_the_scoped_list(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let tenant_id = seed_tenant(&pool, "c6-assign").await;
            let connector_id = seed_connector_with_null_tenant(&pool, "c6-connector").await;

            let status = assign_connector_tenant(
                State(state),
                Path(connector_id.clone()),
                assign_body(tenant_id),
            )
            .await
            .expect("assignment should succeed");
            assert_eq!(status, StatusCode::NO_CONTENT);

            let rows = connectors::list_connectors(
                &pool,
                &connectors::ConnectorFilter {
                    tenant_id: Some(tenant_id),
                },
            )
            .await
            .expect("list_connectors should succeed");
            assert!(
                rows.iter().any(|r| r.id == connector_id),
                "the assigned connector must now be visible in its tenant's scoped list"
            );
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn refuses_an_unknown_tenant_id_with_404(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let connector_id = seed_connector_with_null_tenant(&pool, "c6-orphan").await;
            let unknown_tenant = uuid::Uuid::new_v4();

            let err = assign_connector_tenant(
                State(state),
                Path(connector_id),
                assign_body(unknown_tenant),
            )
            .await
            .expect_err("an unknown tenant id must be refused");
            assert_eq!(err.0.status(), 404);
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn refuses_an_unknown_connector_id_with_404(pool: sqlx::PgPool) {
            let state = state_for(&pool);
            let tenant_id = seed_tenant(&pool, "c6-no-connector").await;

            let err = assign_connector_tenant(
                State(state),
                Path("does-not-exist".to_owned()),
                assign_body(tenant_id),
            )
            .await
            .expect_err("an unknown connector id must be refused");
            assert_eq!(err.0.status(), 404);
        }
    }

    // ── ADR 0002 Addendum 4: user-supplied (managed) credentials ────────

    fn values_body(json: serde_json::Value) -> CredentialValuesBody {
        serde_json::from_value(json).expect("valid credential.values body")
    }

    #[test]
    fn credential_values_are_optional() {
        let result = credential_values(connectors::CredentialSource::Managed, false, None).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn managed_credential_values_are_accepted() {
        let result = credential_values(
            connectors::CredentialSource::Managed,
            true,
            Some(values_body(
                json!({ "primary": "access", "secondary": "secret" }),
            )),
        )
        .unwrap()
        .expect("values present");
        assert_eq!(result.primary.expose_secret(), "access");
        assert_eq!(result.secondary.unwrap().expose_secret(), "secret");
    }

    /// A value sent with an operator-provisioned source would be silently
    /// dropped (the API never writes env/file credentials) — refused.
    #[test]
    fn values_with_an_operator_source_are_refused() {
        for source in [
            connectors::CredentialSource::Env,
            connectors::CredentialSource::File,
        ] {
            let err =
                credential_values(source, false, Some(values_body(json!({ "primary": "pw" }))))
                    .err()
                    .expect("must be refused");
            assert!(matches!(err, ApiError::BadRequest(_)), "{source:?}");
        }
    }

    #[test]
    fn a_secondary_value_without_a_secondary_slot_is_refused() {
        let err = credential_values(
            connectors::CredentialSource::Managed,
            false,
            Some(values_body(json!({ "primary": "pw", "secondary": "x" }))),
        )
        .err()
        .expect("must be refused");
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    /// A two-part credential stored half would be reported as stored and
    /// never authenticate — refused before any row exists.
    #[test]
    fn a_declared_secondary_slot_without_its_value_is_refused() {
        let err = credential_values(
            connectors::CredentialSource::Managed,
            true,
            Some(values_body(json!({ "primary": "access-only" }))),
        )
        .err()
        .expect("must be refused");
        let ApiError::BadRequest(message) = err else {
            panic!("expected 400");
        };
        assert!(message.contains("secondary is required"), "{message}");
    }

    fn credential_info(
        adapter: Option<&str>,
        primary: &str,
        secondary: Option<&str>,
    ) -> ConnectorDialInfo {
        ConnectorDialInfo {
            kind: "test".to_owned(),
            host: "unused".to_owned(),
            secret_ref: primary.to_owned(),
            secret_ref_secondary: secondary.map(str::to_owned),
            adapter: adapter.map(str::to_owned),
            dial: json!({}),
        }
    }

    fn set_body(json: serde_json::Value) -> SetCredentialBody {
        serde_json::from_value(json).expect("valid set-credential body")
    }

    fn managed(kind: connectors::CredentialKind) -> String {
        connectors::derive_secret_ref("conn-x", connectors::CredentialSource::Managed, kind)
    }

    /// A `PostgreSQL` connector reads one password; a second credential
    /// would be stored and never used.
    #[test]
    fn slot_changes_refuses_a_secondary_for_a_one_credential_connector() {
        let info = credential_info(
            Some("sql"),
            &managed(connectors::CredentialKind::Password),
            None,
        );
        let err = slot_changes(
            "conn-x",
            &info,
            set_body(json!({
                "primary": { "kind": "password", "value": "pw" },
                "secondary": { "kind": "token", "value": "t" }
            })),
        )
        .err()
        .expect("must be refused");
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    /// A REST connector moving to basic auth gains a second credential.
    #[test]
    fn slot_changes_accepts_a_new_secondary_for_a_rest_connector() {
        let info = credential_info(
            Some("rest"),
            &managed(connectors::CredentialKind::Token),
            None,
        );
        let changes = slot_changes(
            "conn-x",
            &info,
            set_body(json!({
                "primary": { "kind": "access_key", "value": "user" },
                "secondary": { "kind": "password", "value": "pw" }
            })),
        )
        .expect("a rest connector can have two credentials");
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[1].old_ref, None);
    }

    /// Changing one slot to the kind the other slot already has would make
    /// both name one file, and each write overwrite the other.
    #[test]
    fn slot_changes_refuses_a_kind_the_other_slot_already_has() {
        let info = credential_info(
            Some("files"),
            &managed(connectors::CredentialKind::AccessKey),
            Some(&managed(connectors::CredentialKind::SecretKey)),
        );
        let err = slot_changes(
            "conn-x",
            &info,
            set_body(json!({ "primary": { "kind": "secret_key", "value": "v" } })),
        )
        .err()
        .expect("must be refused");
        let ApiError::BadRequest(message) = err else {
            panic!("expected 400");
        };
        assert!(message.contains("different kinds"), "{message}");
    }

    #[test]
    fn slot_changes_refuses_the_same_kind_for_both_slots() {
        let info = credential_info(
            Some("files"),
            &managed(connectors::CredentialKind::AccessKey),
            None,
        );
        let err = slot_changes(
            "conn-x",
            &info,
            set_body(json!({
                "primary": { "kind": "password", "value": "a" },
                "secondary": { "kind": "password", "value": "b" }
            })),
        )
        .err()
        .expect("must be refused");
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    /// Changing the sign-in method (REST bearer to basic) in the same edit:
    /// the probe must test the new credential with the NEW settings.
    #[test]
    fn candidate_dial_info_tests_with_the_pending_connection_settings() {
        let info = credential_info(
            Some("rest"),
            &managed(connectors::CredentialKind::Token),
            None,
        );
        let changes = slot_changes(
            "conn-x",
            &info,
            set_body(json!({
                "primary": { "kind": "access_key", "value": "user" },
                "secondary": { "kind": "password", "value": "pw" }
            })),
        )
        .unwrap();
        let basic = json!({
            "baseUrl": "https://api.example.com",
            "auth": { "type": "basic" },
            "pagination": { "type": "none" },
            "endpoints": [{ "path": "/orders", "recordsPath": null }]
        });
        let candidate = candidate_dial_info(&info, &changes, Some(basic.clone())).unwrap();
        assert_eq!(candidate.dial, basic);
        assert_eq!(
            candidate.secret_ref,
            managed(connectors::CredentialKind::AccessKey)
        );
        assert_eq!(
            candidate.secret_ref_secondary,
            Some(managed(connectors::CredentialKind::Password))
        );
    }

    #[test]
    fn candidate_dial_info_refuses_settings_that_do_not_parse() {
        let info = credential_info(
            Some("rest"),
            &managed(connectors::CredentialKind::Token),
            None,
        );
        let err = candidate_dial_info(&info, &[], Some(json!({ "baseUrl": 42 })))
            .err()
            .expect("must be refused");
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    fn rest_dial(base_url: &str, auth: &str) -> serde_json::Value {
        json!({
            "baseUrl": base_url,
            "auth": { "type": auth },
            "pagination": { "type": "none" },
            "endpoints": []
        })
    }

    /// `SEC-14`: settings that move a two-credential connector to another
    /// host, sent with only one of its credentials, are refused with the
    /// fixed 409 before any probe — the stored other slot would otherwise be
    /// resolved and sent to the new host.
    #[test]
    fn candidate_dial_info_refuses_a_re_pointing_dial_without_every_slot() {
        let mut info = credential_info(
            Some("rest"),
            &managed(connectors::CredentialKind::AccessKey),
            Some(&managed(connectors::CredentialKind::Password)),
        );
        info.dial = rest_dial("https://api.example.com", "basic");
        let moved = rest_dial("https://elsewhere.example.com", "basic");

        let primary_only = slot_changes(
            "conn-x",
            &info,
            set_body(json!({ "primary": { "kind": "access_key", "value": "user" } })),
        )
        .unwrap();
        let err = candidate_dial_info(&info, &primary_only, Some(moved.clone()))
            .err()
            .expect("must be refused");
        let ApiError::Conflict(message) = err else {
            panic!("expected 409");
        };
        assert_eq!(message, REPOINT_NEEDS_CREDENTIALS);

        let neither = candidate_dial_info(&info, &[], Some(moved.clone()))
            .err()
            .expect("must be refused");
        assert!(matches!(neither, ApiError::Conflict(_)));

        let both = slot_changes(
            "conn-x",
            &info,
            set_body(json!({
                "primary": { "kind": "access_key", "value": "user" },
                "secondary": { "kind": "password", "value": "pw" }
            })),
        )
        .unwrap();
        let candidate = candidate_dial_info(&info, &both, Some(moved.clone())).unwrap();
        assert_eq!(candidate.dial, moved);
    }

    /// Settings that keep the target (same host, default port written out,
    /// other pagination) are tested with the stored credentials as before.
    #[test]
    fn candidate_dial_info_accepts_settings_that_keep_the_target_with_one_slot() {
        let mut info = credential_info(
            Some("rest"),
            &managed(connectors::CredentialKind::AccessKey),
            Some(&managed(connectors::CredentialKind::Password)),
        );
        info.dial = rest_dial("https://api.example.com", "basic");
        let mut same = rest_dial("https://API.example.com:443/v2", "basic");
        same["pagination"] = json!({ "type": "page", "param": "p" });

        let primary_only = slot_changes(
            "conn-x",
            &info,
            set_body(json!({ "primary": { "kind": "access_key", "value": "user" } })),
        )
        .unwrap();
        candidate_dial_info(&info, &primary_only, Some(same))
            .expect("the target is the same, so one slot may change alone");
    }

    #[test]
    fn slots_cover_names_what_each_slot_count_needs() {
        assert!(slots_cover(0, false, false));
        assert!(!slots_cover(1, false, false));
        assert!(slots_cover(1, true, false));
        assert!(!slots_cover(2, true, false));
        assert!(!slots_cover(2, false, true));
        assert!(slots_cover(2, true, true));
    }

    fn host_row(adapter: Option<&str>, host: &str) -> ConnectorDialInfo {
        let mut info = credential_info(adapter, "env:X", None);
        info.host = host.to_owned();
        info
    }

    /// `SEC-14` (D4), narrowed by `SEC-25` (b): only a connector that dials
    /// from its `host` column (no adapter — the legacy `kind` dispatch)
    /// cannot have it changed through `PATCH`. A connector WITH an adapter
    /// dials from `dial`, so the column is a label — including `files`,
    /// whose target since `SRC-6` is `dial.protocol`/`dial.endpoint`/
    /// `dial.bucket`, never `host` (the old rule refused it and protected
    /// nothing). Repeating the stored value is accepted either way.
    #[test]
    fn host_change_refusal_covers_the_rows_that_dial_from_host() {
        let legacy = host_row(None, "lakehouse@db:5432/lakehouse");
        let sql = host_row(Some("sql"), "label");

        let err = host_change_refusal(&legacy, "lakehouse@other:5432/lakehouse")
            .expect("a changed host must be refused");
        let ApiError::Conflict(message) = err else {
            panic!("expected 409");
        };
        assert_eq!(message, HOST_CHANGE_NEEDS_CREDENTIALS);
        assert!(host_change_refusal(&legacy, " LAKEHOUSE@db:5432/lakehouse ").is_none());
        assert!(host_change_refusal(&sql, "another label").is_none());
        for adapter in ["files", "cdc", "rest", "sheets", "mongodb", "kafka", "sftp"] {
            assert!(host_change_refusal(&host_row(Some(adapter), "x"), "y").is_none());
        }
    }

    /// Two slots trading kinds end up naming different files, so it is
    /// allowed.
    #[test]
    fn slot_changes_allows_two_slots_to_trade_kinds() {
        let info = credential_info(
            Some("rest"),
            &managed(connectors::CredentialKind::AccessKey),
            Some(&managed(connectors::CredentialKind::Password)),
        );
        let changes = slot_changes(
            "conn-x",
            &info,
            set_body(json!({
                "primary": { "kind": "password", "value": "a" },
                "secondary": { "kind": "access_key", "value": "b" }
            })),
        )
        .expect("trading kinds is allowed");
        assert_eq!(
            changes[0].new_ref,
            managed(connectors::CredentialKind::Password)
        );
        assert_eq!(
            changes[1].new_ref,
            managed(connectors::CredentialKind::AccessKey)
        );
    }

    /// A value the resolvers would read back trimmed is refused before any
    /// row is created, and the error names the slot but never the value.
    #[test]
    fn a_padded_value_is_refused_without_echoing_it() {
        let err = credential_values(
            connectors::CredentialSource::Managed,
            false,
            Some(values_body(json!({ "primary": " hunter2 " }))),
        )
        .err()
        .expect("must be refused");
        let ApiError::BadRequest(message) = err else {
            panic!("expected 400");
        };
        assert!(message.contains("credential.values.primary"), "{message}");
        assert!(!message.contains("hunter2"), "{message}");
    }

    #[test]
    fn an_unknown_values_slot_is_refused() {
        let parsed: Result<CredentialValuesBody, _> =
            serde_json::from_value(json!({ "primary": "pw", "tertiary": "x" }));
        assert!(parsed.is_err());
    }

    /// Every request body that carries a credential derives `Debug`; none
    /// of them may print the value.
    #[test]
    fn debug_of_a_body_carrying_a_credential_never_prints_it() {
        let create: CreateConnectorBody = serde_json::from_value(json!({
            "name": "n", "type": "PostgreSQL", "direction": "source", "host": "db.internal",
            "credential": {
                "source": "managed", "primary": "password",
                "values": { "primary": "hunter2-create" }
            },
            "environment": "production", "tenant": "t"
        }))
        .unwrap();
        let set: SetCredentialBody = serde_json::from_value(json!({
            "primary": { "kind": "password", "value": "hunter2-set" }
        }))
        .unwrap();
        let rendered = format!("{create:?} {set:?}");
        assert!(!rendered.contains("hunter2"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
    }

    #[test]
    fn set_credential_body_refuses_unknown_fields() {
        for body in [
            json!({ "primary": { "kind": "password", "value": "pw" }, "source": "env" }),
            json!({ "primary": { "kind": "password", "value": "pw", "slot": "primary" } }),
        ] {
            let parsed: Result<SetCredentialBody, _> = serde_json::from_value(body.clone());
            assert!(parsed.is_err(), "{body}");
        }
    }

    fn ingestible(id: &str, adapter: &str, cron: Option<&str>) -> connectors::IngestibleConnector {
        connectors::IngestibleConnector {
            id: id.to_owned(),
            kind: "PostgreSQL".to_owned(),
            adapter: adapter.to_owned(),
            ingest_mode: if adapter == "cdc" { "cdc" } else { "batch" }.to_owned(),
            dial: json!({}),
            source_objects: json!([]),
            schedule_cron: cron.map(str::to_owned),
            secret_ref: format!("file:/run/secrets/connector_managed_{id}_password"),
            secret_ref_secondary: None,
            paused: false,
            schema_change_policy: "apply_non_breaking".to_owned(),
        }
    }

    /// The schedule sensor's window: a connector is due when its cron
    /// fires after `dueAfter` and no later than `dueUntil`; `cdc` and an
    /// unscheduled connector never are.
    #[test]
    fn is_due_follows_the_cron_and_leaves_out_cdc_and_manual_connectors() {
        let until = time::macros::datetime!(2026 - 09 - 30 02:00:00 UTC);
        let after = until - time::Duration::minutes(1);
        assert!(is_due(
            &ingestible("a", "sql", Some("0 2 * * *")),
            after,
            until
        ));
        assert!(!is_due(
            &ingestible("b", "sql", Some("0 3 * * *")),
            after,
            until
        ));
        assert!(!is_due(
            &ingestible("c", "cdc", Some("0 2 * * *")),
            after,
            until
        ));
        assert!(!is_due(&ingestible("d", "sql", None), after, until));
    }

    /// `SRC-8` F6: a paused connector is left out of the due list even when
    /// its cron fires in the window.
    #[test]
    fn is_due_leaves_out_a_paused_connector() {
        let until = time::macros::datetime!(2026 - 09 - 30 02:00:00 UTC);
        let after = until - time::Duration::minutes(1);
        let mut paused = ingestible("p", "sql", Some("0 2 * * *"));
        assert!(is_due(&paused, after, until));
        paused.paused = true;
        assert!(!is_due(&paused, after, until));
    }

    #[test]
    fn due_window_takes_both_bounds_or_neither() {
        let query = |after: Option<&str>, until: Option<&str>| IngestibleQuery {
            due_after: after.map(str::to_owned),
            due_until: until.map(str::to_owned),
        };
        assert!(due_window(&query(None, None)).unwrap().is_none());
        let (after, until) = due_window(&query(
            Some("2026-09-30T01:59:00+00:00"),
            Some("2026-09-30T02:00:00+00:00"),
        ))
        .unwrap()
        .unwrap();
        assert_eq!(until - after, time::Duration::minutes(1));
        assert!(due_window(&query(Some("2026-09-30T01:59:00+00:00"), None)).is_err());
        assert!(due_window(&query(Some("yesterday"), Some("2026-09-30T02:00:00+00:00"))).is_err());
    }

    fn spec(adapter: &str, cron: Option<&str>) -> connectors::IngestSpec {
        connectors::IngestSpec {
            adapter: Some(adapter.to_owned()),
            ingest_mode: Some("batch".to_owned()),
            dial: json!({}),
            source_objects: json!([]),
            schedule_cron: cron.map(str::to_owned),
            secret_refs: connectors::IngestSecretRefs {
                primary: "file:/run/secrets/x".to_owned(),
                secondary: None,
            },
        }
    }

    /// `nextRunAt` sits next to the stored spec's own fields, and is `null`
    /// where nothing is scheduled to run.
    #[test]
    fn ingest_spec_response_adds_the_next_run() {
        let now = time::macros::datetime!(2026 - 09 - 30 01:30:00 UTC);
        let body = |adapter: &str, cron: Option<&str>, paused: bool| {
            serde_json::to_value(IngestSpecResponse::new(spec(adapter, cron), now, paused)).unwrap()
        };
        let scheduled = body("sql", Some("0 2 * * *"), false);
        assert_eq!(scheduled["nextRunAt"], "2026-09-30T02:00:00Z");
        assert_eq!(scheduled["scheduleCron"], "0 2 * * *");
        assert_eq!(scheduled["adapter"], "sql");
        assert!(body("sql", None, false)["nextRunAt"].is_null());
        assert!(body("cdc", Some("0 2 * * *"), false)["nextRunAt"].is_null());
        // `SRC-75` D6: the scheduler skips a paused connector, so no next run
        // is promised; the schedule itself is still there.
        let paused = body("sql", Some("0 2 * * *"), true);
        assert!(paused["nextRunAt"].is_null());
        assert_eq!(paused["scheduleCron"], "0 2 * * *");
    }
    // ── SRC-12 part B: a credential can be a reference ───────────────────

    static VAULT_PREFIXES: std::sync::LazyLock<Vec<String>> =
        std::sync::LazyLock::new(|| vec!["vault:secret/".to_owned()]);

    fn vault_policy(typed_allowed: bool) -> CredentialPolicy<'static> {
        CredentialPolicy {
            manager: Some(SecretManagerKind::Vault),
            typed_allowed,
            prefixes: &VAULT_PREFIXES,
            tenant: None,
        }
    }

    /// `SRC-12 review B1 BLOCKER 1`: no prefixes, no reference; outside them,
    /// none either; `{tenant}` is the connector's own tenant.
    #[test]
    fn a_reference_must_lie_under_an_allowed_prefix() {
        let info = credential_info(Some("sql"), "env:CONNECTOR_X_PASSWORD", None);
        let body = |reference: &str| set_body(json!({ "primary": { "reference": reference } }));
        let message_of = |result: Result<Vec<SlotChange>, ApiError>| match result {
            Err(ApiError::BadRequest(message)) => message,
            _ => panic!("expected 400"),
        };
        let mut policy = vault_policy(true);
        let none: [String; 0] = [];
        policy.prefixes = &none;
        assert_eq!(
            message_of(slot_changes_with(
                "c",
                &info,
                body("vault:secret/a#k"),
                policy
            )),
            manager_refs::NO_PREFIXES_TEXT
        );
        let tenant_prefixes = ["vault:secret/tenants/{tenant}/".to_owned()];
        policy.prefixes = &tenant_prefixes;
        policy.tenant = Some("t1");
        assert!(slot_changes_with("c", &info, body("vault:secret/tenants/t1/a#k"), policy).is_ok());
        for outside in [
            "vault:secret/tenants/t2/a#k",
            "vault:secret/tenants/t1/../t2/a#k",
            "vault:secret/other/a#k",
        ] {
            let result = slot_changes_with("c", &info, body(outside), policy);
            assert!(matches!(result, Err(ApiError::BadRequest(_))), "{outside}");
        }
        policy.tenant = None;
        assert_eq!(
            message_of(slot_changes_with(
                "c",
                &info,
                body("vault:secret/tenants/t1/a#k"),
                policy
            )),
            manager_refs::OUTSIDE_PREFIXES_TEXT
        );
    }

    /// A reference is its own ref: nothing is derived, nothing is written, and
    /// the file the slot used to name is the old ref (removed after the swap).
    #[test]
    fn a_reference_is_its_own_ref_and_has_nothing_to_store() {
        let info = credential_info(
            Some("sql"),
            &managed(connectors::CredentialKind::Password),
            None,
        );
        let changes = slot_changes_with(
            "conn-x",
            &info,
            set_body(json!({ "primary": { "reference": "vault:secret/a#k" } })),
            vault_policy(true),
        )
        .expect("a reference for the configured manager");
        assert_eq!(changes[0].new_ref, "vault:secret/a#k");
        assert!(changes[0].is_reference());
        assert!(changes[0].value_to_store().is_none());
        assert!(changes[0].candidate_value().is_none(), "not read yet");
        assert_eq!(
            changes[0].old_ref.as_deref(),
            Some(managed(connectors::CredentialKind::Password).as_str())
        );
    }

    #[test]
    fn a_reference_is_refused_without_a_secret_manager_or_of_another_managers_scheme() {
        let info = credential_info(Some("sql"), "env:CONNECTOR_X_PASSWORD", None);
        let body = || set_body(json!({ "primary": { "reference": "vault:secret/a#k" } }));
        let none = slot_changes_with("conn-x", &info, body(), CredentialPolicy::default());
        let Err(ApiError::BadRequest(message)) = none else {
            panic!("expected 400");
        };
        assert_eq!(message, NO_SECRET_MANAGER);
        for bad in [
            "aws-sm:prod/orders",
            "vault:secret/../etc#k",
            "vault:secret/a",
            "env:CONNECTOR_X_PASSWORD",
        ] {
            let result = slot_changes_with(
                "conn-x",
                &info,
                set_body(json!({ "primary": { "reference": bad } })),
                vault_policy(true),
            );
            assert!(matches!(result, Err(ApiError::BadRequest(_))), "{bad}");
        }
    }

    #[test]
    fn a_slot_sends_a_value_or_a_reference_never_both_or_neither() {
        let info = credential_info(Some("sql"), "env:CONNECTOR_X_PASSWORD", None);
        for slot in [
            json!({ "kind": "password", "value": "pw", "reference": "vault:secret/a#k" }),
            json!({ "kind": "password" }),
            json!({}),
            json!({ "value": "pw" }),
        ] {
            let result = slot_changes_with(
                "conn-x",
                &info,
                set_body(json!({ "primary": slot })),
                vault_policy(true),
            );
            assert!(matches!(result, Err(ApiError::BadRequest(_))), "{slot}");
        }
    }

    #[test]
    fn typing_a_value_can_be_turned_off_while_a_reference_still_works() {
        let info = credential_info(Some("sql"), "env:CONNECTOR_X_PASSWORD", None);
        let typed = slot_changes_with(
            "conn-x",
            &info,
            set_body(json!({ "primary": { "kind": "password", "value": "hunter2" } })),
            vault_policy(false),
        );
        let Err(ApiError::BadRequest(message)) = typed else {
            panic!("expected 400");
        };
        assert_eq!(message, TYPED_CREDENTIALS_OFF);
        assert!(!message.contains("hunter2"));
        assert!(
            slot_changes_with(
                "conn-x",
                &info,
                set_body(json!({ "primary": { "reference": "vault:secret/a#k" } })),
                vault_policy(false),
            )
            .is_ok()
        );
    }

    /// Decision 11: the audit details name a reference and the manager, and
    /// carry neither a typed value nor the derived managed name.
    #[test]
    fn the_audit_details_name_a_reference_and_never_a_value() {
        let info = credential_info(
            Some("rest"),
            &managed(connectors::CredentialKind::AccessKey),
            Some(&managed(connectors::CredentialKind::Password)),
        );
        let changes = slot_changes_with(
            "conn-x",
            &info,
            set_body(json!({
                "primary": { "kind": "access_key", "value": "hunter2-typed" },
                "secondary": { "reference": "vault:secret/a#k" }
            })),
            vault_policy(true),
        )
        .expect("a typed primary and a referenced secondary");
        let details = credential_audit_details(Some(SecretManagerKind::Vault), &changes, true);
        assert_eq!(details["sources"], json!(["managed", "reference"]));
        assert_eq!(details["references"], json!(["vault:secret/a#k"]));
        assert_eq!(details["manager"], "vault");
        assert_eq!(details["verified"], true);
        let shown = details.to_string();
        assert!(!shown.contains("hunter2-typed"), "{shown}");
        assert!(!shown.contains("connector_managed_"), "{shown}");
    }

    #[test]
    fn a_slot_body_prints_a_reference_but_nothing_of_a_value() {
        let reference: CredentialSlotBody =
            serde_json::from_value(json!({ "reference": "vault:secret/a#k" })).unwrap();
        assert!(format!("{reference:?}").contains("vault:secret/a#k"));
        let value: CredentialSlotBody =
            serde_json::from_value(json!({ "kind": "password", "value": "hunter2-slot" })).unwrap();
        assert!(!format!("{value:?}").contains("hunter2-slot"));
        let unknown: Result<CredentialSlotBody, _> =
            serde_json::from_value(json!({ "reference": "x", "extra": 1 }));
        assert!(unknown.is_err());
    }

    /// `lakehouse-store` names the four schemes itself (it cannot depend on
    /// this crate); they must be the managers' own.
    #[test]
    fn the_store_recognises_exactly_the_managers_schemes() {
        for kind in SecretManagerKind::ALL {
            assert!(
                connectors::MANAGER_REF_SCHEMES.contains(&kind.scheme()),
                "{}",
                kind.scheme()
            );
            assert_eq!(
                connectors::credential_source_of_ref(&format!("{}x", kind.scheme())),
                Some(connectors::CredentialSource::Reference)
            );
        }
        assert_eq!(
            connectors::MANAGER_REF_SCHEMES.len(),
            SecretManagerKind::ALL.len()
        );
    }
}
