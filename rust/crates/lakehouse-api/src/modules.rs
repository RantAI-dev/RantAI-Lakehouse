//! The installation-wide module switch (`ADM-5`, decisions D1, D2, D6, D9).
//!
//! One table owns which feature modules can be switched off, which API paths
//! belong to each module, and which assistant tools belong to each module.
//! The console reads the resulting keys from `GET /api/auth/me` and keeps no
//! copy of these rules (feature page decision 4, plan D9).
//!
//! # What can be switched off
//!
//! The twelve keys are the signed D2 set: `assistant`, `dashboards`,
//! `reports`, `embed`, `query_studio`, `pipelines`, `uploads`, `governance`,
//! `lineage`, `alerts`, `gold_exports`, `intelligence`. Home, Data Explorer
//! and the catalog, Sources, Administration, Monitoring health and the audit
//! trail are core and have no [`Module`] variant, so they can never be gated.
//!
//! # The path map and the shared-prefix rule (D10)
//!
//! Every path below is checked against the console clients before it is
//! gated. A prefix a module that stays on also calls is NOT gated in the API:
//!
//! - `/api/query` is shared by dashboards, the assistant and Query Studio, so
//!   `query_studio` has no API prefix; the console hides its page only.
//! - `/api/catalog`, `/api/health`, `/api/auth`, `/api/identity`,
//!   `/api/settings`, `/api/connectors` (Sources), `/api/storage`,
//!   `/api/lakehouse`, `/api/iceberg`, `/api/usage`, `/api/notifications`,
//!   `/api/home`, `/api/semantic`, `/api/render` and `/api/branding` are core
//!   and never gated.
//! - Under `/api/governance`, audit (`/api/governance/audit*`), maintenance
//!   (`/api/governance/maintenance*`), replication
//!   (`/api/governance/replication*`) and connector ingest history
//!   (`/api/governance/ingest-runs*`) are core Monitoring/Sources reads and
//!   stay on. The governance module owns `policies`, `tag-keys`,
//!   `classification`, `quality` (the data-quality pages), `sla`,
//!   `row-filter-grammar` and `residency`.
//! - `/api/overview*` (including the overview alert state changes) and
//!   `/api/ops*` are core Monitoring and never gated.
//! - `/api/dashboard/charts/{id}/lineage` is a lineage route nested under the
//!   dashboard prefix for historical reasons, so it maps to `lineage`, not
//!   `dashboards`.
//! - `/api/agents/approvals*` is the human approval queue shared with access
//!   requests and destructive assistant tools, so it belongs to `governance`
//!   (D9). The rest of `/api/agents*` is `intelligence`.
//! - `/api/dashboard` and `/api/maps` are `dashboards`; `/api/reports` and
//!   `/api/dashboard/reports*` are `reports`; `/api/embed`, `/api/public`,
//!   `/api/dashboard/public-link` and `/api/dashboard/embed-*` are `embed`.
//!   When `dashboards` is off, [`parse_disabled_modules`] expands the set to
//!   include `reports` and `embed` (D6).
//! - `ADM-5 Opus review fix (S2/S3)`: reports and embed also live under
//!   `/api/dashboard/`; they map to their own modules rather than
//!   `dashboards` so switching off `reports` alone gates both the report
//!   editor routes and scheduled reports, and switching off `embed` alone
//!   gates public links and embed settings while dashboards stay on.
//!
//! The gate itself reads the concrete request path, not the matched pattern,
//! because `/api/governance/{kind}` serves both gated kinds (`quality`,
//! `classification`) and core kinds (`audit`, `maintenance`, `replication`)
//! through one route pattern.

use std::fmt;
use std::str::FromStr;

/// Error returned when a value in `LAKEHOUSE_DISABLED_MODULES` is not one of
/// the twelve signed D2 module keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownModule(pub String);

impl fmt::Display for UnknownModule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown module {:?}; valid modules are: {}",
            self.0,
            Module::ALL.map(Module::as_str).join(", ")
        )
    }
}

impl std::error::Error for UnknownModule {}

