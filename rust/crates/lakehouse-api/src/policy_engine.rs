//! Computes real read-time obligations (`mask`/`rowFilter`) from
//! authored `policy.conditions` for a `(principal, table)` pair.
//!
//! See the WS7 plan §0 item 3 for why this does NOT parse
//! `policy.subjects`/`policy.resources` (free-text prose) — only a
//! structured `conditions` JSON blob participates in enforcement.
//!
//! # Hard Requirement 1 — an unparseable authored condition is never
//! "no restriction"
//!
//! [`PolicyCondition::parse`] returns `None` for two very different
//! situations: nothing was authored (or legacy free-text prose, which
//! Phase A deliberately still allows), and a condition that IS
//! JSON-shaped — very likely an attempt at a structured, enforceable
//! clause — but fails to parse into a valid [`PolicyCondition`] (a
//! missing field, empty `roles`/`table`, or no real obligation). WS7 item A4
//! refuses the second shape at `POST /api/governance/policies` time, but
//! a `policy` row written before A4 landed, or written directly against
//! Postgres, bypasses that guard. At READ time — this module —
//! [`load_enforceable_conditions`] tells the two apart: legacy prose (not
//! JSON at all) is silently skipped, exactly as `PolicyCondition::parse`'s
//! own doc comment says; a JSON-shaped-but-unparseable `status = 'ready'`
//! condition instead fails the whole prefetch
//! ([`PolicyEngineError::UnenforceableAuthoredCondition`]), refusing every
//! query for every principal until an admin fixes or removes the row.
//! This is deliberately broad — the broken condition might name any
//! role/table, and there is no safe narrower scope to refuse instead —
//! rather than the alternative this Hard Requirement exists to forbid:
//! silently treating a broken authored restriction as "nothing to
//! enforce".

use serde::Deserialize;
use serde_json::Value;
use sqlparser::dialect::Dialect;

use lakehouse_clickhouse::ChClient;
use lakehouse_core::ident::{Ident, SqlLiteral};
use lakehouse_store::PgPool;
use lakehouse_store::governance;
use lakehouse_trino::TrinoClient;

use crate::config::QueryEngine;
use crate::sql_rewrite::{self, ObligationsSource, SystemTablesCatalog, TableObligations};
use crate::state::AppState;

/// A parsed, structurally valid enforcement clause. Never constructed
/// directly outside [`PolicyCondition::parse`] — that constructor is the
/// one place "well-formed JSON" and "actually enforceable" are both
/// checked together.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PolicyCondition {
    /// Role names this policy applies to (matched against
    /// `lakehouse_auth::Principal::role_names`, WS7 item A1). Never empty
    /// for a parsed condition — see [`PolicyCondition::parse`].
    pub roles: Vec<String>,
    /// The fully-qualified table this policy governs, e.g.
    /// `"serving.mart_customer_segment"`. Matched against every table a
    /// query references (Phase B's `sql_rewrite`, not built yet).
    pub table: String,
    /// Columns to mask on read. May be empty IFF `row_filter` is
    /// present (a condition needs at least one real obligation).
    #[serde(default)]
    pub mask: Vec<String>,
    /// A row-filter expression, authored by an admin, appended to the
    /// query's `WHERE` (Phase B). Re-parsed and re-validated before use —
    /// never trusted as a raw string (Hard Requirement 1's "validated
    /// grammar, not string concatenation").
    #[serde(default, rename = "rowFilter")]
    pub row_filter: Option<String>,
}

impl PolicyCondition {
    /// Parse `raw` as a [`PolicyCondition`]. Returns `None` — not an
    /// error — for anything that isn't well-formed enforceable JSON:
    /// legacy prose, absent conditions, or a condition with no real
    /// obligation (empty `mask` AND blank/absent `rowFilter`). A
    /// genuinely malformed but JSON-shaped condition (e.g. `roles: []`)
    /// also returns `None` here; `routes::governance::create_policy_body`
    /// (WS7 item A4) is where AUTHORING such a condition is refused with a
    /// 400 — this function's job is only "can this be enforced right
    /// now", for every read-time caller that must never error on an old,
    /// non-JSON policy row.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let cond: Self = serde_json::from_str(raw).ok()?;
        if cond.roles.is_empty() || cond.table.is_empty() {
            return None;
        }
        let has_mask = !cond.mask.is_empty();
        let has_filter = cond
            .row_filter
            .as_deref()
            .is_some_and(|f| !f.trim().is_empty());
        if !has_mask && !has_filter {
            return None;
        }
        Some(cond)
    }

    /// [`Self::parse`] over an `Option<&str>`, for the common
    /// `policy.conditions: Option<String>` shape.
    #[must_use]
    pub fn parse_opt(raw: Option<&str>) -> Option<Self> {
        raw.and_then(Self::parse)
    }
}

/// Whether a policy's authored `conditions` name `role` among the roles it
/// applies to.
///
/// The match is [`PolicyEngineObligations::obligations_for_async`]'s own —
/// an exact entry in `PolicyCondition::roles` — exposed so the role-rename
/// refusal (`WEB-3` review R2) asks the engine's question instead of
/// growing a second parser. `false` for anything
/// [`PolicyCondition::parse_opt`] does not accept: an unenforceable
/// condition masks nothing and filters no rows today, so a rename cannot
/// take an obligation away from the role through it.
#[must_use]
pub fn condition_names_role(conditions: Option<&str>, role: &str) -> bool {
    PolicyCondition::parse_opt(conditions).is_some_and(|cond| cond.roles.iter().any(|r| r == role))
}

/// The one sentence a table a caller may not read is refused with.
///
/// Defined here, in the module that refuses such a table (`GOV-7` D2), and
/// reused by `SEC-20`'s tenant gate in `routes::query::table_not_available`:
/// a table hidden from a role and a table outside the caller's tenant are
/// refused with the SAME words and the same 404, so the refusal says nothing
/// about which of the two it was.
#[must_use]
pub fn table_not_available_message(table: &str) -> String {
    format!("{TABLE_NOT_AVAILABLE_PREFIX}{table}")
}

/// `GOV-7` / `SEC-20` fixed prefix, shared with
/// [`is_table_not_available_message`] so the pipeline builder can recognise
/// the gate's table refusal and answer its honest authoring sentence
/// (BLD-34(b)) without parroting or re-deriving the message.
pub(crate) const TABLE_NOT_AVAILABLE_PREFIX: &str =
    "Table not found or not available to your organisation: ";

/// Whether `message` is the gate's/rewrite's hidden-table sentence.
#[must_use]
pub(crate) fn is_table_not_available_message(message: &str) -> bool {
    message
        .strip_prefix(TABLE_NOT_AVAILABLE_PREFIX)
        .is_some_and(|table| !table.is_empty())
}

/// The one sentence a statement that lists objects without naming one table
/// is refused with (`SEC-20`, reused by `GOV-7` D5 for a narrowed principal
/// whose sources cannot be resolved).
pub const LISTING_NOT_AVAILABLE: &str = "This statement is not available to your organisation.";

/// Errors resolving real obligations for a principal's query — never
/// forwarded verbatim to an HTTP response (`AGENTS.md` rule 4); callers
/// map every variant through [`enforcement_error_message`] instead.
#[derive(Debug, thiserror::Error)]
pub enum PolicyEngineError {
    /// `sql` did not parse under the configured dialect at all — this
    /// module cannot even enumerate which tables it touches.
    #[error("statement did not parse")]
    Unparseable,
    /// Loading `policy` rows from Postgres failed.
    #[error("{0}")]
    Store(#[from] lakehouse_store::StoreError),
    /// See this module's own doc comment ("Hard Requirement 1").
    #[error(
        "policy `{policy_name}` has an authored, JSON-shaped condition that cannot be enforced"
    )]
    UnenforceableAuthoredCondition {
        /// The offending policy's own name — for logs only, never placed
        /// in a response.
        policy_name: String,
    },
}

/// Fixed, non-leaking messages for [`PolicyEngineError`] — the Postgres/
/// `sql_rewrite` internals behind each variant never reach a caller.
#[must_use]
pub fn engine_error_message(err: &PolicyEngineError) -> &'static str {
    match err {
        // QS-11 (LH-QS-4-02), D6: a statement that does not parse is a syntax
        // problem; no policy was in question, so no access-rule wording.
        PolicyEngineError::Unparseable => crate::upstream_error::SYNTAX_SENTENCE,
        PolicyEngineError::Store(_) => {
            "Access rules could not be checked because of a database error."
        }
        PolicyEngineError::UnenforceableAuthoredCondition { .. } => {
            "Access rules could not be checked because an active policy has a condition that \
             cannot be enforced."
        }
    }
}

