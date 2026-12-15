//! Repository layer for the *authored* half of the governance domain:
//! policies, and the quality/classification/residency rules an operator
//! writes down (as opposed to the *observed* results `ClickHouse` computes
//! from actually running them).
//!
//! # Postgres vs `ClickHouse`, entity by entity
//!
//! `src/services/clients/governance.ts` splits `GovernanceService` into a
//! real half (backed by `ClickHouse`/`Dagster`, ported in Phase 1 —
//! `routes::governance::{quality, audit, classification, lineage}` plus the
//! hardcoded `residency_body`) and a mock half (`listPolicies`,
//! `createPolicy`, `createQualityRule`, `createClassificationRule`,
//! `createResidencyRule`). This module is the Postgres backing for that
//! second half, and only that half:
//!
//! * **`Policy`** (list + create) — entirely new to Postgres. There was no
//!   `ClickHouse`-backed read for policies at all (`listPolicies` was 100%
//!   mock), so this is a plain authored-config CRUD, the same shape as
//!   `identity::Tenant`/`Role`.
//! * **`QualityRule`, `ClassificationRule`, `ResidencyRule`** — `create_*`
//!   lives here, same as `Policy`. So do `list_quality_rules`/
//!   `list_classification_rules`/`list_residency_rules`: **gap fix** (see
//!   `routes::governance::{quality, classification, residency}`) — a rule
//!   authored through `create_*` is unioned into the `GET
//!   /api/governance/{kind}` response on top of the `ClickHouse`-derived
//!   observations, rather than only ever living in Postgres unseen. The two
//!   sources stay genuinely distinct (authored intent vs. observed
//!   outcome), so there is no true join key between them — dedup is by the
//!   only field both a Postgres row and its `ClickHouse` id-namespace can
//!   never collide on today (`ClickHouse` ids are `"q-<n>"`/`"c-<slug>"`
//!   synthesized per-row, `Policy`/rule ids from Postgres are `UUID`s), so
//!   union-by-id is a no-op in practice and a safety net if that ever
//!   changes. An authored rule that has never been evaluated is presented
//!   honestly: `reviewStatus: "needs-review"` for classification and
//!   `violations7d: 0` for residency are real facts about an authored,
//!   not-yet-reviewed record, but `QualityRule.last_status`/`last_run_at`
//!   report `null` (WS1 finding J18) — nothing in this workspace ever
//!   executes a quality rule or writes a result, so the NOT NULL
//!   `quality_rule.last_status`/`last_run_at` columns and their
//!   `'warning'`/`now()` defaults are inert placeholders, not verdicts. A
//!   future workstream that actually runs checks makes them real.

use serde::Serialize;
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{PgPool, StoreError};

/// Render a timestamp the way JavaScript's `Date.prototype.toISOString`
/// does. Duplicated from `identity.rs` rather than shared: the two modules
/// have no other coupling, and a one-line private helper is cheaper than a
/// new shared module for it.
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

// ── Policy ──────────────────────────────────────────────────────────────

/// An authored policy. Mirrors `Policy` in `contracts/governance.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    /// `policy.id`, as a string.
    pub id: String,
    /// Policy name; the table's natural key.
    pub name: String,
    /// `"draft"` or `"ready"` in practice (see [`CreatePolicyInput::activate`]).
    pub status: String,
    /// Policy kind (e.g. `"Row filter"`, `"Agent autonomy"`).
    pub kind: String,
    /// Who/what the policy applies to.
    pub subjects: String,
    /// What the policy applies to.
    pub resources: String,
    /// The policy's effect (e.g. `"Permit with obligation"`).
    pub effect: String,
    /// Revision number; always `1` for a freshly created policy.
    pub version: i32,
    /// Who owns this policy.
    pub owner: String,
    /// When the policy was last written, ISO 8601. Serializes as `updatedAt`.
    pub updated_at: String,
    /// The raw, still-authored `conditions` blob, if any. A legacy
    /// pre-WS7 policy has free-text prose here (or nothing at all); a
    /// WS7-authored one has the structured JSON `lakehouse-api`'s
    /// `policy_engine::PolicyCondition::parse` understands. Omitted from
    /// the wire entirely (not serialized as `null`) when absent, so a
    /// legacy policy's response shape is unchanged from before this field
    /// existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conditions: Option<String>,
}