/// One switchable module key (`ADM-5` D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Module {
    /// The AI assistant and its chat pages (`/api/ai*`).
    Assistant,
    /// Dashboards, charts, boards, maps and the BI definitions they use.
    Dashboards,
    /// Scheduled email reports (`/api/reports*`).
    Reports,
    /// Signed embeds and public dashboard links (`/api/embed*`,
    /// `/api/public*`).
    Embed,
    /// Query Studio (console-only; `/api/query` is shared and never gated).
    QueryStudio,
    /// Pipelines and runs (`/api/pipelines*`).
    Pipelines,
    /// File uploads (`/api/uploads*`).
    Uploads,
    /// Governance pages, quality, classification, tag keys and approvals.
    Governance,
    /// Data lineage graph and column lineage.
    Lineage,
    /// Alert rules and digests (`/api/alerts*`).
    Alerts,
    /// Gold exports (`/api/gold*`).
    GoldExports,
    /// Digital employees and their runs (`/api/agents*` minus approvals).
    Intelligence,
}

impl Module {
    /// Every switchable module key in the signed D2 order.
    pub const ALL: [Self; 12] = [
        Self::Assistant,
        Self::Dashboards,
        Self::Reports,
        Self::Embed,
        Self::QueryStudio,
        Self::Pipelines,
        Self::Uploads,
        Self::Governance,
        Self::Lineage,
        Self::Alerts,
        Self::GoldExports,
        Self::Intelligence,
    ];

    /// The canonical key as it appears in `.env`, `GET /api/auth/me` and the
    /// console (`query_studio`, `gold_exports`, …).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Assistant => "assistant",
            Self::Dashboards => "dashboards",
            Self::Reports => "reports",
            Self::Embed => "embed",
            Self::QueryStudio => "query_studio",
            Self::Pipelines => "pipelines",
            Self::Uploads => "uploads",
            Self::Governance => "governance",
            Self::Lineage => "lineage",
            Self::Alerts => "alerts",
            Self::GoldExports => "gold_exports",
            Self::Intelligence => "intelligence",
        }
    }
}

impl FromStr for Module {
    type Err = UnknownModule;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let key = raw.trim();
        match key {
            "assistant" => Ok(Self::Assistant),
            "dashboards" => Ok(Self::Dashboards),
            "reports" => Ok(Self::Reports),
            "embed" => Ok(Self::Embed),
            "query_studio" => Ok(Self::QueryStudio),
            "pipelines" => Ok(Self::Pipelines),
            "uploads" => Ok(Self::Uploads),
            "governance" => Ok(Self::Governance),
            "lineage" => Ok(Self::Lineage),
            "alerts" => Ok(Self::Alerts),
            "gold_exports" => Ok(Self::GoldExports),
            "intelligence" => Ok(Self::Intelligence),
            other => Err(UnknownModule(other.to_owned())),
        }
    }
}

/// The fixed D3 response body's `error` value for a switched-off route.
pub const MODULE_DISABLED_ERROR: &str = "module_disabled";

/// The fixed D3 sentence for a switched-off route and a refused tool.
pub const MODULE_DISABLED_MESSAGE: &str = "This feature is switched off on this installation.";

/// The fixed D3 refusal for a connector type switched off by the operator
/// (`ADM-5` D12).
pub const CONNECTOR_TYPE_SWITCHED_OFF_MESSAGE: &str =
    "This connector type is switched off on this installation.";

/// Parses `LAKEHOUSE_DISABLED_MODULES` (comma-separated keys) and applies
/// D6's expansion once.
///
/// Whitespace around a name is ignored, empty entries are skipped, and a
/// repeated name is kept once (first occurrence order). `dashboards` off also
/// switches off `reports` and `embed`, appended in the D2 order when not
/// already named. An unknown name returns [`UnknownModule`], which names the
/// bad value and lists every valid key — no bad value is silently ignored.
///
/// # Errors
///
/// Returns [`UnknownModule`] for the first name that is not one of
/// [`Module::ALL`].
pub fn parse_disabled_modules(raw: &str) -> Result<Vec<Module>, UnknownModule> {
    let mut modules = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let module: Module = trimmed.parse()?;
        if !modules.contains(&module) {
            modules.push(module);
        }
    }
    // `ADM-5` D6: dashboards, reports and embeds all show dashboards, so
    // switching dashboards off switches the other two off too. Config's
    // stored list carries the expansion so `/api/auth/me` tells the console
    // every key that is off.
    if modules.contains(&Module::Dashboards) {
        for implied in [Module::Reports, Module::Embed] {
            if !modules.contains(&implied) {
                modules.push(implied);
            }
        }
    }
    Ok(modules)
}

