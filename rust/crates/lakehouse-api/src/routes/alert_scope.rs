//! `SEC-91` (`LH-EXTRA-12`): unified alert visibility, target hiding, incident
//! filtering, and observed-value authorization across every alert surface.
//!
//! # Policy (amending `DEC-16`)
//!
//! `alert:write` is **not** an alert administrator. Only the rule's **owner**
//! (`rule.owner_id == Some(caller_id)`) and **Platform Admin (`*:*`)** may:
//!
//! 1. see a rule's webhook/email `target` ([`AlertScope::can_see_target`]);
//! 2. see observed metric/mart numeric values in incidents
//!    ([`AlertScope::can_see_observed_value`]);
//! 3. test-run a rule (`POST /api/alerts/test` and assistant `run_alert_rule`).
//!
//! `alert:write` still permits creating rules, editing visible rules (while
//! preserving a hidden stored target when the editor leaves it blank), and
//! deleting visible rules.
//!
//! # Single per-request resolver
//!
//! [`AlertScope::for_request`] resolves table access (`GOV-7` "Only these"),
//! tenant reach (`SEC-20`), table claims, metrics / SQL sources, dashboard and
//! chart visibility (`GOV-17`), connector tenant membership (`SRC-7`), and
//! authored pipeline tenant ownership in one batched pass per request. Every
//! unresolvable dependency fails closed (`false`).

use std::collections::{HashMap, HashSet};

use axum::http::HeaderMap;
use lakehouse_alerts::{AlertKind, AlertRule};
use lakehouse_auth::Principal;
use lakehouse_bi::fields::SourceKind;
use lakehouse_bi::metrics::MetricDef;
use lakehouse_bi::sources::SqlSource;
use lakehouse_bi::store::{self as bi_store, DEFAULT_BOARD_ID};
use lakehouse_core::ApiError;
use lakehouse_store::overview::AlertItem;
use lakehouse_store::pipelines::{PipelineFilter, list_pipelines};
use sqlparser::dialect::ClickHouseDialect;
use uuid::Uuid;

use crate::routes::catalog::is_unrestricted;
use crate::routes::dashboard_access::viewer_for;
use crate::routes::query::{TenantReach, reachable_names, resolve_reach};
use crate::sql_rewrite::{canonicalize, referenced_tables};
use crate::state::AppState;
use crate::table_access::{TableAccess, for_principal};
use crate::upstream_error;

/// Whether `principal` owns `rule` (`rule.owner_id` matches the principal's
/// UUID). Returns `false` when there is no principal or the rule has no owner.
#[must_use]
pub(crate) fn is_owner(principal: Option<&Principal>, rule: &AlertRule) -> bool {
    let Some(principal) = principal else {
        return false;
    };
    let me = principal.id.uuid().to_string();
    rule.owner_id.as_deref() == Some(me.as_str())
}

/// `SEC-91` (amending `DEC-16`): whether `principal` may see `rule`'s
/// webhook/email target, see observed numeric values in its incidents, or
/// test-run it.
///
/// True **only** for the rule's owner or a Platform Admin (`*:*`). Holding
/// `alert:write` alone is deliberately **not** sufficient.
#[must_use]
pub(crate) fn is_owner_or_admin(principal: Option<&Principal>, rule: &AlertRule) -> bool {
    let Some(principal) = principal else {
        return false;
    };
    is_unrestricted(principal) || is_owner(Some(principal), rule)
}

/// Result of loading authored pipeline tenant ownership for pipeline-rule
/// visibility (`SEC-91 review fix`, BLOCKER B2).
///
/// Distinguishes "no Postgres pool configured / no specific pipeline rules"
/// from a database lookup error so [`AlertScope::can_see_pipeline_rule`] never
/// fails open and treats another tenant's authored pipeline as a shared
/// `Dagster` job when Postgres errors.
#[derive(Debug)]
enum AuthoredPipelinesIndex {
    /// Authored pipelines were loaded from Postgres (`pipeline_id -> tenant_id`).
    Loaded(HashMap<String, Option<Uuid>>),
    /// Postgres is not configured (or no specific pipeline rules were present
    /// in the request), so no authored pipelines exist to distinguish.
    Absent,
    /// Postgres was configured and queried, but the lookup failed: fail closed
    /// for every specific (non-`*`) pipeline rule.
    LookupFailed,
}

/// Per-request visibility and redaction scope for alert rules and incidents.
#[derive(Debug)]
pub(crate) struct AlertScope {
    unrestricted: bool,
    caller_id: Option<String>,
    has_alert_write: bool,
    table_access: TableAccess,
    reach: TenantReach,
    /// Canonical lowercase `schema.table` keys reachable by `reach`.
    reachable_tables: HashSet<String>,
    /// Metric name -> [`MetricDef`]. `None` when not needed or fetch failed.
    metrics: Option<HashMap<String, MetricDef>>,
    /// SQL source id -> [`SqlSource`]. `None` when not needed or fetch failed.
    sql_sources: Option<HashMap<String, SqlSource>>,
    /// Dashboard ids visible to the caller via `GOV-17` + ACLs (`DEFAULT_BOARD_ID`
    /// represents the built-in Main dashboard). `None` when not resolved or failed.
    visible_boards: Option<HashSet<String>>,
    /// Chart ids visible to the caller via `GOV-17` + ACLs. `None` when not resolved.
    visible_charts: Option<HashSet<String>>,
    /// Connector ids belonging to the caller's tenants.
    own_connectors: HashSet<String>,
    /// Authored pipeline ids mapped to their tenant id (or absent / failed) so
    /// we can tell an authored pipeline from a shared `Dagster` job without
    /// failing open on Postgres errors (`SEC-91 review fix`, BLOCKER B2).
    authored_pipelines: AuthoredPipelinesIndex,
}

