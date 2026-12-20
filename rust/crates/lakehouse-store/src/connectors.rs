//! Repository layer for connector definitions: source/sink systems the
//! lakehouse pulls from or pushes to. Postgres backing for
//! `src/services/mock/connectors.ts`.
//!
//! # Credential handling — read this before adding a field
//!
//! This module never stores, accepts, returns, logs, or `Debug`-prints a
//! credential *value*. `CreateConnectorInput` (mirroring
//! `contracts/connectors.ts`) carries a `secret_ref: String` — a reference
//! to WHERE a credential lives (an env var name, a secret-manager path),
//! never the credential itself. See `0013_connectors.sql`'s header comment
//! for the full decision record and the product consequence.
//!
//! Three separate guarantees hold this up, each independently:
//!
//! 1. **[`Connector`] and [`ConnectorDetail`] have no `host`/`secret_ref`
//!    field at all.** They cannot serialize what they do not contain —
//!    this is a compile-time guarantee, not a runtime redaction step that
//!    a future edit could accidentally remove. [`Connector`]'s shape is
//!    exactly `contracts/connectors.ts`'s `Connector` type, which likewise
//!    has no such field.
//! 2. [`ConnectorRow`] and [`ConnectorDialInfo`] (the only two places
//!    `host`/`secret_ref` are held in-process) never print either value:
//!    `ConnectorRow` has a hand-written [`std::fmt::Debug`] that redacts
//!    both — same pattern `lakehouse-api::config::Config` already uses for
//!    `ch_password`/`llm_key`/`database_url` — and `ConnectorDialInfo` goes
//!    further, having no `Debug` impl at all (see its doc comment).
//! 3. [`create_connector`] rejects a `secret_ref` that is *shaped* like a
//!    raw secret (long hex/base64 blob, JWT, PEM block, `user:pass@host`)
//!    via [`looks_like_raw_secret`] — defense in depth against a caller
//!    who misunderstands the field and pastes an actual credential into
//!    it. Nothing downstream could exploit a stored secret today (there is
//!    no way to read `secret_ref` back out through any GET response), but
//!    rejecting it at the write is strictly better than accepting garbage
//!    that violates this module's whole reason for existing.
//!
//! As of P6, [`get_connector_dial_info`] hands `host`/`secret_ref` to
//! exactly one caller — `lakehouse-api`'s `connector_probe` module — so a
//! real connectivity test can resolve the referenced credential via
//! [`lakehouse_core::secret::SecretResolver`] (ADR 0002) and attempt a
//! bounded, timed-out dial. That module still never logs or serializes the
//! resolved value; it only ever reports whether the dial succeeded, how
//! long it took, and a human-readable message.

use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{PgPool, StoreError};

fn iso_millis(at: OffsetDateTime) -> String {
    let at = at.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.millisecond()
    )
}

fn iso_opt(at: Option<OffsetDateTime>) -> Option<String> {
    at.map(iso_millis)
}

/// A connector, as returned by every read endpoint. Mirrors `Connector` in
/// `contracts/connectors.ts` — deliberately has no `host` or `secret_ref`
/// field. See the module doc comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Connector {
    /// `connector.id`.
    pub id: String,
    /// Display name; the table's natural key.
    pub name: String,
    /// Connector type label (e.g. `"PostgreSQL CDC"`, `"Kafka"`).
    #[serde(rename = "type")]
    pub kind: String,
    /// `"source" | "sink" | "bidirectional"`.
    pub direction: String,
    /// `"healthy" | "degraded" | "unhealthy" | "unknown"`.
    pub health: String,
    /// Deployment environment (e.g. `"production"`, `"staging"`).
    pub environment: String,
    /// Owning tenant's display name.
    pub tenant: String,
    /// Last connection-test time, ISO 8601. `None` until a real, supported
    /// probe has run via [`record_test_result`] -- WS1 finding J19: a
    /// freshly created connector must never claim a test that never
    /// happened.
    pub last_test_at: Option<String>,
    /// Last observed activity time, ISO 8601. Always `None` on read today:
    /// no writer anywhere sets `connector.last_activity_at` yet -- WS3's
    /// planned ingest-run tracking is the intended source.
    pub last_activity_at: Option<String>,
    /// Feature/capability labels this connector supports.
    pub capabilities: Vec<String>,
    /// Owning team or person.
    pub owner: String,
    /// When the latest successful run finished, ISO 8601. `None` until a
    /// run has been reported by the orchestrator (`SRC-7` F4): never
    /// derived from a manual test.
    pub last_run_success_at: Option<String>,
    /// When the latest failed run finished, ISO 8601. `None` until a failed
    /// run has been reported (`SRC-7` F4).
    pub last_run_failure_at: Option<String>,
    /// Failed runs since the last success; `0` after a success (`SRC-7` F4,
    /// decision D2).
    pub failure_streak: i32,
    /// What a non-breaking source schema change does: `"apply_non_breaking"`
    /// (the default), `"apply_all"`, `"ask_first"` or `"pause"` (`SRC-8`
    /// decision D1; a breaking change waits under every value).
    pub schema_change_policy: String,
    /// Why the connector is held back from loading, or `None` when it is
    /// not paused (`SRC-8` F6). Written with [`Self::paused_at`]; the
    /// policy `"pause"` sets it and an approval lifts it.
    pub paused_reason: Option<String>,
    /// When the pause began, ISO 8601; `None` when not paused.
    pub paused_at: Option<String>,
}

/// A dependent pipeline, derived (never stored) from `pipeline_definition`
/// rows whose `connector_id` names this connector. Mirrors
/// `ConnectorDependent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorDependent {
    /// Dependent's id.
    pub id: String,
    /// Dependent's display name.
    pub name: String,
    /// Always `"pipeline"` today: nothing in this schema records a
    /// streaming-job dependency yet (the `streaming` domain has no
    /// Postgres backing — see Task 2.10's report). Kept as a `String`
    /// rather than a hardcoded literal so a future streaming-job dependent
    /// can be added without a shape change here.
    pub kind: String,
}

/// [`ConnectorDetail`] enrichment this repository does not fabricate.
/// `discoveredAssets`/`discoveredSchemas`/`recentErrors` all require a
/// schema-discovery engine or an error-log store that does not exist
/// anywhere in this repository (see `AI_PROJECT_INSIGHTS.md`: "There is no
/// real ... streaming engine ... in this repository"), so they are always
/// empty/zero here rather than invented — the same "report honestly, don't
/// fabricate" call the task brief makes for the `streaming` domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorDetail {
    /// The base connector fields, flattened onto this struct's JSON.
    #[serde(flatten)]
    pub connector: Connector,
    /// Always `0` today — see the struct doc comment.
    pub discovered_assets: i64,
    /// Always empty today — see the struct doc comment.
    pub discovered_schemas: Vec<DiscoveredSchema>,
    /// Always empty today — see the struct doc comment.
    pub recent_errors: Vec<RecentError>,
    /// Pipelines whose `connector_id` names this connector.
    pub dependent_pipelines: Vec<ConnectorDependent>,
    /// The newest real `audit_event` row recorded against this connector
    /// (`resource_kind = 'connector'`, `resource_id = id`), resolved on
    /// read by [`get_connector`] — never stored. `None` until WS5 starts
    /// recording connector audit events; see `get_connector`'s doc comment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_event_id: Option<String>,
    /// Whether the primary credential is one the API stores itself
    /// ([`CredentialSource::Managed`]), so the UI can offer "replace
    /// credential" instead of telling the user to ask an operator. A
    /// boolean derived from the ref on read — the ref itself is still never
    /// returned (module doc comment, guarantee 1).
    pub credential_managed: bool,
    /// How the primary credential is held: `managed` (sealed on the
    /// credentials volume, `SRC-12`), `env` (an operator's environment
    /// variable, read at start-up) or `file` (an operator's file). `None` for
    /// a reference of any other scheme. `SRC-12` decision 10: the connector
    /// page names it and, for `env`, says a restart is needed after a
    /// change. A scheme only, never the reference or the value.
    pub credential_source: Option<CredentialSource>,
    /// The primary credential's kind (password, access key, …), read from
    /// its ref's suffix so the edit page asks for the right thing. `None`
    /// for a ref whose name does not end in a known suffix (e.g. a
    /// hand-seeded one). A kind, never the ref or its value.
    pub credential_kind: Option<CredentialKind>,
    /// The secondary slot's kind, or `None` when the connector has no
    /// secondary credential (e.g. `PostgreSQL`; an S3 connector's
    /// secret key is `Some`).
    pub credential_secondary_kind: Option<CredentialKind>,
    /// Residency policy label, as stored at create/update — read back so
    /// the edit page can show the current value.
    pub residency: String,
    /// The owning tenant's id, or `None` for an unassigned connector
    /// (`0042_tenant_provisioning.sql`) — the edit page's tenant select.
    pub tenant_id: Option<String>,
}

/// Mirrors `DiscoveredSchema`. Never populated today — see
/// [`ConnectorDetail`]'s doc comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredSchema {
    /// Schema/topic/prefix name.
    pub name: String,
    /// `"table" | "topic" | "prefix"`.
    pub kind: String,
    /// Column or field count.
    pub columns_or_fields: i64,
}

/// Mirrors the anonymous `{ at, message }` shape of `recentErrors`. Never
/// populated today — see [`ConnectorDetail`]'s doc comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentError {
    /// When the error occurred, ISO 8601.
    pub at: String,
    /// Human-readable error message.
    pub message: String,
}

/// The row [`list_connectors`]/[`get_connector`]/[`create_connector`]
/// select. Holds `host`/`secret_ref` — hence the hand-written
/// [`std::fmt::Debug`] below that redacts both. See the module doc
/// comment, guarantee 2. [`get_connector_dial_info`] deliberately does NOT
/// go through this type — it runs its own narrower query into
/// [`ConnectorDialInfo`], which has no `Debug` impl at all.
#[derive(FromRow)]
struct ConnectorRow {
    id: String,
    name: String,
    #[sqlx(rename = "type")]
    kind: String,
    direction: String,
    health: String,
    environment: String,
    tenant: String,
    #[allow(
        dead_code,
        reason = "selected so it round-trips through UPDATE...RETURNING, but never read: no \
                  code in this crate resolves a connector to a live connection, and the \
                  Debug impl below deliberately does not print it either — see the module \
                  doc comment"
    )]
    host: String,
    /// A reference name, never a value. Read only by [`get_connector`], to
    /// derive [`ConnectorDetail::credential_managed`]; never returned and
    /// never printed by the `Debug` impl below.
    secret_ref: String,
    last_test_at: Option<OffsetDateTime>,
    capabilities: Vec<String>,
    owner: String,
    /// Read only by [`get_connector`], for [`ConnectorDetail::residency`].
    residency: String,
    /// Read only by [`get_connector`], for [`ConnectorDetail::tenant_id`].
    tenant_id: Option<Uuid>,
    /// `SRC-7` F4: written only by [`record_run_result`].
    last_run_success_at: Option<OffsetDateTime>,
    last_run_failure_at: Option<OffsetDateTime>,
    failure_streak: i32,
    /// `SRC-8` F2/F6: written by [`update_connector`] (the policy) and by
    /// `schema_change.rs` (the pause).
    schema_change_policy: String,
    paused_reason: Option<String>,
    paused_at: Option<OffsetDateTime>,
}

const REDACTED: &str = "<redacted>";

impl std::fmt::Debug for ConnectorRow {
    /// Redacts `host` and `secret_ref` unconditionally — see the module
    /// doc comment, guarantee 2. Every other field is either a display
    /// label or already public via [`Connector`].
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectorRow")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("direction", &self.direction)
            .field("health", &self.health)
            .field("environment", &self.environment)
            .field("tenant", &self.tenant)
            .field("host", &REDACTED)
            .field("secret_ref", &REDACTED)
            .field("last_test_at", &self.last_test_at)
            .field("capabilities", &self.capabilities)
            .field("owner", &self.owner)
            .field("residency", &self.residency)
            .field("tenant_id", &self.tenant_id)
            .field("last_run_success_at", &self.last_run_success_at)
            .field("last_run_failure_at", &self.last_run_failure_at)
            .field("failure_streak", &self.failure_streak)
            .field("schema_change_policy", &self.schema_change_policy)
            .field("paused_reason", &self.paused_reason)
            .field("paused_at", &self.paused_at)
            .finish()
    }
}

impl From<ConnectorRow> for Connector {
    fn from(row: ConnectorRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            kind: row.kind,
            direction: row.direction,
            health: row.health,
            environment: row.environment,
            tenant: row.tenant,
            last_test_at: iso_opt(row.last_test_at),
            // No writer sets this column yet -- see the field's doc comment
            // on `Connector` and the module doc comment.
            last_activity_at: None,
            capabilities: row.capabilities,
            owner: row.owner,
            last_run_success_at: iso_opt(row.last_run_success_at),
            last_run_failure_at: iso_opt(row.last_run_failure_at),
            failure_streak: row.failure_streak,
            schema_change_policy: row.schema_change_policy,
            paused_reason: row.paused_reason,
            paused_at: iso_opt(row.paused_at),
        }
    }
}

// `last_activity_at` is deliberately NOT selected here: nothing writes it
// (see `Connector::last_activity_at`'s doc comment), so every read maps it
// to `None` rather than selecting a column this crate never populates.
const CONNECTOR_COLUMNS: &str = "id, name, type, direction, health, environment, tenant, host, \
     secret_ref, last_test_at, capabilities, owner, residency, tenant_id, \
     last_run_success_at, last_run_failure_at, failure_streak, \
     schema_change_policy, paused_reason, paused_at";

/// Optional narrowing for [`list_connectors`] for tenant isolation: a
/// caller must never see a connector outside its own tenant.
///
/// `tenant_id: None` means "unscoped": every connector, including one
/// whose own `tenant_id` column is `NULL` (unassigned). That branch exists
/// only so callers with no tenant concept at all (the AI copilot's
/// internal tool dispatch when its principal belongs to zero tenants would
/// otherwise 401 before reaching here, and this crate's own non-route
/// integration tests) keep today's behaviour. Every HTTP-reachable caller
/// of [`list_connectors`] (`routes::connectors::list`) resolves a required
/// tenant via `tenant_scope::resolve` FIRST and returns an empty list
/// itself when that resolves to `None` — `list_connectors` is never
/// invoked with `tenant_id: None` on a real tenant-scoped request. When
/// `tenant_id` is `Some`, a connector with `tenant_id IS NULL` never
/// matches (SQL `NULL = $1` is never `true`), which is exactly the "an
/// unassigned row is invisible to a tenant-scoped read" contract migration
/// `0042_tenant_provisioning.sql` documents.
#[derive(Debug, Clone, Default)]
pub struct ConnectorFilter {
    /// Restrict to this tenant, if given.
    pub tenant_id: Option<Uuid>,
}

/// List every connector, newest first, optionally narrowed by
/// [`ConnectorFilter`].
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_connectors(
    pool: &PgPool,
    filter: &ConnectorFilter,
) -> Result<Vec<Connector>, StoreError> {
    let sql = format!(
        "SELECT {CONNECTOR_COLUMNS} FROM connector \
         WHERE ($1::uuid IS NULL OR tenant_id = $1) \
         ORDER BY created_at DESC"
    );
    // safe: only the constant `CONNECTOR_COLUMNS` is formatted in; values are bound.
    let rows: Vec<ConnectorRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(filter.tenant_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(Connector::from).collect())
}

/// Whether connector `id` belongs to one of `tenant_ids`: the access rule
/// every `/api/connectors/{id}/*` route applies
/// (`routes::connectors::require_connector_in_tenants`). `false` for an
/// unknown id, another tenant's connector and one with no tenant alike, so
/// the answer says nothing about which connector ids exist.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn connector_in_tenants(
    pool: &PgPool,
    id: &str,
    tenant_ids: &[Uuid],
) -> Result<bool, StoreError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM connector WHERE id = $1 AND tenant_id = ANY($2))",
    )
    .bind(id)
    .bind(tenant_ids)
    .fetch_one(pool)
    .await?)
}