/// Parses `LAKEHOUSE_DISABLED_CONNECTOR_TYPES` (comma-separated exact
/// `connector_type.name` values).
///
/// Trimmed, empty entries skipped and duplicates removed in first-occurrence
/// order. The names are checked against the database at start-up
/// (`crate::validate_disabled_connector_types`), because only the table knows
/// the valid connector type names (D8).
#[must_use]
pub fn parse_disabled_connector_types(raw: &str) -> Vec<String> {
    let mut types = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if !trimmed.is_empty() && !types.iter().any(|existing| existing == trimmed) {
            types.push(trimmed.to_owned());
        }
    }
    types
}

/// Whether `module` is switched off by `disabled` (D2 plus D6's expansion).
///
/// Config expands `dashboards` to `reports` and `embed` at parse time, but
/// this also applies the implication so a caller holding a partial slice
/// (tests, a helper) can never accidentally leave an implied module on.
#[must_use]
pub fn is_disabled(disabled: &[Module], module: Module) -> bool {
    disabled.contains(&module)
        || (disabled.contains(&Module::Dashboards)
            && matches!(module, Module::Reports | Module::Embed))
}

/// Whether `path` is `prefix` itself or one of its child paths, at a path
/// boundary (`/api/pipelines` matches `/api/pipelines` and
/// `/api/pipelines/x`, never `/api/pipelines-extra`).
fn under(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode a raw URI path, returning `None` when the decoded bytes are
/// not UTF-8 (`ADM-5 Opus review fix (S6)`). Malformed `%` sequences are kept
/// literally so a bad request never panics.
fn percent_decode_path(raw: &str) -> Option<String> {
    if !raw.contains('%') {
        return Some(raw.to_owned());
    }
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).copied().and_then(hex_value),
                bytes.get(index + 2).copied().and_then(hex_value),
            )
        {
            decoded.push((high << 4) | low);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(decoded).ok()
}

/// The module that owns `path`, or `None` for a core/shared route that can
/// never be switched off.
///
/// `path` may be the concrete request path or a registered route pattern;
/// concrete paths are what the middleware passes, because the governance
/// `{kind}` route carries both gated and core kinds. See the module doc for
/// the full path table and the D10 shared-prefix decisions.
#[must_use]
pub fn module_for_path(path: &str) -> Option<Module> {
    let path = path.split('?').next().unwrap_or(path);
    // `ADM-5 Opus review fix (S6)`: `Request::uri().path()` keeps the raw
    // percent-encoding, so `/api/governance/qualit%79` would bypass the
    // plain-prefix match below while the route handler decodes the `{kind}`
    // segment to `quality`. Decode once before matching (the handler decodes
    // once too); malformed/invalid UTF-8 falls back to the raw path, which
    // still fails closed for unmatched routes.
    let decoded = percent_decode_path(path);
    let path = decoded.as_deref().unwrap_or(path);
    // Nested lineage route: must be checked before the `/api/dashboard`
    // prefix it sits under.
    if path.starts_with("/api/dashboard/charts/") && path.ends_with("/lineage") {
        return Some(Module::Lineage);
    }
    // `ADM-5 Opus review fix (S2)`: reports under the dashboard prefix belong
    // to the reports module, not dashboards (D6 still turns them off with
    // dashboards through is_disabled/parse expansion).
    if under(path, "/api/dashboard/reports") {
        return Some(Module::Reports);
    }
    // `ADM-5 Opus review fix (S3)`: public links and embed settings live
    // under `/api/dashboard` but belong to the embed module.
    if under(path, "/api/dashboard/public-link") || path.starts_with("/api/dashboard/embed-") {
        return Some(Module::Embed);
    }
    if under(path, "/api/ai") {
        return Some(Module::Assistant);
    }
    // D9 splits `/api/agents`: approvals are the governance approval queue;
    // employees, tools and runs are intelligence.
    if under(path, "/api/agents/approvals") {
        return Some(Module::Governance);
    }
    if under(path, "/api/agents") {
        return Some(Module::Intelligence);
    }
    if under(path, "/api/dashboard") || under(path, "/api/maps") {
        return Some(Module::Dashboards);
    }
    if under(path, "/api/reports") {
        return Some(Module::Reports);
    }
    if under(path, "/api/embed") || under(path, "/api/public") {
        return Some(Module::Embed);
    }
    if under(path, "/api/pipelines") {
        return Some(Module::Pipelines);
    }
    if under(path, "/api/uploads") {
        return Some(Module::Uploads);
    }
    if under(path, "/api/governance/lineage") {
        return Some(Module::Lineage);
    }
    if [
        "/api/governance/policies",
        "/api/governance/tag-keys",
        "/api/governance/classification",
        "/api/governance/quality",
        "/api/governance/sla",
        "/api/governance/row-filter-grammar",
        "/api/governance/residency",
    ]
    .iter()
    .any(|prefix| under(path, prefix))
    {
        return Some(Module::Governance);
    }
    if under(path, "/api/alerts") {
        return Some(Module::Alerts);
    }
    if under(path, "/api/gold") {
        return Some(Module::GoldExports);
    }
    None
}