impl AlertScope {
    /// Fail-closed scope for an unauthenticated caller.
    #[must_use]
    pub(crate) fn closed() -> Self {
        Self {
            unrestricted: false,
            caller_id: None,
            has_alert_write: false,
            table_access: TableAccess::none(),
            reach: TenantReach::NoTenant,
            reachable_tables: HashSet::new(),
            metrics: None,
            sql_sources: None,
            visible_boards: None,
            visible_charts: None,
            own_connectors: HashSet::new(),
            authored_pipelines: AuthoredPipelinesIndex::LookupFailed,
        }
    }

    /// Unrestricted scope for a Platform Admin (`*:*`) — avoids any redundant
    /// dependency lookups.
    #[must_use]
    fn unrestricted_for(principal: &Principal) -> Self {
        Self {
            unrestricted: true,
            caller_id: Some(principal.id.uuid().to_string()),
            has_alert_write: true,
            table_access: TableAccess::All,
            reach: TenantReach::All,
            reachable_tables: HashSet::new(),
            metrics: None,
            sql_sources: None,
            visible_boards: None,
            visible_charts: None,
            own_connectors: HashSet::new(),
            authored_pipelines: AuthoredPipelinesIndex::Absent,
        }
    }

    /// Build the caller's [`AlertScope`] once for a request covering `rules`
    /// and any additional qualified table names (for example from unlinked
    /// seeded alert instances).
    ///
    /// # Errors
    ///
    /// Returns [`ApiError::NotFound`] when `X-Tenant` names a tenant the caller
    /// does not belong to, [`ApiError::Unavailable`] when tenant reach or
    /// connector/table claims cannot be read, or [`ApiError::Internal`] on a
    /// store failure while reading role table access.
    pub(crate) async fn for_request(
        state: &AppState,
        principal: Option<&Principal>,
        headers: &HeaderMap,
        rules: &[AlertRule],
        extra_tables: &[String],
    ) -> Result<Self, ApiError> {
        let Some(principal) = principal else {
            return Ok(Self::closed());
        };
        if is_unrestricted(principal) {
            return Ok(Self::unrestricted_for(principal));
        }

        let caller_id = principal.id.uuid().to_string();
        let has_alert_write = principal.has("alert:write");
        let table_access = for_principal(state.pg.as_deref(), principal)
            .await
            .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
        let reach = resolve_reach(state, principal, headers).await?;

        // 1. Resolve metrics and SQL sources once if any rule watches a metric.
        let (metrics, sql_sources) = load_metrics_and_sources(state, rules).await;

        // 2. Collect every canonical table dependency across rules + extra_tables
        //    and check tenant reach in a single batched lookup.
        let mut table_keys: Vec<String> = extra_tables
            .iter()
            .filter_map(|t| canonical_table_key(t))
            .collect();
        for rule in rules {
            collect_rule_tables(
                rule,
                metrics.as_ref(),
                sql_sources.as_ref(),
                &mut table_keys,
            );
        }
        table_keys.sort();
        table_keys.dedup();
        let reachable_tables = if table_keys.is_empty() {
            HashSet::new()
        } else {
            reachable_names(state, reach, &table_keys).await?
        };

        // 3. Resolve dashboard and chart visibility once (GOV-17 + ACLs) when
        //    any digest rule or non-owned chart rule is present.
        let has_digest = rules.iter().any(|r| r.kind == AlertKind::Digest);
        let has_other_chart = has_alert_write
            && rules
                .iter()
                .any(|r| r.chart.is_some() && r.owner_id.as_deref() != Some(caller_id.as_str()));
        let (visible_boards, visible_charts) = if has_digest || has_other_chart {
            load_dashboard_visibility(state, principal, rules, has_digest, has_other_chart).await
        } else {
            (None, None)
        };

        // 4. Resolve connector tenant membership once when any connector rule
        //    is present (SRC-7).
        let own_connectors = load_own_connectors(state, principal, rules).await?;

        // 5. Resolve authored pipeline tenant ownership once when any specific
        //    pipeline rule is present.
        let authored_pipelines = load_authored_pipelines(state, rules).await;

        Ok(Self {
            unrestricted: false,
            caller_id: Some(caller_id),
            has_alert_write,
            table_access,
            reach,
            reachable_tables,
            metrics,
            sql_sources,
            visible_boards,
            visible_charts,
            own_connectors,
            authored_pipelines,
        })
    }

    /// Whether the caller owns `rule`.
    #[must_use]
    pub(crate) fn is_owner(&self, rule: &AlertRule) -> bool {
        self.caller_id
            .as_deref()
            .is_some_and(|me| rule.owner_id.as_deref() == Some(me))
    }

    /// `SEC-91` question (b): whether the caller may see `rule`'s webhook or
    /// email `target`. True only for the rule owner or `*:*`.
    #[must_use]
    pub(crate) fn can_see_target(&self, rule: &AlertRule) -> bool {
        self.unrestricted || self.is_owner(rule)
    }

    /// `SEC-91` question (c): whether the caller may see observed metric/mart
    /// numeric values for `rule` (in incidents or test runs). True only for
    /// the rule owner or `*:*`.
    #[must_use]
    pub(crate) fn can_see_observed_value(&self, rule: &AlertRule) -> bool {
        self.unrestricted || self.is_owner(rule)
    }