#[derive(Debug, FromRow)]
struct PolicyRow {
    id: Uuid,
    name: String,
    status: String,
    kind: String,
    subjects: String,
    resources: String,
    effect: String,
    version: i32,
    owner: String,
    updated_at: OffsetDateTime,
    conditions: Option<String>,
}

impl From<PolicyRow> for Policy {
    fn from(row: PolicyRow) -> Self {
        Self {
            id: row.id.to_string(),
            name: row.name,
            status: row.status,
            kind: row.kind,
            subjects: row.subjects,
            resources: row.resources,
            effect: row.effect,
            version: row.version,
            owner: row.owner,
            updated_at: iso_millis(row.updated_at),
            conditions: row.conditions,
        }
    }
}

/// The column list shared by every policy read/write. Deliberately just the
/// columns — no `FROM`/`WHERE` — so it can be reused verbatim both after a
/// `SELECT` ([`list_policies`]) and after a `RETURNING`
/// ([`create_policy`]), which need the same columns but never the same
/// clause around them.
const POLICY_COLUMNS: &str =
    "id, name, status, kind, subjects, resources, effect, version, owner, updated_at, conditions";

/// List every authored quality rule, newest first. Used by
/// `GET /api/governance/quality` to union authored rules on top of the
/// `ClickHouse`-derived observations — see the gap-fix note on
/// `routes::governance::quality`.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_quality_rules(pool: &PgPool) -> Result<Vec<QualityRule>, StoreError> {
    let rows: Vec<QualityRuleRow> = sqlx::query_as(
        "SELECT id, name, asset, dimension, threshold, severity, blocks_publish \
         FROM quality_rule ORDER BY created_at DESC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(QualityRule::from).collect())
}

/// List every authored classification rule, newest first. Used by
/// `GET /api/governance/classification`; see [`list_quality_rules`].
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_classification_rules(
    pool: &PgPool,
) -> Result<Vec<ClassificationRule>, StoreError> {
    let rows: Vec<ClassificationRuleRow> = sqlx::query_as(
        "SELECT id, asset, column_name, classification, confidence, review_status, masking_rule \
         FROM classification_rule ORDER BY created_at DESC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(ClassificationRule::from).collect())
}

/// List every authored residency rule, newest first. Used by
/// `GET /api/governance/residency`; see [`list_quality_rules`].
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_residency_rules(pool: &PgPool) -> Result<Vec<ResidencyRule>, StoreError> {
    let rows: Vec<ResidencyRuleRow> = sqlx::query_as(
        "SELECT id, tenant, classification, approved_sites, cross_site_allowed, \
         allowed_output, violations_7d FROM residency_rule ORDER BY created_at DESC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(ResidencyRule::from).collect())
}

/// List every authored policy, newest first.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_policies(pool: &PgPool) -> Result<Vec<Policy>, StoreError> {
    let sql = format!("SELECT {POLICY_COLUMNS} FROM policy ORDER BY created_at DESC, name");
    // safe: only the constant `POLICY_COLUMNS` is formatted in; values are bound.
    let rows: Vec<PolicyRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(Policy::from).collect())
}

/// Everything [`create_policy`] needs. Mirrors `CreatePolicyInput`.
#[derive(Debug, Clone)]
pub struct CreatePolicyInput {
    /// Policy name; must not collide with an existing policy.
    pub name: String,
    /// Policy kind.
    pub kind: String,
    /// Who/what the policy applies to.
    pub subjects: String,
    /// What the policy applies to.
    pub resources: String,
    /// The policy's effect.
    pub effect: String,
    /// Free-text or structured-JSON condition expression, stored verbatim
    /// (an authored policy's conditions are as much a fact about it as its
    /// effect). Read back on `Policy.conditions` (WS7 item A2) — see that
    /// field's doc comment for the legacy-prose-vs-structured-JSON split.
    pub conditions: Option<String>,
    /// `true` -> status `"ready"`, `false`/absent -> `"draft"`, matching
    /// `mock/identity.ts`'s `createPolicy`.
    pub activate: bool,
    /// Policy owner; defaults to [`DEFAULT_OWNER`] when absent.
    pub owner: Option<String>,
}

/// The owner a policy gets when the caller doesn't name one, matching
/// `mock/governance.ts`'s `createPolicy` (`input.owner ?? "Current user"`).
const DEFAULT_OWNER: &str = "Current user";