/// The module every registered assistant tool belongs to, or `None` for a
/// tool that serves a core module which cannot be switched off.
///
/// One row per entry in `routes::ai::registry::TOOLS`; a unit test there fails
/// when a tool is added without a row or a row names a tool that no longer
/// exists (`ADM-5` D9, D13). Ordered as the registry orders its tools, only
/// for readability — lookups are by name.
#[rustfmt::skip]
pub const TOOL_MODULES: &[(&str, Option<Module>)] = &[
    // Core data / catalog / query tools: Data Explorer and query are core.
    ("run_sql", None),
    ("list_datasets", None),
    ("lakehouse_overview", None),
    ("describe_dataset", None),
    ("get_lineage", Some(Module::Lineage)),
    ("get_quality", Some(Module::Governance)),
    ("trigger_lakehouse_build", Some(Module::Pipelines)),
    ("get_build_status", Some(Module::Pipelines)),
    // Dashboard builder and BI definitions.
    ("describe_mart", Some(Module::Dashboards)),
    ("create_chart", Some(Module::Dashboards)),
    ("update_chart", Some(Module::Dashboards)),
    ("format_chart", Some(Module::Dashboards)),
    ("set_dashboard_theme", Some(Module::Dashboards)),
    ("set_cache_rule", Some(Module::Dashboards)),
    ("create_board", Some(Module::Dashboards)),
    ("list_boards", Some(Module::Dashboards)),
    ("suggest_dashboard", Some(Module::Dashboards)),
    ("list_charts", Some(Module::Dashboards)),
    ("list_sql_sources", Some(Module::Dashboards)),
    ("suggest_join", Some(Module::Dashboards)),
    ("get_query_limits", None),
    ("stop_query", None),
    ("delete_chart", Some(Module::Dashboards)),
    ("create_tab", Some(Module::Dashboards)),
    ("rename_tab", Some(Module::Dashboards)),
    ("move_charts_to_tab", Some(Module::Dashboards)),
    ("move_tab", Some(Module::Dashboards)),
    ("delete_tab", Some(Module::Dashboards)),
    ("list_formula_functions", Some(Module::Dashboards)),
    ("list_calculated_fields", Some(Module::Dashboards)),
    ("validate_formula", Some(Module::Dashboards)),
    ("create_calculated_field", Some(Module::Dashboards)),
    ("update_calculated_field", Some(Module::Dashboards)),
    ("delete_calculated_field", Some(Module::Dashboards)),
    ("rename_board", Some(Module::Dashboards)),
    ("delete_board", Some(Module::Dashboards)),
    ("undo_last_change", Some(Module::Dashboards)),
    ("arrange_board", Some(Module::Dashboards)),
    ("move_chart", Some(Module::Dashboards)),
    ("set_board_view_filters", Some(Module::Dashboards)),
    ("save_board_filters", Some(Module::Dashboards)),
    ("list_metrics", Some(Module::Dashboards)),
    ("describe_metric", Some(Module::Dashboards)),
    ("query_metric", Some(Module::Dashboards)),
    ("create_metric", Some(Module::Dashboards)),
    ("update_metric", Some(Module::Dashboards)),
    ("delete_metric", Some(Module::Dashboards)),
    ("create_value_group", Some(Module::Dashboards)),
    ("list_hierarchies", Some(Module::Dashboards)),
    ("create_hierarchy", Some(Module::Dashboards)),
    ("delete_hierarchy", Some(Module::Dashboards)),
    ("list_parameters", Some(Module::Dashboards)),
    ("create_parameter", Some(Module::Dashboards)),
    ("update_parameter", Some(Module::Dashboards)),
    ("delete_parameter", Some(Module::Dashboards)),
    // Alerts.
    ("list_alert_rules", Some(Module::Alerts)),
    ("create_alert_rule", Some(Module::Alerts)),
    ("update_alert_rule", Some(Module::Alerts)),
    ("delete_alert_rule", Some(Module::Alerts)),
    ("run_alert_rule", Some(Module::Alerts)),
    ("list_dashboard_comments", Some(Module::Dashboards)),
    // Connectors / Sources: core, not a switchable module (connector types
    // are switched by name instead, D12).
    ("list_connectors", None),
    ("create_connector", None),
    ("test_connector", None),
    ("delete_connector", None),
    // Pipelines.
    ("list_pipelines", Some(Module::Pipelines)),
    ("list_pipeline_runs", Some(Module::Pipelines)),
    ("get_pipeline_run_logs", Some(Module::Pipelines)),
    ("trigger_pipeline", Some(Module::Pipelines)),
    ("retry_pipeline_run", Some(Module::Pipelines)),
    ("pause_pipeline", Some(Module::Pipelines)),
    ("resume_pipeline", Some(Module::Pipelines)),
    ("cancel_pipeline_run", Some(Module::Pipelines)),
    // Query Studio.
    ("save_query", Some(Module::QueryStudio)),
    ("list_saved_queries", Some(Module::QueryStudio)),
    ("run_saved_query", Some(Module::QueryStudio)),
    // Core audit trail; governance pages and drafts.
    ("get_audit_history", None),
    ("list_classification_rules", Some(Module::Governance)),
    ("list_quality_rules", Some(Module::Governance)),
    ("list_quality_incidents", Some(Module::Governance)),
    ("get_cdc_health", None),
    ("get_maintenance_metrics", None),
    ("run_bronze_maintenance", None),
    ("list_workloads", None),
    ("kill_query", None),
    // Gold exports.
    ("export_gold_mart", Some(Module::GoldExports)),
    ("get_gold_export", Some(Module::GoldExports)),
    // Governance drafts.
    ("draft_policy", Some(Module::Governance)),
    ("draft_classification_rule", Some(Module::Governance)),
    ("draft_quality_rule", Some(Module::Governance)),
    // Connector ingest tools: Sources is core.
    ("get_ingest_spec", None),
    ("set_ingest_spec", None),
    ("discover_source", None),
    ("run_ingest", None),
    ("list_ingest_runs", None),
    ("rotate_connector_credential", None),
    // Authored pipelines.
    ("create_pipeline", Some(Module::Pipelines)),
    ("get_pipeline", Some(Module::Pipelines)),
    ("mark_pipeline_ready", Some(Module::Pipelines)),
    ("set_pipeline_target_lag", Some(Module::Pipelines)),
    // Iceberg table / operations: core Data Explorer and Monitoring.
    ("list_iceberg_tables", None),
    ("describe_iceberg_table", None),
    ("get_table_maintenance", None),
    ("set_table_maintenance", None),
    ("get_capacity", None),
    // Dashboard downloads and written reports.
    ("export_dashboard", Some(Module::Dashboards)),
    ("export_chart", Some(Module::Dashboards)),
    // Scheduled reports.
    ("create_report_subscription", Some(Module::Reports)),
    ("list_report_subscriptions", Some(Module::Reports)),
    ("find_report_recipients", Some(Module::Reports)),
    ("update_report_subscription", Some(Module::Reports)),
    ("delete_report_subscription", Some(Module::Reports)),
    // Assistant interaction and Query Studio SQL help.
    ("ask_user", Some(Module::Assistant)),
    ("propose_sql", Some(Module::QueryStudio)),
    // Maps, embeds and public links.
    ("list_maps", Some(Module::Dashboards)),
    ("enable_embed", Some(Module::Embed)),
    ("set_embed_filter_modes", Some(Module::Embed)),
    ("withdraw_embed_tokens", Some(Module::Embed)),
    ("get_embed_snippet", Some(Module::Embed)),
    ("create_public_link", Some(Module::Embed)),
    ("revoke_public_link", Some(Module::Embed)),
    ("list_dashboard_access", Some(Module::Dashboards)),
    // `ADM-5 Opus review fix (S2)`: report tools belong to reports, alongside
    // the scheduled-report subscription tools below.
    ("list_reports", Some(Module::Reports)),
    ("create_report", Some(Module::Reports)),
    ("update_report", Some(Module::Reports)),
    ("delete_report", Some(Module::Reports)),
    ("list_templates", Some(Module::Dashboards)),
    ("create_dashboard_from_template", Some(Module::Dashboards)),
    ("delete_template", Some(Module::Dashboards)),
];