/// Fixed, non-leaking messages for every [`sql_rewrite::RewriteError`]
/// variant — `enforce`'s own internals (a `sqlparser` message can echo the
/// raw SQL fragment back) never reach a caller, matching this module's
/// `engine_error_message` and `AGENTS.md` rule 4.
#[must_use]
pub fn refusal_message(err: &sql_rewrite::RewriteError) -> &'static str {
    match err {
        // QS-11 (LH-QS-4-02), D6: same reason as `PolicyEngineError::Unparseable`
        // — the statement's syntax, not the policy engine, is the problem.
        sql_rewrite::RewriteError::Unparseable => crate::upstream_error::SYNTAX_SENTENCE,
        sql_rewrite::RewriteError::UnprovableSubstitution { .. } => {
            "The query reads a policy-governed table through a construct the policy engine does \
             not support, such as a table function or ARRAY JOIN."
        }
        sql_rewrite::RewriteError::InvalidRowFilter { .. } => {
            "The row filter authorized for this table is not valid. Ask a policy administrator."
        }
        sql_rewrite::RewriteError::TableFunctionDenied { .. } => {
            "Table functions are not allowed in a query that policies govern."
        }
        sql_rewrite::RewriteError::SensitiveSystemTable { .. } => {
            "This system table cannot be read from here. Use the Audit page."
        }
        sql_rewrite::RewriteError::ConsoleInternalTable { .. } => {
            "this table is internal to the console and cannot be queried"
        }
        sql_rewrite::RewriteError::DictOrJoinFunctionDenied { .. } => {
            "dictGet and joinGet are not allowed while a policy applies to you, because their \
             source table cannot be checked."
        }
        sql_rewrite::RewriteError::ViewOverGovernedTable { .. } => {
            "The query reads a view over a policy-governed table, which is not supported."
        }
        sql_rewrite::RewriteError::InvalidPastVersion => {
            "Pick a past version by its version id, not by a timestamp."
        }
    }
}