/// The tenant a connector belongs to, or `None` for an unknown id or a
/// connector with no tenant. Read by the secret-reference check
/// (`SRC-12 review B1 BLOCKER 1`), which expands `{tenant}` in the operator's
/// allowed prefixes with it.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn connector_tenant_id(pool: &PgPool, id: &str) -> Result<Option<Uuid>, StoreError> {
    let row: Option<Option<Uuid>> =
        sqlx::query_scalar("SELECT tenant_id FROM connector WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(row.flatten())
}

/// Which of `ids` are connectors of one of `tenant_ids`: [`connector_in_tenants`]
/// for many ids in one query, for a caller that filters a list (the alert
/// rule list, `SRC-7` review BLOCKER 1) and must not pay a round trip per
/// row. An unknown id, another tenant's connector and one with no tenant are
/// all absent from the answer alike.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn connector_ids_in_tenants(
    pool: &PgPool,
    ids: &[String],
    tenant_ids: &[Uuid],
) -> Result<Vec<String>, StoreError> {
    Ok(
        sqlx::query_scalar("SELECT id FROM connector WHERE id = ANY($1) AND tenant_id = ANY($2)")
            .bind(ids)
            .bind(tenant_ids)
            .fetch_all(pool)
            .await?,
    )
}

/// Assign (or reassign) a connector to a tenant — the write behind `PUT
/// /api/connectors/{id}/tenant`. Closes the gap
/// `0042_tenant_provisioning.sql` deliberately leaves open: that migration
/// backfills `tenant_id` on only the two seeded connector rows, so every
/// connector a real deployment creates afterward starts `tenant_id = NULL`
/// and is invisible to [`list_connectors`]'s tenant-scoped reads until
/// assigned here.
///
/// The `tenant_id` value is bound, never interpolated into the SQL text
/// (AGENTS.md: "SQL values bound, `format!` only for constant
/// identifiers").
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] if no connector with `id` exists.
/// `routes::connectors::assign_connector_tenant` checks
/// `identity::tenant_exists` before calling this, so a foreign-key
/// violation on `tenant_id` should not occur in practice; a
/// [`StoreError::ForeignKeyViolation`] surfaces if it somehow does (a
/// caller who raced a tenant deletion between the check and this write).
/// Returns [`StoreError::Database`] on any other failure.
pub async fn assign_tenant(pool: &PgPool, id: &str, tenant_id: Uuid) -> Result<(), StoreError> {
    let result = sqlx::query("UPDATE connector SET tenant_id = $1 WHERE id = $2")
        .bind(tenant_id)
        .bind(id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(StoreError::NotFound);
    }
    Ok(())
}

/// Fetch one connector's detail: base fields plus dependent pipelines
/// derived from `pipeline_definition.connector_id`.
///
/// # `auditEventId` resolution (WS1 task 1.14, judge finding J12)
///
/// This used to compute `aud-conn-<id>` on every read — a label-shaped
/// string that named no `audit_event` row, so "View audit" always 404ed.
/// It now looks up the newest real `audit_event` row with
/// `resource_kind = 'connector'` and `resource_id = id` and returns `None`
/// when no such event exists. The composite index
/// `audit_event_resource_idx (resource_kind, resource_id)`
/// (`0024_audit_event.sql`) covers this lookup. Nothing inserts a
/// `connector` audit event yet (WS5), so this is `None` today for every
/// connector — that is honest, not a bug.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if a query fails.
pub async fn get_connector(pool: &PgPool, id: &str) -> Result<Option<ConnectorDetail>, StoreError> {
    let sql = format!("SELECT {CONNECTOR_COLUMNS} FROM connector WHERE id = $1");
    // safe: only the constant `CONNECTOR_COLUMNS` is formatted in; values are bound.
    let row: Option<ConnectorRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let credential_managed = is_managed_secret_ref(&row.secret_ref);
    let credential_source = credential_source_of_ref(&row.secret_ref);
    let credential_kind = credential_kind_of_ref(&row.secret_ref);
    // Not in `CONNECTOR_COLUMNS` (list rows never need it); read here only
    // to report its KIND — the ref itself is never returned.
    let secondary_ref: Option<String> =
        sqlx::query_scalar("SELECT secret_ref_secondary FROM connector WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?
            .flatten();
    let credential_secondary_kind = secondary_ref.as_deref().and_then(credential_kind_of_ref);
    let residency = row.residency.clone();
    let tenant_id = row.tenant_id.map(|id| id.to_string());
    let connector = Connector::from(row);

    let dependent_pipelines = dependent_pipelines(pool, id).await?;

    let audit_event_id: Option<String> = sqlx::query_scalar(
        "SELECT id FROM audit_event WHERE resource_kind = 'connector' AND resource_id = $1 \
         ORDER BY at DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;

    Ok(Some(ConnectorDetail {
        audit_event_id,
        credential_managed,
        credential_source,
        credential_kind,
        credential_secondary_kind,
        residency,
        tenant_id,
        connector,
        discovered_assets: 0,
        discovered_schemas: Vec::new(),
        recent_errors: Vec::new(),
        dependent_pipelines,
    }))
}

/// Everything [`create_connector`] needs. Mirrors `CreateConnectorInput`.
///
/// There is no `secret_ref`/`secret_ref_secondary` field here any more
/// (ADR 0002 Addendum 3): a client does not choose a credential reference
/// NAME, only a [`CredentialSpec`] (source + kind per slot). The server
/// generates the connector's id (`slug_id`, below) and derives the actual
/// reference names from it, in [`create_connector`], after the id is
/// known.
#[derive(Debug, Clone)]
pub struct CreateConnectorInput {
    /// Display name; must not collide with an existing connector.
    pub name: String,
    /// Connector type label.
    pub kind: String,
    /// `"source" | "sink" | "bidirectional"`.
    pub direction: String,
    /// Connection target (hostname/endpoint label). Never returned by any
    /// GET response — see the module doc comment.
    pub host: String,
    /// What to derive this connector's credential reference name(s) from —
    /// see [`derive_secret_ref`] and ADR 0002 Addendum 3.
    pub credential: CredentialSpec,
    /// Deployment environment.
    pub environment: String,
    /// Owning tenant's display name.
    pub tenant: String,
    /// Residency policy label; read back as [`ConnectorDetail::residency`].
    pub residency: String,
    /// Feature/capability labels this connector supports.
    pub capabilities: Vec<String>,
    /// Owner; defaults to [`DEFAULT_OWNER`] when absent.
    pub owner: Option<String>,
}

const DEFAULT_OWNER: &str = "Current user";

/// Where a derived connector-credential reference name should be looked up
/// at resolve time. Mirrors `CredentialSource` in `contracts/connectors.ts`
/// — ADR 0002 Addendum 3's two operator-provisioned schemes, `env:` and
/// `file:`, plus Addendum 4's `managed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    /// `env:CONNECTOR_<ID>_<SUFFIX>`, resolved by `EnvSecretResolver`.
    /// The operator provisions the value.
    Env,
    /// `file:/run/secrets/connector_<id>_<suffix>`, resolved by
    /// `FileSecretResolver`. The operator provisions the value.
    File,
    /// `file:/run/secrets/connector_managed_<id>_<suffix>` (ADR 0002
    /// Addendum 4): the USER supplies the value through the API, which
    /// writes it to that file (`lakehouse-api`'s `connector_secret_store`).
    /// Still a plain `file:` ref, so both resolvers — the API's and
    /// Dagster's — read it unchanged. The distinct `connector_managed_`
    /// prefix is what lets [`is_managed_secret_ref`] tell it apart from an
    /// operator's `File` ref for the same id, and it cannot collide with
    /// one: every id begins `conn-`, so a `File` name always begins
    /// `connector_conn_`.
    Managed,
    /// A reference to a secret in the installation's secret manager
    /// (`SRC-12` part B): `vault:…`, `aws-sm:…`, `gcp-sm:…` or `azure-kv:…`.
    /// Only the reference is stored; the product reads the value from the
    /// manager at every use. Never derived from a connector id (the user
    /// names the place), so it is set only by `PUT …/credential`, and
    /// [`derive_secret_ref`] has no real name to give it.
    Reference,
}

/// The schemes of the secret-manager references ([`CredentialSource::Reference`]).
/// `lakehouse-api`'s `SecretManagerKind::scheme` is the authority and a test
/// there asserts this list equals it; this crate cannot depend on it.
pub const MANAGER_REF_SCHEMES: [&str; 4] = ["vault:", "aws-sm:", "gcp-sm:", "azure-kv:"];

/// The fixed prefix every [`CredentialSource::Managed`] ref starts with —
/// see that variant's doc comment.
pub const MANAGED_SECRET_REF_PREFIX: &str = "file:/run/secrets/connector_managed_";

/// Whether `secret_ref` names a credential the API itself stores
/// ([`CredentialSource::Managed`]) rather than one an operator provisions.
/// A pure predicate over a reference NAME, never a value — this module's
/// credential guarantees are unaffected.
#[must_use]
pub fn is_managed_secret_ref(secret_ref: &str) -> bool {
    secret_ref.starts_with(MANAGED_SECRET_REF_PREFIX)
}

/// How a reference NAME says its credential is held (`SRC-12` decision 10).
/// A pure predicate over the name, like [`is_managed_secret_ref`].
#[must_use]
pub fn credential_source_of_ref(secret_ref: &str) -> Option<CredentialSource> {
    if is_managed_secret_ref(secret_ref) {
        Some(CredentialSource::Managed)
    } else if secret_ref.starts_with("env:") {
        Some(CredentialSource::Env)
    } else if secret_ref.starts_with("file:") {
        Some(CredentialSource::File)
    } else if MANAGER_REF_SCHEMES
        .iter()
        .any(|scheme| secret_ref.starts_with(scheme))
    {
        Some(CredentialSource::Reference)
    } else {
        None
    }
}

/// The credential kind a reference NAME ends in, e.g.
/// `file:/run/secrets/connector_managed_conn_x_secret_key` →
/// [`CredentialKind::SecretKey`]. Case-insensitive, since [`derive_secret_ref`]
/// upper-cases `env:` names and lower-cases `file:` ones. Checked longest
/// suffix first so `_secret_key`/`_private_key`/`_access_key`/`_api_key`
/// are never mistaken for a shorter one. `None` when no known suffix
/// matches — a best-effort label, never an authorization input.
#[must_use]
pub fn credential_kind_of_ref(secret_ref: &str) -> Option<CredentialKind> {
    let lower = secret_ref.to_ascii_lowercase();
    [
        CredentialKind::PrivateKey,
        CredentialKind::SecretKey,
        CredentialKind::AccessKey,
        CredentialKind::Password,
        CredentialKind::ApiKey,
        CredentialKind::Token,
    ]
    .into_iter()
    .find(|kind| lower.ends_with(&format!("_{}", kind.suffix().to_ascii_lowercase())))
}

/// Which fixed credential-name suffix a slot derives. Mirrors
/// `CredentialKind` in `contracts/connectors.ts` — exactly the six
/// suffixes ADR 0002 Addendum 3 and
/// `lakehouse_api::state::CONNECTOR_ALLOWED_SECRET_REF_PATTERNS` both
/// name; adding a seventh here without adding it there would derive a name
/// the resolver never admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialKind {
    /// `_PASSWORD` suffix.
    Password,
    /// `_SECRET_KEY` suffix.
    SecretKey,
    /// `_ACCESS_KEY` suffix.
    AccessKey,
    /// `_API_KEY` suffix.
    ApiKey,
    /// `_TOKEN` suffix.
    Token,
    /// `_PRIVATE_KEY` suffix — the `sftp` adapter's `SftpAuth::PublicKey`
    /// auth kind needs this (a private-key PEM is not honestly any of the
    /// five kinds above); added for that case rather than overloading
    /// `SecretKey`, whose suffix an S3 connector's secondary slot already
    /// uses for an unrelated shape.
    PrivateKey,
}

impl CredentialKind {
    /// Every kind, so a caller can name every credential a connector could
    /// have (e.g. to clean up after one whose refs it did not read).
    pub const ALL: [Self; 6] = [
        Self::Password,
        Self::SecretKey,
        Self::AccessKey,
        Self::ApiKey,
        Self::Token,
        Self::PrivateKey,
    ];

    /// The upper-case suffix ADR 0002 Addendum 3 names, e.g. `"PASSWORD"`.
    /// [`derive_secret_ref`]'s `file:` form lower-cases this itself, rather
    /// than this method offering a second casing — one source of truth for
    /// the suffix text.
    #[must_use]
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Password => "PASSWORD",
            Self::SecretKey => "SECRET_KEY",
            Self::AccessKey => "ACCESS_KEY",
            Self::ApiKey => "API_KEY",
            Self::Token => "TOKEN",
            Self::PrivateKey => "PRIVATE_KEY",
        }
    }
}

/// What a client chooses for a connector's credential(s): a source scheme
/// and a kind per slot. Never a reference NAME — the client does not know
/// the connector's id yet (the server generates it), so it cannot name a
/// ref itself. See [`derive_secret_ref`] and ADR 0002 Addendum 3.
#[derive(Debug, Clone)]
pub struct CredentialSpec {
    /// `env:` or `file:` — which resolver scheme the derived name(s) use.
    pub source: CredentialSource,
    /// The primary slot's kind (`connector.secret_ref`).
    pub primary: CredentialKind,
    /// `None` for a connector type that needs only one credential (e.g.
    /// `PostgreSQL`). `Some` for e.g. an S3 connector's access-key/
    /// secret-key pair — see
    /// [`ConnectorDialInfo::secret_ref_secondary`].
    pub secondary: Option<CredentialKind>,
}

/// The credential reference NAMES a newly created connector's operator
/// must provision — returned ONCE, by [`create_connector`], and never
/// again: no GET response for this connector repeats them (this does not
/// weaken the module doc comment's guarantees 1/2 — [`Connector`] and
/// [`ConnectorDetail`] gain no field; this is a distinct, create-only
/// return value). Mirrors the `credential` field of `CreateConnectorResponse`
/// in `contracts/connectors.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorCredentialNames {
    /// The primary slot's derived reference name.
    pub primary: String,
    /// The secondary slot's derived reference name, or `None` when
    /// [`CredentialSpec::secondary`] was `None`.
    pub secondary: Option<String>,
}

/// Derive a user-created connector's credential reference name from ITS
/// OWN id — ADR 0002 Addendum 3 (`docs/adr/0002-secretref-resolution.md`).
/// For `id = "conn-orders-k3x9"`, `source = Env`, `kind = Password`:
/// `"env:CONNECTOR_CONN_ORDERS_K3X9_PASSWORD"`.
///
/// `id` is always [`slug_id`]'s output, `[a-z0-9-]` only, so upper-casing
/// (for `env:`) or lower-casing (for `file:`) and mapping `-` to `_` is a
/// lossless, one-to-one transform: two different ids can never derive the
/// same name, and every derived name already matches
/// `lakehouse_api::state::CONNECTOR_ALLOWED_SECRET_REF_PATTERNS` — both
/// resolvers (the API's `AllowlistedSecretResolver` and Dagster's
/// `secret_resolver.resolve_secret_ref`) are unchanged by this ADR; this
/// function is the only place the invariant "every derived name matches
/// the allowlist" has to be kept true.
#[must_use]
pub fn derive_secret_ref(id: &str, source: CredentialSource, kind: CredentialKind) -> String {
    match source {
        CredentialSource::Env => {
            let key = id.to_ascii_uppercase().replace('-', "_");
            format!("env:CONNECTOR_{key}_{}", kind.suffix())
        }
        // A reference is what the user names, not something derived from the
        // id, so it has no real name to give: callers refuse that source
        // before asking (`create`, `rotate_secret`). If one ever did not, it
        // gets the operator-file name of the slot, which nothing provisions:
        // a read fails closed (not found) and never reads a wrong secret.
        CredentialSource::File | CredentialSource::Reference => {
            let key = id.replace('-', "_");
            format!(
                "file:/run/secrets/connector_{key}_{}",
                kind.suffix().to_ascii_lowercase()
            )
        }
        CredentialSource::Managed => {
            let key = id.replace('-', "_");
            format!(
                "{MANAGED_SECRET_REF_PREFIX}{key}_{}",
                kind.suffix().to_ascii_lowercase()
            )
        }
    }
}