    /// Whether the caller can reach the shared catalog (`TenantReach::All` or
    /// `owns_catalog == true`).
    #[must_use]
    fn catalog_reachable(&self) -> bool {
        matches!(
            self.reach,
            TenantReach::All
                | TenantReach::Tenant {
                    owns_catalog: true,
                    ..
                }
        )
    }

    /// Whether a canonical `schema.table` key is both allowed by `GOV-7` table
    /// access ("Only these") and reachable by the caller's `SEC-20` tenant
    /// reach.
    #[must_use]
    fn table_readable_and_reachable(&self, canonical_key: &str) -> bool {
        if !canonical_key.contains('.') {
            return false;
        }
        self.table_access.allows_key(canonical_key) && self.reachable_tables.contains(canonical_key)
    }

    /// `SEC-109` (`LH-EXTRA-12`, `LH-GOV-7-03`, `LH-BI-19-05`): whether `rule`
    /// may appear in a rule list or be read, updated, deleted or test-run by
    /// the caller.
    ///
    /// The caller must first be able to see the rule's data ([`Self::can_see_rule_data`]):
    /// the old `SEC-91` table/metadata reach. On top of that, `SEC-109` limits
    /// the rules themselves:
    ///
    /// - the rule's **owner** sees their own rule;
    /// - a **chart alert** is shared through its visible chart (the existing
    ///   `BI-19` rule: another `alert:write` holder who can view the chart);
    /// - a **digest** is shared through its visible dashboard (`GOV-17`);
    /// - a Platform Admin (`*:*`) sees every rule (handled in
    ///   [`Self::can_see_rule_data`]).
    ///
    /// Mart, metric, freshness, connector and pipeline rules are not shared
    /// through a table being in reach; a narrowed `alert:read` user must not
    /// receive another person's rule just because they can read the table it
    /// watches. Incidents keep `SEC-91`'s wider data visibility through
    /// [`Self::can_see_rule_for_incident`]; this strict rule visibility governs
    /// the rule surfaces and assistant alert tools.
    #[must_use]
    pub(crate) fn can_see_rule(&self, rule: &AlertRule) -> bool {
        if !self.can_see_rule_data(rule) {
            return false;
        }
        if self.unrestricted {
            return true;
        }
        if self.caller_id.is_none() {
            return false;
        }
        match rule.kind {
            // The dashboard itself is the sharing boundary for a digest.
            AlertKind::Digest => true,
            // A chart alert is shared only through a visible chart (checked in
            // `can_see_alert_rule`); a mart/metric alert belongs to its owner.
            AlertKind::Alert => {
                if rule.chart.as_deref().is_some_and(|c| !c.trim().is_empty()) {
                    true
                } else {
                    self.is_owner(rule)
                }
            }
            // Owned operational rules: no implicit team visibility from table
            // reach (`SEC-109`). Quality rules remain platform-admin only
            // (`DATA-14`, already refused by `can_see_rule_data`).
            AlertKind::Freshness
            | AlertKind::PipelineFailure
            | AlertKind::PipelineSlow
            | AlertKind::PipelineLate
            | AlertKind::PipelineVolumeDrop
            | AlertKind::PipelineBehindTarget
            | AlertKind::ConnectorFailure
            | AlertKind::ConnectorRepeatedFailure
            | AlertKind::ConnectorDisabled
            | AlertKind::ConnectorSchemaChange
            | AlertKind::ConnectorSuccess
            | AlertKind::ConnectorLag
            | AlertKind::UploadFailure => self.is_owner(rule),
            AlertKind::QualityIncident => false,
        }
    }

    /// `SEC-91` (`LH-EXTRA-12`): whether `rule`'s data is in the caller's
    /// reach (table access + tenant reach, dashboard/chart visibility,
    /// connector tenant membership, pipeline ownership). This is the
    /// pre-`SEC-109` visibility rule; incidents keep it through
    /// [`Self::can_see_rule_for_incident`] so an allowed table's incidents stay
    /// visible (redacted for non-owners) as `SEC-91` requires, while rule lists
    /// and management use the stricter [`Self::can_see_rule`].
    #[must_use]
    fn can_see_rule_data(&self, rule: &AlertRule) -> bool {
        if self.unrestricted {
            return true;
        }
        if self.caller_id.is_none() {
            return false;
        }
        if rule.kind.is_asset_scoped() {
            // `DATA-14`: quality incident rules are installation-wide; only
            // `*:*` (handled above) sees them.
            return false;
        }
        if rule.kind.is_connector_scoped() {
            if rule.kind == AlertKind::UploadFailure {
                return false;
            }
            return rule
                .connector
                .as_deref()
                .filter(|c| !c.is_empty() && *c != "*")
                .is_some_and(|c| self.own_connectors.contains(c));
        }

        match rule.kind {
            AlertKind::Alert => self.can_see_alert_rule(rule),
            AlertKind::Freshness => rule
                .mart
                .as_deref()
                .and_then(canonical_table_key)
                .is_some_and(|key| self.table_readable_and_reachable(&key)),
            AlertKind::Digest => self.can_see_digest_rule(rule),
            AlertKind::PipelineFailure
            | AlertKind::PipelineSlow
            | AlertKind::PipelineLate
            | AlertKind::PipelineVolumeDrop
            | AlertKind::PipelineBehindTarget => self.can_see_pipeline_rule(rule),
            AlertKind::ConnectorFailure
            | AlertKind::ConnectorRepeatedFailure
            | AlertKind::ConnectorDisabled
            | AlertKind::ConnectorSchemaChange
            | AlertKind::ConnectorSuccess
            | AlertKind::ConnectorLag
            | AlertKind::UploadFailure
            | AlertKind::QualityIncident => false,
        }
    }