/// Either failure source [`rewrite_sql_for_roles`] can hit: resolving
/// obligations (a Store failure, or Hard Requirement 1's unenforceable
/// authored condition), rewriting `sql` once obligations are known (a
/// table function, sensitive `system.*` read, `dictGet`/`joinGet` call, a
/// view over a governed table, or an unparseable/unprovable statement), or a
/// table the principal's roles do not include (`GOV-7` D2/D5). Never
/// forwarded verbatim to an HTTP response — see
/// [`enforcement_error_message`].
#[derive(Debug, thiserror::Error)]
pub enum EnforcementError {
    /// See [`PolicyEngineError`].
    #[error(transparent)]
    Engine(#[from] PolicyEngineError),
    /// See [`sql_rewrite::RewriteError`].
    #[error(transparent)]
    Rewrite(#[from] sql_rewrite::RewriteError),
    /// A table the statement reads is not one the principal's roles include
    /// (`GOV-7` D2). Carries the canonical `"schema.table"` name, which is
    /// the caller's own SQL text, never an upstream error's.
    #[error("table `{0}` is not readable by this principal")]
    TableNotReadable(String),
    /// A narrowed principal's statement names sources that cannot be
    /// resolved to concrete `schema.table` names — it lists objects rather
    /// than naming a table (`GOV-7` D5). It is refused rather than passed,
    /// because no per-table answer exists to check.
    #[error("the statement names no resolvable table")]
    Unresolvable,
}

/// [`engine_error_message`]/[`refusal_message`], dispatched over
/// [`EnforcementError`]'s variants — the one non-leaking message function
/// every [`rewrite_sql_for_roles`] caller uses.
///
/// A table the principal may not read answers with [`table_not_available_message`]
/// and a listing with [`LISTING_NOT_AVAILABLE`], the sentences `SEC-20`'s
/// tenant gate already uses (`GOV-7` D2): same text, and `routes::support::enforcement_refusal`
/// gives them the same status.
#[must_use]
pub fn enforcement_error_message(err: &EnforcementError) -> String {
    match err {
        EnforcementError::Engine(e) => engine_error_message(e).to_owned(),
        EnforcementError::Rewrite(e) => refusal_message(e).to_owned(),
        EnforcementError::TableNotReadable(table) => table_not_available_message(table),
        EnforcementError::Unresolvable => LISTING_NOT_AVAILABLE.to_owned(),
    }
}

/// A statement a narrowed principal may not read, as [`hidden_read`] finds it
/// (`GOV-7` D5, `BI-51` plan D19): one table its roles do not include, or a
/// statement that lists objects and so names no table to answer for.
pub(crate) enum HiddenRead {
    /// `schema.table`, named by the statement, that the roles do not read.
    Table(String),
    /// The statement lists objects (`SHOW TABLES` and the like).
    Listing,
}

/// Which part of a narrowed principal's access a statement runs into, or
/// `None` for a statement every table of which its roles read.
///
/// A narrowed principal reads only what its roles name. `gate_targets` is the
/// tenant gate's own resolver (one parse, one collector, rule 4): the tables
/// the statement names, or the fact that it lists objects without naming one.
/// A listing, and a statement whose sources cannot be resolved to concrete
/// `schema.table` names, are refused rather than passed — no per-table answer
/// exists (D5). An unparseable statement is left to the rewrite's own
/// `Unparseable`.
///
/// `pub(crate)` for the alert save gate (`GOV-24`, QA `LH-GOV-7-03` finding
/// 1): a rule's statement is refused the same way Query Studio refuses it,
/// rather than with a second copy of this rule.
pub(crate) fn hidden_read<D: Dialect>(
    sql: &str,
    dialect: &D,
    access: &crate::table_access::TableAccess,
) -> Option<HiddenRead> {
    if access.is_all() {
        return None;
    }
    match sql_rewrite::gate_targets(sql, dialect) {
        Some(sql_rewrite::GateTargets::Tables(named)) => named
            .into_iter()
            .find(|table| !access.allows_key(table))
            .map(HiddenRead::Table),
        Some(sql_rewrite::GateTargets::ListsObjects) => Some(HiddenRead::Listing),
        // `SEC-98`: a catalog's own metadata and an unknown metadata
        // suffix are answered with the table refusal — a role that may read
        // only some tables has no grant that covers either, and the answer
        // says nothing about which of the two it was beyond the name the
        // caller wrote.
        Some(
            sql_rewrite::GateTargets::CatalogMetadata { table }
            | sql_rewrite::GateTargets::UnknownMetadata { table },
        ) => Some(HiddenRead::Table(table)),
        None => None,
    }
}

/// The one shared rewrite path Query Studio (`routes::query::run`, WS7
/// item C2), dashboards/embeds (WS7 item D1), and Gold export (WS7 item
/// D2) all go through — never a parallel, simplified masking primitive
/// (WS7 plan Hard Requirement 1's "apply the same engine", read
/// literally). Resolves every table `sql` references under `dialect`,
/// refuses a table the principal's roles do not include (`GOV-7` D5),
/// prefetches real obligations for `roles` from `obligations_source`,
/// then rewrites through [`sql_rewrite::enforce`].
///
/// `dialect` is generic (`D: Dialect + Sync`, a concrete type like
/// `ClickHouseDialect`/`GenericDialect`), never `&dyn Dialect`: this
/// function's own local `dialect` binding is live both before AND after
/// the `.await` below (used again by `sql_rewrite::enforce`), so for the
/// generated future to be `Send` the held reference itself must be
/// `Send`, which requires `D: Sync` — a `&dyn Dialect` trait object does
/// not implement that automatically, but a concrete, stateless dialect
/// struct does (see `routes::query::rewrite_sql_for_principal_inner`'s
/// own doc comment, which hit this exact constraint and worked around it
/// by constructing two separate `&dyn Dialect` locals, one on each side
/// of the `.await`, before this shared function existed).
///
/// `engine` says which engine's SQL the rewrite is written in
/// (`DATA-21` D1): the same obligations, the engine's own identifiers and
/// functions. Every `ClickHouse` caller passes
/// [`sql_rewrite::Engine::ClickHouse`] and gets the text it got before
/// the argument existed.
///
/// # Errors
/// [`EnforcementError::Engine`] if obligations or the principal's table
/// access cannot be resolved; [`EnforcementError::TableNotReadable`] if the
/// statement reads a table the principal's roles do not include;
/// [`EnforcementError::Unresolvable`] if a narrowed principal's statement
/// names sources that cannot be resolved to tables; and
/// [`EnforcementError::Rewrite`] if `sql` fails classification or
/// substitution once obligations are known.
/// QS-10 (LH-QS-2-05), D4: the obligations a rewrite can report, in the
/// order the console lists them. No table or column name is included — the
/// result already shows the masked values, and `BI-51` does not name masked
/// columns.
pub const OBLIGATION_COLUMN_MASKS: &str = "Column masks";
/// QS-10 (LH-QS-2-05), D4: the second reportable obligation, listed after
/// [`OBLIGATION_COLUMN_MASKS`].
pub const OBLIGATION_ROW_FILTERS: &str = "Row filters";

/// A rewrite's output alongside the obligations it applied (QS-10, D4).
pub struct RoleRewrite {
    /// The statement the engine runs, rewritten for the caller's roles.
    pub sql: String,
    /// The obligations the rewrite applied, in report order, each at most
    /// once.
    pub obligations: Vec<&'static str>,
}

/// Who a governed read executes as (`SEC-88`, `LH-GOV-6-02`).
///
/// Ordinary requests read as one role set (the signed-in caller's roles, or
/// `Dashboard Viewer` for a signed embed). A public dashboard link reads as the
/// live **intersection** of its publisher's current roles and
/// `Dashboard Viewer`:
///
/// - **Table access ("Only these")** is checked against EACH role set in
///   [`Self::role_sets`] independently; a table is readable only when EVERY set
///   allows it. Flattening both into one slice would union their table grants
///   (`table_access.rs`), letting an unrestricted `Dashboard Viewer` widen a
///   narrowed publisher.
/// - **Column masks and row filters** apply across [`Self::obligation_roles`]
///   (the union of every role set), because [`PolicyEngineObligations`] already
///   unions masks and `AND`s row filters across every matching role.
/// - **Row-filter placeholders** (`__principal_id__`,
///   `__principal_tenant_ids__`) come from [`Self::placeholders`] (the
///   publisher's values on a public link; empty on a signed embed).
#[derive(Debug, Clone)]
pub struct ReadAs {
    role_sets: Vec<Vec<String>>,
    obligation_roles: Vec<String>,
    placeholders: sql_rewrite::PlaceholderValues,
}

impl ReadAs {
    /// A single-actor read (signed-in principal or `Dashboard Viewer` signed
    /// embed).
    #[must_use]
    pub fn for_roles(roles: &[String], placeholders: sql_rewrite::PlaceholderValues) -> Self {
        Self::intersection(vec![roles.to_vec()], placeholders)
    }

    /// An intersection across several role sets — e.g. `[creator_roles,
    /// [EMBED_VIEWER_ROLE]]` for a public dashboard link (`SEC-88`).
    ///
    /// Every role set must independently allow a table for it to be readable,
    /// while masks and row filters from every role in every set all apply.
    #[must_use]
    pub fn intersection(
        role_sets: Vec<Vec<String>>,
        placeholders: sql_rewrite::PlaceholderValues,
    ) -> Self {
        let mut obligation_roles = Vec::new();
        for set in &role_sets {
            for role in set {
                if !obligation_roles.contains(role) {
                    obligation_roles.push(role.clone());
                }
            }
        }
        Self {
            role_sets,
            obligation_roles,
            placeholders,
        }
    }

    /// Each role set that must independently pass table-access enforcement.
    #[must_use]
    pub fn role_sets(&self) -> &[Vec<String>] {
        &self.role_sets
    }

    /// The deduplicated union of every role across [`Self::role_sets`], used
    /// for mask and row-filter obligation lookup.
    #[must_use]
    pub fn obligation_roles(&self) -> &[String] {
        &self.obligation_roles
    }

    /// Row-filter placeholder values bound to this read.
    #[must_use]
    pub fn placeholders(&self) -> &sql_rewrite::PlaceholderValues {
        &self.placeholders
    }
}

/// The shared rewrite for a [`ReadAs`] subject, also reporting which
/// obligations it applied (`SEC-88`, `LH-GOV-6-02`).
///
/// Table access is checked against every role set in `read_as.role_sets()`
/// independently so an unrestricted role set never widens a narrowed one.
/// Column masks and row filters are then prefetched and enforced over
/// `read_as.obligation_roles()` using `read_as.placeholders()`.
///
/// # Errors
/// [`EnforcementError::Engine`] if obligations or table access cannot be
/// resolved; [`EnforcementError::TableNotReadable`] if any role set in
/// `read_as` does not include a table the statement reads;
/// [`EnforcementError::Unresolvable`] if a narrowed role set's statement
/// names sources that cannot be resolved to tables; and
/// [`EnforcementError::Rewrite`] if `sql` fails classification or
/// substitution once obligations are known.
pub async fn rewrite_sql_for_read_as_reporting<D: Dialect + Sync>(
    sql: &str,
    dialect: &D,
    engine: sql_rewrite::Engine,
    read_as: &ReadAs,
    obligations_source: &PolicyEngineObligations<'_>,
) -> Result<RoleRewrite, EnforcementError> {
    // Both keys per table: a policy authored on a 3-part external catalog
    // binds to that catalog only, while a 2-part policy still binds to the
    // same table in every catalog (`BI-44` slice 2).
    let keys =
        sql_rewrite::referenced_table_keys(sql, dialect).ok_or(PolicyEngineError::Unparseable)?;
    // GOV-7 D5 & SEC-88: what each role set may read at all is settled BEFORE
    // any obligation is prefetched, so a hidden table never reaches the mask
    // path (which would answer "no policy", not "hidden"). Checking each set
    // separately implements table-access intersection across role sets.
    for roles in read_as.role_sets() {
        let access = obligations_source.table_access(roles).await?;
        if !access.is_all() {
            match hidden_read(sql, dialect, &access) {
                Some(HiddenRead::Table(table)) => {
                    return Err(EnforcementError::TableNotReadable(table));
                }
                Some(HiddenRead::Listing) => return Err(EnforcementError::Unresolvable),
                None => {}
            }
        }
    }
    let obl_roles = read_as.obligation_roles();
    let (obligations, views) = obligations_source
        .prefetch_for_table_keys(&keys, obl_roles)
        .await?;
    // QS-10 (LH-QS-2-05), D4: read what the rewrite is about to apply before
    // handing the obligations to `enforce` — it borrows them, so nothing is
    // consumed and the report stays truthful.
    let applied = obligations.applied();
    let sql = sql_rewrite::enforce(
        sql,
        dialect,
        engine,
        obl_roles,
        read_as.placeholders(),
        &obligations,
        &views,
    )?;
    Ok(RoleRewrite {
        sql,
        obligations: applied,
    })
}

/// The shared rewrite's SQL for a [`ReadAs`] subject, for callers that do not
/// report obligations (`SEC-88`).
///
/// # Errors
/// Every [`EnforcementError`] [`rewrite_sql_for_read_as_reporting`] can return.
pub async fn rewrite_sql_for_read_as<D: Dialect + Sync>(
    sql: &str,
    dialect: &D,
    engine: sql_rewrite::Engine,
    read_as: &ReadAs,
    obligations_source: &PolicyEngineObligations<'_>,
) -> Result<String, EnforcementError> {
    Ok(
        rewrite_sql_for_read_as_reporting(sql, dialect, engine, read_as, obligations_source)
            .await?
            .sql,
    )
}

/// The shared rewrite, also reporting which obligations it applied.
///
/// # Errors
/// [`EnforcementError::Engine`] if obligations or the principal's table
/// access cannot be resolved; [`EnforcementError::TableNotReadable`] if the
/// statement reads a table the principal's roles do not include;
/// [`EnforcementError::Unresolvable`] if a narrowed principal's statement
/// names sources that cannot be resolved to tables; and
/// [`EnforcementError::Rewrite`] if `sql` fails classification or
/// substitution once obligations are known.
pub async fn rewrite_sql_for_roles_reporting<D: Dialect + Sync>(
    sql: &str,
    dialect: &D,
    engine: sql_rewrite::Engine,
    roles: &[String],
    placeholders: &sql_rewrite::PlaceholderValues,
    obligations_source: &PolicyEngineObligations<'_>,
) -> Result<RoleRewrite, EnforcementError> {
    let read_as = ReadAs::for_roles(roles, placeholders.clone());
    rewrite_sql_for_read_as_reporting(sql, dialect, engine, &read_as, obligations_source).await
}

/// The shared rewrite's SQL, for callers that do not report obligations.
///
/// # Errors
/// Every [`EnforcementError`] [`rewrite_sql_for_roles_reporting`] can return.
pub async fn rewrite_sql_for_roles<D: Dialect + Sync>(
    sql: &str,
    dialect: &D,
    engine: sql_rewrite::Engine,
    roles: &[String],
    placeholders: &sql_rewrite::PlaceholderValues,
    obligations_source: &PolicyEngineObligations<'_>,
) -> Result<String, EnforcementError> {
    Ok(rewrite_sql_for_roles_reporting(
        sql,
        dialect,
        engine,
        roles,
        placeholders,
        obligations_source,
    )
    .await?
    .sql)
}

/// Loads every `status = 'ready'` policy's `conditions`, applying Hard
/// Requirement 1 (see this module's own doc comment): legacy free-text
/// prose is skipped, a JSON-shaped-but-unparseable condition fails the
/// whole load.
///
/// # Errors
/// [`PolicyEngineError::Store`] if the read fails;
/// [`PolicyEngineError::UnenforceableAuthoredCondition`] per the rule
/// above.
async fn load_enforceable_conditions(
    pg: &PgPool,
) -> Result<Vec<PolicyCondition>, PolicyEngineError> {
    let policies = governance::list_policies(pg).await?;
    let mut out = Vec::new();
    for policy in policies.into_iter().filter(|p| p.status == "ready") {
        let Some(raw) = policy.conditions.as_deref() else {
            continue;
        };
        if raw.trim().is_empty() {
            continue;
        }
        let is_json = serde_json::from_str::<Value>(raw).is_ok();
        if !is_json {
            continue; // legacy prose — genuinely unenforceable, Phase A allows this
        }
        match PolicyCondition::parse(raw) {
            Some(cond) => out.push(cond),
            None => {
                return Err(PolicyEngineError::UnenforceableAuthoredCondition {
                    policy_name: policy.name,
                });
            }
        }
    }
    Ok(out)
}

/// Extends `mask` to every column whose `default_kind`/`default_expression`
/// (`ClickHouse`'s `ALIAS`/`MATERIALIZED`/`DEFAULT` computed-column
/// mechanism) references an already-masked column, iterating to a
/// fixpoint (a two-level chain needs two passes). A column whose
/// `default_expression` is non-empty but fails to parse — or parses into
/// a shape [`sql_rewrite::referenced_identifiers`] does not fully
/// enumerate — is masked too: cannot prove it does NOT reference a masked
/// column, so it fails closed (WS7 item C1, N2). A `default_expression`
/// calling `dictGet*`/`joinGet*` is masked unconditionally regardless of
/// its identifier references (N5, closes Deviation 9's cross-table gap).
fn transitive_mask_closure(
    columns: &[(String, String, String)],
    mut mask: std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    loop {
        let mut changed = false;
        for (name, default_kind, default_expression) in columns {
            if mask.contains(name) || default_kind.is_empty() {
                continue; // already masked, or an ordinary stored column
            }
            let calls_dict_or_join = sql_rewrite::contains_dict_or_join_call(default_expression);
            let refs = sql_rewrite::referenced_identifiers(default_expression);
            let derives_from_masked = match &refs {
                Some(names) => names.iter().any(|n| mask.contains(n)),
                None => true, // unparseable/unenumerable — fail closed
            };
            if (derives_from_masked || calls_dict_or_join) && mask.insert(name.clone()) {
                changed = true;
            }
        }
        if !changed {
            return mask;
        }
    }
}

/// Computes real obligations for a `(table, roles)` pair from authored
/// `policy.conditions`, backed by real Postgres (`policy` rows) and
/// `ClickHouse` (`system.columns`/`system.tables`) reads.
pub struct PolicyEngineObligations<'a> {
    pg: Option<&'a PgPool>,
    ch: &'a ChClient,
    /// `Config::iceberg_query_db`: where an Iceberg table's columns are
    /// resolved when `system.columns` does not list it (see
    /// [`Self::iceberg_columns`]).
    iceberg_db: Option<&'a Ident>,
    /// A `bi-only` install has no loaded tables to ask `ClickHouse` about
    /// columns. The active engine's in-place introspection is the only
    /// honest source of a governed external table's real columns
    /// (`BI-44` slice 2). `None` means `full` mode and the existing path.
    in_place_engine: Option<QueryEngine>,
    /// The one installed engine's client, when that engine is `Trino`.
    trino: Option<&'a TrinoClient>,
}

impl<'a> PolicyEngineObligations<'a> {
    /// `pg: None` degrades every method to "no obligations, no views" —
    /// matching every other Postgres-optional read path in this crate
    /// (`AppState::pg`'s own doc comment) rather than a panic or a 500 for
    /// a deployment running with no Postgres pool configured.
    #[must_use]
    pub fn new(pg: Option<&'a PgPool>, ch: &'a ChClient) -> Self {
        Self {
            pg,
            ch,
            iceberg_db: None,
            in_place_engine: None,
            trino: None,
        }
    }