/// A caller-supplied `secret_ref` is a REFERENCE NAME (`"env:FOO"`,
/// `"vault:secret/data/x"`), never a credential value. This heuristically
/// rejects the shapes an actual secret tends to take, as defense in depth
/// against a caller who misunderstands the field — see the module doc
/// comment, guarantee 3. Deliberately loose (a false positive just means a
/// legitimate reference name has to be reworded) rather than an attempt at
/// exhaustive secret detection; `tests/parity/check-no-secrets.sh` is the
/// system's actual defense-in-depth layer for corpus data, this is the
/// analogous check for what a client can persist through this API.
#[must_use]
pub fn looks_like_raw_secret(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.contains("://") && trimmed.contains('@') {
        // e.g. `postgres://user:pass@host:5432/db`.
        return true;
    }
    if trimmed.contains("BEGIN") && trimmed.contains("PRIVATE KEY") {
        return true;
    }
    // A signed JWT: three dot-separated base64url segments.
    let dot_parts: Vec<&str> = trimmed.split('.').collect();
    if dot_parts.len() == 3
        && dot_parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
    {
        return true;
    }
    // A long unbroken run of hex or base64-alphabet characters with no
    // `:`/`/` structure at all looks like a raw key/token rather than a
    // reference name (every reference name in this codebase's convention
    // is `scheme:path`, which contains `:`).
    let alnum_run = trimmed.chars().all(|c| {
        c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=' || c == '-' || c == '_'
    });
    if alnum_run && trimmed.len() >= 32 && !trimmed.contains(':') {
        return true;
    }
    false
}

/// Create a connector. `health` always starts `"unknown"` and `lastTestAt`/
/// `lastActivityAt` start `null` — WS1 finding J19: no probe has run yet, so
/// nothing about this connector's health or test history has been measured.
/// `record_test_result` is the only function that ever moves `health` off
/// `"unknown"` or sets `lastTestAt`.
///
/// # Credential names are derived here, after the id is known (ADR 0002 Addendum 3)
///
/// The id is generated FIRST ([`slug_id`]), then [`derive_secret_ref`]
/// builds `secret_ref`/`secret_ref_secondary` from it and `input.credential`
/// — never the other way around, and never from a caller-supplied name.
/// This is the one place that ordering has to hold, so it lives here
/// rather than at the API layer: a route that generated the id itself and
/// passed refs in would duplicate `slug_id`'s definition, the exact
/// "grep for the existing helper" this module already asks of a caller
/// (AGENTS.md rule 4).
///
/// The returned [`ConnectorCredentialNames`] is the ONLY time these names
/// are ever produced — `routes::connectors::create` returns them straight
/// through in its response, once; no other function in this crate
/// recomputes or re-reveals them (a GET can recompute the SAME names from
/// the connector's own `id`, since the derivation is pure, but nothing
/// does — see [`ConnectorCredentialNames`]'s doc comment).
///
/// # Errors
///
/// Returns [`StoreError::Conflict`] (409) if the name is taken. Shape
/// validation of `name`/`type`/`direction`/etc. is NOT done here — that
/// belongs to the API layer, matching the `identity`/`pipelines` modules'
/// split (repository does persistence, route does request validation).
pub async fn create_connector(
    pool: &PgPool,
    input: &CreateConnectorInput,
) -> Result<(Connector, ConnectorCredentialNames), StoreError> {
    let id = slug_id(&input.name);
    let owner = input.owner.as_deref().unwrap_or(DEFAULT_OWNER);
    let secret_ref = derive_secret_ref(&id, input.credential.source, input.credential.primary);
    let secret_ref_secondary = input
        .credential
        .secondary
        .map(|kind| derive_secret_ref(&id, input.credential.source, kind));
    // `last_test_at`/`last_activity_at` are omitted: neither column has a
    // default any more (`0028_connector_health_unknown_until_tested.sql`),
    // so both come back `NULL` -- no test has run and nothing measures
    // activity, so nothing is claimed.
    let sql = format!(
        "INSERT INTO connector (id, name, type, direction, health, environment, tenant, host, \
         secret_ref, secret_ref_secondary, residency, capabilities, owner) \
         VALUES ($1, $2, $3, $4, 'unknown', $5, $6, $7, $8, $9, $10, $11, $12) \
         RETURNING {CONNECTOR_COLUMNS}"
    );
    // safe: only the constant `CONNECTOR_COLUMNS` is formatted in; values are bound.
    let row: ConnectorRow = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&id)
        .bind(&input.name)
        .bind(&input.kind)
        .bind(&input.direction)
        .bind(&input.environment)
        .bind(&input.tenant)
        .bind(&input.host)
        .bind(&secret_ref)
        .bind(&secret_ref_secondary)
        .bind(&input.residency)
        .bind(&input.capabilities)
        .bind(owner)
        .fetch_one(pool)
        .await?;
    let names = ConnectorCredentialNames {
        primary: secret_ref,
        secondary: secret_ref_secondary,
    };
    Ok((row.into(), names))
}

/// The outcome of a connectivity test. Mirrors `ConnectorTestResult`.
///
/// As of P6, this is only ever built from a REAL probe result
/// (`lakehouse-api`'s `connector_probe` module) via
/// [`record_test_result`] — never fabricated here. `latency_ms` is `None`
/// exactly when `supported` is `false`: an untested connector type must
/// never report a latency it did not measure.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorTestResult {
    /// Whether a real connectivity probe succeeded. Always `false` when
    /// `supported` is `false` — an unsupported type is never reported as a
    /// success.
    pub ok: bool,
    /// Whether this build knows how to dial this connector's type at all.
    /// `false` for a type this build has no client for (Oracle, `MongoDB`,
    /// Kafka, SFTP, Google Sheets, ...) — see `connector_probe`'s module doc
    /// comment for the types it does dial and why.
    pub supported: bool,
    /// Real measured latency in milliseconds, or `None` when `supported`
    /// is `false` (no attempt was made, so no latency exists to report).
    pub latency_ms: Option<i64>,
    /// Human-readable result message. For an unsupported type, states
    /// plainly that this build cannot test it — never a fabricated
    /// success/failure message.
    pub message: String,
    /// When the test ran, ISO 8601, or `None` when `supported` is `false`:
    /// an unsupported type was never actually dialed, so no test time was
    /// stamped — see [`record_test_result`].
    pub tested_at: Option<String>,
    /// `true` only for a test launched in the orchestrator that has not
    /// finished (`SRC-4` T1.1): nothing was dialled yet, so `ok` is `false`
    /// without being a failure, and the result is read from
    /// `GET /api/connectors/{id}/discovery/test` and the probe history.
    /// Left out of the JSON otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// For a change-capture connector (`SRC-4` decision S4-f): what the source
    /// must have switched on, read with fixed statements. Empty, and left out of
    /// the JSON, for every other connector. Never decides `ok`: a connector can
    /// be saved whatever these say.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub setup_checks: Vec<SetupCheck>,
}

/// How one setting a change-capture source needs came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SetupStatus {
    /// The setting is as change capture needs it.
    Ok,
    /// It is not; `command` says how to set it.
    Missing,
    /// It could not be read (usually a permission); nothing is claimed.
    Unchecked,
}

/// One setting a change-capture source needs (`SRC-4` decision S4-f). Every
/// word is chosen by this build from a fixed table; none is text from the
/// server, so none can leak one (principle 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupCheck {
    /// The setting's name, as the person would look for it.
    pub setting: String,
    /// How it came out.
    pub status: SetupStatus,
    /// A fixed sentence about the result.
    pub message: String,
    /// The statement or line that sets it; present for `missing`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

impl ConnectorTestResult {
    /// The answer of a test launched in the orchestrator: supported, not
    /// passed, no latency, no time (nothing has run), `message` saying so.
    #[must_use]
    pub fn pending(message: &str) -> Self {
        Self {
            ok: false,
            supported: true,
            latency_ms: None,
            message: message.to_owned(),
            tested_at: None,
            pending: true,
            setup_checks: Vec::new(),
        }
    }
}

/// Fetch the connectivity-relevant fields (`type`, `host`, `secret_ref`,
/// `secret_ref_secondary`) needed to attempt a real dial. Returns
/// `Ok(None)` if `id` does not name a connector.
///
/// Deliberately returns a dedicated [`ConnectorDialInfo`] rather than
/// [`Connector`] or [`ConnectorRow`] — see that type's doc comment for why
/// it has no `Debug` impl at all.
///
/// The raw row shape [`get_connector_dial_info`]'s query returns, before
/// it's reshaped into [`ConnectorDialInfo`] — named purely to satisfy
/// `clippy::type_complexity`, not used anywhere else.
type ConnectorDialInfoRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    serde_json::Value,
);

/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn get_connector_dial_info(
    pool: &PgPool,
    id: &str,
) -> Result<Option<ConnectorDialInfo>, StoreError> {
    let row: Option<ConnectorDialInfoRow> = sqlx::query_as(
        "SELECT type, host, secret_ref, secret_ref_secondary, adapter, dial FROM connector \
             WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(kind, host, secret_ref, secret_ref_secondary, adapter, dial)| ConnectorDialInfo {
            kind,
            host,
            secret_ref,
            secret_ref_secondary,
            adapter,
            dial,
        },
    ))
}

/// Everything a real connectivity probe needs. Returned only to the one
/// caller that is about to attempt a dial (`lakehouse-api`'s
/// `connector_probe` module, via [`get_connector_dial_info`]) — never
/// logged, never serialized, never returned from any HTTP response.
///
/// Deliberately has NO [`std::fmt::Debug`] impl at all — not even a
/// hand-written redacting one like [`ConnectorRow`]'s. A caller that tries
/// `{:?}` on this fails to compile instead of needing to remember a
/// runtime redaction, the same compile-time-guarantee pattern
/// `lakehouse_core::secret::SecretValue` uses for a resolved credential
/// (see the module doc comment, guarantee 2, and ADR 0002).
#[derive(Clone)]
pub struct ConnectorDialInfo {
    /// Connector type label (e.g. `"PostgreSQL"`, `"Object storage"`),
    /// used to decide whether/how to dial.
    pub kind: String,
    /// Connection target. Never a credential by itself, but still handled
    /// with the same care as `secret_ref` here — see the module doc
    /// comment.
    pub host: String,
    /// Reference to the primary credential (e.g. a password, or an S3
    /// access key id secretRef).
    pub secret_ref: String,
    /// Reference to a secondary credential, for connector types that need
    /// two (e.g. S3 access key id + secret access key). `None` for types
    /// that only ever need one.
    pub secret_ref_secondary: Option<String>,
    /// One of `sql | cdc | files | rest | sheets` (`connector_adapter_check`,
    /// `0033_connector_ingest_spec.sql`), or `None` for a connector row
    /// created before that migration added the column ("not ingestible
    /// yet"). This is what `lakehouse-api`'s connector-deletion deprovision
    /// step dispatches on (WS3 plan review X4): only `adapter = "cdc"`, or
    /// the bounded `adapter IS NULL` legacy-Postgres case, ever attempts to
    /// drop a replication slot/publication — a `sql`/`files`/`rest`/
    /// `sheets` connector never had one, regardless of what its `kind`
    /// string says.
    pub adapter: Option<String>,
    /// The connector's raw ingest `dial` (`{}` until `set_ingest_spec` has
    /// ever been called — `0033`'s column default). Handed back unparsed
    /// rather than as a `crate::ingest_spec::Dial` because the one caller
    /// that needs it (the deprovision step, for `adapter = "cdc"`) is the
    /// only place that knows which shape to parse it against.
    pub dial: serde_json::Value,
}

impl ConnectorDialInfo {
    /// Whether saving `new` as this connector's ingest spec re-points it
    /// ([`crate::ingest_spec::is_repoint`]), judged on what this row holds:
    /// its adapter and dial, its `host` and whether it holds a credential
    /// (`SEC-86`). The one call the route handlers make, so none of them can
    /// forget the stored host.
    #[must_use]
    pub fn is_repoint_to(&self, new: &crate::ingest_spec::Dial) -> bool {
        crate::ingest_spec::is_repoint(
            self.adapter.as_deref(),
            &self.dial,
            &self.host,
            crate::ingest_spec::holds_credential(
                &self.secret_ref,
                self.secret_ref_secondary.as_deref(),
            ),
            new,
        )
    }
}

/// Caller-supplied fields for [`set_ingest_spec`]. Mirrors `IngestSpecInput`
/// in `contracts/connectors.ts`.
///
/// `dial` is opaque `serde_json::Value` here: [`set_ingest_spec`] is what
/// actually validates its shape, via [`crate::ingest_spec::Dial::parse`],
/// dispatched on `adapter` — see that function's doc comment for why the
/// parse happens BEFORE any write.
#[derive(Debug, Clone)]
pub struct IngestSpecInput {
    /// One of `sql | cdc | files | rest | sheets | mongodb | kafka | sftp`
    /// — the value [`crate::ingest_spec::Dial::parse`] dispatches on.
    pub adapter: String,
    /// `"batch" | "cdc" | "stream"`, matching `connector_ingest_mode_check`
    /// (`0033_connector_ingest_spec.sql`, widened by
    /// `0043_ingest_tier2_adapters.sql` to admit `"stream"` for the
    /// `kafka` adapter).
    pub ingest_mode: String,
    /// Validated by [`crate::ingest_spec::Dial::parse`] against the shape
    /// `adapter` names. Never free-form at the application level, even
    /// though the `dial` column itself is plain `JSONB`.
    pub dial: serde_json::Value,
    /// The objects (tables/endpoints/sheet ranges) this ingest job
    /// targets. Not individually validated by this function — see
    /// `crate::ingest_spec::SourceObject::validate` for the per-object
    /// check, applied by the caller before this is invoked.
    pub source_objects: serde_json::Value,
    /// An optional cron schedule for a `batch`-mode ingest job.
    pub schedule_cron: Option<String>,
}

/// Names ONLY (`"env:FOO"`, `"vault:secret/data/x"`) of the credentials a
/// connector's ingest job resolves at run time — never a resolved value.
/// Mirrors `IngestSecretRefs` in `contracts/connectors.ts`. Reuses the same
/// `connector.secret_ref`/`secret_ref_secondary` columns
/// [`ConnectorDialInfo`] already names; `set_ingest_spec` never writes
/// either column, since a credential reference is set at connector-create
/// time (`create_connector`), not at ingest-spec-configuration time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestSecretRefs {
    /// The primary credential's reference name.
    pub primary: String,
    /// The secondary credential's reference name, or `None` for a
    /// connector type that only ever needs one.
    pub secondary: Option<String>,
}

/// A connector's ingest configuration, as returned by [`get_ingest_spec`].
/// Mirrors `IngestSpec` in `contracts/connectors.ts`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestSpec {
    /// `None` for a connector that has never had an ingest spec set — see
    /// `0033_connector_ingest_spec.sql`'s "additive" header comment: every
    /// pre-WS3 connector row parses with `adapter = NULL` until this is
    /// called for it.
    pub adapter: Option<String>,
    /// `None` under the same condition as `adapter`.
    pub ingest_mode: Option<String>,
    /// `{}` until [`set_ingest_spec`] is ever called — the column default.
    pub dial: serde_json::Value,
    /// `[]` until [`set_ingest_spec`] is ever called — the column default.
    pub source_objects: serde_json::Value,
    /// `None` for a `cdc`-mode ingest job, or one that has never been
    /// scheduled.
    pub schedule_cron: Option<String>,
    /// Credential reference NAMES only — see [`IngestSecretRefs`]'s doc
    /// comment.
    pub secret_refs: IngestSecretRefs,
}