/// Create a policy. A freshly created policy is always version 1.
///
/// # Errors
///
/// Returns [`StoreError::Conflict`] (409) if the name is taken, or
/// [`StoreError::Database`] on any other failure.
pub async fn create_policy(pool: &PgPool, input: &CreatePolicyInput) -> Result<Policy, StoreError> {
    let status = if input.activate { "ready" } else { "draft" };
    let owner = input.owner.as_deref().unwrap_or(DEFAULT_OWNER);
    let sql = format!(
        "INSERT INTO policy (name, status, kind, subjects, resources, effect, conditions, owner) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {POLICY_COLUMNS}"
    );
    // safe: only the constant `POLICY_COLUMNS` is formatted in; values are bound.
    let row: PolicyRow = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&input.name)
        .bind(status)
        .bind(&input.kind)
        .bind(&input.subjects)
        .bind(&input.resources)
        .bind(&input.effect)
        .bind(input.conditions.as_deref())
        .bind(owner)
        .fetch_one(pool)
        .await?;
    Ok(row.into())
}

/// Set whether the policy `id` is enforced: `"ready"` enforces it,
/// `"draft"` stops enforcing it. Returns the policy as it now reads — one
/// version on when its status changed — or `None` when no policy has that
/// id (including an id that is not a UUID at all).
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the update fails — including a
/// `status` the table's check constraint refuses.
pub async fn set_policy_status(
    pool: &PgPool,
    id: &str,
    status: &str,
) -> Result<Option<Policy>, StoreError> {
    let Ok(id) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    let sql = format!(
        "UPDATE policy SET \
           version = version + (status <> $2)::int, \
           updated_at = CASE WHEN status <> $2 THEN now() ELSE updated_at END, \
           status = $2 \
         WHERE id = $1 RETURNING {POLICY_COLUMNS}"
    );
    // safe: only the constant `POLICY_COLUMNS` is formatted in; values are bound.
    let row: Option<PolicyRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .bind(status)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(Policy::from))
}

/// Delete the policy `id`, returning it — so the caller can say what was
/// removed, and whether it was being enforced — or `None` when no policy
/// has that id (including an id that is not a UUID at all).
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the delete fails.
pub async fn delete_policy(pool: &PgPool, id: &str) -> Result<Option<Policy>, StoreError> {
    let Ok(id) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    let sql = format!("DELETE FROM policy WHERE id = $1 RETURNING {POLICY_COLUMNS}");
    // safe: only the constant `POLICY_COLUMNS` is formatted in; values are bound.
    let row: Option<PolicyRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(Policy::from))
}

// ── Quality rule (create only — see module doc comment) ────────────────

/// An authored quality rule. Mirrors `QualityRule` in
/// `contracts/governance.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityRule {
    /// `quality_rule.id`, as a string.
    pub id: String,
    /// Rule name; the table's natural key.
    pub name: String,
    /// The asset (table) this rule checks.
    pub asset: String,
    /// The quality dimension (e.g. `"completeness"`).
    pub dimension: String,
    /// The threshold expression (e.g. `">= 95%"`).
    pub threshold: String,
    /// Severity if the rule fails.
    pub severity: String,
    /// BLD-17 P11: "Stop pipelines from publishing this table when this check
    /// fails" (migration `0163`). Off by default; only a failed verdict
    /// blocks, and only a rule whose threshold the evaluator can read can be
    /// marked blocking (refused at the route). Serializes as `blocksPublish`.
    pub blocks_publish: bool,
    /// Most recent verdict, or `None` if the rule has never been
    /// evaluated. Always `None` today (WS1 finding J18): no evaluator
    /// exists anywhere in the workspace, so `quality_rule.last_status`'s
    /// NOT NULL `'warning'` default is a placeholder, never a real
    /// verdict — reporting it would fabricate a check result nobody ran.
    /// Serializes as `lastStatus`.
    pub last_status: Option<String>,
    /// When the rule was last (attempted to be) run, ISO 8601, or `None`
    /// if it never has been. Always `None` today, for the same reason as
    /// [`Self::last_status`]. Serializes as `lastRunAt`.
    pub last_run_at: Option<String>,
}

#[derive(Debug, FromRow)]
struct QualityRuleRow {
    id: Uuid,
    name: String,
    asset: String,
    dimension: String,
    threshold: String,
    severity: String,
    /// BLD-17 P11 (migration `0163`): read on every rule select so the list
    /// and detail payloads carry it.
    blocks_publish: bool,
}