    fn can_see_alert_rule(&self, rule: &AlertRule) -> bool {
        // Chart alert: owner always sees their own chart alert (`BI-19` C);
        // another `alert:write` user sees it only if they can view the chart
        // under `GOV-17` + ACLs and reach the catalog.
        if let Some(chart_id) = rule.chart.as_deref().filter(|c| !c.trim().is_empty()) {
            if self.is_owner(rule) {
                return true;
            }
            return self.has_alert_write
                && self.catalog_reachable()
                && self
                    .visible_charts
                    .as_ref()
                    .is_some_and(|charts| charts.contains(chart_id));
        }

        // Metric alert: resolve metric -> mart or SQL source tables; fail
        // closed if the metric or source cannot be resolved.
        if let Some(metric_name) = rule.metric.as_deref().filter(|m| !m.trim().is_empty()) {
            let Some(metric) = self.metrics.as_ref().and_then(|map| map.get(metric_name)) else {
                return false;
            };
            return match metric.source_kind {
                SourceKind::Mart => mart_table_key(&metric.source_id)
                    .is_some_and(|key| self.table_readable_and_reachable(&key)),
                SourceKind::SqlSource => {
                    let Some(source) = self
                        .sql_sources
                        .as_ref()
                        .and_then(|map| map.get(&metric.source_id))
                    else {
                        return false;
                    };
                    let Some(tables) = referenced_tables(&source.sql, &ClickHouseDialect {}) else {
                        return false;
                    };
                    !tables.is_empty()
                        && tables
                            .iter()
                            .all(|table| self.table_readable_and_reachable(table))
                }
            };
        }

        // Mart alert: `serving.<mart>` must be readable AND tenant-reachable.
        rule.mart
            .as_deref()
            .and_then(mart_table_key)
            .is_some_and(|key| self.table_readable_and_reachable(&key))
    }

    fn can_see_digest_rule(&self, rule: &AlertRule) -> bool {
        if !self.catalog_reachable() {
            return false;
        }
        let board_id = rule
            .board
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .unwrap_or(DEFAULT_BOARD_ID);
        self.visible_boards
            .as_ref()
            .is_some_and(|boards| boards.contains(board_id))
    }

    fn can_see_pipeline_rule(&self, rule: &AlertRule) -> bool {
        let Some(pipeline) = rule
            .pipeline
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        else {
            return false;
        };
        if pipeline == "*" {
            return self.catalog_reachable();
        }
        // `SEC-91 review fix` (BLOCKER B2): fail closed on a Postgres lookup
        // error instead of falling through to the shared `Dagster` job branch,
        // which would expose another tenant's authored pipeline rules and
        // incidents to any catalog-tenant member.
        match &self.authored_pipelines {
            AuthoredPipelinesIndex::LookupFailed => false,
            AuthoredPipelinesIndex::Loaded(authored) => {
                if let Some(owner_tenant) = authored.get(pipeline) {
                    match self.reach {
                        TenantReach::All => true,
                        TenantReach::NoTenant => false,
                        TenantReach::Tenant {
                            tenant_id,
                            owns_catalog,
                        } => match owner_tenant {
                            Some(t) => *t == tenant_id,
                            None => owns_catalog,
                        },
                    }
                } else {
                    // Not an authored pipeline -> shared `Dagster` job, gated
                    // like the shared catalog (`routes::pipelines`).
                    self.catalog_reachable()
                }
            }
            AuthoredPipelinesIndex::Absent => {
                // Postgres pool absent: no authored pipelines exist, so any
                // specific pipeline name is a shared `Dagster` job.
                self.catalog_reachable()
            }
        }
    }

    /// `SEC-91` (`LH-EXTRA-12`): the data-reach visibility incidents and
    /// notifications keep after `SEC-109` narrowed rule lists. A rule-backed
    /// incident is still visible when the caller can reach the rule's data
    /// (observed values redacted by [`Self::sanitize_incident`]); the rule
    /// itself is not listed or manageable unless [`Self::can_see_rule`] holds.
    #[must_use]
    pub(crate) fn can_see_rule_for_incident(&self, rule: &AlertRule) -> bool {
        self.can_see_rule_data(rule)
    }

    /// `SEC-91`: whether an `alert_instance` row (`GET /api/overview/alerts`,
    /// `GET /api/notifications`, and ack/resolve/silence) is visible to this
    /// caller.
    ///
    /// - When `item.rule_id` is `Some(id)`: look up the rule in `rules`; if
    ///   missing or `!can_see_rule_for_incident(rule)`, hide it (fail closed).
    /// - When `item.rule_id` is `None` (seeded demo rows from `0012` or legacy
    ///   unlinked rows): if `item.affected` names a qualified `schema.table`
    ///   (e.g. `serving.mart_customer_segment` or `rt.orders_flow_mv`), require
    ///   both table access and tenant reach; otherwise require catalog reach.
    #[must_use]
    pub(crate) fn can_see_incident(
        &self,
        item: &AlertItem,
        rules: &HashMap<&str, &AlertRule>,
    ) -> bool {
        if self.unrestricted {
            return true;
        }
        if self.caller_id.is_none() {
            return false;
        }
        if let Some(rule_id) = item.rule_id.as_deref() {
            return rules
                .get(rule_id)
                .is_some_and(|rule| self.can_see_rule_for_incident(rule));
        }
        if let Some(table_key) = incident_affected_table_key(&item.affected) {
            return self.table_readable_and_reachable(&table_key);
        }
        self.catalog_reachable()
    }