/// The raw tuple shape [`get_ingest_spec`]/[`set_ingest_spec`] both decode
/// from a `SELECT`/`RETURNING` naming the same seven columns, in the same
/// order: `adapter, ingest_mode, dial, source_objects, schedule_cron,
/// secret_ref, secret_ref_secondary`. A module-level alias rather than a
/// local one in each function -- `clippy::items_after_statements` forbids
/// a local `type` declared after `Dial::parse`'s validation statement in
/// [`set_ingest_spec`].
type IngestSpecRow = (
    Option<String>,
    Option<String>,
    serde_json::Value,
    serde_json::Value,
    Option<String>,
    String,
    Option<String>,
);

/// Build an [`IngestSpec`] from an [`IngestSpecRow`], shared by
/// [`get_ingest_spec`] and [`set_ingest_spec`].
fn ingest_spec_from_row(row: IngestSpecRow) -> IngestSpec {
    let (
        adapter,
        ingest_mode,
        dial,
        source_objects,
        schedule_cron,
        secret_ref,
        secret_ref_secondary,
    ) = row;
    IngestSpec {
        adapter,
        ingest_mode,
        dial,
        source_objects,
        schedule_cron,
        secret_refs: IngestSecretRefs {
            primary: secret_ref,
            secondary: secret_ref_secondary,
        },
    }
}

/// Read a connector's ingest configuration. Returns `Ok(None)` if `id` does
/// not name a connector.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn get_ingest_spec(pool: &PgPool, id: &str) -> Result<Option<IngestSpec>, StoreError> {
    let row: Option<IngestSpecRow> = sqlx::query_as(
        "SELECT adapter, ingest_mode, dial, source_objects, schedule_cron, secret_ref, \
         secret_ref_secondary FROM connector WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(ingest_spec_from_row))
}

/// Set a connector's ingest configuration.
///
/// [`crate::ingest_spec::Dial::parse`] runs FIRST, against `spec.dial`
/// dispatched on `spec.adapter` — an invalid `dial` (an unknown field, a
/// missing required field, an unsafe hostname) fails here as
/// [`StoreError::Validation`] and never reaches the `UPDATE` below, so a
/// half-written or malformed `dial` is never persisted.
///
/// Second (WS3 plan review Z6): once the `dial` shape itself is valid,
/// this checks that the connector's declared secret refs are ENOUGH for
/// what `spec.adapter` (and, for `rest`/`kafka`/`sftp`, `dial.auth.type`)
/// needs —
/// [`crate::ingest_spec::secret_field_names`] names the ordered fields
/// (mirrored by `dagster/dispar_orchestrate/secret_map.py`'s
/// `SECRET_FIELD_NAMES`, same commit), and a two-field combination
/// (e.g. `rest`/`basic` needs `username`+`password`) REQUIRES
/// `secret_ref_secondary` to already be set on the connector row. A
/// mismatch is rejected here, at SAVE time, rather than surfacing as a
/// `KeyError` deep inside `secret_resolver.resolve_secrets`
/// (`dagster/dispar_orchestrate/secret_resolver.py`) when a Dagster
/// ingest job actually runs.
///
/// Third (`SEC-14`): this never changes where the connector points. The
/// connector keeps its stored credential, so a different target
/// ([`crate::ingest_spec::is_repoint`]) would receive it on the next dial;
/// that change is [`repoint_ingest_spec`]'s, which takes the credentials.
/// The first dial of a connector that has none yet is not a change of
/// target when it names the connector's own `host` or the connector holds no
/// credential (`SEC-86`, [`crate::ingest_spec::is_repoint`]).
///
/// # Errors
///
/// Returns [`StoreError::Validation`] if `spec.dial` fails
/// [`crate::ingest_spec::Dial::parse`] for `spec.adapter`, or if the
/// connector's secret-ref count does not match
/// [`crate::ingest_spec::secret_field_names`] for `spec.adapter`/the
/// dial's auth type (`rest`, `kafka` or `sftp` — [`crate::ingest_spec::Dial::secret_map_auth_type`]).
/// Returns [`StoreError::Conflict`] if `spec` changes the connector's
/// target identity (nothing is written). Returns [`StoreError::NotFound`]
/// if `id` does not name a connector. Returns [`StoreError::Database`] on
/// any other failure.
pub async fn set_ingest_spec(
    pool: &PgPool,
    id: &str,
    spec: &IngestSpecInput,
) -> Result<IngestSpec, StoreError> {
    save_ingest_spec(pool, id, spec, None).await
}

/// Change where a connector points AND its credential refs, all or nothing
/// (`SEC-14`): the spec write and the [`SecretRefSwap`]s commit in ONE
/// transaction, or none of it does.
///
/// [`set_ingest_spec`] refuses a change of target identity
/// ([`crate::ingest_spec::is_repoint`]) because the connector keeps its
/// stored credential and the next dial would send it to the new place. This
/// is the only write that can re-point: when the target changes, `swaps`
/// must carry EVERY credential slot the new dial reads
/// ([`crate::ingest_spec::secret_field_names`]: the primary slot for one
/// field, both for two). A slot whose ref name does not change is passed as
/// a swap with `new_ref == expected_old`, which still checks that nobody
/// changed it since it was read. A re-point whose `swaps` leave a slot out
/// is [`StoreError::Conflict`], so a caller that skips the route-level
/// check still cannot re-point without credentials.
///
/// The connector row is locked (`FOR UPDATE`) while the stored target is
/// compared, so a concurrent save cannot slip a different target in
/// between the comparison and the write.
///
/// The credential VALUES are not this function's business: the caller puts
/// them in place (and takes them back if this fails) around this call.
///
/// # Errors
///
/// As [`set_ingest_spec`] for validation and `NotFound`. Returns
/// [`StoreError::Conflict`] when the target changes and `swaps` do not cover
/// every credential slot the new dial reads, or when a swap's
/// `expected_old` no longer matches the stored ref ([`swap_secret_refs`]).
pub async fn repoint_ingest_spec(
    pool: &PgPool,
    id: &str,
    spec: &IngestSpecInput,
    swaps: &[SecretRefSwap<'_>],
) -> Result<IngestSpec, StoreError> {
    save_ingest_spec(pool, id, spec, Some(swaps)).await
}

/// The one write behind [`set_ingest_spec`] (`swaps` is `None`: a change of
/// target is refused) and [`repoint_ingest_spec`] (`swaps` is `Some`: the
/// change is allowed when the swaps carry the credentials).
async fn save_ingest_spec(
    pool: &PgPool,
    id: &str,
    spec: &IngestSpecInput,
    swaps: Option<&[SecretRefSwap<'_>]>,
) -> Result<IngestSpec, StoreError> {
    let mut tx = pool.begin().await?;
    let saved = save_ingest_spec_in(&mut tx, id, spec, swaps).await?;
    tx.commit().await?;
    Ok(saved)
}

/// [`save_ingest_spec`] inside a transaction the caller owns (and commits):
/// the same validation, the same `SEC-14` comparison under the row lock and
/// the same `UPDATE`. `append_source_objects_in` uses it so that adding
/// tables passes through exactly the checks a person's save does.
async fn save_ingest_spec_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    spec: &IngestSpecInput,
    swaps: Option<&[SecretRefSwap<'_>]>,
) -> Result<IngestSpec, StoreError> {
    let dial = crate::ingest_spec::Dial::parse(&spec.adapter, &spec.dial)
        .map_err(|err| StoreError::Validation(err.to_string()))?;

    let auth_type = dial.secret_map_auth_type();
    let fields =
        crate::ingest_spec::secret_field_names(&spec.adapter, auth_type).ok_or_else(|| {
            StoreError::Validation(format!(
                "no secret field mapping for adapter {:?} auth_type {auth_type:?}",
                spec.adapter
            ))
        })?;

    // The stored target, read under a row lock so the comparison below and
    // the write stay one decision (SEC-14).
    // `host` and the secret refs are read here as well: the first dial of a
    // credentialed connector is pinned to its `host` (`SEC-86`), and that
    // comparison must see the same locked row as the write.
    let (
        stored_adapter,
        stored_dial,
        stored_objects,
        stored_host,
        secret_ref,
        secret_ref_secondary,
    ): (
        Option<String>,
        serde_json::Value,
        serde_json::Value,
        String,
        String,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT adapter, dial, source_objects, host, secret_ref, secret_ref_secondary \
         FROM connector WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(StoreError::NotFound)?;

    // SEC-14: a change of target needs the credentials in the same write.
    // `set_ingest_spec` has none to offer, so it refuses; `repoint_ingest_spec`
    // must cover every slot the new dial reads.
    if crate::ingest_spec::is_repoint(
        stored_adapter.as_deref(),
        &stored_dial,
        &stored_host,
        crate::ingest_spec::holds_credential(&secret_ref, secret_ref_secondary.as_deref()),
        &dial,
    ) {
        let covered = swaps.is_some_and(|swaps| {
            let has = |slot: SecretSlot| swaps.iter().any(|swap| swap.slot == slot);
            (fields.is_empty() || has(SecretSlot::Primary))
                && (fields.len() < 2 || has(SecretSlot::Secondary))
        });
        if !covered {
            return Err(StoreError::Conflict);
        }
    }
    if let Some(swaps) = swaps {
        apply_swaps(tx, id, swaps).await?;
    }

    // Read the connector's OWN declared secret-ref count before writing —
    // never derived from `id` (the exact bug Z6 replaces on the Dagster
    // side), only from the row this connector already carries. After the
    // swaps above, so a re-point that supplies the second slot is judged on
    // the refs it leaves behind.
    let secret_ref_secondary = sqlx::query_scalar::<_, Option<String>>(
        "SELECT secret_ref_secondary FROM connector WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(StoreError::NotFound)?;

    if fields.len() == 2 && secret_ref_secondary.is_none() {
        return Err(StoreError::Validation(format!(
            "adapter {:?} auth_type {auth_type:?} needs {} secret refs (fields: {:?}), but this \
             connector has only secretRef set, no secretRefSecondary",
            spec.adapter,
            fields.len(),
            fields
        )));
    }

    let row: Option<IngestSpecRow> = sqlx::query_as(
        "UPDATE connector SET adapter = $2, ingest_mode = $3, dial = $4, source_objects = $5, \
         schedule_cron = $6 WHERE id = $1 RETURNING adapter, ingest_mode, dial, source_objects, \
         schedule_cron, secret_ref, secret_ref_secondary",
    )
    .bind(id)
    .bind(&spec.adapter)
    .bind(&spec.ingest_mode)
    .bind(&spec.dial)
    .bind(&spec.source_objects)
    .bind(&spec.schedule_cron)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Err(StoreError::NotFound);
    };
    // `SRC-8 review BLOCKER 3b`: the one place the selection is written (a
    // person's save, a re-point and "apply all" all come through here), so
    // the tables that just left it are cleared in the same transaction.
    let removed = removed_object_names(&stored_objects, &spec.source_objects);
    crate::schema_change::clear_removed_tables_in(tx, id, &removed).await?;
    // `SRC-11` D10: the columns left out of a table that keeps its rows are
    // marked inactive, and a column ticked again is cleared, in the same
    // transaction as the spec that says so.
    crate::schema_change::sync_excluded_columns_in(
        tx,
        id,
        &crate::ingest_spec::inactive_exclusions(&spec.source_objects),
        OffsetDateTime::now_utc(),
    )
    .await?;
    Ok(ingest_spec_from_row(row))
}

/// Names (`source_objects[].name`) in `before` and not in `after`. Pure.
fn removed_object_names(before: &serde_json::Value, after: &serde_json::Value) -> Vec<String> {
    let names = |value: &serde_json::Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| o.get("name").and_then(serde_json::Value::as_str))
            .map(str::to_owned)
            .collect()
    };
    let kept = names(after);
    names(before)
        .into_iter()
        .filter(|name| !kept.contains(name))
        .collect()
}

/// One string field of a stored `source_objects` entry, or `None` when the
/// entry is not an object or the field is absent/null/non-string.
///
/// One reader for the many places that ask a `source_objects` entry for a
/// name or a target (`BLD-7` decision 2 asks this module for a connector's
/// ingest targets rather than parsing the JSON a second time, `AGENTS.md`
/// rule 4).
fn source_object_text(object: &serde_json::Value, key: &str) -> Option<String> {
    object
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// The Bronze table (`source_objects[].target`) of every object a connector
/// ingests, in the stored order.
///
/// `BLD-7` decision 2: a pipeline that names a connector may read only one
/// of these tables, because they are the ones that connector's ingest job
/// actually writes. A connector with no ingest spec yet, or whose
/// `source_objects` is not an array, has no targets — the caller reports
/// that honestly instead of inventing a table.
#[must_use]
pub fn ingest_targets(source_objects: &serde_json::Value) -> Vec<String> {
    source_objects
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|object| source_object_text(object, "target"))
        .collect()
}

/// One table [`append_source_objects_in`] is asked to add to a connector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceObjectAddition {
    /// `<schema>.<table>`, the source object's `name`.
    pub name: String,
    /// The Bronze table it lands in.
    pub target: String,
}

/// What [`append_source_objects_in`] did with one addition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdditionOutcome {
    /// Appended, with load mode `replace`.
    Added,
    /// The connector already loads a source object of this name: nothing to do.
    AlreadySelected,
    /// Another source object of this connector already lands in the target
    /// (decided under the row lock, so two racing callers cannot both take it).
    TargetTaken,
}