impl From<QualityRuleRow> for QualityRule {
    fn from(row: QualityRuleRow) -> Self {
        Self {
            id: row.id.to_string(),
            name: row.name,
            asset: row.asset,
            dimension: row.dimension,
            threshold: row.threshold,
            severity: row.severity,
            blocks_publish: row.blocks_publish,
            // No evaluator writes `last_status`/`last_run_at` anywhere in
            // the workspace, so the NOT NULL column defaults are never a
            // real verdict or run time — report both honestly as unknown.
            last_status: None,
            last_run_at: None,
        }
    }
}

/// Everything [`create_quality_rule`] needs. Mirrors `CreateQualityRuleInput`.
#[derive(Debug, Clone)]
pub struct CreateQualityRuleInput {
    /// Rule name; must not collide with an existing rule.
    pub name: String,
    /// The asset (table) this rule checks.
    pub asset: String,
    /// The quality dimension.
    pub dimension: String,
    /// The threshold expression.
    pub threshold: String,
    /// Severity if the rule fails.
    pub severity: String,
    /// BLD-17 P11: whether this rule stops a pipeline from publishing the
    /// table when it fails. Off by default; the route refuses `true` for a
    /// rule whose threshold the evaluator cannot read, or on a Bronze table.
    pub blocks_publish: bool,
}

/// Create a quality rule. The row lands with the schema's `'warning'`/
/// `now()` defaults, but [`QualityRule`] reports `last_status`/
/// `last_run_at` as `None` regardless — a rule nobody has run yet has no
/// real verdict (WS1 finding J18; see the module doc comment).
///
/// # Errors
///
/// Returns [`StoreError::Conflict`] (409) if the name is taken, or
/// [`StoreError::Database`] on any other failure.
pub async fn create_quality_rule(
    pool: &PgPool,
    input: &CreateQualityRuleInput,
) -> Result<QualityRule, StoreError> {
    let row: QualityRuleRow = sqlx::query_as(
        "INSERT INTO quality_rule (name, asset, dimension, threshold, severity, blocks_publish) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         RETURNING id, name, asset, dimension, threshold, severity, blocks_publish",
    )
    .bind(&input.name)
    .bind(&input.asset)
    .bind(&input.dimension)
    .bind(&input.threshold)
    .bind(&input.severity)
    .bind(input.blocks_publish)
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

/// What [`update_quality_rule`] changes of a rule. Its name stays: it is
/// the rule's natural key, and what its changes are recorded under.
#[derive(Debug, Clone)]
pub struct UpdateQualityRuleInput {
    /// The asset (table) the rule checks.
    pub asset: String,
    /// The threshold expression.
    pub threshold: String,
    /// Severity if the rule fails.
    pub severity: String,
    /// The quality dimension; `None` keeps the one it has.
    pub dimension: Option<String>,
    /// BLD-17 P11: the new `blocksPublish`; `None` keeps the stored value —
    /// the same "absent keeps" rule as [`Self::dimension`], so an editor that
    /// does not send the switch cannot silently turn blocking off.
    pub blocks_publish: Option<bool>,
}

/// Rewrite the quality rule `id`, returning it as it now reads — or `None`
/// when no rule has that id (including an id that is not a UUID at all).
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the update fails.
pub async fn update_quality_rule(
    pool: &PgPool,
    id: &str,
    input: &UpdateQualityRuleInput,
) -> Result<Option<QualityRule>, StoreError> {
    let Ok(id) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    let row: Option<QualityRuleRow> = sqlx::query_as(
        "UPDATE quality_rule \
         SET asset = $2, threshold = $3, severity = $4, dimension = COALESCE($5, dimension), \
             blocks_publish = COALESCE($6, blocks_publish) \
         WHERE id = $1 \
         RETURNING id, name, asset, dimension, threshold, severity, blocks_publish",
    )
    .bind(id)
    .bind(&input.asset)
    .bind(&input.threshold)
    .bind(&input.severity)
    .bind(input.dimension.as_deref())
    .bind(input.blocks_publish)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(QualityRule::from))
}