    /// `SEC-91`: strip observed numeric values from a rule-backed incident's
    /// `detail` when `!can_see_observed_value(rule)` by rebuilding `detail`
    /// strictly from the rule's own metadata (same pattern as chart alerts).
    #[must_use]
    pub(crate) fn sanitize_incident(
        &self,
        mut item: AlertItem,
        rules: &HashMap<&str, &AlertRule>,
    ) -> AlertItem {
        if self.unrestricted {
            return item;
        }
        if let Some(rule_id) = item.rule_id.as_deref()
            && let Some(rule) = rules.get(rule_id)
            && !self.can_see_observed_value(rule)
        {
            item.detail = redacted_detail(rule);
        }
        item
    }
}

/// Rebuild an incident's `detail` purely from `rule`'s configuration metadata,
/// with **no** observed numeric values (`SEC-91` / `LH-EXTRA-12`).
#[must_use]
pub(crate) fn redacted_detail(rule: &AlertRule) -> String {
    match rule.kind {
        AlertKind::Freshness => format!(
            "{} is stale — value hidden",
            rule.mart.as_deref().unwrap_or("")
        ),
        AlertKind::Alert if rule.chart.is_some() => format!(
            "chart alert: the chart is {} its line",
            match rule.condition.as_deref() {
                Some("below") => "below",
                Some("any_rows") => "returning rows against",
                _ => "above",
            }
        ),
        AlertKind::Alert if rule.metric.is_some() => format!(
            "metric {} {} {} — value hidden",
            rule.metric.as_deref().unwrap_or(""),
            rule.op.as_str(),
            rule.threshold
        ),
        AlertKind::Alert | AlertKind::Digest => format!(
            "{}({}) on {} {} {} — value hidden",
            rule.agg,
            rule.measure.as_deref().unwrap_or(""),
            rule.mart.as_deref().unwrap_or(""),
            rule.op.as_str(),
            rule.threshold
        ),
        AlertKind::PipelineFailure => "pipeline failure".to_owned(),
        AlertKind::PipelineSlow => "pipeline run exceeded its duration SLA".to_owned(),
        AlertKind::PipelineLate => {
            "pipeline is late (no successful run within the SLA window)".to_owned()
        }
        AlertKind::PipelineVolumeDrop => {
            "pipeline run processed fewer than half the median rows of prior runs".to_owned()
        }
        AlertKind::PipelineBehindTarget => "pipeline is behind its target lag".to_owned(),
        AlertKind::ConnectorFailure
        | AlertKind::ConnectorRepeatedFailure
        | AlertKind::ConnectorDisabled
        | AlertKind::ConnectorSchemaChange
        | AlertKind::ConnectorSuccess
        | AlertKind::ConnectorLag
        | AlertKind::UploadFailure => "connector or upload event".to_owned(),
        AlertKind::QualityIncident => "quality incident".to_owned(),
    }
}

/// Extract a canonical `schema.table` key from an incident's `affected` field
/// when it names a table (e.g. `serving.mart_customer_segment` or
/// `rt.orders_flow_mv`), and `None` when it names a pipeline, agent, or tenant.
#[must_use]
pub(crate) fn incident_affected_table_key(affected: &str) -> Option<String> {
    let trimmed = affected.trim();
    if trimmed.is_empty()
        || !trimmed.contains('.')
        || trimmed.contains(char::is_whitespace)
        || trimmed.contains(':')
    {
        return None;
    }
    canonical_table_key(trimmed)
}

/// Canonicalize a mart name (`mart_x` or `serving.mart_x`) to `serving.mart_x`.
fn mart_table_key(mart: &str) -> Option<String> {
    let trimmed = mart.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('.') {
        canonical_table_key(trimmed)
    } else {
        let key = canonicalize(&["serving".to_owned(), trimmed.to_owned()]);
        key.contains('.').then_some(key)
    }
}

/// Canonicalize an already-qualified `schema.table` (or `catalog.schema.table`)
/// into lowercase `schema.table`. Returns `None` for bare names or empty parts.
fn canonical_table_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.contains('.') {
        return None;
    }
    let parts: Vec<String> = trimmed.split('.').map(|p| p.trim().to_owned()).collect();
    if parts.len() < 2 || parts.iter().any(String::is_empty) {
        return None;
    }
    let key = canonicalize(&parts);
    key.contains('.').then_some(key)
}

/// Collect canonical table keys needed to decide `can_see_rule` for `rule`.
fn collect_rule_tables(
    rule: &AlertRule,
    metrics: Option<&HashMap<String, MetricDef>>,
    sql_sources: Option<&HashMap<String, SqlSource>>,
    out: &mut Vec<String>,
) {
    match rule.kind {
        AlertKind::Alert => {
            if rule.chart.as_deref().is_some_and(|c| !c.trim().is_empty()) {
                return;
            }
            if let Some(metric_name) = rule.metric.as_deref().filter(|m| !m.trim().is_empty()) {
                let Some(metric) = metrics.and_then(|map| map.get(metric_name)) else {
                    return;
                };
                match metric.source_kind {
                    SourceKind::Mart => {
                        if let Some(key) = mart_table_key(&metric.source_id) {
                            out.push(key);
                        }
                    }
                    SourceKind::SqlSource => {
                        if let Some(source) = sql_sources.and_then(|map| map.get(&metric.source_id))
                            && let Some(tables) =
                                referenced_tables(&source.sql, &ClickHouseDialect {})
                        {
                            out.extend(tables);
                        }
                    }
                }
            } else if let Some(key) = rule.mart.as_deref().and_then(mart_table_key) {
                out.push(key);
            }
        }
        AlertKind::Freshness => {
            if let Some(key) = rule.mart.as_deref().and_then(canonical_table_key) {
                out.push(key);
            }
        }
        _ => {}
    }
}