/// Append tables to a connector's `source_objects` in a transaction the
/// caller owns (`SRC-8` task 8, decision D2), one outcome per addition, in
/// order.
///
/// The row is locked (`FOR UPDATE`), the new list is the stored one plus the
/// additions that are neither already selected nor land in a target the
/// connector already uses, and it is written through
/// [`save_ingest_spec_in`]: the very `UPDATE` and checks a person's save
/// goes through. The dial and the adapter are written back unchanged, so
/// `SEC-14`'s re-point comparison finds the target identity the same and
/// passes; the load mode is `replace` (the default of a source object that
/// names none), so a table added without a person is never appended to twice.
///
/// Nothing is written when nothing is appended.
///
/// # Errors
///
/// [`StoreError::NotFound`] for an unknown connector;
/// [`StoreError::Validation`] when the connector has no ingest spec yet or
/// its stored `source_objects` is not an array; otherwise as
/// [`set_ingest_spec`].
pub(crate) async fn append_source_objects_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    additions: &[SourceObjectAddition],
) -> Result<Vec<AdditionOutcome>, StoreError> {
    type Locked = (
        Option<String>,
        Option<String>,
        serde_json::Value,
        serde_json::Value,
        Option<String>,
    );
    let (adapter, ingest_mode, dial, source_objects, schedule_cron): Locked = sqlx::query_as(
        "SELECT adapter, ingest_mode, dial, source_objects, schedule_cron FROM connector \
         WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(StoreError::NotFound)?;
    let (Some(adapter), Some(ingest_mode)) = (adapter, ingest_mode) else {
        return Err(StoreError::Validation(
            "the connector has no ingest spec yet".to_owned(),
        ));
    };
    let serde_json::Value::Array(mut objects) = source_objects else {
        return Err(StoreError::Validation(
            "the connector's source objects are not a list".to_owned(),
        ));
    };
    let text = source_object_text;
    let mut names: std::collections::HashSet<String> =
        objects.iter().filter_map(|o| text(o, "name")).collect();
    let mut targets: std::collections::HashSet<String> =
        objects.iter().filter_map(|o| text(o, "target")).collect();

    let mut outcomes = Vec::with_capacity(additions.len());
    for addition in additions {
        if names.contains(&addition.name) {
            outcomes.push(AdditionOutcome::AlreadySelected);
        } else if targets.contains(&addition.target) {
            outcomes.push(AdditionOutcome::TargetTaken);
        } else {
            names.insert(addition.name.clone());
            targets.insert(addition.target.clone());
            objects.push(serde_json::json!({
                "name": addition.name,
                "target": addition.target,
                "loadMode": "replace",
            }));
            outcomes.push(AdditionOutcome::Added);
        }
    }
    if outcomes.contains(&AdditionOutcome::Added) {
        let input = IngestSpecInput {
            adapter,
            ingest_mode,
            dial,
            source_objects: serde_json::Value::Array(objects),
            schedule_cron,
        };
        save_ingest_spec_in(tx, id, &input, None).await?;
    }
    Ok(outcomes)
}

/// Persist the outcome of a real connectivity probe and, when the probe
/// type is supported, stamp `lastTestAt` and append a
/// [`crate::connector_probe_result::ConnectorProbeResult`] history row.
/// Called by `lakehouse-api`'s `connector_probe` module AFTER it has
/// actually attempted (or declined to attempt, for an unsupported type) a
/// dial — this function never decides `ok`/`supported` itself, only
/// records what the caller measured.
///
/// `health` is updated to `"healthy"`/`"unhealthy"` only when `supported`
/// is `true` — an unsupported type's last-known health is left untouched,
/// since declining to test a connector is not evidence about whether it is
/// healthy. `last_test_at` follows the same rule and for the same reason:
/// an unsupported probe type was never actually dialed, so it must not
/// claim a test time it does not have (WS1 finding J19). The history row
/// follows the exact same rule: an unsupported probe has no outcome to
/// record, so no row is written for one.
///
/// The current-state `connector` UPDATE and the history insert-and-trim
/// both run inside ONE transaction, committed together: the history row's
/// `tested_at` is bound to the SAME value the `UPDATE ... RETURNING`
/// produced (never a second `now()` call), so `connector.last_test_at` and
/// the newest `connector_probe_result` row can never disagree about when
/// the last supported probe ran.
///
/// `SRC-67`: a passing supported test does not take back a capture's
/// `unhealthy`. When the change capture marked the connector unhealthy
/// (`capture_marked_unhealthy`, migration `0171`), a passing test still
/// stamps `last_test_at` and writes its history row, but leaves `health` and
/// the flag as they are: the login can connect while the capture is failed,
/// and only the capture's own report (`clear_capture_unhealthy`) puts
/// `healthy` back. A FAILING supported test still writes `unhealthy` and
/// clears the flag (the test now owns the badge), and a passing test on a
/// connector the capture did not mark writes `healthy` as before. This
/// supersedes the `0171` header sentence that any other writer of `health`
/// clears the flag, for a passing test.
///
/// `message` is stored exactly as given. `connector_probe`'s module doc
/// comment ("Error messages never echo upstream data") guarantees every
/// value this function is ever called with is one of a small set of fixed
/// failure classes, the resolver's own refusal text, or a caller-supplied
/// config-shape complaint — never raw upstream `Display` text — and
/// `POST .../test` already returns this same string to the same
/// `connector:manage` caller this history is later read back by, so
/// recording it adds no new exposure.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] if `id` does not name a connector (in
/// which case nothing is written), or [`StoreError::Database`] on any
/// other failure.
pub async fn record_test_result(
    pool: &PgPool,
    id: &str,
    ok: bool,
    supported: bool,
    latency_ms: Option<i64>,
    message: &str,
) -> Result<ConnectorTestResult, StoreError> {
    let mut tx = pool.begin().await?;
    // SRC-67: a passing test leaves a capture's `unhealthy` (and its flag) alone;
    // `SET` expressions read the row's old values, so `capture_marked_unhealthy`
    // here is the flag as it was before this statement.
    let sql = "UPDATE connector SET last_test_at = CASE WHEN $2 THEN now() ELSE last_test_at END, \
               health = CASE WHEN $2 THEN (CASE WHEN $3 THEN \
               (CASE WHEN capture_marked_unhealthy THEN health ELSE 'healthy' END) \
               ELSE 'unhealthy' END) ELSE health END, \
               capture_marked_unhealthy = CASE WHEN $2 AND NOT $3 THEN FALSE \
               ELSE capture_marked_unhealthy END \
               WHERE id = $1 RETURNING last_test_at";
    let row: Option<(Option<OffsetDateTime>,)> = sqlx::query_as(sql)
        .bind(id)
        .bind(supported)
        .bind(ok)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((tested_at,)) = row else {
        return Err(StoreError::NotFound);
    };

    if supported {
        // `tested_at` is `Some` whenever `supported` is `true` -- the
        // `UPDATE`'s own `CASE WHEN $2 THEN now() ...` guarantees it, so
        // this `if let` never silently skips a history row for a
        // supported probe.
        if let Some(tested_at) = tested_at {
            crate::connector_probe_result::insert_and_trim(
                &mut tx, id, tested_at, ok, latency_ms, message,
            )
            .await?;
        }
    }

    tx.commit().await?;
    Ok(ConnectorTestResult {
        ok,
        supported,
        latency_ms,
        message: message.to_owned(),
        tested_at: iso_opt(tested_at),
        pending: false,
        setup_checks: Vec::new(),
    })
}

/// Failed runs in a row at which a connector turns `"unhealthy"` and the
/// "repeated failures" alert fires (`SRC-7`, decision D2/D6). One constant for
/// the store's health rule and the API's alert trigger, so they cannot drift.
pub const REPEATED_FAILURE_STREAK: i32 = 3;

/// Failed runs in a row at which a connector is paused (`SRC-11` decision D3,
/// Airbyte's threshold). The API reads `CONNECTOR_AUTO_DISABLE_AFTER` and
/// passes the value to [`record_run_once`]; this is the default.
pub const DEFAULT_AUTO_DISABLE_AFTER: i32 = 30;

/// The words of the pause an auto-disable sets, either side of the number
/// (`SRC-11` decision D3: "Paused after 30 failed runs in a row"). The number
/// comes from the setting, so [`is_auto_disable_pause_reason`] recognises the
/// pause by its shape, not by one number: a pause set when the setting was 30
/// is still resumable after the setting was changed.
const AUTO_DISABLE_REASON_HEAD: &str = "Paused after ";
const AUTO_DISABLE_REASON_TAIL: &str = " failed runs in a row";

/// The `paused_reason` an auto-disable after `after` failed runs writes.
#[must_use]
pub fn auto_disable_pause_reason(after: i32) -> String {
    format!("{AUTO_DISABLE_REASON_HEAD}{after}{AUTO_DISABLE_REASON_TAIL}")
}

/// Whether `reason` is a pause written by an auto-disable, and so the only
/// pause [`resume_connector`] lifts (`SRC-11` decision D4). A pause set by
/// the schema-change policy ([`crate::schema_change::SCHEMA_CHANGE_PAUSE_REASON`])
/// or by anything else is not.
#[must_use]
pub fn is_auto_disable_pause_reason(reason: &str) -> bool {
    reason
        .strip_prefix(AUTO_DISABLE_REASON_HEAD)
        .and_then(|rest| rest.strip_suffix(AUTO_DISABLE_REASON_TAIL))
        .is_some_and(|number| !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
}

/// What [`record_run_result`] leaves on the connector row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHealth {
    /// `"healthy"` after a counted success, `"degraded"` for 1 or 2 failures in
    /// a row, `"unhealthy"` from [`REPEATED_FAILURE_STREAK`]. A late report
    /// (`SRC-32`) leaves it as it was.
    pub health: String,
    /// Failed runs since the last counted success, after this result. A late
    /// report (`SRC-32`) leaves it as it was.
    pub failure_streak: i32,
}

/// The statement behind [`record_run_result`] and [`record_run_once`]: one
/// `UPDATE ... RETURNING` for the run facts, the streak and the health.
///
/// # A report that arrives out of order (`SRC-32`)
///
/// The failure and the success of a connector's runs come from two
/// independent sensors, so one report can arrive after a report for a later
/// run. A report is **late** when the connector has already counted a run of
/// the *other* outcome that ended strictly later: a success is late when
/// `last_run_failure_at > $3`, a failure when `last_run_success_at > $3`.
/// `NULL` never makes a report late; equal times are not late.
///
/// A late report changes neither `failure_streak` nor `health`, because the
/// run it describes ended before the one the connector's state describes: a
/// success reported after a later failure cannot set the count of a run that
/// already ended back to 0 (`SRC-32`, the `g6-ops` sequence in which the
/// connector never paused). It still records its own run, and the recorded
/// time only moves forward: `GREATEST` keeps an older report of the same
/// outcome from moving `last_run_success_at`/`last_run_failure_at` back.
///
/// # A failure that ended after the pause (`SRC-76`)
///
/// A failure whose run ended at or after the connector's `paused_at`
/// (`paused_at IS NOT NULL AND paused_at <= $3`) changes neither
/// `failure_streak` nor `health`, like a late report. The auto-pause is written
/// when the run sensor counts the failure that reaches the threshold, some time
/// after the orchestrator ended that run; a Run now accepted in that gap used to
/// add 31 and 32 to a streak whose pause reason says 30 (QA `LH-SRC-11-06`).
/// The run is still recorded (`last_run_failure_at` moves) and its alert rules
/// still apply; resume sets the streak to 0, and a success after it resets it
/// as before. The failure that writes the pause is counted, because the pause
/// is written after this statement, in the same transaction.
///
/// The third column says whether this report counted, which is what keeps a
/// late failure, or one after the pause, from pausing the connector (`SRC-11`
/// D3 in [`record_run_once`]). In Postgres every right-hand side of `SET` reads
/// the row's old values, so all the `CASE`s above judge one snapshot; `RETURNING`
/// reads the new row, where this statement leaves the other outcome's
/// timestamp untouched, so it judges the same snapshot.
const RECORD_RUN_SQL: &str = "UPDATE connector SET \
                 last_run_success_at = CASE WHEN $2 \
                   THEN GREATEST(last_run_success_at, $3) ELSE last_run_success_at END, \
                 last_run_failure_at = CASE WHEN $2 \
                   THEN last_run_failure_at ELSE GREATEST(last_run_failure_at, $3) END, \
                 failure_streak = CASE \
                   WHEN $2 AND last_run_failure_at > $3 THEN failure_streak \
                   WHEN $2 THEN 0 \
                   WHEN last_run_success_at > $3 THEN failure_streak \
                   WHEN paused_at IS NOT NULL AND paused_at <= $3 THEN failure_streak \
                   ELSE failure_streak + 1 END, \
                 health = CASE \
                   WHEN $2 AND last_run_failure_at > $3 THEN health \
                   WHEN $2 THEN 'healthy' \
                   WHEN last_run_success_at > $3 THEN health \
                   WHEN paused_at IS NOT NULL AND paused_at <= $3 THEN health \
                   WHEN failure_streak + 1 >= $4 THEN 'unhealthy' \
                   ELSE 'degraded' END, \
                 capture_marked_unhealthy = CASE \
                   WHEN $2 AND last_run_failure_at > $3 THEN capture_marked_unhealthy \
                   WHEN NOT $2 AND last_run_success_at > $3 THEN capture_marked_unhealthy \
                   WHEN NOT $2 AND paused_at IS NOT NULL AND paused_at <= $3 \
                     THEN capture_marked_unhealthy \
                   ELSE FALSE END \
               WHERE id = $1 \
               RETURNING health, failure_streak, \
                 CASE WHEN $2 THEN last_run_failure_at IS NULL OR last_run_failure_at <= $3 \
                      ELSE (last_run_success_at IS NULL OR last_run_success_at <= $3) \
                        AND (paused_at IS NULL OR paused_at > $3) END";

/// What [`record_run_once`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunRecord {
    /// `true` when this call counted the run; `false` for a retry of a run
    /// that was already counted (nothing was changed).
    pub first_seen: bool,
    /// The connector's failure streak right after THIS run was counted: the
    /// value of the first report, also returned to its retries. `None` when
    /// the run counted no failure of its own: a run counted before `0069`
    /// kept the streak, and a late report (`SRC-32` review round 1,
    /// BLOCKER 1), whose run ended before the state the connector's streak
    /// describes, so it must not raise "3 in a row" for failures it did not
    /// produce. A late success is `None` for the same reason, and so is a
    /// failure that ended after the connector was paused (`SRC-76`), which
    /// leaves the streak where the pause found it.
    pub failure_streak: Option<i32>,
    /// `true` when THIS run's failure paused the connector (`SRC-11` D3): the
    /// streak reached the auto-disable threshold and nothing had paused the
    /// connector yet. Also `true` for a retry of that run's report, which is
    /// what lets the retry deliver `connector_disabled` once after a rule-store
    /// failure (the same reason the streak is kept per run).
    pub auto_disabled: bool,
}

/// Count one real run on the connector exactly once, and remember the streak
/// it produced (`SRC-17` F2, `0069`).
///
/// The dedupe row `(run_id, kind)` and the connector's run facts are written
/// in one transaction: a failure in between leaves neither, so the
/// orchestrator's retry counts the run, instead of finding a dedupe row and
/// skipping a run that was never counted. A retry of a run that was counted
/// changes nothing and gets the same streak back, so "3 in a row" is decided
/// by the run's own streak, not by whatever the connector has reached since.
///
/// `kind` is the dedupe kind of the outcome (`"failure"` or `"success"`,
/// `routes::load_alerts::Outcome::event_kind`).
///
/// # A report that arrives late (`SRC-32`)
///
/// A report whose run ended before a counted run of the other outcome changes
/// neither the streak nor the health ([`RECORD_RUN_SQL`] says how "late" is
/// decided): the connector's state describes its latest run, so a success
/// reported after a later failure must not clear the count that failure
/// started. A late report produced none of the count it would have read, so
/// its dedupe row keeps `failure_streak = NULL` and its answer (and its
/// retry's) is `None` (`SRC-32` review round 1, BLOCKER 1): reading the
/// connector's streak into the row would make the API raise "3 in a row" for
/// a run that ended before those failures. The run's own run time still moves
/// forward, and the retry of that report answers the same way.
///
/// # Auto-disable (`SRC-11` decision D3)
///
/// A counted failed run that brings the streak to `auto_disable_after` or more
/// pauses the connector, in the same transaction as the count, with
/// [`auto_disable_pause_reason`]. A late failure never pauses: the streak it
/// reads is the one a later run already reached. It pauses once: a connector that is already
/// paused (by the schema-change policy, say) keeps its pause and its reason,
/// and the run is not reported as having disabled it. When this run did pause
/// it, a dedupe row `(run_id, "auto_disabled")` is written with it, so
/// [`RunRecord::auto_disabled`] is the same answer for the run's retries and
/// the caller raises `connector_disabled` exactly once. A success resets the
/// streak, as before; it never lifts a pause.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] if `id` does not name a connector (the
/// transaction is rolled back, nothing is recorded), or
/// [`StoreError::Database`] on any other failure.
pub async fn record_run_once(
    pool: &PgPool,
    run_id: &str,
    id: &str,
    kind: &str,
    succeeded: bool,
    at: OffsetDateTime,
    auto_disable_after: i32,
) -> Result<RunRecord, StoreError> {
    let mut tx = pool.begin().await?;
    let inserted: Option<(String,)> = sqlx::query_as(
        "INSERT INTO pipeline_run_event (run_id, pipeline_id, kind) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (run_id, kind) DO NOTHING \
         RETURNING run_id",
    )
    .bind(run_id)
    .bind(format!("connector:{id}"))
    .bind(kind)
    .fetch_optional(&mut *tx)
    .await?;
    if inserted.is_none() {
        let stored: Option<(Option<i32>,)> = sqlx::query_as(
            "SELECT failure_streak FROM pipeline_run_event WHERE run_id = $1 AND kind = $2",
        )
        .bind(run_id)
        .bind(kind)
        .fetch_optional(&mut *tx)
        .await?;
        let auto_disabled: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pipeline_run_event \
             WHERE run_id = $1 AND kind = $2)",
        )
        .bind(run_id)
        .bind(AUTO_DISABLED_KIND)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(RunRecord {
            first_seen: false,
            failure_streak: stored.and_then(|(streak,)| streak),
            auto_disabled,
        });
    }
    let row: Option<(String, i32, bool)> = sqlx::query_as(RECORD_RUN_SQL)
        .bind(id)
        .bind(succeeded)
        .bind(at)
        .bind(REPEATED_FAILURE_STREAK)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((_health, failure_streak, counted)) = row else {
        // Dropping `tx` rolls the dedupe row back with it.
        return Err(StoreError::NotFound);
    };
    // `SRC-32` review round 1, BLOCKER 1: a late report counted no failure,
    // so its dedupe row keeps `NULL` instead of the connector's streak. The
    // retry path above reads this column, and `routes::load_alerts` raises
    // `connector_repeated_failure` off it: a run that ended before the
    // failures that make up the streak must not raise "3 in a row" for them,
    // on the first report or on a retry.
    let counted_streak = counted.then_some(failure_streak);
    sqlx::query(
        "UPDATE pipeline_run_event SET failure_streak = $3 WHERE run_id = $1 AND kind = $2",
    )
    .bind(run_id)
    .bind(kind)
    .bind(counted_streak)
    .execute(&mut *tx)
    .await?;
    // `SRC-11` D3: the pause and its dedupe row are part of counting the run.
    // `paused_at IS NULL` makes it pause once, and leave another pause alone.
    // `counted` keeps a late report (`SRC-32`) from pausing: the streak it
    // reads is the one a later run already reached.
    let mut auto_disabled = false;
    if counted && !succeeded && failure_streak >= auto_disable_after {
        let paused: Option<(String,)> = sqlx::query_as(
            "UPDATE connector SET paused_reason = $2, paused_at = $3 \
             WHERE id = $1 AND paused_at IS NULL RETURNING id",
        )
        .bind(id)
        .bind(auto_disable_pause_reason(auto_disable_after))
        .bind(at)
        .fetch_optional(&mut *tx)
        .await?;
        if paused.is_some() {
            sqlx::query(
                "INSERT INTO pipeline_run_event (run_id, pipeline_id, kind) \
                 VALUES ($1, $2, $3)",
            )
            .bind(run_id)
            .bind(format!("connector:{id}"))
            .bind(AUTO_DISABLED_KIND)
            .execute(&mut *tx)
            .await?;
            auto_disabled = true;
        }
    }
    tx.commit().await?;
    Ok(RunRecord {
        first_seen: true,
        failure_streak: counted_streak,
        auto_disabled,
    })
}