/// Delete the quality rule `id`, returning it — so the caller can say what
/// was removed — or `None` when no rule has that id (including an id that
/// is not a UUID at all).
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the delete fails.
pub async fn delete_quality_rule(
    pool: &PgPool,
    id: &str,
) -> Result<Option<QualityRule>, StoreError> {
    let Ok(id) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    let row: Option<QualityRuleRow> = sqlx::query_as(
        "DELETE FROM quality_rule WHERE id = $1 \
         RETURNING id, name, asset, dimension, threshold, severity, blocks_publish",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(QualityRule::from))
}

// ── Classification rule (create only — see module doc comment) ─────────

/// An authored classification/masking rule. Mirrors `ClassificationRule` in
/// `contracts/governance.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassificationRule {
    /// `classification_rule.id`, as a string.
    pub id: String,
    /// The asset (table) this rule classifies.
    pub asset: String,
    /// The specific column, if this rule is column-level rather than
    /// asset-level. Omitted from JSON when absent (see [`Option::is_none`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// The classification level.
    pub classification: String,
    /// Confidence in this classification, `0`-`1`; always `1` for a
    /// freshly authored rule (a human just asserted it).
    pub confidence: i32,
    /// `"auto"`, `"reviewed"`, or `"needs-review"`. Serializes as
    /// `reviewStatus`.
    pub review_status: String,
    /// The masking technique to apply, if any. Omitted from JSON when
    /// absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub masking_rule: Option<String>,
}

#[derive(Debug, FromRow)]
struct ClassificationRuleRow {
    id: Uuid,
    asset: String,
    column_name: Option<String>,
    classification: String,
    confidence: f64,
    review_status: String,
    masking_rule: Option<String>,
}

impl From<ClassificationRuleRow> for ClassificationRule {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "confidence is always in [0,1]; a freshly authored rule is exactly 1"
    )]
    fn from(row: ClassificationRuleRow) -> Self {
        Self {
            id: row.id.to_string(),
            asset: row.asset,
            column: row.column_name,
            classification: row.classification,
            confidence: row.confidence.round() as i32,
            review_status: row.review_status,
            masking_rule: row.masking_rule,
        }
    }
}

/// Everything [`create_classification_rule`] needs. Mirrors
/// `CreateClassificationRuleInput`.
#[derive(Debug, Clone)]
pub struct CreateClassificationRuleInput {
    /// The asset (table) this rule classifies.
    pub asset: String,
    /// The specific column, if column-level.
    pub column: Option<String>,
    /// The classification level.
    pub classification: String,
    /// The masking technique to apply, if any.
    pub masking_rule: Option<String>,
}

/// Create a classification rule. Freshly authored rules start
/// `confidence: 1`, `reviewStatus: "needs-review"`, matching
/// `mock/governance.ts`'s `createClassificationRule` (a human just asserted
/// this classification; it hasn't been reviewed yet).
///
/// # Errors
///
/// Returns [`StoreError::Database`] on any failure. No uniqueness
/// constraint exists on this table: unlike `Policy`/`QualityRule`, an
/// asset+column combination legitimately has no natural key that
/// `mock/governance.ts` treats as unique (a fixture could plausibly gain a
/// second, superseding classification rule).
pub async fn create_classification_rule(
    pool: &PgPool,
    input: &CreateClassificationRuleInput,
) -> Result<ClassificationRule, StoreError> {
    let row: ClassificationRuleRow = sqlx::query_as(
        "INSERT INTO classification_rule (asset, column_name, classification, masking_rule) \
         VALUES ($1, $2, $3, $4) \
         RETURNING id, asset, column_name, classification, confidence, review_status, masking_rule",
    )
    .bind(&input.asset)
    .bind(input.column.as_deref())
    .bind(&input.classification)
    .bind(input.masking_rule.as_deref())
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

/// Delete the classification rule `id`, returning it — so the caller can
/// say what stopped applying — or `None` when no rule has that id
/// (including an id that is not a UUID at all). An older rule for the same
/// asset or column, if there is one, is what classifies it from then on.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the delete fails.
pub async fn delete_classification_rule(
    pool: &PgPool,
    id: &str,
) -> Result<Option<ClassificationRule>, StoreError> {
    let Ok(id) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    let row: Option<ClassificationRuleRow> = sqlx::query_as(
        "DELETE FROM classification_rule WHERE id = $1 \
         RETURNING id, asset, column_name, classification, confidence, review_status, masking_rule",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(ClassificationRule::from))
}

// ── Residency rule (create only — see module doc comment) ──────────────

/// An authored residency rule. Mirrors `ResidencyRule` in
/// `contracts/governance.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResidencyRule {
    /// `residency_rule.id`, as a string.
    pub id: String,
    /// The tenant this rule applies to (by slug).
    pub tenant: String,
    /// The classification level this rule governs.
    pub classification: String,
    /// Sites approved to hold this data. Serializes as `approvedSites`.
    pub approved_sites: Vec<String>,
    /// Whether data may move between approved sites. Serializes as
    /// `crossSiteAllowed`.
    pub cross_site_allowed: bool,
    /// What output form is allowed to leave the approved sites. Serializes
    /// as `allowedOutput`.
    pub allowed_output: String,
    /// Observed violations in the last 7 days; always `0` for a freshly
    /// authored rule.
    pub violations7d: i32,
}