    /// The engine every request path should use: this deployment's
    /// Postgres, `ClickHouse`, and Iceberg query database. Built in ONE
    /// place so no ad hoc SQL surface resolves governed tables differently
    /// from another.
    #[must_use]
    pub fn from_state(state: &'a AppState) -> Self {
        let engine = state
            .config
            .is_bi_only()
            .then_some(state.config.query_engine);
        let trino = (engine == Some(QueryEngine::Trino)).then_some(state.trino.as_ref());
        Self::new(state.pg.as_deref(), &state.clickhouse)
            .with_iceberg_db(state.config.iceberg_query_db.as_ref())
            .with_in_place_engine(engine, trino)
    }

    /// Enables in-place column resolution for a `bi-only` installation.
    /// `trino` must be `Some` when `engine` is `Trino`; a missing client
    /// fails closed rather than falling back to a `ClickHouse` dial the
    /// installation did not start.
    #[must_use]
    pub fn with_in_place_engine(
        mut self,
        engine: Option<QueryEngine>,
        trino: Option<&'a TrinoClient>,
    ) -> Self {
        self.in_place_engine = engine;
        self.trino = trino;
        self
    }

    /// Resolve Iceberg tables' columns through `db` (a `DataLakeCatalog`
    /// database); `None` keeps the fail-closed default.
    #[must_use]
    pub fn with_iceberg_db(mut self, db: Option<&'a Ident>) -> Self {
        self.iceberg_db = db;
        self
    }

    /// `(name, "", "")` for every column of the Iceberg table
    /// `namespace.table`, via `DESCRIBE` on the configured `DataLakeCatalog`
    /// database — `system.columns` does not list such tables. Iceberg has
    /// no `ClickHouse` computed columns, hence the empty
    /// `default_kind`/`default_expression`. `None` (fail closed) with no
    /// database configured, a name that is not a plain identifier, or any
    /// error, including "no such table".
    async fn iceberg_columns(
        &self,
        namespace: &str,
        table: &str,
    ) -> Option<Vec<(String, String, String)>> {
        let db = self.iceberg_db?;
        let (namespace, table) = (Ident::new(namespace).ok()?, Ident::new(table).ok()?);
        let sql = format!("DESCRIBE TABLE {db}.`{namespace}.{table}`");
        let rows = self.ch.rows(&sql, None).await.ok()?;
        if rows.is_empty() {
            return None;
        }
        Some(
            rows.iter()
                .filter_map(|r| r.get("name").and_then(Value::as_str))
                .map(|name| (name.to_owned(), String::new(), String::new()))
                .collect(),
        )
    }

    /// `(name, default_kind, default_expression)` for every real column of
    /// `schema.table`, from `system.columns` — `None` when the table is
    /// unknown to the catalog (zero rows) or the query itself fails; both
    /// are "cannot determine this table's real columns", the same
    /// fail-closed signal [`sql_rewrite::TableObligations::real_columns`]
    /// being `None` already carries into `substitute_governed_tables`.
    async fn real_columns_with_defaults(
        &self,
        schema: &str,
        table: &str,
    ) -> Option<Vec<(String, String, String)>> {
        let sql = format!(
            "SELECT name, default_kind, default_expression FROM system.columns \
             WHERE database={} AND table={}",
            SqlLiteral::from(schema),
            SqlLiteral::from(table),
        );
        let rows = self.ch.rows(&sql, None).await.ok()?;
        if rows.is_empty() {
            return None;
        }
        Some(
            rows.iter()
                .map(|r| {
                    let name = r
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let default_kind = r
                        .get("default_kind")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let default_expression = r
                        .get("default_expression")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    (name, default_kind, default_expression)
                })
                .collect(),
        )
    }

    /// The column names of `schema.table`: a `ClickHouse` table first, then
    /// an Iceberg table through the configured `DataLakeCatalog` database,
    /// the same two steps [`Self::obligations_for_async`] takes. `None` when
    /// the table is unknown to both or a query fails. Column lineage
    /// (`DATA-13`) uses it to expand `*` and to tell which table an
    /// unqualified column belongs to; `None` makes the mapping partial
    /// instead of guessed.
    pub async fn table_columns(&self, schema: &str, table: &str) -> Option<Vec<String>> {
        let columns = match self.real_columns_with_defaults(schema, table).await {
            Some(cols) => cols,
            None => self.iceberg_columns(schema, table).await?,
        };
        Some(columns.into_iter().map(|(name, ..)| name).collect())
    }

    /// What a principal holding `roles` may read at all (`GOV-7` D4),
    /// resolved through THIS engine's pool so every governed read path asks
    /// the same deployment with the same credentials as the mask read.
    ///
    /// `pg: None` → [`TableAccess::All`], the same degradation
    /// [`Self::obligations_for_async`] makes and for the same reason: there
    /// is no store to answer "may this role read that table", and a
    /// deployment running without Postgres has no roles to narrow either.
    ///
    /// # Errors
    /// [`PolicyEngineError::Store`] if the roles cannot be read. The caller
    /// refuses the statement — a database that cannot say who may read what
    /// must not be read as "everyone".
    pub async fn table_access(
        &self,
        roles: &[String],
    ) -> Result<crate::table_access::TableAccess, PolicyEngineError> {
        Ok(crate::table_access::for_roles(self.pg, roles).await?)
    }

    /// The real columns of a governed table in a `bi-only` installation,
    /// from the one engine that is actually installed. A two-part key on
    /// `Trino` names no catalog, so it cannot be introspected honestly and
    /// fails closed; the three-part key of the same physical table does
    /// carry the catalog and is used for that engine's column lookup.
    async fn in_place_columns(&self, table: &str) -> Option<Vec<(String, String, String)>> {
        let engine = self.in_place_engine?;
        match engine {
            QueryEngine::Trino => {
                let parts: Vec<&str> = table.split('.').collect();
                if parts.len() != 3 {
                    return None;
                }
                let client = self.trino?;
                let columns =
                    crate::in_place::introspect_trino_columns(client, parts[0], parts[1], parts[2])
                        .await
                        .ok()?;
                // The rewrite needs names only; no computed-column
                // defaults exist on an external table, so both default
                // slots stay empty and the mask closure has nothing to
                // widen. (`BI-44` slice 2.)
                Some(
                    columns
                        .into_iter()
                        .map(|column| (column.name, String::new(), String::new()))
                        .collect(),
                )
            }
            QueryEngine::ClickHouse => {
                let short = sql_rewrite::short_key_of(table);
                let (database, name) = short.split_once('.')?;
                let columns =
                    crate::in_place::introspect_clickhouse_columns(self.ch, database, name)
                        .await
                        .ok()?;
                // The rewrite needs names only; no computed-column
                // defaults exist on an external table, so both default
                // slots stay empty and the mask closure has nothing to
                // widen. (`BI-44` slice 2.)
                Some(
                    columns
                        .into_iter()
                        .map(|column| (column.name, String::new(), String::new()))
                        .collect(),
                )
            }
        }
    }