/// The `pipeline_run_event.kind` of the row that records that a run's failure
/// paused the connector (`SRC-11` decision D3). Not one of the outcome kinds
/// (`failure`, `success`, `*_alerted`, `slow`, `volume_drop`).
const AUTO_DISABLED_KIND: &str = "auto_disabled";

/// The `paused_reason` a person's pause writes (`SRC-4` decision S2-e), a fixed
/// sentence like the other two reasons. [`resume_connector`] lifts it.
pub const PERSON_PAUSE_REASON: &str = "Paused by a person";

/// Whether `reason` is the pause a person set with [`pause_connector`].
#[must_use]
pub fn is_person_pause_reason(reason: &str) -> bool {
    reason == PERSON_PAUSE_REASON
}

/// What [`pause_connector`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseOutcome {
    /// The connector is paused now, with [`PERSON_PAUSE_REASON`].
    Paused,
    /// It was paused already (for this or another reason); nothing changed.
    AlreadyPaused,
}

/// Pause a connector on a person's request (`SRC-4` decision S2-e): it runs
/// nothing until [`resume_connector`] lifts the pause. A pause that is already
/// there, whatever its reason, is left as it is, so a schema-change pause is not
/// relabelled.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] if `id` does not name a connector, or
/// [`StoreError::Database`] on any other failure.
pub async fn pause_connector(pool: &PgPool, id: &str) -> Result<PauseOutcome, StoreError> {
    let paused: Option<(String,)> = sqlx::query_as(
        "UPDATE connector SET paused_reason = $2, paused_at = now() \
         WHERE id = $1 AND paused_at IS NULL RETURNING id",
    )
    .bind(id)
    .bind(PERSON_PAUSE_REASON)
    .fetch_optional(pool)
    .await?;
    if paused.is_some() {
        return Ok(PauseOutcome::Paused);
    }
    let exists: Option<(String,)> = sqlx::query_as("SELECT id FROM connector WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    if exists.is_some() {
        Ok(PauseOutcome::AlreadyPaused)
    } else {
        Err(StoreError::NotFound)
    }
}

/// What [`resume_connector`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeOutcome {
    /// The auto-disable pause (or a person's) was lifted and the failure streak
    /// is 0.
    Resumed,
    /// The connector is not paused; nothing changed.
    NotPaused,
    /// The connector is paused for another reason (the schema-change policy,
    /// for one); nothing changed.
    PausedForAnotherReason,
}

/// Resume a connector that an auto-disable paused (`SRC-11` decision D4) or a
/// person paused (`SRC-4` decision S2-e): lift the pause, set the failure streak
/// back to 0 (so it gets the full number of tries again) and its health to
/// `unknown` until its next run says. Only a pause [`is_auto_disable_pause_reason`]
/// or [`is_person_pause_reason`] recognises is lifted; a schema-change pause is
/// lifted by approving the change (`SRC-8`).
///
/// The row is locked while the reason is read, so a pause set a moment later
/// by something else is not lifted by mistake.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] if `id` does not name a connector, or
/// [`StoreError::Database`] on any other failure.
pub async fn resume_connector(pool: &PgPool, id: &str) -> Result<ResumeOutcome, StoreError> {
    let mut tx = pool.begin().await?;
    let row: Option<(Option<String>, Option<OffsetDateTime>)> =
        sqlx::query_as("SELECT paused_reason, paused_at FROM connector WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((reason, paused_at)) = row else {
        return Err(StoreError::NotFound);
    };
    if paused_at.is_none() {
        return Ok(ResumeOutcome::NotPaused);
    }
    // `SRC-4` decision S2-e: a person's own pause is lifted by the same route.
    let Some(reason) =
        reason.filter(|r| is_auto_disable_pause_reason(r) || is_person_pause_reason(r))
    else {
        return Ok(ResumeOutcome::PausedForAnotherReason);
    };
    sqlx::query(
        "UPDATE connector SET paused_reason = NULL, paused_at = NULL, failure_streak = 0, \
           health = 'unknown', capture_marked_unhealthy = FALSE, capture_resumed_at = now() \
         WHERE id = $1 AND paused_reason = $2",
    )
    .bind(id)
    .bind(&reason)
    .execute(&mut *tx)
    .await?;
    // Slice 4 review SHOULD-FIX 3: a person's pause is not lag. No report counts as "up to
    // date" while the capture is paused, so without this a pause longer than the lag limit
    // would alert as soon as the connector runs again. After a resume the lag counts from the
    // resume; changes made during the pause show as backlog until they are applied.
    sqlx::query(
        "UPDATE connector_capture_table SET caught_up_at = GREATEST(caught_up_at, now()) \
         WHERE connector_id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ResumeOutcome::Resumed)
}

/// Record the outcome of one real run (not a manual test) on the connector:
/// the run time, the failure streak and `health`, together in one
/// `UPDATE ... RETURNING` (`SRC-7` F4, decision D6). Success: `healthy`,
/// streak 0. Failure: streak + 1, `degraded` below
/// [`REPEATED_FAILURE_STREAK`], `unhealthy` from it. `at` is the caller's
/// run-end time; nothing is stamped that was not reported.
///
/// A report whose run ended before a counted run of the other outcome changes
/// neither the streak nor the health, and moves its own run time forward only
/// ([`RECORD_RUN_SQL`], `SRC-32`): the answer describes the connector's latest
/// run, so a late success does not read as `"healthy"` on a connector whose
/// later run failed.
///
/// This function counts every call. The run report does not use it directly:
/// it goes through [`record_run_once`], which dedupes the run in the same
/// transaction (`SRC-17` F2).
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] if `id` does not name a connector, or
/// [`StoreError::Database`] on any other failure.
pub async fn record_run_result(
    pool: &PgPool,
    id: &str,
    succeeded: bool,
    at: OffsetDateTime,
) -> Result<RunHealth, StoreError> {
    let row: Option<(String, i32, bool)> = sqlx::query_as(RECORD_RUN_SQL)
        .bind(id)
        .bind(succeeded)
        .bind(at)
        .bind(REPEATED_FAILURE_STREAK)
        .fetch_optional(pool)
        .await?;
    let Some((health, failure_streak, _counted)) = row else {
        return Err(StoreError::NotFound);
    };
    Ok(RunHealth {
        health,
        failure_streak,
    })
}

/// Which of a connector's two credential slots [`swap_secret_ref`]
/// targets. Mirrors `RotateConnectorSecretRequest["slot"]` in
/// `contracts/connectors.ts`.
///
/// `secret_ref` (primary) is `NOT NULL` (`0013_connectors.sql`);
/// `secret_ref_secondary` is nullable (`0021_connector_dial_columns.sql`
/// — see [`ConnectorDialInfo::secret_ref_secondary`]'s doc comment), so
/// only [`Self::Secondary`] can ever legitimately have `None` as the
/// "current" value [`swap_secret_ref`]'s `expected_old` compares against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretSlot {
    /// `connector.secret_ref`.
    Primary,
    /// `connector.secret_ref_secondary`.
    Secondary,
}

impl SecretSlot {
    /// The lowercase label this slot is recorded under -- e.g. in an
    /// audit event's `args` (`lakehouse-api`'s `connector_audit_event`,
    /// action `connector.secret_rotate`). Matches this enum's own
    /// `#[serde(rename_all = "lowercase")]` wire form; kept as an
    /// explicit method rather than round-tripping the value through
    /// `serde_json::to_value` at every call site that only wants the
    /// label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
        }
    }
}

/// Conditionally rotate one of a connector's two credential REFERENCE
/// NAMES (never a credential value -- see the module doc comment) from
/// `expected_old` to `new_ref`.
///
/// This is an optimistic-concurrency compare-and-swap: the `UPDATE` only
/// takes effect `WHERE id = $2 AND <col> IS NOT DISTINCT FROM
/// expected_old`, so a caller who read the connector's current ref, then
/// lost a race with a second rotation of the same slot before this call
/// lands, gets [`StoreError::Conflict`] instead of silently clobbering a
/// rotation it never observed.
///
/// This function does NOT verify that `new_ref` resolves to a working
/// credential -- that is the caller's job, BEFORE calling this at all.
/// `lakehouse-api`'s `routes::connectors::rotate_secret` runs a real
/// connectivity probe (the same one `POST .../test` uses, via the same
/// allowlisted resolver) against a candidate built with `new_ref` in
/// place, and only calls this function once that probe reports
/// `supported: true, ok: true` -- see that handler's doc comment for why
/// the probe result itself is never persisted as
/// `connector_probe_result` history here (it tested a credential the
/// connector was not yet using when the probe ran).
///
/// `<col>` is picked by matching [`SecretSlot`] between two constant SQL
/// string literals below -- `format!` is not used at all in this
/// function, so there is no identifier interpolation to audit against
/// AGENTS.md's "format! only for constant identifiers" rule in the first
/// place.
///
/// # Zero rows: connector gone vs. ref changed since read
///
/// A single conditional `UPDATE` cannot itself distinguish "no such
/// connector" from "the connector exists but its current ref no longer
/// equals `expected_old`" -- both leave `rows_affected() == 0`. Rather
/// than wrapping the whole call in a `SELECT ... FOR UPDATE` transaction
/// (which would need to hold a row lock across the caller's earlier
/// probe too, to actually close the race, at the cost of serializing
/// every rotation attempt against that connector behind a lock held for
/// the probe's `DIAL_TIMEOUT`), this runs a second, cheap query ONLY on
/// the zero-rows path: if the row is now absent, [`StoreError::NotFound`];
/// if it is still present (so the `IS NOT DISTINCT FROM` comparison is
/// what failed the `WHERE` clause), [`StoreError::Conflict`]. Two
/// round-trips only on the rare zero-rows path -- the common (one-row)
/// success path is a single statement.
///
/// # Errors
///
/// Returns [`StoreError::NotFound`] if `id` does not name a connector.
/// Returns [`StoreError::Conflict`] if `id` names a connector but its
/// current value in slot `slot` no longer equals `expected_old`. Returns
/// [`StoreError::Database`] on any other failure.
pub async fn swap_secret_ref(
    pool: &PgPool,
    id: &str,
    slot: SecretSlot,
    expected_old: Option<&str>,
    new_ref: &str,
) -> Result<(), StoreError> {
    swap_secret_refs(
        pool,
        id,
        &[SecretRefSwap {
            slot,
            expected_old,
            new_ref,
        }],
    )
    .await
}

/// One slot's guarded ref change, for [`swap_secret_refs`].
#[derive(Debug, Clone, Copy)]
pub struct SecretRefSwap<'a> {
    /// Which slot changes.
    pub slot: SecretSlot,
    /// What the slot must still hold for the change to apply.
    pub expected_old: Option<&'a str>,
    /// What the slot is set to.
    pub new_ref: &'a str,
}

/// [`swap_secret_ref`] for several slots at once, in ONE transaction: an
/// S3 access-key/secret-key pair changes together or not at all. Without
/// it, the first slot could commit and the second hit a conflict, leaving
/// the connector with a new access key and its old secret key — a pair
/// that never authenticates.
///
/// # Errors
///
/// As [`swap_secret_ref`], for the first swap that does not apply; every
/// swap before it is rolled back.
pub async fn swap_secret_refs(
    pool: &PgPool,
    id: &str,
    swaps: &[SecretRefSwap<'_>],
) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    apply_swaps(&mut tx, id, swaps).await?;
    tx.commit().await?;
    Ok(())
}