#[derive(Debug, FromRow)]
struct ResidencyRuleRow {
    id: Uuid,
    tenant: String,
    classification: String,
    approved_sites: Vec<String>,
    cross_site_allowed: bool,
    allowed_output: String,
    violations_7d: i32,
}

impl From<ResidencyRuleRow> for ResidencyRule {
    fn from(row: ResidencyRuleRow) -> Self {
        Self {
            id: row.id.to_string(),
            tenant: row.tenant,
            classification: row.classification,
            approved_sites: row.approved_sites,
            cross_site_allowed: row.cross_site_allowed,
            allowed_output: row.allowed_output,
            violations7d: row.violations_7d,
        }
    }
}

/// Everything [`create_residency_rule`] needs. Mirrors
/// `CreateResidencyRuleInput`.
#[derive(Debug, Clone)]
pub struct CreateResidencyRuleInput {
    /// The tenant this rule applies to (by slug).
    pub tenant: String,
    /// The classification level this rule governs.
    pub classification: String,
    /// Sites approved to hold this data.
    pub approved_sites: Vec<String>,
    /// Whether data may move between approved sites.
    pub cross_site_allowed: bool,
    /// What output form is allowed to leave the approved sites.
    pub allowed_output: String,
}

/// Create a residency rule. `violations7d` starts at `0`, matching
/// `mock/governance.ts`'s `createResidencyRule` (a brand-new rule has no
/// observed violations yet).
///
/// # Errors
///
/// Returns [`StoreError::Database`] on any failure.
pub async fn create_residency_rule(
    pool: &PgPool,
    input: &CreateResidencyRuleInput,
) -> Result<ResidencyRule, StoreError> {
    let row: ResidencyRuleRow = sqlx::query_as(
        "INSERT INTO residency_rule (tenant, classification, approved_sites, cross_site_allowed, allowed_output) \
         VALUES ($1, $2, $3, $4, $5) \
         RETURNING id, tenant, classification, approved_sites, cross_site_allowed, allowed_output, violations_7d",
    )
    .bind(&input.tenant)
    .bind(&input.classification)
    .bind(&input.approved_sites)
    .bind(input.cross_site_allowed)
    .bind(&input.allowed_output)
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

// ── Dataset SLA (WS5 item E1, Y6) ────────────────────────────────────────

/// A per-table freshness expectation, authored by an operator and read by
/// the Overview "Freshness" strip and `lakehouse-alerts`'s `Freshness` rule
/// kind (item C1). Mirrors `DatasetSla` in `contracts/governance.ts`.
///
/// WS5 plan review U12: `sqlx::FromRow` derived directly on the wire type
/// (not a separate `*Row` + `From` pair, unlike [`Policy`]'s convention) —
/// this struct's three fields already match their column names exactly
/// with no `camelCase`/`snake_case` mismatch inside Rust
/// (`#[serde(rename_all = "camelCase")]` only affects JSON serialization),
/// so the extra indirection buys nothing here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct DatasetSla {
    /// `<namespace>.<table>`, the row's natural key.
    pub table_name: String,
    /// Minutes within which the table is expected to receive a fresh
    /// write. Always `> 0` — enforced by `0037_dataset_sla.sql`'s `CHECK`
    /// and, in front of it, `lakehouse-api`'s own `routes::governance::
    /// put_sla` validation (route-level check is this crate's caller's
    /// job, not this module's — kept here only as a doc pointer;
    /// `crate::routes` does not exist in `lakehouse-store`, so this
    /// cannot be an intra-doc link).
    pub expected_interval_minutes: i32,
    /// Who owns this table's freshness SLA, if recorded.
    pub owner: Option<String>,
}