    /// The mask/row-filter obligations `table` carries for a principal
    /// holding `roles`, unioning every matching `status = 'ready'` policy
    /// (masks union; row filters `AND` together) — or `None` if none
    /// apply. `mask`/`real_columns` in the returned [`TableObligations`]
    /// are extended through [`transitive_mask_closure`] whenever `table`
    /// resolves against `system.columns` (N2).
    ///
    /// # Errors
    /// See [`PolicyEngineError`].
    pub async fn obligations_for_async(
        &self,
        table: &str,
        roles: &[String],
    ) -> Result<Option<TableObligations>, PolicyEngineError> {
        let Some(pg) = self.pg else {
            return Ok(None);
        };
        let conditions = load_enforceable_conditions(pg).await?;
        let matching: Vec<&PolicyCondition> = conditions
            .iter()
            .filter(|c| {
                c.table.eq_ignore_ascii_case(table) && c.roles.iter().any(|r| roles.contains(r))
            })
            .collect();
        if matching.is_empty() {
            return Ok(None);
        }
        let mut mask: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut filters: Vec<String> = Vec::new();
        for cond in &matching {
            mask.extend(cond.mask.iter().cloned());
            if let Some(f) = cond
                .row_filter
                .as_deref()
                .map(str::trim)
                .filter(|f| !f.is_empty())
            {
                filters.push(format!("({f})"));
            }
        }
        let row_filter = (!filters.is_empty()).then(|| filters.join(" AND "));

        let Some((schema, table_name)) = table.split_once('.') else {
            // An authored table name with no schema qualifier cannot be
            // resolved against `system.columns` (which needs both parts)
            // — fail closed (`real_columns: None`) rather than guess a
            // schema; `substitute_governed_tables` refuses on this.
            return Ok(Some(TableObligations {
                mask: mask.into_iter().collect(),
                row_filter,
                real_columns: None,
            }));
        };
        // In a `bi-only` install the active engine is the only column
        // source: there is no loaded `ClickHouse` table or Iceberg catalog
        // to ask. In `full` mode the two existing lookups are unchanged.
        let columns = if self.in_place_engine.is_some() {
            self.in_place_columns(table).await
        } else {
            // A `ClickHouse` table first; an Iceberg table (canonicalized
            // from a `DataLakeCatalog` read, see
            // `sql_rewrite::canonicalize`) second.
            match self.real_columns_with_defaults(schema, table_name).await {
                Some(cols) => Some(cols),
                None => self.iceberg_columns(schema, table_name).await,
            }
        };
        let real_columns = columns
            .as_ref()
            .map(|cols| cols.iter().map(|(name, ..)| name.clone()).collect());
        let mask = match &columns {
            Some(cols) => transitive_mask_closure(cols, mask).into_iter().collect(),
            None => mask.into_iter().collect(),
        };
        Ok(Some(TableObligations {
            mask,
            row_filter,
            real_columns,
        }))
    }

    /// N5: whether ANY `status = 'ready'` policy names ANY role in
    /// `roles`, for ANY table — never matched on table, since a
    /// `dictGet`/`joinGet` call names no table syntactically at all (see
    /// [`sql_rewrite::ObligationsSource::has_any_obligation`]'s own doc
    /// comment).
    ///
    /// # Errors
    /// See [`PolicyEngineError`].
    pub async fn has_any_obligation_async(
        &self,
        roles: &[String],
    ) -> Result<bool, PolicyEngineError> {
        let Some(pg) = self.pg else {
            return Ok(false);
        };
        let conditions = load_enforceable_conditions(pg).await?;
        Ok(conditions
            .iter()
            .any(|c| c.roles.iter().any(|r| roles.contains(r))))
    }

    /// `GOV-27`: the tables (lowercased, reduced to their last two segments) on which
    /// a `status = 'ready'` policy puts a row filter on a principal holding
    /// `roles`. One policy read for any number of tables, so a catalog list
    /// can ask once. It applies the same match as [`Self::obligations_for_async`]
    /// (a table name compared ignoring case, any role in common), and counts a
    /// row filter only when it is not blank, as that method does.
    ///
    /// # Errors
    /// See [`PolicyEngineError`].
    pub async fn row_filtered_tables_async(
        &self,
        roles: &[String],
    ) -> Result<std::collections::HashSet<String>, PolicyEngineError> {
        let Some(pg) = self.pg else {
            return Ok(std::collections::HashSet::new());
        };
        let conditions = load_enforceable_conditions(pg).await?;
        Ok(conditions
            .iter()
            .filter(|c| {
                c.roles.iter().any(|r| roles.contains(r))
                    && c.row_filter
                        .as_deref()
                        .is_some_and(|f| !f.trim().is_empty())
            })
            // `PR #859 review B2`: a policy may be authored on a three-part
            // name (`iceberg.bronze.x`, `BI-44` slice 2), while an asset's
            // key is two-part. Keeping the last two segments makes a
            // three-part policy match on any catalog, the fail-closed reading.
            .map(|c| crate::sql_rewrite::short_key_of(&c.table.to_ascii_lowercase()))
            .collect())
    }

    /// Fallible variant of [`Self::engine_and_definitions`] (`SEC-90 Opus R1
    /// review fix`, SHOULD-FIX 1): returns `Err` when `ClickHouse` cannot
    /// answer the `system.tables` query, so fail-closed callers can distinguish
    /// a lookup outage from "the table is not a view".
    ///
    /// # Errors
    ///
    /// Returns [`lakehouse_clickhouse::ChError`] if the `ClickHouse`
    /// `system.tables` query fails.
    async fn try_engine_and_definitions(
        &self,
        tables: &[String],
    ) -> Result<
        std::collections::HashMap<String, (String, Option<String>)>,
        lakehouse_clickhouse::ChError,
    > {
        let pairs: Vec<(&str, &str)> = tables.iter().filter_map(|t| t.split_once('.')).collect();
        if pairs.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let list = pairs
            .iter()
            .map(|(db, name)| format!("({}, {})", SqlLiteral::from(*db), SqlLiteral::from(*name)))
            .collect::<Vec<_>>()
            .join(", ");
        // A key may also name a table whose OWN name holds the dot
        // (``lake.`a.b` `` canonicalizes to `a.b`, see
        // `sql_rewrite::canonicalize`), in whichever database — so match
        // the whole key as a table name too. Over-matching only means more
        // views get checked, never fewer.
        // Never render `IN ()`: a malformed lookup would fail as a whole
        // and leave every view unchecked.
        let dotted: Vec<String> = tables
            .iter()
            .filter(|t| t.contains('.'))
            .map(|t| SqlLiteral::from(t.as_str()).to_string())
            .collect();
        let by_name = if dotted.is_empty() {
            String::new()
        } else {
            format!(" OR name IN ({})", dotted.join(", "))
        };
        let sql = format!(
            "SELECT database, name, engine, create_table_query FROM system.tables \
             WHERE (database, name) IN ({list}){by_name}"
        );
        let rows = self.ch.rows(&sql, None).await?;
        let mut out: std::collections::HashMap<String, (String, Option<String>)> =
            std::collections::HashMap::new();
        for r in &rows {
            let (Some(db), Some(name), Some(engine)) = (
                r.get("database").and_then(Value::as_str),
                r.get("name").and_then(Value::as_str),
                r.get("engine").and_then(Value::as_str),
            ) else {
                continue;
            };
            let create = r
                .get("create_table_query")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let key = if name.contains('.') {
                name.to_ascii_lowercase()
            } else {
                format!("{db}.{name}")
            };
            // Several databases may hold the same dotted name; a view
            // among them must win over a plain table, or it goes unchecked.
            let is_view = engine == "View" || engine == "MaterializedView";
            let keep_existing = out
                .get(&key)
                .is_some_and(|(e, _)| e == "View" || e == "MaterializedView");
            if is_view || !keep_existing {
                out.insert(key, (engine.to_owned(), create));
            }
        }
        Ok(out)
    }