/// The guarded `UPDATE`s of [`swap_secret_refs`], inside a transaction the
/// caller owns: [`repoint_ingest_spec`] runs them in the same transaction as
/// the spec write. Dropping the transaction without committing rolls back
/// every swap that applied.
async fn apply_swaps(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    swaps: &[SecretRefSwap<'_>],
) -> Result<(), StoreError> {
    for swap in swaps {
        let sql = match swap.slot {
            SecretSlot::Primary => {
                "UPDATE connector SET secret_ref = $1 WHERE id = $2 AND secret_ref IS NOT DISTINCT \
                 FROM $3"
            }
            SecretSlot::Secondary => {
                "UPDATE connector SET secret_ref_secondary = $1 WHERE id = $2 AND \
                 secret_ref_secondary IS NOT DISTINCT FROM $3"
            }
        };
        let result = sqlx::query(sql)
            .bind(swap.new_ref)
            .bind(id)
            .bind(swap.expected_old)
            .execute(&mut **tx)
            .await?;
        if result.rows_affected() == 0 {
            // Zero rows: figure out which of the two honest reasons
            // applies -- see `swap_secret_ref`'s doc comment.
            let exists: Option<(i32,)> = sqlx::query_as("SELECT 1 FROM connector WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?;
            return Err(match exists {
                Some(_) => StoreError::Conflict,
                None => StoreError::NotFound,
            });
        }
    }
    Ok(())
}

/// Everything `dagster/dispar_orchestrate/ingest_factory.py` needs to build
/// and run one ingest job for a connector, and nothing else — narrower
/// than [`ConnectorDialInfo`] (which also carries `host`/`kind` fields
/// this route has no use for) and a STRICT SUPERSET of what [`Connector`]
/// (the public, redacted read type) can express, since `Connector` has no
/// `adapter`/`dial`/`secretRef` fields at all (see the module doc
/// comment). Returned only by [`list_ingestible_connectors`], exposed
/// ONLY to `ingest:read`-scoped callers
/// (`GET /api/connectors/ingestible`, `0033_connector_ingest_spec.sql`'s
/// grant) — a caller with ONLY `ingest:read` and no `connector:manage`
/// still gets `secretRef` NAMES here (never resolved values), the same
/// "name, never resolve" posture `GET .../ingest-spec` already
/// established for `connector:manage` callers.
///
/// `host` still never appears as its own field — it lives inside `dial`,
/// which this type DOES expose (unlike `Connector`), since the whole
/// point of `/ingestible` is handing a trusted, `ingest:read`-scoped
/// internal caller enough to actually dial.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestibleConnector {
    /// `connector.id`.
    pub id: String,
    /// The connector's type label (`connector.type`, an exact
    /// `connector_type.name` value). Carried for the API's `ADM-5` D12
    /// filter, which drops connectors whose type the operator switched off;
    /// `serde(skip)` keeps the `/api/connectors/ingestible` wire shape
    /// unchanged.
    #[serde(skip)]
    pub kind: String,
    /// One of `sql | cdc | files | rest | sheets | mongodb | kafka | sftp`
    /// — never `NULL` here, since [`list_ingestible_connectors`] only
    /// selects rows where `adapter IS NOT NULL`.
    pub adapter: String,
    /// `"batch" | "cdc" | "stream"` (the last one only for a `kafka`
    /// adapter — see [`IngestSpecInput::ingest_mode`]). `set_ingest_spec`
    /// always writes this in the same `UPDATE` as `adapter`, so a row
    /// this query selects (`adapter IS NOT NULL`) has always had
    /// `ingest_mode` written too in practice — but see this struct's
    /// `# Note` if that invariant is ever weakened.
    pub ingest_mode: String,
    /// Validated at `set_ingest_spec` time against
    /// [`crate::ingest_spec::Dial::parse`] for this row's `adapter`.
    pub dial: serde_json::Value,
    /// The objects (tables/endpoints/sheet ranges) this ingest job
    /// targets.
    pub source_objects: serde_json::Value,
    /// `None` for a `cdc`-mode job, or a `batch`-mode job that has never
    /// been scheduled.
    pub schedule_cron: Option<String>,
    /// Reference NAME to the primary credential — never resolved here.
    pub secret_ref: String,
    /// Reference NAME to a secondary credential, for an adapter/auth-type
    /// combination that needs two (`secret_map.secret_field_names`,
    /// Dagster-side; `ingest_spec::secret_field_names`, Rust-side).
    pub secret_ref_secondary: Option<String>,
    /// Whether the connector is paused (`connector.paused_at IS NOT NULL`,
    /// `SRC-8` F6). The schedule's due list leaves a paused connector out;
    /// the unfiltered list still carries it, so the orchestrator's own
    /// single fetch of a connector keeps working.
    pub paused: bool,
    /// The connector's `schema_change_policy` (`SRC-8`): the orchestrator
    /// asks for the tables that appeared in a schema it loads only when this
    /// is `apply_all` (decision D2). Sent as stored; the API re-checks it on
    /// the route that adds tables.
    pub schema_change_policy: String,
}

/// The raw tuple shape [`list_ingestible_connectors`] decodes from its
/// `SELECT`, naming the same eleven columns in the same order: `id, type,
/// adapter, ingest_mode, dial, source_objects, schedule_cron, secret_ref,
/// secret_ref_secondary, paused, schema_change_policy`. A module-level alias rather than an
/// inline type, same `clippy::type_complexity` reason [`IngestSpecRow`] exists for.
type IngestibleConnectorRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    serde_json::Value,
    serde_json::Value,
    Option<String>,
    String,
    Option<String>,
    bool,
    String,
);

/// List every connector that has ever had an ingest spec set
/// (`adapter IS NOT NULL`) — the source `ingest_factory.py`'s schedule
/// factory and `run_ingest` op both read from, via
/// `GET /api/connectors/ingestible`.
///
/// Every tenant's rows, and the unassigned ones: only for the service
/// identity and an unrestricted principal (`SEC-16`). A tenant-scoped
/// caller goes through [`list_ingestible_connectors_for_tenant`].
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_ingestible_connectors(
    pool: &PgPool,
) -> Result<Vec<IngestibleConnector>, StoreError> {
    list_ingestible(pool, None).await
}

/// The ingest-spec connectors of one tenant (`SEC-16`): the same rows as
/// [`list_ingestible_connectors`] narrowed in SQL to `tenant_id = $1`. A
/// connector with no tenant never matches (`NULL = $1` is never true), so
/// it is visible only to the unscoped list. `tenant_id` is bound.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_ingestible_connectors_for_tenant(
    pool: &PgPool,
    tenant_id: Uuid,
) -> Result<Vec<IngestibleConnector>, StoreError> {
    list_ingestible(pool, Some(tenant_id)).await
}

/// Shared body of the two public lists; `None` means unscoped.
async fn list_ingestible(
    pool: &PgPool,
    tenant_id: Option<Uuid>,
) -> Result<Vec<IngestibleConnector>, StoreError> {
    let rows: Vec<IngestibleConnectorRow> = sqlx::query_as(
        "SELECT id, type, adapter, ingest_mode, dial, source_objects, schedule_cron, secret_ref, \
         secret_ref_secondary, paused_at IS NOT NULL, schema_change_policy FROM connector \
         WHERE adapter IS NOT NULL \
         AND ($1::uuid IS NULL OR tenant_id = $1)",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(
                id,
                kind,
                adapter,
                ingest_mode,
                dial,
                source_objects,
                schedule_cron,
                secret_ref,
                secret_ref_secondary,
                paused,
                schema_change_policy,
            )| {
                // `adapter IS NOT NULL` is the query's own WHERE clause, so
                // this `?` never actually short-circuits in practice — it
                // exists so a future change to the query can never turn a
                // NULL adapter into a fabricated empty string here instead
                // of silently dropping the row (AGENTS.md principle 2).
                // Same reasoning for `ingest_mode`: `set_ingest_spec` always
                // writes it alongside `adapter`, so this only guards
                // against a hand-edited or future-migration-violated row.
                Some(IngestibleConnector {
                    id,
                    kind,
                    adapter: adapter?,
                    ingest_mode: ingest_mode?,
                    dial,
                    source_objects,
                    schedule_cron,
                    secret_ref,
                    secret_ref_secondary,
                    paused,
                    schema_change_policy,
                })
            },
        )
        .collect())
}

/// Whether any connector (of any tenant: raw table names are shared) lands
/// rows in the table `table`, that is, whether its `source_objects` array
/// holds an element whose `target` is exactly `table`.
///
/// The check an upload makes before it may load into a name: it may never
/// load into a table a connector loads (ADR 0014, decision 5), whether or
/// not that table exists yet.
///
/// `source_objects` is a JSONB array of `{ "name", "target", ... }` objects
/// ([`crate::ingest_spec::SourceObject`], `0033_connector_ingest_spec.sql`),
/// and `target` is the raw table the object lands in. The comparison is
/// exact, no case folding: the caller passes the name as it will be loaded.
/// `table` is bound, never spliced into the SQL.
///
/// Array containment (`@>`) does the matching, not `jsonb_array_elements`,
/// on purpose: the column is a plain JSONB with no CHECK that it is an
/// array, `jsonb_array_elements` raises on a value that is not one and
/// would turn one odd row into an error for every upload, while containment
/// answers `false` for it.
///
/// # Errors
///
/// Returns [`StoreError::Database`] on a database failure.
pub async fn any_connector_targets(pool: &PgPool, table: &str) -> Result<bool, StoreError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM connector \
         WHERE source_objects @> jsonb_build_array(jsonb_build_object('target', $1::text)))",
    )
    .bind(table)
    .fetch_one(pool)
    .await?)
}

/// [`any_connector_targets`] narrowed to the connectors of one tenant
/// (`SEC-16`): an upload may learn that a connector blocks a name only when
/// that connector is its own tenant's; another tenant's connector must not
/// be distinguishable from any other reason a name is taken. Same
/// containment match, `table` and `tenant_id` bound.
///
/// # Errors
///
/// Returns [`StoreError::Database`] on a database failure.
pub async fn any_connector_of_tenant_targets(
    pool: &PgPool,
    tenant_id: Uuid,
    table: &str,
) -> Result<bool, StoreError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM connector WHERE tenant_id = $1 \
         AND source_objects @> jsonb_build_array(jsonb_build_object('target', $2::text)))",
    )
    .bind(tenant_id)
    .bind(table)
    .fetch_one(pool)
    .await?)
}

/// Pipelines that read from connector `id`, by name. There is no foreign
/// key behind `pipeline_definition.connector_id`, so this is the only
/// thing standing between a connector delete and a pipeline left pointing
/// at nothing (`DELETE /api/connectors/{id}` refuses while it is
/// non-empty).
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn dependent_pipelines(
    pool: &PgPool,
    id: &str,
) -> Result<Vec<ConnectorDependent>, StoreError> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, name FROM pipeline_definition WHERE connector_id = $1 ORDER BY name",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name)| ConnectorDependent {
            id,
            name,
            kind: "pipeline".to_owned(),
        })
        .collect())
}

/// Delete a connector by id. Returns `Ok(false)` (not an error) if `id`
/// does not name a connector — matching the idempotent-delete convention
/// most of this codebase's `DELETE` handlers already use.
///
/// # What this does NOT do
///
/// This function itself never connects to the connector's `host` and never
/// drops any replication slot/publication a `PostgreSQL` CDC connector may
/// have created there — this repository layer only ever touches the
/// registry row, same as every other function in this module. That is no
/// longer a gap in practice: `lakehouse-api`'s
/// `routes::connectors::delete` (the only caller) resolves the connector's
/// `secret_ref`, dials its `host`, and drops the slot/publication via
/// `connector_deprovision::drop_slot_and_publication` BEFORE calling this
/// function for a `PostgreSQL`-kind connector — see that handler's doc
/// comment for the full 409/`force` contract. If that deprovisioning
/// fails, the caller does not call this function at all (unless
/// `?force=true`), which is what keeps the registry row around as the
/// visible record of an orphaned slot instead of this function silently
/// deleting it anyway.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn delete_connector(pool: &PgPool, id: &str) -> Result<bool, StoreError> {
    let result = sqlx::query("DELETE FROM connector WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// The editable, non-credential fields of a connector — the write behind
/// `PATCH /api/connectors/{id}`. `None` leaves a field unchanged.
///
/// Deliberately absent: `type` (it fixes the adapter, the `dial` shape and
/// the derived credential names — changing it is a different connector),
/// the credential (its own probe-first route), `dial` (the ingest spec's
/// route), and the tenant (`assign_tenant`, a separately-audited
/// governance decision).
#[derive(Debug, Clone, Default)]
pub struct UpdateConnectorInput {
    /// New display name; must not collide with another connector's.
    pub name: Option<String>,
    /// New `"source" | "sink" | "bidirectional"`.
    pub direction: Option<String>,
    /// New deployment environment.
    pub environment: Option<String>,
    /// New residency label.
    pub residency: Option<String>,
    /// New connection target label — kept in step with `dial` by the
    /// console, since the legacy probe and CDC deprovisioning still read it.
    pub host: Option<String>,
    /// New `SRC-8` schema-change policy (one of
    /// [`crate::schema_change::SchemaChangePolicy`]'s wire values; the
    /// column's CHECK refuses anything else). Moving it from `pause` to
    /// another policy lifts a schema-change pause in the same transaction
    /// (`SRC-16` F3); it never touches a pause set for another reason.
    pub schema_change_policy: Option<String>,
}

impl UpdateConnectorInput {
    /// Whether this update changes nothing at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.direction.is_none()
            && self.environment.is_none()
            && self.residency.is_none()
            && self.host.is_none()
            && self.schema_change_policy.is_none()
    }
}

/// Apply an [`UpdateConnectorInput`]. Every value is bound, never
/// interpolated; an absent field keeps its current value via `COALESCE`.
///
/// `SRC-16` F3 (delivery review 2026-10-12): when the policy moves from
/// `pause` to another, a pause whose reason is
/// [`crate::schema_change::SCHEMA_CHANGE_PAUSE_REASON`] is lifted in the
/// same transaction. Before, only an approval lifted it, and a pause with
/// nothing to approve (`SRC-16` F1) had no way out. Tables with pending
/// changes keep waiting individually, as under the other policies; a pause
/// with another reason (`SRC-11`) is left alone.
///
/// # Errors
///
/// [`StoreError::NotFound`] if no connector has `id`;
/// [`StoreError::Conflict`] if the new name is taken;
/// [`StoreError::Database`] otherwise.
pub async fn update_connector(
    pool: &PgPool,
    id: &str,
    input: &UpdateConnectorInput,
) -> Result<Connector, StoreError> {
    let mut tx = pool.begin().await?;
    let previous: Option<(String,)> =
        sqlx::query_as("SELECT schema_change_policy FROM connector WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((previous,)) = previous else {
        return Err(StoreError::NotFound);
    };
    let pause = crate::schema_change::SchemaChangePolicy::Pause.as_str();
    if previous == pause
        && input
            .schema_change_policy
            .as_deref()
            .is_some_and(|new| new != pause)
    {
        // Before the main UPDATE, so its RETURNING row already shows it.
        sqlx::query(
            "UPDATE connector SET paused_reason = NULL, paused_at = NULL, \
               capture_resumed_at = now() \
             WHERE id = $1 AND paused_reason = $2",
        )
        .bind(id)
        .bind(crate::schema_change::SCHEMA_CHANGE_PAUSE_REASON)
        .execute(&mut *tx)
        .await?;
    }
    let sql = format!(
        "UPDATE connector SET \
           name = COALESCE($2, name), \
           direction = COALESCE($3, direction), \
           environment = COALESCE($4, environment), \
           residency = COALESCE($5, residency), \
           host = COALESCE($6, host), \
           schema_change_policy = COALESCE($7, schema_change_policy) \
         WHERE id = $1 RETURNING {CONNECTOR_COLUMNS}"
    );
    // safe: only the constant `CONNECTOR_COLUMNS` is formatted in; values are bound.
    let row: Option<ConnectorRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .bind(input.name.as_deref())
        .bind(input.direction.as_deref())
        .bind(input.environment.as_deref())
        .bind(input.residency.as_deref())
        .bind(input.host.as_deref())
        .bind(input.schema_change_policy.as_deref())
        .fetch_optional(&mut *tx)
        .await?;
    let connector = row.map(Connector::from).ok_or(StoreError::NotFound)?;
    tx.commit().await?;
    Ok(connector)
}

/// A slug-based id, same shape `pipelines::slug_id` uses
/// (`"conn-<slug>-<base36 millis>"`).
fn slug_id(name: &str) -> String {
    let slug: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-');
    let slug: String = slug.chars().take(32).collect();
    let slug = slug.trim_matches('-');
    let millis = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
    #[allow(
        clippy::cast_sign_loss,
        reason = "unix millis since epoch is always positive"
    )]
    let millis = millis as u128;
    format!(
        "conn-{}-{}",
        if slug.is_empty() { "new" } else { slug },
        radix36(millis)
    )
}