/// Load metric and SQL-source catalogs once per request when any alert rule
/// watches a metric. Any read failure degrades to `None` (fail-closed: metric
/// rules hidden).
async fn load_metrics_and_sources(
    state: &AppState,
    rules: &[AlertRule],
) -> (
    Option<HashMap<String, MetricDef>>,
    Option<HashMap<String, SqlSource>>,
) {
    let has_metric_rules = rules
        .iter()
        .any(|r| r.kind == AlertKind::Alert && r.chart.is_none() && r.metric.is_some());
    let metrics = if has_metric_rules {
        match lakehouse_bi::metrics::list_metrics(&state.clickhouse).await {
            Ok(list) => Some(
                list.into_iter()
                    .map(|m| (m.name.clone(), m))
                    .collect::<HashMap<_, _>>(),
            ),
            Err(err) => {
                tracing::warn!(%err, "alert_scope: metrics could not be read; hiding metric rules");
                None
            }
        }
    } else {
        None
    };

    let needs_sql_sources = metrics.as_ref().is_some_and(|map| {
        rules.iter().any(|r| {
            r.kind == AlertKind::Alert
                && r.chart.is_none()
                && r.metric
                    .as_deref()
                    .and_then(|name| map.get(name))
                    .is_some_and(|m| m.source_kind == SourceKind::SqlSource)
        })
    });
    let sql_sources = if needs_sql_sources {
        match lakehouse_bi::sources::list_sources(&state.clickhouse).await {
            Ok(list) => Some(
                list.into_iter()
                    .map(|s| (s.id.clone(), s))
                    .collect::<HashMap<_, _>>(),
            ),
            Err(err) => {
                tracing::warn!(%err, "alert_scope: SQL sources could not be read; hiding SQL-source metric rules");
                None
            }
        }
    } else {
        None
    };

    (metrics, sql_sources)
}

/// Load visible board ids and chart ids for `principal` via `GOV-17`
/// (`viewer_for`). A `PermissionDenied` from `viewer_for` means the caller has
/// neither `dashboard:read` nor any board grant, so they see zero dashboards
/// and zero non-owned charts (never an error on `/api/alerts`).
async fn load_dashboard_visibility(
    state: &AppState,
    principal: &Principal,
    rules: &[AlertRule],
    need_boards: bool,
    need_charts: bool,
) -> (Option<HashSet<String>>, Option<HashSet<String>>) {
    let viewer = match viewer_for(state, principal).await {
        Ok(viewer) => viewer,
        Err(ApiError::PermissionDenied(_)) => {
            return (
                need_boards.then(HashSet::new),
                need_charts.then(HashSet::new),
            );
        }
        Err(err) => {
            tracing::warn!(%err, "alert_scope: dashboard visibility could not be resolved");
            return (None, None);
        }
    };

    let visible_boards = if need_boards {
        match bi_store::list_boards(&state.clickhouse, &viewer).await {
            Ok(boards) => {
                let mut set: HashSet<String> = boards.into_iter().map(|b| b.id).collect();
                let wants_default = rules.iter().any(|r| {
                    r.kind == AlertKind::Digest
                        && r.board
                            .as_deref()
                            .map(str::trim)
                            .is_none_or(|b| b.is_empty() || b == DEFAULT_BOARD_ID)
                });
                if wants_default
                    && let Ok(Some(builtin)) =
                        bi_store::get_board(&state.clickhouse, DEFAULT_BOARD_ID, &viewer).await
                {
                    set.insert(builtin.id);
                }
                Some(set)
            }
            Err(err) => {
                tracing::warn!(%err, "alert_scope: boards could not be listed; hiding digest rules");
                None
            }
        }
    } else {
        None
    };

    let visible_charts = if need_charts {
        match bi_store::list_stored_charts(&state.clickhouse, &viewer).await {
            Ok(charts) => Some(charts.into_iter().map(|c| c.spec.id).collect()),
            Err(err) => {
                tracing::warn!(%err, "alert_scope: charts could not be listed; hiding non-owned chart rules");
                None
            }
        }
    } else {
        None
    };

    (visible_boards, visible_charts)
}

/// Load connector ids belonging to `principal`'s tenants in one query (`SRC-7`).
async fn load_own_connectors(
    state: &AppState,
    principal: &Principal,
    rules: &[AlertRule],
) -> Result<HashSet<String>, ApiError> {
    let mut ids: Vec<String> = rules
        .iter()
        .filter(|rule| rule.kind.is_connector_scoped() && rule.kind != AlertKind::UploadFailure)
        .filter_map(|rule| rule.connector.clone())
        .filter(|connector| !connector.is_empty() && connector != "*")
        .collect();
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let pool = state
        .pg
        .as_deref()
        .ok_or_else(|| ApiError::Unavailable("connector store unavailable".to_owned()))?;
    let own =
        lakehouse_store::connectors::connector_ids_in_tenants(pool, &ids, &principal.tenant_ids)
            .await?;
    Ok(own.into_iter().collect())
}