/// The module of the assistant tool named `name`, or `None` when the tool
/// serves a core module or is not registered. The registry test uses
/// [`TOOL_MODULES`] to distinguish "core" from "missing".
#[must_use]
pub fn module_for_tool(name: &str) -> Option<Module> {
    TOOL_MODULES
        .iter()
        .find(|(tool, _)| *tool == name)
        .and_then(|(_, module)| *module)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn every_module_key_round_trips_and_is_listed_in_an_error() {
        for module in Module::ALL {
            let key = module.as_str();
            assert_eq!(key.parse::<Module>().unwrap(), module);
            assert!(key.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
        }
        let err = "pipelnes".parse::<Module>().unwrap_err();
        let message = err.to_string();
        assert!(message.contains("pipelnes"), "{message}");
        for module in Module::ALL {
            assert!(message.contains(module.as_str()), "{message}");
        }
    }

    #[test]
    fn disabled_modules_parse_empty_two_names_whitespace_and_duplicates() {
        assert_eq!(parse_disabled_modules("").unwrap(), Vec::<Module>::new());
        assert_eq!(
            parse_disabled_modules("pipelines,reports").unwrap(),
            vec![Module::Pipelines, Module::Reports]
        );
        assert_eq!(
            parse_disabled_modules(" pipelines , reports ").unwrap(),
            vec![Module::Pipelines, Module::Reports]
        );
        assert_eq!(
            parse_disabled_modules("pipelines,pipelines").unwrap(),
            vec![Module::Pipelines]
        );
    }

    #[test]
    fn a_mistyped_module_names_the_bad_value_and_the_valid_ones() {
        let err = parse_disabled_modules("pipelines,pipelnes").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("pipelnes"), "{message}");
        for module in Module::ALL {
            assert!(message.contains(module.as_str()), "{message}");
        }
    }

    #[test]
    fn dashboards_off_expands_to_reports_and_embed_once() {
        assert_eq!(
            parse_disabled_modules("dashboards").unwrap(),
            vec![Module::Dashboards, Module::Reports, Module::Embed]
        );
        assert_eq!(
            parse_disabled_modules("reports,dashboards,embed").unwrap(),
            vec![Module::Reports, Module::Dashboards, Module::Embed]
        );
    }

    #[test]
    fn connector_types_parse_trimmed_deduped_and_skipping_empty_entries() {
        assert_eq!(parse_disabled_connector_types(""), Vec::<String>::new());
        assert_eq!(
            parse_disabled_connector_types(" Kafka , MongoDB "),
            vec!["Kafka".to_owned(), "MongoDB".to_owned()]
        );
        assert_eq!(
            parse_disabled_connector_types("Kafka,Kafka,,MongoDB"),
            vec!["Kafka".to_owned(), "MongoDB".to_owned()]
        );
    }

    #[test]
    fn dashboards_off_also_disables_reports_and_embed_through_the_helper() {
        assert!(is_disabled(&[Module::Dashboards], Module::Dashboards));
        assert!(is_disabled(&[Module::Dashboards], Module::Reports));
        assert!(is_disabled(&[Module::Dashboards], Module::Embed));
        assert!(!is_disabled(&[Module::Dashboards], Module::Pipelines));
    }

    #[test]
    fn path_map_gates_each_module_and_never_gates_core_or_shared_paths() {
        let cases = [
            ("/api/ai/chat", Module::Assistant),
            ("/api/agents/employees", Module::Intelligence),
            ("/api/agents/approvals", Module::Governance),
            ("/api/agents/approvals/id/decide", Module::Governance),
            ("/api/dashboard", Module::Dashboards),
            ("/api/dashboard/boards", Module::Dashboards),
            ("/api/maps", Module::Dashboards),
            ("/api/reports/subscriptions", Module::Reports),
            ("/api/dashboard/reports", Module::Reports),
            ("/api/dashboard/reports/id/pdf", Module::Reports),
            ("/api/embed/data", Module::Embed),
            ("/api/public/dashboard/token", Module::Embed),
            ("/api/dashboard/public-link", Module::Embed),
            ("/api/dashboard/embed-info", Module::Embed),
            ("/api/dashboard/embed-settings", Module::Embed),
            ("/api/dashboard/embed-revoke", Module::Embed),
            ("/api/pipelines", Module::Pipelines),
            ("/api/pipelines/id/trigger", Module::Pipelines),
            ("/api/uploads", Module::Uploads),
            ("/api/governance/policies", Module::Governance),
            ("/api/governance/tag-keys", Module::Governance),
            ("/api/governance/classification", Module::Governance),
            ("/api/governance/quality", Module::Governance),
            ("/api/governance/qualit%79", Module::Governance),
            ("/api/%70ipelines", Module::Pipelines),
            ("/api/governance/sla", Module::Governance),
            ("/api/governance/lineage", Module::Lineage),
            ("/api/governance/lineage/columns", Module::Lineage),
            ("/api/dashboard/charts/id/lineage", Module::Lineage),
            ("/api/alerts", Module::Alerts),
            ("/api/gold/export/x", Module::GoldExports),
        ];
        for (path, expected) in cases {
            assert_eq!(module_for_path(path), Some(expected), "{path}");
        }

        for core in [
            "/health",
            "/api/health",
            "/api/auth/me",
            "/api/identity/users",
            "/api/settings/reporting",
            "/api/catalog",
            "/api/catalog/query",
            "/api/query/run",
            "/api/query/saved",
            "/api/connectors",
            "/api/governance/audit",
            "/api/governance/audit/events",
            "/api/governance/maintenance",
            "/api/governance/replication",
            "/api/governance/ingest-runs",
            "/api/ops/logs",
            "/api/overview",
            "/api/overview/alerts",
            "/api/usage/queries",
            "/api/storage",
            "/api/lakehouse/tables",
            "/api/iceberg/v1/config",
            "/api/knowledge/sources",
            "/api/notifications",
            "/api/home/layout",
            "/api/semantic",
            "/api/render/data",
            "/api/branding",
        ] {
            assert_eq!(module_for_path(core), None, "{core}");
        }
    }

    #[test]
    fn module_for_path_respects_path_boundaries() {
        assert_eq!(module_for_path("/api/pipelines-extra"), None);
        assert_eq!(module_for_path("/api/dashboardish"), None);
    }

    #[test]
    fn tool_map_has_no_duplicates_and_returns_the_assigned_module() {
        let mut seen = std::collections::HashSet::new();
        for (name, _) in TOOL_MODULES {
            assert!(seen.insert(*name), "duplicate tool mapping for {name}");
        }
        assert_eq!(module_for_tool("list_pipelines"), Some(Module::Pipelines));
        assert_eq!(module_for_tool("get_lineage"), Some(Module::Lineage));
        assert_eq!(module_for_tool("list_reports"), Some(Module::Reports));
        assert_eq!(module_for_tool("create_report"), Some(Module::Reports));
        assert_eq!(module_for_tool("update_report"), Some(Module::Reports));
        assert_eq!(module_for_tool("delete_report"), Some(Module::Reports));
        assert_eq!(module_for_tool("get_audit_history"), None);
        assert_eq!(module_for_tool("not_a_tool"), None);
    }

    #[test]
    fn malformed_or_invalid_percent_escapes_do_not_panic_and_do_not_fake_a_gate() {
        assert_eq!(module_for_path("/api/pipelines%ZZ"), None);
        assert_eq!(module_for_path("/api/pipelines%2"), None);
        assert_eq!(
            percent_decode_path("/api/pipelines%2Fid"),
            Some("/api/pipelines/id".to_owned())
        );
        assert_eq!(percent_decode_path("/api/%FF"), None);
    }
}