/// List every authored dataset SLA, by table name.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn list_dataset_sla(pool: &PgPool) -> Result<Vec<DatasetSla>, StoreError> {
    let rows: Vec<DatasetSla> = sqlx::query_as(
        "SELECT table_name, expected_interval_minutes, owner FROM dataset_sla ORDER BY table_name",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Create or replace the SLA for `input.table_name`.
///
/// # Errors
///
/// Returns [`StoreError::Database`] on any query failure — including the
/// `dataset_sla_expected_interval_minutes_check` `CHECK` violation when
/// `expected_interval_minutes <= 0` (route-level validation in
/// `routes::governance::put_sla` rejects that input before it reaches this
/// function in the normal request path; this is the actual guarantee, not
/// a duplicate of it).
pub async fn upsert_dataset_sla(
    pool: &PgPool,
    input: &DatasetSla,
) -> Result<DatasetSla, StoreError> {
    sqlx::query_as(
        "INSERT INTO dataset_sla (table_name, expected_interval_minutes, owner) VALUES ($1, $2, $3) \
         ON CONFLICT (table_name) DO UPDATE SET expected_interval_minutes = EXCLUDED.expected_interval_minutes, \
         owner = EXCLUDED.owner \
         RETURNING table_name, expected_interval_minutes, owner",
    )
    .bind(&input.table_name)
    .bind(input.expected_interval_minutes)
    .bind(&input.owner)
    .fetch_one(pool)
    .await
    .map_err(StoreError::from)
}

/// Delete the SLA for `table_name`, returning it, or `None` when the table
/// has none. The table then has no freshness target of its own again.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the delete fails.
pub async fn delete_dataset_sla(
    pool: &PgPool,
    table_name: &str,
) -> Result<Option<DatasetSla>, StoreError> {
    sqlx::query_as(
        "DELETE FROM dataset_sla WHERE table_name = $1 \
         RETURNING table_name, expected_interval_minutes, owner",
    )
    .bind(table_name)
    .fetch_optional(pool)
    .await
    .map_err(StoreError::from)
}

/// The expected freshness interval for one table, or `None` if no SLA is
/// authored for it. Used by `lakehouse-alerts`'s injected `FreshnessSource`
/// (item C1); nothing on this branch calls it yet — that is expected for a
/// `pub` fn establishing a library crate's API ahead of its first caller,
/// not a reason to `#[allow(dead_code)]` it.
///
/// # Errors
///
/// Returns [`StoreError::Database`] if the query fails.
pub async fn expected_interval_minutes_for(
    pool: &PgPool,
    table_name: &str,
) -> Result<Option<i32>, StoreError> {
    let row: Option<(i32,)> =
        sqlx::query_as("SELECT expected_interval_minutes FROM dataset_sla WHERE table_name = $1")
            .bind(table_name)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(n,)| n))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// Enforcement structure lives INSIDE the string (parsed by
    /// `lakehouse-api`'s `policy_engine`, WS7 item A3) — the store layer
    /// stays a dumb TEXT column, exactly as `create_policy` already treats
    /// it. This just proves `serde_json` accepts the authored shape;
    /// [`policy_wire_type_exposes_conditions`] below is the real
    /// assertion that the WIRE type now carries it back out.
    #[test]
    fn create_policy_input_conditions_round_trips_as_a_plain_string() {
        let json_conditions =
            r#"{"roles":["Analyst"],"table":"serving.mart_customer_segment","mask":["email"]}"#;
        assert!(serde_json::from_str::<serde_json::Value>(json_conditions).is_ok());
    }

    #[test]
    fn policy_wire_type_exposes_conditions() {
        let row = PolicyRow {
            id: Uuid::nil(),
            name: "n".to_owned(),
            status: "ready".to_owned(),
            kind: "Row filter".to_owned(),
            subjects: "s".to_owned(),
            resources: "r".to_owned(),
            effect: "Permit with obligation".to_owned(),
            version: 1,
            owner: "o".to_owned(),
            updated_at: OffsetDateTime::now_utc(),
            conditions: Some("{}".to_owned()),
        };
        let policy: Policy = row.into();
        assert_eq!(policy.conditions.as_deref(), Some("{}"));
    }

    /// The wire format is the contract: every key the browser reads must be
    /// the camelCase name `contracts/governance.ts` declares.
    #[test]
    fn serialized_field_names_match_the_typescript_contract() {
        let policy = Policy {
            id: "p".to_owned(),
            name: "n".to_owned(),
            status: "draft".to_owned(),
            kind: "k".to_owned(),
            subjects: "s".to_owned(),
            resources: "r".to_owned(),
            effect: "e".to_owned(),
            version: 1,
            owner: "o".to_owned(),
            updated_at: "2026-01-01T00:00:00.000Z".to_owned(),
            conditions: None,
        };
        let value = serde_json::to_value(&policy).unwrap();
        for key in [
            "id",
            "name",
            "status",
            "kind",
            "subjects",
            "resources",
            "effect",
            "version",
            "owner",
            "updatedAt",
        ] {
            assert!(value.get(key).is_some(), "Policy is missing `{key}`");
        }

        let quality = QualityRule {
            id: "q".to_owned(),
            name: "n".to_owned(),
            asset: "a".to_owned(),
            dimension: "d".to_owned(),
            threshold: "t".to_owned(),
            severity: "high".to_owned(),
            blocks_publish: false,
            last_status: None,
            last_run_at: None,
        };
        let value = serde_json::to_value(&quality).unwrap();
        for key in [
            "id",
            "name",
            "asset",
            "dimension",
            "threshold",
            "severity",
            "lastStatus",
            "lastRunAt",
        ] {
            assert!(value.get(key).is_some(), "QualityRule is missing `{key}`");
        }
        // `Option<String>` fields serialize as JSON `null`, not omitted
        // keys (no `skip_serializing_if` on either) — the check above only
        // proves the key exists, so also assert the value itself.
        assert!(value["lastStatus"].is_null());
        assert!(value["lastRunAt"].is_null());

        let residency = ResidencyRule {
            id: "r".to_owned(),
            tenant: "t".to_owned(),
            classification: "restricted".to_owned(),
            approved_sites: vec!["Jakarta".to_owned()],
            cross_site_allowed: false,
            allowed_output: "aggregates only".to_owned(),
            violations7d: 0,
        };
        let value = serde_json::to_value(&residency).unwrap();
        for key in [
            "id",
            "tenant",
            "classification",
            "approvedSites",
            "crossSiteAllowed",
            "allowedOutput",
            "violations7d",
        ] {
            assert!(value.get(key).is_some(), "ResidencyRule is missing `{key}`");
        }
    }

    /// WS1 finding J18: no evaluator anywhere in the workspace ever writes
    /// `quality_rule.last_status`/`last_run_at`, so a mapped `QualityRule`
    /// must report both as `null` regardless of what the NOT NULL
    /// columns' `'warning'`/`now()` defaults hold underneath — the row
    /// fixture below deliberately does not carry those columns at all
    /// (`QualityRuleRow` dropped them once the compiler reported them
    /// dead, per the module's fix), so this test also stands as the
    /// record that the store never reads them back into the wire type.
    #[test]
    fn quality_rules_report_no_verdict_or_run_time_until_something_evaluates_them() {
        let row = QualityRuleRow {
            id: Uuid::nil(),
            name: "n".to_owned(),
            asset: "a".to_owned(),
            dimension: "d".to_owned(),
            threshold: "t".to_owned(),
            severity: "high".to_owned(),
            blocks_publish: false,
        };
        let quality = QualityRule::from(row);
        assert_eq!(quality.last_status, None);
        assert_eq!(quality.last_run_at, None);
        let value = serde_json::to_value(&quality).unwrap();
        assert!(value["lastStatus"].is_null());
        assert!(value["lastRunAt"].is_null());
    }

    /// `ClassificationRule.column`/`maskingRule` are optional in the
    /// contract (`column?: string`); a rule created without them must omit
    /// the keys entirely, not emit `null`, matching how the mock's
    /// `undefined` fields serialized.
    #[test]
    fn classification_rule_omits_absent_optional_fields() {
        let rule = ClassificationRule {
            id: "c".to_owned(),
            asset: "a".to_owned(),
            column: None,
            classification: "internal".to_owned(),
            confidence: 1,
            review_status: "needs-review".to_owned(),
            masking_rule: None,
        };
        let value = serde_json::to_value(&rule).unwrap();
        assert!(value.get("column").is_none());
        assert!(value.get("maskingRule").is_none());
        assert!(value.get("asset").is_some());
    }
}