/// Load authored pipeline ids -> tenant ids when any specific pipeline rule is
/// present so an authored pipeline rule can be matched against the caller's
/// tenant. Returns [`AuthoredPipelinesIndex::Absent`] when Postgres is absent
/// or no specific pipeline rule exists, and
/// [`AuthoredPipelinesIndex::LookupFailed`] on a Postgres error so callers fail
/// closed (`SEC-91 review fix`, BLOCKER B2).
async fn load_authored_pipelines(state: &AppState, rules: &[AlertRule]) -> AuthoredPipelinesIndex {
    let has_specific_pipeline = rules.iter().any(|r| {
        matches!(
            r.kind,
            AlertKind::PipelineFailure
                | AlertKind::PipelineSlow
                | AlertKind::PipelineLate
                | AlertKind::PipelineVolumeDrop
                | AlertKind::PipelineBehindTarget
        ) && r
            .pipeline
            .as_deref()
            .map(str::trim)
            .is_some_and(|p| !p.is_empty() && p != "*")
    });
    if !has_specific_pipeline {
        return AuthoredPipelinesIndex::Absent;
    }
    let Some(pool) = state.pg.as_deref() else {
        return AuthoredPipelinesIndex::Absent;
    };
    let filter = PipelineFilter {
        tenant_id: None,
        all_tenants: true,
    };
    match list_pipelines(pool, &filter).await {
        Ok(list) => {
            AuthoredPipelinesIndex::Loaded(list.into_iter().map(|p| (p.id, p.tenant_id)).collect())
        }
        Err(err) => {
            tracing::warn!(
                %err,
                "alert_scope: authored pipelines could not be listed; hiding specific pipeline rules"
            );
            AuthoredPipelinesIndex::LookupFailed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lakehouse_alerts::{AlertChannel, AlertOp};
    use lakehouse_auth::{PermissionSet, PrincipalId};

    fn make_principal(perms: &str, id: u128) -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::from_u128(id)),
            tenant_ids: Vec::new(),
            display_name: "Test".to_owned(),
            permissions: PermissionSet::parse(perms),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    fn mart_rule(owner: Option<&str>) -> AlertRule {
        AlertRule {
            id: "al_1".to_owned(),
            name: "Orders".to_owned(),
            kind: AlertKind::Alert,
            mart: Some("mart_orders".to_owned()),
            measure: Some("orders".to_owned()),
            agg: "sum".to_owned(),
            op: AlertOp::Gt,
            threshold: 100.0,
            board: None,
            channel: AlertChannel::Webhook,
            target: "https://hooks.example.com/secret".to_owned(),
            enabled: true,
            created_at: None,
            severity: Some("high".to_owned()),
            pipeline: None,
            metric: None,
            connector: None,
            asset: None,
            chart: None,
            series: None,
            filters: Vec::new(),
            condition: None,
            owner_id: owner.map(str::to_owned),
            schedule: None,
            time_zone: None,
        }
    }

    fn pipeline_rule(pipeline: &str) -> AlertRule {
        let mut rule = mart_rule(Some(&Uuid::from_u128(1).to_string()));
        rule.id = format!("al_pipe_{pipeline}");
        rule.kind = AlertKind::PipelineFailure;
        rule.mart = None;
        rule.measure = None;
        rule.pipeline = Some(pipeline.to_owned());
        rule
    }

    fn catalog_member_scope(
        tenant_id: Uuid,
        authored_pipelines: AuthoredPipelinesIndex,
    ) -> AlertScope {
        AlertScope {
            unrestricted: false,
            caller_id: Some(Uuid::from_u128(1).to_string()),
            has_alert_write: true,
            table_access: TableAccess::All,
            reach: TenantReach::Tenant {
                tenant_id,
                owns_catalog: true,
            },
            reachable_tables: HashSet::new(),
            metrics: None,
            sql_sources: None,
            visible_boards: None,
            visible_charts: None,
            own_connectors: HashSet::new(),
            authored_pipelines,
        }
    }

    /// A narrowed non-admin scope whose data reach includes `mart_orders`, a
    /// connector, the default board and chart `c1`.
    fn full_data_reach_scope() -> AlertScope {
        AlertScope {
            unrestricted: false,
            caller_id: Some(Uuid::from_u128(1).to_string()),
            has_alert_write: true,
            table_access: TableAccess::All,
            reach: TenantReach::All,
            reachable_tables: HashSet::from(["serving.mart_orders".to_owned()]),
            metrics: None,
            sql_sources: None,
            visible_boards: Some(HashSet::from([DEFAULT_BOARD_ID.to_owned()])),
            visible_charts: Some(HashSet::from(["c1".to_owned()])),
            own_connectors: HashSet::from(["conn-1".to_owned()]),
            authored_pipelines: AuthoredPipelinesIndex::Absent,
        }
    }

    #[test]
    fn only_owner_or_platform_admin_sees_target() {
        let owner = make_principal("alert:read", 1);
        let other_writer = make_principal("alert:read, alert:write", 2);
        let admin = make_principal("*:*", 3);
        let rule = mart_rule(Some(&owner.id.uuid().to_string()));

        assert!(is_owner_or_admin(Some(&owner), &rule));
        assert!(is_owner_or_admin(Some(&admin), &rule));
        assert!(!is_owner_or_admin(Some(&other_writer), &rule));
        assert!(!is_owner_or_admin(None, &rule));
    }

    #[test]
    fn redacted_detail_omits_observed_numeric_values() {
        let rule = mart_rule(None);
        let detail = redacted_detail(&rule);
        assert_eq!(detail, "sum(orders) on mart_orders > 100 — value hidden");
        assert!(!detail.contains("observed"));
    }

    #[test]
    fn incident_affected_table_key_parses_only_table_names() {
        assert_eq!(
            incident_affected_table_key("serving.mart_customer_segment").as_deref(),
            Some("serving.mart_customer_segment")
        );
        assert_eq!(
            incident_affected_table_key("rt.orders_flow_mv").as_deref(),
            Some("rt.orders_flow_mv")
        );
        assert_eq!(incident_affected_table_key("tenant: meridian-group"), None);
        assert_eq!(incident_affected_table_key("erp_inventory_sync"), None);
        assert_eq!(incident_affected_table_key("inventory-copilot"), None);
    }

    /// `SEC-91 review fix` (BLOCKER B2): when the authored-pipeline DB lookup
    /// fails, `can_see_pipeline_rule` fails closed and hides non-`*` pipeline
    /// rules even for a catalog-tenant member, while still allowing wildcard
    /// `*` rules.
    #[test]
    fn pipeline_lookup_failure_fails_closed_for_specific_rules() {
        let tenant_a = Uuid::from_u128(10);
        let tenant_b = Uuid::from_u128(20);
        let tenant_b_pipe = pipeline_rule("tenant_b_authored");
        let shared_dagster_job = pipeline_rule("shared_dagster_job");
        let wildcard = pipeline_rule("*");

        // LookupFailed: hide every specific pipeline rule even though the
        // caller owns the catalog; only wildcard `*` remains visible.
        let failed_scope = catalog_member_scope(tenant_a, AuthoredPipelinesIndex::LookupFailed);
        assert!(!failed_scope.can_see_pipeline_rule(&tenant_b_pipe));
        assert!(!failed_scope.can_see_rule(&tenant_b_pipe));
        assert!(!failed_scope.can_see_pipeline_rule(&shared_dagster_job));
        assert!(failed_scope.can_see_pipeline_rule(&wildcard));
        assert!(failed_scope.can_see_rule(&wildcard));

        // Loaded: tenant B's authored pipeline is hidden from tenant A, while a
        // shared Dagster job not in the authored index remains visible.
        let loaded_scope = catalog_member_scope(
            tenant_a,
            AuthoredPipelinesIndex::Loaded(HashMap::from([(
                "tenant_b_authored".to_owned(),
                Some(tenant_b),
            )])),
        );
        assert!(!loaded_scope.can_see_pipeline_rule(&tenant_b_pipe));
        assert!(loaded_scope.can_see_pipeline_rule(&shared_dagster_job));
        assert!(loaded_scope.can_see_pipeline_rule(&wildcard));

        // Absent (no Postgres pool): no authored pipelines exist, so catalog
        // members can see shared Dagster jobs.
        let absent_scope = catalog_member_scope(tenant_a, AuthoredPipelinesIndex::Absent);
        assert!(absent_scope.can_see_pipeline_rule(&shared_dagster_job));
        assert!(absent_scope.can_see_pipeline_rule(&wildcard));
    }

    /// `SEC-109`: holding table reach (or connector membership) is not enough
    /// to list another person's rule. A narrowed non-owner sees only shared
    /// chart alerts and digests (targets still hidden); owners see their own
    /// rules and `*:*` sees every rule.
    #[test]
    fn narrowed_non_owner_sees_only_own_shared_owner_and_admin_rules() {
        let other = Uuid::from_u128(2).to_string();
        let me = Uuid::from_u128(1).to_string();
        let scope = full_data_reach_scope();

        let mart_other = mart_rule(Some(&other));
        let mart_mine = mart_rule(Some(&me));
        assert!(!scope.can_see_rule(&mart_other));
        assert!(scope.can_see_rule_for_incident(&mart_other));
        assert!(scope.can_see_rule(&mart_mine));

        let mut connector = mart_rule(Some(&other));
        connector.kind = AlertKind::ConnectorFailure;
        connector.mart = None;
        connector.measure = None;
        connector.connector = Some("conn-1".to_owned());
        assert!(!scope.can_see_rule(&connector));
        connector.owner_id = Some(me);
        assert!(scope.can_see_rule(&connector));

        let pipeline_other = {
            let mut rule = pipeline_rule("*");
            rule.owner_id = Some(other.clone());
            rule
        };
        assert!(!scope.can_see_rule(&pipeline_other));
        let pipeline_mine = pipeline_rule("*");
        assert!(scope.can_see_rule(&pipeline_mine));

        let mut quality = mart_rule(Some(&other));
        quality.kind = AlertKind::QualityIncident;
        quality.mart = None;
        quality.asset = Some("*".to_owned());
        assert!(!scope.can_see_rule(&quality));

        // Shared through a visible chart / dashboard: listed, target hidden.
        let mut chart = mart_rule(Some(&other));
        chart.chart = Some("c1".to_owned());
        assert!(scope.can_see_rule(&chart));
        assert!(!scope.can_see_target(&chart));
        let mut digest = mart_rule(Some(&other));
        digest.kind = AlertKind::Digest;
        digest.mart = None;
        digest.measure = None;
        assert!(scope.can_see_rule(&digest));
        assert!(!scope.can_see_target(&digest));

        let admin = AlertScope::unrestricted_for(&make_principal("*:*", 3));
        for rule in [
            &mart_other,
            &connector,
            &pipeline_other,
            &quality,
            &chart,
            &digest,
        ] {
            assert!(admin.can_see_rule(rule), "{rule:?}");
        }
    }
}