/// Render `n` in base 36 lowercase, matching JavaScript's
/// `n.toString(36)`. Duplicated from `pipelines::radix36` rather than
/// shared: both are private to their module and the duplication is three
/// lines, not worth a new shared module for.
fn radix36(mut n: u128) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_owned();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn credential_kind_of_ref_reads_every_derived_suffix() {
        for source in [
            CredentialSource::Env,
            CredentialSource::File,
            CredentialSource::Managed,
        ] {
            for kind in [
                CredentialKind::Password,
                CredentialKind::SecretKey,
                CredentialKind::AccessKey,
                CredentialKind::ApiKey,
                CredentialKind::Token,
                CredentialKind::PrivateKey,
            ] {
                let r = derive_secret_ref("conn-orders-k3x9", source, kind);
                assert_eq!(credential_kind_of_ref(&r), Some(kind), "{r}");
            }
        }
        assert_eq!(credential_kind_of_ref("env:SOMETHING_ELSE"), None);
    }
    use uuid::Uuid;

    /// `SRC-8 review BLOCKER 3b`: only names that left the selection are
    /// cleared; a malformed entry never counts as a name.
    #[test]
    fn only_the_names_that_left_the_selection_are_removed() {
        let before = serde_json::json!([{"name": "a.t"}, {"name": "b.t"}, {"nope": 1}]);
        let after = serde_json::json!([{"name": "b.t"}, {"name": "c.t"}]);
        assert_eq!(super::removed_object_names(&before, &after), ["a.t"]);
        let unchanged = super::removed_object_names(&before, &before);
        assert!(unchanged.is_empty(), "{unchanged:?}");
        let from_null = super::removed_object_names(&serde_json::Value::Null, &after);
        assert!(from_null.is_empty(), "{from_null:?}");
    }

    #[test]
    fn connector_serializes_without_host_or_secret_ref() {
        let connector = Connector {
            id: "conn-x".to_owned(),
            name: "n".to_owned(),
            kind: "PostgreSQL CDC".to_owned(),
            direction: "source".to_owned(),
            health: "healthy".to_owned(),
            environment: "production".to_owned(),
            tenant: "Meridian Group".to_owned(),
            // Exercises both states: a test that has run, and activity that
            // (today) never gets measured -- see the field doc comments.
            last_test_at: Some("2026-01-01T00:00:00.000Z".to_owned()),
            last_activity_at: None,
            capabilities: vec!["CDC".to_owned()],
            owner: "o".to_owned(),
            last_run_success_at: None,
            last_run_failure_at: Some("2026-01-02T00:00:00.000Z".to_owned()),
            failure_streak: 1,
            schema_change_policy: "apply_non_breaking".to_owned(),
            paused_reason: None,
            paused_at: None,
        };
        let value = serde_json::to_value(&connector).unwrap();
        for key in [
            "id",
            "name",
            "type",
            "direction",
            "health",
            "environment",
            "tenant",
            "lastTestAt",
            "lastActivityAt",
            "capabilities",
            "owner",
            "lastRunSuccessAt",
            "lastRunFailureAt",
            "failureStreak",
        ] {
            assert!(value.get(key).is_some(), "Connector is missing `{key}`");
        }
        assert_eq!(value.get("lastActivityAt"), Some(&serde_json::Value::Null));
        // The whole point of this domain: no credential-adjacent field
        // exists on the wire type at all.
        assert!(value.get("host").is_none());
        assert!(value.get("secretRef").is_none());
        assert!(value.get("secret_ref").is_none());
    }

    #[test]
    fn connector_detail_serializes_without_host_or_secret_ref() {
        let detail = ConnectorDetail {
            connector: Connector {
                id: "conn-x".to_owned(),
                name: "n".to_owned(),
                kind: "Kafka".to_owned(),
                direction: "source".to_owned(),
                health: "healthy".to_owned(),
                environment: "production".to_owned(),
                tenant: "Meridian Group".to_owned(),
                last_test_at: Some("2026-01-01T00:00:00.000Z".to_owned()),
                last_activity_at: None,
                capabilities: vec![],
                owner: "o".to_owned(),
                last_run_success_at: None,
                last_run_failure_at: None,
                failure_streak: 0,
                schema_change_policy: "apply_non_breaking".to_owned(),
                paused_reason: None,
                paused_at: None,
            },
            discovered_assets: 0,
            discovered_schemas: vec![],
            recent_errors: vec![],
            dependent_pipelines: vec![],
            // This is a serialization test, not a resolution test — the
            // exact value doesn't matter, but it stands for a real
            // `audit_event.id` (see `audit::insert`'s `audit-<uuid>`
            // format), not the `aud-conn-<id>` label this crate used to
            // fabricate.
            audit_event_id: Some(format!("audit-{}", Uuid::new_v4())),
            credential_managed: true,
            credential_source: Some(CredentialSource::Managed),
            credential_kind: Some(CredentialKind::Password),
            credential_secondary_kind: None,
            residency: "in-region".to_owned(),
            tenant_id: None,
        };
        let value = serde_json::to_value(&detail).unwrap();
        assert!(value.get("host").is_none());
        assert!(value.get("secretRef").is_none());
        assert!(value.get("discoveredAssets").is_some());
        assert!(value.get("dependentPipelines").is_some());
        // A boolean only — never the ref it was derived from.
        assert_eq!(
            value.get("credentialManaged"),
            Some(&serde_json::Value::Bool(true))
        );
        assert_eq!(
            value.get("credentialSource"),
            Some(&serde_json::Value::String("managed".to_owned()))
        );
    }

    /// The `ConnectorRow::Debug` impl — the one type in this crate that
    /// actually holds `host`/`secret_ref` in memory — must never print
    /// either value, however it is constructed.
    #[test]
    fn connector_row_debug_redacts_host_and_secret_ref() {
        let row = ConnectorRow {
            id: "conn-x".to_owned(),
            name: "n".to_owned(),
            kind: "PostgreSQL CDC".to_owned(),
            direction: "source".to_owned(),
            health: "healthy".to_owned(),
            environment: "production".to_owned(),
            tenant: "Meridian Group".to_owned(),
            host: "super-secret-internal-host.example:5432".to_owned(),
            secret_ref: "env:VERY_SENSITIVE_LOOKING_NAME".to_owned(),
            last_test_at: Some(OffsetDateTime::now_utc()),
            capabilities: vec![],
            owner: "o".to_owned(),
            residency: "in-region".to_owned(),
            tenant_id: None,
            last_run_success_at: None,
            last_run_failure_at: None,
            failure_streak: 0,
            schema_change_policy: "apply_non_breaking".to_owned(),
            paused_reason: None,
            paused_at: None,
        };
        let debug = format!("{row:?}");
        assert!(!debug.contains("super-secret-internal-host"));
        assert!(!debug.contains("VERY_SENSITIVE_LOOKING_NAME"));
        assert!(debug.contains(REDACTED));
    }

    #[test]
    fn looks_like_raw_secret_flags_url_with_embedded_credentials() {
        assert!(looks_like_raw_secret(
            "postgres://admin:hunter2@db.internal:5432/oms"
        ));
    }

    #[test]
    fn looks_like_raw_secret_flags_pem_block() {
        assert!(looks_like_raw_secret(
            "-----BEGIN RSA PRIVATE KEY-----\nMIIB...\n-----END RSA PRIVATE KEY-----"
        ));
    }

    #[test]
    fn looks_like_raw_secret_flags_jwt() {
        assert!(looks_like_raw_secret(
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"
        ));
    }

    #[test]
    fn looks_like_raw_secret_flags_long_unstructured_hex() {
        assert!(looks_like_raw_secret(
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        ));
    }

    #[test]
    fn looks_like_raw_secret_accepts_reference_names() {
        assert!(!looks_like_raw_secret("env:PG_OMS_PASSWORD"));
        assert!(!looks_like_raw_secret(
            "vault:secret/data/connectors/pg-oms"
        ));
        assert!(!looks_like_raw_secret("aws-secrets-manager:oms/cdc/creds"));
    }

    #[test]
    fn slug_id_lowercases_and_strips_punctuation() {
        let id = slug_id("Order Events Stream!!");
        assert!(id.starts_with("conn-order-events-stream-"));
    }

    #[test]
    fn radix36_matches_js_to_string_36() {
        assert_eq!(radix36(0), "0");
        assert_eq!(radix36(35), "z");
        assert_eq!(radix36(36), "10");
    }

    // ── ADR 0002 Addendum 3: derived connector-credential names ─────────

    /// The exact example the addendum documents.
    #[test]
    fn derive_secret_ref_matches_the_documented_example() {
        assert_eq!(
            derive_secret_ref(
                "conn-orders-k3x9",
                CredentialSource::Env,
                CredentialKind::Password
            ),
            "env:CONNECTOR_CONN_ORDERS_K3X9_PASSWORD"
        );
        assert_eq!(
            derive_secret_ref(
                "conn-orders-k3x9",
                CredentialSource::File,
                CredentialKind::Password
            ),
            "file:/run/secrets/connector_conn_orders_k3x9_password"
        );
        assert_eq!(
            derive_secret_ref(
                "conn-orders-k3x9",
                CredentialSource::Managed,
                CredentialKind::Password
            ),
            "file:/run/secrets/connector_managed_conn_orders_k3x9_password"
        );
    }

    /// ADR 0002 Addendum 4: only a `Managed` ref is recognized as one the
    /// API stores itself — never an operator's `File` or `Env` ref for the
    /// same id, which the API must never overwrite or delete.
    #[test]
    fn only_a_managed_ref_is_recognized_as_managed() {
        for kind in [
            CredentialKind::Password,
            CredentialKind::SecretKey,
            CredentialKind::PrivateKey,
        ] {
            let id = "conn-orders-k3x9";
            assert!(is_managed_secret_ref(&derive_secret_ref(
                id,
                CredentialSource::Managed,
                kind
            )));
            assert!(!is_managed_secret_ref(&derive_secret_ref(
                id,
                CredentialSource::File,
                kind
            )));
            assert!(!is_managed_secret_ref(&derive_secret_ref(
                id,
                CredentialSource::Env,
                kind
            )));
        }
        // The seeded, deployment-owned refs are never managed.
        assert!(!is_managed_secret_ref("env:CONNECTOR_PG_PASSWORD"));
        // SRC-12 decision 10: the scheme the connector page names.
        assert_eq!(
            credential_source_of_ref("env:CONNECTOR_PG_PASSWORD"),
            Some(CredentialSource::Env)
        );
        assert_eq!(
            credential_source_of_ref("file:/run/secrets/connector_conn_x_password"),
            Some(CredentialSource::File)
        );
        assert_eq!(
            credential_source_of_ref("file:/run/secrets/connector_managed_conn_x_password"),
            Some(CredentialSource::Managed)
        );
        // `SRC-12` part B: a secret-manager reference is its own kind (this
        // asserted `None` before the references existed).
        assert_eq!(
            credential_source_of_ref("vault:secret/x#k"),
            Some(CredentialSource::Reference)
        );
        assert_eq!(credential_source_of_ref("consul:secret/x"), None);
        assert!(!is_managed_secret_ref(
            "file:/run/secrets/connector_pg_password"
        ));
    }

    /// A pattern-match check, ported the same way
    /// `dagster/dispar_orchestrate/secret_resolver.py`'s `_pattern_matches`
    /// is: exactly one `*` splitting a fixed prefix and a fixed suffix.
    /// Test-only mirror of `lakehouse_core::secret::pattern_matches` --
    /// this crate does not depend on `lakehouse-core`'s `secret` module,
    /// so the test reimplements the one predicate it needs rather than add
    /// a dependency just for an assertion helper.
    fn test_pattern_matches(pattern: &str, value: &str) -> bool {
        let (prefix, suffix) = pattern.split_once('*').expect("every pattern has one '*'");
        value.len() >= prefix.len() + suffix.len()
            && value.starts_with(prefix)
            && value.ends_with(suffix)
    }

    /// Every derived name, for every source/kind combination, matches
    /// `lakehouse_api::state::CONNECTOR_ALLOWED_SECRET_REF_PATTERNS`
    /// (mirrored here as a literal, since `lakehouse-api` depends on
    /// `lakehouse-store` and not the reverse — a dependency this test
    /// cannot invert just to import the constant). If either list ever
    /// changes, this and that crate's own
    /// `connector_secret_resolver_admits_credential_suffixed_refs_...`
    /// test must be updated together.
    #[test]
    fn every_derived_name_matches_the_connector_allowlist_patterns() {
        let patterns = [
            "env:CONNECTOR_*_PASSWORD",
            "env:CONNECTOR_*_SECRET_KEY",
            "env:CONNECTOR_*_ACCESS_KEY",
            "env:CONNECTOR_*_API_KEY",
            "env:CONNECTOR_*_TOKEN",
            "env:CONNECTOR_*_PRIVATE_KEY",
            "file:/run/secrets/connector_*",
        ];
        for id in ["conn-orders-k3x9", "conn-a", "conn-pg-lakehouse-2"] {
            for source in [
                CredentialSource::Env,
                CredentialSource::File,
                CredentialSource::Managed,
            ] {
                for kind in [
                    CredentialKind::Password,
                    CredentialKind::SecretKey,
                    CredentialKind::AccessKey,
                    CredentialKind::ApiKey,
                    CredentialKind::Token,
                    CredentialKind::PrivateKey,
                ] {
                    let derived = derive_secret_ref(id, source, kind);
                    assert!(
                        patterns.iter().any(|p| test_pattern_matches(p, &derived)),
                        "{derived:?} (id={id}, source={source:?}, kind={kind:?}) matches no \
                         allowlist pattern"
                    );
                }
            }
        }
    }

    /// No seeded ref (`0014_seed_connectors.sql`, `0022_prune_connector_seed.sql`,
    /// `0023_connector_dedicated_secret_refs.sql`) can ever be derived from
    /// any id beginning `conn-` — every derived `env:` name begins
    /// `CONNECTOR_CONN_`, and every seeded ref does not.
    #[test]
    fn no_seeded_ref_can_be_derived_from_any_connector_id() {
        let seeded_refs = [
            // 0014 (deleted by 0022, kept here since the assertion is
            // about the SHAPE, not which rows are currently live).
            "env:CLICKHOUSE_SERVING_PASSWORD",
            "env:ERP_FINANCE_PASSWORD",
            "env:FX_RATES_API_KEY",
            "env:GSHEETS_OAUTH_REFRESH_TOKEN",
            "env:ICEBERG_CATALOG_TOKEN",
            "env:KAFKA_CLICKSTREAM_SASL",
            "env:KAFKA_FLEET_SASL",
            "env:KAFKA_ORDERS_SASL",
            "env:MONGO_CATALOG_URI",
            "env:MQTT_WAREHOUSE_PASSWORD",
            "env:MYSQL_POS_PASSWORD",
            "env:ORACLE_GL_PASSWORD",
            "env:PG_OMS_CDC_PASSWORD",
            "env:PRICE_CRAWLER_PROXY_TOKEN",
            "env:WEATHER_API_KEY",
            // 0022/0023 (live today).
            "env:CONNECTOR_PG_PASSWORD",
            "env:CONNECTOR_S3_ACCESS_KEY",
            "env:CONNECTOR_S3_SECRET_KEY",
        ];
        for r in seeded_refs {
            assert!(
                !r.starts_with("env:CONNECTOR_CONN_"),
                "{r:?} would collide with a derived name's fixed prefix"
            );
        }
    }

    /// Two distinct ids never derive the same name, for ANY pair of kinds
    /// and either source. The collision that would matter is across kinds:
    /// `conn-a` + `SECRET_KEY` and `conn-a-secret` + a `KEY` suffix would
    /// both spell `..._CONN_A_SECRET_KEY`. It cannot happen because no
    /// allowed suffix is an `_`-separated tail of another; the cross-kind
    /// pairs below are the ids that would exploit it if one ever were.
    #[test]
    fn distinct_ids_never_derive_the_same_name() {
        const KINDS: [CredentialKind; 6] = [
            CredentialKind::Password,
            CredentialKind::SecretKey,
            CredentialKind::AccessKey,
            CredentialKind::ApiKey,
            CredentialKind::Token,
            CredentialKind::PrivateKey,
        ];
        let pairs = [
            ("conn-a-password", "conn-a"),
            ("conn-a-b", "conn-a-b-"),
            ("conn-ab", "conn-a-b"),
            ("conn-x-y-z", "conn-x-y-z-"),
            ("conn-a", "conn-a-secret"),
            ("conn-a", "conn-a-access"),
            ("conn-a", "conn-a-api"),
            ("conn-a-secret-key", "conn-a"),
        ];
        for (left, right) in pairs {
            assert_ne!(left, right, "test fixture bug: ids must differ");
            for source in [
                CredentialSource::Env,
                CredentialSource::File,
                CredentialSource::Managed,
            ] {
                for left_kind in KINDS {
                    for right_kind in KINDS {
                        let left_ref = derive_secret_ref(left, source, left_kind);
                        let right_ref = derive_secret_ref(right, source, right_kind);
                        assert_ne!(
                            left_ref, right_ref,
                            "distinct ids {left:?} ({left_kind:?}) and {right:?} ({right_kind:?}) \
                             derived the same name"
                        );
                    }
                }
            }
        }
    }
}