    /// `(engine, create_table_query)` for every table in `tables`, from
    /// `system.tables`, in one batched query — an entry absent from the
    /// result (query failure, or the table genuinely unknown) is simply
    /// missing from the returned map, matching
    /// [`sql_rewrite::SystemTablesCatalog::engine_and_definition`]'s own
    /// `None`-for-unknown contract.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "kept for policy_engine unit tests; production callers go through prefetch_views"
        )
    )]
    async fn engine_and_definitions(
        &self,
        tables: &[String],
    ) -> std::collections::HashMap<String, (String, Option<String>)> {
        self.try_engine_and_definitions(tables)
            .await
            .unwrap_or_default()
    }

    /// Prefetch `ClickHouse` `system.tables` view metadata for `tables`
    /// (`SEC-90 Opus R1 review fix`, SHOULD-FIX 1 & 2). Records
    /// [`PrefetchedViews::lookup_failed`] when the `system.tables` query fails
    /// so fail-closed callers never mistake an engine outage for "no views".
    pub async fn prefetch_views(&self, tables: &[String]) -> PrefetchedViews {
        match self.try_engine_and_definitions(tables).await {
            Ok(entries) => PrefetchedViews {
                entries,
                lookup_failed: false,
            },
            Err(_) => PrefetchedViews {
                entries: std::collections::HashMap::new(),
                lookup_failed: true,
            },
        }
    }

    /// Prefetch only `Postgres` policy obligations for `keys` and `roles`,
    /// without touching `ClickHouse` (`SEC-90 Opus R1 review fix`, SHOULD-FIX 2:
    /// lets callers that already resolved board tables and view definitions once
    /// evaluate multiple candidate approvers without repeating `ClickHouse` reads).
    ///
    /// # Errors
    /// [`PolicyEngineError`] per [`Self::obligations_for_async`] and
    /// [`Self::has_any_obligation_async`].
    pub async fn prefetch_obligations_for_table_keys(
        &self,
        keys: &[sql_rewrite::TableKeys],
        roles: &[String],
    ) -> Result<PrefetchedObligations, PolicyEngineError> {
        let has_any = self.has_any_obligation_async(roles).await?;
        let mut obligations = std::collections::HashMap::new();
        for key in keys {
            if let Some(obl) = self.obligations_for_async(&key.short, roles).await? {
                obligations.insert(key.short.clone(), obl);
            }
            if key.full != key.short
                && let Some(obl) = self.obligations_for_async(&key.full, roles).await?
            {
                obligations.insert(key.full.clone(), obl);
            }
        }
        Ok(PrefetchedObligations {
            map: obligations,
            has_any,
        })
    }

    /// Resolves everything [`sql_rewrite::enforce`] needs for `tables`
    /// (the caller's own [`sql_rewrite::referenced_tables`] result — a
    /// plain `[String]`, never a `&dyn Dialect`/raw `sql`: a `sqlparser`
    /// `Dialect` trait object is not `Send`, so it must never be held
    /// across an `.await` point, which every step in this method crosses;
    /// the caller resolves `tables` synchronously, before calling this,
    /// with whichever dialect matches the engine it is about to run
    /// against), asynchronously, up front — the "prefetch, then rewrite"
    /// shape the WS7 plan's item C1 Step 2 describes:
    /// `sql_rewrite::ObligationsSource`/`SystemTablesCatalog` stay sync
    /// per Phase B's design, since `sqlparser`'s own AST walk is sync.
    /// Returns a [`PrefetchedObligations`]/[`PrefetchedViews`] pair
    /// implementing those sync traits by plain lookup into what this call
    /// already fetched.
    ///
    /// # Errors
    /// [`PolicyEngineError::Store`]/[`PolicyEngineError::UnenforceableAuthoredCondition`]
    /// per [`Self::obligations_for_async`]/[`Self::has_any_obligation_async`].
    pub async fn prefetch_for_tables(
        &self,
        tables: &[String],
        roles: &[String],
    ) -> Result<(PrefetchedObligations, PrefetchedViews), PolicyEngineError> {
        let keys: Vec<sql_rewrite::TableKeys> = tables
            .iter()
            .map(|table| sql_rewrite::TableKeys {
                short: table.clone(),
                full: table.clone(),
            })
            .collect();
        self.prefetch_for_table_keys(&keys, roles).await
    }

    /// The same prefetch, for callers that see both keys of every table.
    /// A three-part policy is fetched under its full key and a two-part
    /// policy under the short one; the rewrite merges both when a query
    /// matches both. Views are still looked up under the short key, which
    /// is the shape `system.tables` actually holds.
    ///
    /// # Errors
    /// [`PolicyEngineError`] per [`Self::obligations_for_async`] and
    /// [`Self::has_any_obligation_async`].
    pub async fn prefetch_for_table_keys(
        &self,
        keys: &[sql_rewrite::TableKeys],
        roles: &[String],
    ) -> Result<(PrefetchedObligations, PrefetchedViews), PolicyEngineError> {
        let obligations = self
            .prefetch_obligations_for_table_keys(keys, roles)
            .await?;
        let short_tables: Vec<String> = keys.iter().map(|key| key.short.clone()).collect();
        let views = self.prefetch_views(&short_tables).await;
        Ok((obligations, views))
    }

    /// Why a statement that already failed gave no rows, when the viewer's own
    /// access explains it (`BI-51`, QA `LH-BI-13-03`, plan D16–D18): a table
    /// their roles do not read, or a column the policy masks that is among
    /// `columns` — the columns the question itself names, never read out of the
    /// statement. Called only after a question has failed, to word its sentence
    /// without a reference.
    ///
    /// It never decides whether data may be read — the rewrite did that, before
    /// this runs. `None` means "cannot tell", so the caller keeps the sentence
    /// it had. A masked column reached through a join (`table__column`), a
    /// calculated field, a metric or a reassigning SQL source is not
    /// recognised: such a statement keeps its reference.
    pub async fn access_cause<D: Dialect + Sync>(
        &self,
        sql: &str,
        dialect: &D,
        columns: &[String],
        roles: &[String],
    ) -> Option<AccessCause> {
        let read_as = ReadAs::for_roles(roles, sql_rewrite::PlaceholderValues::none());
        self.access_cause_for(sql, dialect, columns, &read_as).await
    }

    /// [`Self::access_cause`] for a [`ReadAs`] subject (`SEC-88`), checking
    /// table access against every role set and masks across the combined
    /// obligation roles.
    pub async fn access_cause_for<D: Dialect + Sync>(
        &self,
        sql: &str,
        dialect: &D,
        columns: &[String],
        read_as: &ReadAs,
    ) -> Option<AccessCause> {
        let tables = sql_rewrite::referenced_tables(sql, dialect)?;
        for roles in read_as.role_sets() {
            let access = self.table_access(roles).await.ok()?;
            if matches!(
                hidden_read(sql, dialect, &access),
                Some(HiddenRead::Table(_))
            ) {
                return Some(AccessCause::HiddenTable);
            }
        }
        let obl_roles = read_as.obligation_roles();
        let (obligations, _views) = self.prefetch_for_tables(&tables, obl_roles).await.ok()?;
        for table in &tables {
            let Some(found) = obligations.obligations_for(table, obl_roles) else {
                continue;
            };
            if found
                .mask
                .iter()
                .any(|masked| columns.iter().any(|c| c.eq_ignore_ascii_case(masked)))
            {
                return Some(AccessCause::MaskedColumn);
            }
        }
        None
    }
}

/// Why a failed statement gave no rows that the viewer's access explains
/// (`BI-51`, plan D16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessCause {
    /// The statement reads a table the viewer's roles do not include (the
    /// tenant gate is not seen by this function): the rewrite refused it with
    /// [`EnforcementError::TableNotReadable`], or `access_cause` found the
    /// same.
    HiddenTable,
    /// One of the statement's own columns is masked for the viewer's roles on
    /// a table it reads, so the engine refused what the rewrite produced.
    MaskedColumn,
}

/// The sync `sql_rewrite::ObligationsSource` adapter over what
/// [`PolicyEngineObligations::prefetch_for_principal`] already resolved
/// for ONE principal's ONE query — `has_any_obligation` ignores its
/// `principal_roles` argument because the stored `has_any` was already
/// computed for the real caller.
pub struct PrefetchedObligations {
    map: std::collections::HashMap<String, TableObligations>,
    has_any: bool,
}

impl PrefetchedObligations {
    /// The obligations this rewrite applied, in report order (QS-10, D4):
    /// column masks first, then row filters, each at most once. No table or
    /// column names — the result already shows the masked values, and
    /// `BI-51` does not name masked columns.
    #[must_use]
    pub fn applied(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.map.values().any(|obl| !obl.mask.is_empty()) {
            out.push(OBLIGATION_COLUMN_MASKS);
        }
        if self.map.values().any(|obl| obl.row_filter.is_some()) {
            out.push(OBLIGATION_ROW_FILTERS);
        }
        out
    }
}

impl ObligationsSource for PrefetchedObligations {
    fn obligations_for(
        &self,
        table: &str,
        _principal_roles: &[String],
    ) -> Option<TableObligations> {
        self.map.get(table).cloned()
    }

    fn has_any_obligation(&self, _principal_roles: &[String]) -> bool {
        self.has_any
    }
}

/// The sync `sql_rewrite::SystemTablesCatalog` adapter over
/// [`PolicyEngineObligations::prefetch_views`]'s prefetched result.
pub struct PrefetchedViews {
    entries: std::collections::HashMap<String, (String, Option<String>)>,
    /// `SEC-90 Opus R1 review fix` (SHOULD-FIX 1): `true` when the
    /// `ClickHouse` `system.tables` query failed, so fail-closed callers
    /// (such as embed publisher coverage) refuse restricted callers instead
    /// of mistaking an engine outage for "no views".
    lookup_failed: bool,
}

impl PrefetchedViews {
    /// Whether the `ClickHouse` `system.tables` query failed during prefetch.
    #[must_use]
    pub const fn lookup_failed(&self) -> bool {
        self.lookup_failed
    }
}

impl SystemTablesCatalog for PrefetchedViews {
    fn engine_and_definition(&self, table: &str) -> Option<(String, Option<String>)> {
        self.entries.get(table).cloned()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    // QS-10 (LH-QS-2-05), D4: the report lists each obligation once, in
    // order, and names no table or column.
    #[test]
    fn applied_lists_masks_then_filters_once_each() {
        let obligation = |mask: Vec<String>, row_filter: Option<String>| TableObligations {
            mask,
            row_filter,
            real_columns: None,
        };
        let both = PrefetchedObligations {
            map: std::collections::HashMap::from([
                (
                    "silver.a".to_owned(),
                    obligation(vec!["email".to_owned()], None),
                ),
                (
                    "silver.b".to_owned(),
                    obligation(vec!["phone".to_owned()], None),
                ),
                (
                    "silver.c".to_owned(),
                    obligation(Vec::new(), Some("region != 'zz'".to_owned())),
                ),
            ]),
            has_any: true,
        };
        assert_eq!(
            both.applied(),
            vec![OBLIGATION_COLUMN_MASKS, OBLIGATION_ROW_FILTERS]
        );

        let none = PrefetchedObligations {
            map: std::collections::HashMap::from([(
                "silver.plain".to_owned(),
                obligation(Vec::new(), None),
            )]),
            has_any: true,
        };
        assert_eq!(none.applied(), Vec::<&str>::new());
    }

    /// SEC-73: a narrowed principal must not escape the tenant gate by
    /// writing a `WITH` name that differs from the bare table only in case.
    /// `ClickHouse` matches `WITH` names by exact case, so `FROM t` is a real
    /// table in the connection's database, not the `` `T` `` CTE.
    #[test]
    fn a_mixed_case_cte_does_not_hide_a_bare_table_from_the_gate() {
        use sqlparser::dialect::ClickHouseDialect;

        let access = crate::table_access::TableAccess::Listed(
            [("silver".to_owned(), "orders".to_owned())]
                .into_iter()
                .collect(),
            std::collections::HashSet::new(),
        );
        assert!(
            matches!(
                hidden_read(
                    "WITH T AS (SELECT 1) SELECT * FROM t",
                    &ClickHouseDialect {},
                    &access
                ),
                Some(HiddenRead::Table(table)) if table == "t"
            ),
            "the bare table `t` must reach the gate"
        );
        assert!(
            hidden_read(
                "WITH T AS (SELECT 1) SELECT * FROM T",
                &ClickHouseDialect {},
                &access
            )
            .is_none(),
            "an exact-case CTE reference names no table to gate"
        );
    }

    #[test]
    fn engine_error_messages_are_distinct_english_sentences() {
        // The three user-facing texts are English, and each
        // variant keeps its own sentence so a reader can tell a syntax
        // problem from a database fault or an unenforceable policy.
        let unparseable = engine_error_message(&PolicyEngineError::Unparseable);
        let store = engine_error_message(&PolicyEngineError::Store(
            lakehouse_store::StoreError::NotFound,
        ));
        let unenforceable =
            engine_error_message(&PolicyEngineError::UnenforceableAuthoredCondition {
                policy_name: "p".to_owned(),
            });

        assert_eq!(unparseable, crate::upstream_error::SYNTAX_SENTENCE);
        assert_eq!(
            store,
            "Access rules could not be checked because of a database error."
        );
        assert_eq!(
            unenforceable,
            "Access rules could not be checked because an active policy has a condition that cannot be enforced."
        );
        assert_ne!(unparseable, store);
        assert_ne!(unparseable, unenforceable);
        assert_ne!(store, unenforceable);
        for text in [unparseable, store, unenforceable] {
            assert!(
                !text.contains("kebijakan") && !text.contains("tidak"),
                "{text}"
            );
        }
    }

    /// QS-14: every rewrite refusal reaches the person in English, one
    /// distinct sentence per variant, with no em dash or other non-ASCII
    /// character. Most expected texts are the plan's, typed here as literals;
    /// the syntax one is the shared `SYNTAX_SENTENCE` (QS-11, D6), so the two
    /// parse-failure paths cannot drift apart.
    #[test]
    fn refusal_messages_are_distinct_ascii_english_sentences() {
        use sql_rewrite::RewriteError;

        let cases: [(RewriteError, &str); 9] = [
            (
                RewriteError::Unparseable,
                crate::upstream_error::SYNTAX_SENTENCE,
            ),
            (
                RewriteError::UnprovableSubstitution {
                    table: "serving.t".to_owned(),
                },
                "The query reads a policy-governed table through a construct the policy engine does not support, such as a table function or ARRAY JOIN.",
            ),
            (
                RewriteError::InvalidRowFilter {
                    reason: "r".to_owned(),
                },
                "The row filter authorized for this table is not valid. Ask a policy administrator.",
            ),
            (
                RewriteError::TableFunctionDenied {
                    name: "f".to_owned(),
                },
                "Table functions are not allowed in a query that policies govern.",
            ),
            (
                RewriteError::SensitiveSystemTable {
                    table: "system.processes".to_owned(),
                },
                "This system table cannot be read from here. Use the Audit page.",
            ),
            (
                RewriteError::ConsoleInternalTable {
                    table: "console.chat_session".to_owned(),
                },
                "this table is internal to the console and cannot be queried",
            ),
            (
                RewriteError::DictOrJoinFunctionDenied {
                    name: "dictGet".to_owned(),
                },
                "dictGet and joinGet are not allowed while a policy applies to you, because their source table cannot be checked.",
            ),
            (
                RewriteError::ViewOverGovernedTable {
                    view: "serving.v".to_owned(),
                },
                "The query reads a view over a policy-governed table, which is not supported.",
            ),
            (
                RewriteError::InvalidPastVersion,
                "Pick a past version by its version id, not by a timestamp.",
            ),
        ];
        for (err, expected) in &cases {
            let message = refusal_message(err);
            assert_eq!(message, *expected, "{err:?}");
            assert!(message.is_ascii(), "{message}");
            assert!(!message.contains('\u{2014}'), "{message}");
        }
        for (i, (_, a)) in cases.iter().enumerate() {
            for (_, b) in &cases[i + 1..] {
                assert_ne!(a, b, "two variants share one sentence");
            }
        }
    }

    #[test]
    fn parses_a_well_formed_condition() {
        let raw = r#"{"roles":["Analyst"],"table":"serving.mart_customer_segment","mask":["email"],"rowFilter":"tenant_id = 'x'"}"#;
        let cond = PolicyCondition::parse(raw).expect("valid condition");
        assert_eq!(cond.roles, vec!["Analyst"]);
        assert_eq!(cond.table, "serving.mart_customer_segment");
        assert_eq!(cond.mask, vec!["email"]);
        assert_eq!(cond.row_filter.as_deref(), Some("tenant_id = 'x'"));
    }

    #[test]
    fn legacy_prose_conditions_parse_to_none_not_an_error() {
        // A pre-WS7 authored policy's `conditions` is a free-text
        // sentence or absent entirely — never a hard failure to read,
        // just "not enforceable" (WS7 plan §0 item 3).
        assert!(PolicyCondition::parse("Applies to all analysts").is_none());
    }

    #[test]
    fn absent_conditions_parse_to_none() {
        assert!(PolicyCondition::parse_opt(None).is_none());
    }

    #[test]
    fn rejects_empty_mask_and_empty_row_filter() {
        let raw = r#"{"roles":["Analyst"],"table":"serving.mart_x","mask":[],"rowFilter":""}"#;
        // Neither obligation is present — a condition with nothing to
        // enforce is not "valid but inert", it is an authoring mistake
        // that create_policy (WS7 item A4) refuses outright, so an admin
        // never believes they wrote an enforced policy that does nothing.
        assert!(PolicyCondition::parse(raw).is_none());
    }

    #[test]
    fn rejects_empty_roles_even_with_a_real_obligation() {
        // Fail closed: a condition naming no role at all cannot be
        // matched against any principal, so it must never be treated as
        // "applies to everyone" by silently parsing.
        let raw = r#"{"roles":[],"table":"serving.mart_x","mask":["email"]}"#;
        assert!(PolicyCondition::parse(raw).is_none());
    }

    #[test]
    fn rejects_an_empty_table() {
        let raw = r#"{"roles":["Analyst"],"table":"","mask":["email"]}"#;
        assert!(PolicyCondition::parse(raw).is_none());
    }

    /// A key whose table name itself holds the dot (``lake.`v.x` ``
    /// canonicalizes to `v.x`) must still find that table in
    /// `system.tables`, and a view must win over a same-named plain table
    /// in another database — otherwise a view over a governed table could
    /// go unchecked.
    #[tokio::test]
    async fn engine_and_definitions_finds_dotted_names_and_prefers_views() {
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("OR name IN ('v.x', 'serving.mart_x')"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "database", "type": "String"},
                    {"name": "name", "type": "String"},
                    {"name": "engine", "type": "String"},
                    {"name": "create_table_query", "type": "String"},
                ],
                "data": [
                    {"database": "lake", "name": "v.x", "engine": "View",
                     "create_table_query": "CREATE VIEW lake.`v.x` AS SELECT * FROM silver.customers"},
                    {"database": "other", "name": "v.x", "engine": "MergeTree", "create_table_query": ""},
                    {"database": "serving", "name": "mart_x", "engine": "MergeTree", "create_table_query": ""},
                ],
                "rows": 3,
            })))
            .mount(&server)
            .await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let engine = PolicyEngineObligations::new(None, &ch);

        let found = engine
            .engine_and_definitions(&["v.x".to_owned(), "serving.mart_x".to_owned()])
            .await;

        assert_eq!(found.get("v.x").map(|(e, _)| e.as_str()), Some("View"));
        assert_eq!(
            found.get("serving.mart_x").map(|(e, _)| e.as_str()),
            Some("MergeTree")
        );
    }

    /// A policy on an Iceberg table (`bronze.orders`, its Trino-equal key)
    /// resolves real columns through the configured `DataLakeCatalog`
    /// database, so a `ClickHouse` read of it is masked instead of refused
    /// — and without that database it stays refused (`real_columns: None`).
    mod iceberg_columns {
        #![allow(clippy::unwrap_used, clippy::expect_used)]

        use lakehouse_store::governance::CreatePolicyInput;
        use lakehouse_test_support as _;
        use wiremock::matchers::{body_string_contains, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::super::*;

        fn rows(meta: &[&str], data: &Value) -> ResponseTemplate {
            let meta: Vec<Value> = meta
                .iter()
                .map(|n| serde_json::json!({ "name": n, "type": "String" }))
                .collect();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": meta,
                "data": data,
                "rows": data.as_array().map_or(0, Vec::len),
            }))
        }

        async fn seed(pool: &PgPool) {
            governance::create_policy(
                pool,
                &CreatePolicyInput {
                    name: "iceberg-mask-test".to_owned(),
                    kind: "Row filter".to_owned(),
                    subjects: "Analyst".to_owned(),
                    resources: "bronze.orders".to_owned(),
                    effect: "Permit with obligation".to_owned(),
                    conditions: Some(
                        r#"{"roles":["Analyst"],"table":"bronze.orders","mask":["email"]}"#
                            .to_owned(),
                    ),
                    activate: true,
                    owner: None,
                },
            )
            .await
            .expect("seeding the governing policy must succeed");
        }

        async fn clickhouse() -> MockServer {
            let server = MockServer::start().await;
            // Not a ClickHouse table: `system.columns` knows nothing.
            Mock::given(method("POST"))
                .and(body_string_contains("system.columns"))
                .respond_with(rows(
                    &["name", "default_kind", "default_expression"],
                    &serde_json::json!([]),
                ))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(body_string_contains(
                    "DESCRIBE TABLE icecat_api.`bronze.orders`",
                ))
                .respond_with(rows(
                    &["name", "type"],
                    &serde_json::json!([
                        {"name": "id", "type": "Int64"},
                        {"name": "email", "type": "String"},
                    ]),
                ))
                .mount(&server)
                .await;
            server
        }

        #[sqlx::test(migrations = "../../migrations")]
        async fn resolves_iceberg_columns_through_the_query_database(
            pool: PgPool,
        ) -> sqlx::Result<()> {
            seed(&pool).await;
            let server = clickhouse().await;
            let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
            let db = Ident::new("icecat_api").unwrap();
            let roles = ["Analyst".to_owned()];

            let obl = PolicyEngineObligations::new(Some(&pool), &ch)
                .with_iceberg_db(Some(&db))
                .obligations_for_async("bronze.orders", &roles)
                .await
                .unwrap()
                .expect("governed");
            assert_eq!(
                obl.real_columns,
                Some(vec!["id".to_owned(), "email".to_owned()])
            );
            assert_eq!(obl.mask, vec!["email".to_owned()]);

            let without = PolicyEngineObligations::new(Some(&pool), &ch)
                .obligations_for_async("bronze.orders", &roles)
                .await
                .unwrap()
                .expect("governed");
            assert_eq!(without.real_columns, None, "no query database: fail closed");
            Ok(())
        }

        /// End to end through the rewrite every ad hoc surface uses.
        #[sqlx::test(migrations = "../../migrations")]
        async fn masks_a_governed_iceberg_read_through_clickhouse(
            pool: PgPool,
        ) -> sqlx::Result<()> {
            seed(&pool).await;
            let server = clickhouse().await;
            let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
            let db = Ident::new("icecat_api").unwrap();
            let source = PolicyEngineObligations::new(Some(&pool), &ch).with_iceberg_db(Some(&db));

            let sql = rewrite_sql_for_roles(
                "SELECT * FROM icecat_api.`bronze.orders`",
                &sqlparser::dialect::ClickHouseDialect {},
                sql_rewrite::Engine::ClickHouse,
                &["Analyst".to_owned()],
                &sql_rewrite::PlaceholderValues::none(),
                &source,
            )
            .await
            .unwrap();
            assert!(
                sql.contains("replaceRegexpOne(toString(`email`)"),
                "sql={sql}"
            );
            Ok(())
        }

        /// QA `LH-BI-13-03` (`BI-51`, plan D17, T6): the cause is found only
        /// when a column the statement itself names is masked for the viewer's
        /// roles; another column, or a role the policy does not name, gives
        /// `None` ("cannot tell", so the caller keeps its reference).
        #[sqlx::test(migrations = "../../migrations")]
        async fn a_mask_on_a_column_the_statement_names_is_the_cause_and_another_column_is_not(
            pool: PgPool,
        ) -> sqlx::Result<()> {
            seed(&pool).await;
            let server = clickhouse().await;
            let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
            let db = Ident::new("icecat_api").unwrap();
            let source = PolicyEngineObligations::new(Some(&pool), &ch).with_iceberg_db(Some(&db));
            let sql = "SELECT sum(email) FROM icecat_api.`bronze.orders`";
            let dialect = sqlparser::dialect::ClickHouseDialect {};
            let analyst = ["Analyst".to_owned()];
            assert_eq!(
                source
                    .access_cause(sql, &dialect, &["email".to_owned()], &analyst)
                    .await,
                Some(AccessCause::MaskedColumn)
            );
            assert_eq!(
                source
                    .access_cause(sql, &dialect, &["id".to_owned()], &analyst)
                    .await,
                None
            );
            // A seeded role the policy does not name reads every table and
            // carries no mask, so nothing explains the failure.
            assert_eq!(
                source
                    .access_cause(
                        sql,
                        &dialect,
                        &["email".to_owned()],
                        &["Data Scientist".to_owned()]
                    )
                    .await,
                None
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod external_catalog_columns {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_store::governance::CreatePolicyInput;
    use lakehouse_test_support as _;
    use sqlx::PgPool;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn seed(pool: &PgPool, table: &str, name: &str) {
        governance::create_policy(
            pool,
            &CreatePolicyInput {
                name: name.to_owned(),
                kind: "Row filter".to_owned(),
                subjects: "Analyst".to_owned(),
                resources: table.to_owned(),
                effect: "Permit with obligation".to_owned(),
                conditions: Some(format!(
                    r#"{{"roles":["Analyst"],"table":"{table}","mask":["email"],"rowFilter":"id <= 4"}}"#
                )),
                activate: true,
                owner: None,
            },
        )
        .await
        .expect("seed the governing policy");
    }

    /// A 3-part authored policy resolves its real columns through the
    /// active engine's in-place introspection, not through a `ClickHouse`
    /// `system.columns` read. The installed `Trino` is the only dial.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_three_part_policy_resolves_columns_through_trino_introspection(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        seed(&pool, "erp_pg.public.customers", "trino-catalog-mask").await;
        // `Trino`'s REST envelope carries positional rows, not named ones.
        let trino_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "q1",
                "columns": [
                    {"name": "Column", "type": "varchar"},
                    {"name": "Type", "type": "varchar"}
                ],
                "data": [["id", "bigint"], ["email", "varchar"], ["tenant_id", "varchar"]],
            })))
            .mount(&trino_server)
            .await;

        let trino = lakehouse_trino::TrinoClient::new(lakehouse_trino::TrinoConfig::new(
            trino_server.uri(),
        ));
        // A dead `ClickHouse`: if the resolver dialed it, this test would
        // fail with `real_columns: None` instead of the introspected list.
        let ch = ChClient::new(
            "http://127.0.0.1:1".to_owned(),
            "test".to_owned(),
            String::new(),
        );
        let source = PolicyEngineObligations::new(Some(&pool), &ch)
            .with_in_place_engine(Some(QueryEngine::Trino), Some(&trino));
        let roles = ["Analyst".to_owned()];
        let obl = source
            .obligations_for_async("erp_pg.public.customers", &roles)
            .await
            .unwrap()
            .expect("governed");
        assert_eq!(
            obl.real_columns,
            Some(vec![
                "id".to_owned(),
                "email".to_owned(),
                "tenant_id".to_owned()
            ])
        );
        assert_eq!(obl.mask, vec!["email".to_owned()]);
        assert_eq!(obl.row_filter.as_deref(), Some("(id <= 4)"));
        Ok(())
    }

    /// The two-part policy on the same physical table is still resolved,
    /// and a second catalog's table does not inherit the 3-part policy.
    #[sqlx::test(migrations = "../../migrations")]
    async fn both_scopes_are_prefetched_and_only_the_own_catalog_matches(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        seed(&pool, "public.customers", "short-scope-mask").await;
        seed(&pool, "erp_pg.public.customers", "catalog-scope-mask").await;
        let ch = ChClient::new(
            "http://127.0.0.1:1".to_owned(),
            "test".to_owned(),
            String::new(),
        );
        let source = PolicyEngineObligations::new(Some(&pool), &ch);
        let roles = ["Analyst".to_owned()];
        let keys = vec![
            sql_rewrite::TableKeys {
                short: "public.customers".to_owned(),
                full: "erp_pg.public.customers".to_owned(),
            },
            sql_rewrite::TableKeys {
                short: "public.customers".to_owned(),
                full: "crm_pg.public.customers".to_owned(),
            },
        ];
        let (obligations, _) = source.prefetch_for_table_keys(&keys, &roles).await.unwrap();
        assert!(obligations.map.contains_key("public.customers"));
        assert!(obligations.map.contains_key("erp_pg.public.customers"));
        assert!(!obligations.map.contains_key("crm_pg.public.customers"));
        Ok(())
    }
}
