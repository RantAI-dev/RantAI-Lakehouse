import type { LucideIcon } from "lucide-react";
import { Database, BarChart3, GitBranch, Bell, Plug, Bookmark, ShieldCheck, Server } from "lucide-react";
import { isModuleDisabledIn } from "@/lib/modules";
import type { ModuleKey } from "@/services/contracts/auth";
import type { Mode } from "./use-copilot";

/**
 * High-level, MENU-FACING Copilot capabilities — so the user isn't confused
 * by 15 technical tool names. Each capability wraps several real tools
 * behind it. The "Tools" menu in the composer shows these, not the raw
 * tools. `write: true` = changes something → Build mode only.
 */
export type Capability = {
  key: string;
  label: string;
  desc: string;
  icon: LucideIcon;
  write?: boolean;
  /**
   * The switchable module whose tools this menu group wraps (`ADM-5` D13).
   * A group whose module is off is hidden from the Tools menu, and its tools
   * are not sent in the turn's allowlist. Absent for a group that spans core
   * surfaces plus switchable modules (Query Data, Connectors, Operations):
   * the server filters individual tools by `module_for_tool`, so hiding the
   * whole group would remove core reads with it.
   */
  module?: ModuleKey;
  tools: string[]; // tool names in services/clients/ai-tools.ts
  /**
   * The read tools of a write capability (`write: true`). Ask mode sends these
   * and no others: the menu hides the whole capability there, but its reads
   * are questions (`list_saved_queries`, `run_saved_query`). The server keeps
   * writes out of an Ask turn by the registry's risk, so the list here only
   * has to name the reads.
   */
  readTools?: string[];
};

export const CAPABILITIES: Capability[] = [
  {
    key: "data",
    label: "Query Data",
    desc: "Query & explore catalog, lineage, quality",
    icon: Database,
    tools: ["run_sql", "ask_user", "list_datasets", "describe_dataset", "get_lineage", "get_quality", "describe_mart",
      // BI-2 / AI-7: a question for a number is answered from a named metric when one matches, in Ask mode too.
      "list_metrics", "describe_metric", "query_metric",
      // BI-5: the limits that apply to the person, and Stop for their own running queries. Read-only, so Ask mode offers them too.
      "get_query_limits", "stop_query",
      // BI-1 / AI-10: "give me this dashboard as a PDF" is a question, not a change: a link, in Ask mode too.
      "export_dashboard", "export_chart",
      // RPT-1 / AI-10: listing one's scheduled reports is a question too.
      "list_report_subscriptions",
      // BI-37 D8: what people wrote on a dashboard is a read, so Ask mode offers it (the route's own list).
      "list_dashboard_comments",
      // BI-26 slice 2 D10: describing an embed needs no write, so Ask mode
      // offers it here; enabling, the filter modes and the withdrawal are
      // writes and live in the Dashboard Builder.
      "get_embed_snippet",
      // AI-11: who can see a dashboard is a read, so Ask mode offers it here;
      // the link writes live in the Dashboard Builder.
      "list_dashboard_access",
      // BI-18 D review round 1, SHOULD-FIX 2: listing the reports one may read is a question.
      "list_reports",
      // AI-2 AC1: "show only 2026" narrows the person's own view of the page
      // and saves nothing, so Ask mode offers it here; the board's default
      // filters change what every viewer sees and stay in the Dashboard Builder.
      "set_board_view_filters",
      // AI-4: explaining a calculated field is a read, so Ask mode offers it
      // here; the tools that write a formula stay in the Dashboard Builder.
      "list_calculated_fields"],
  },
  {
    key: "dashboard",
    label: "Dashboard Builder",
    desc: "Create & manage charts / boards",
    icon: BarChart3,
    write: true,
    module: "dashboards",
    tools: ["describe_mart", "suggest_join", "list_sql_sources", "list_charts", "list_boards", "suggest_dashboard", "create_chart", "update_chart", "delete_chart", "create_board",
      // BI-17 part A / AI-8: formatting a chart and a dashboard's theme (named here or they never reach the model).
      "format_chart", "set_dashboard_theme",
      // BI-4 part B: how long a chart's or a dashboard's results are remembered.
      "set_cache_rule",
      // BI-18 part C / AI-9: tabs (the composer sends this list as the allowlist, so a tool missing here never reaches the model).
      "create_tab", "rename_tab", "move_charts_to_tab", "move_tab", "delete_tab",
      // BI-8 review fix (BLOCKER) R1: the composer sends this list as the allowlist of tools for the turn, so a tool missing here never reaches the model.
      "list_formula_functions", "list_calculated_fields", "validate_formula", "create_calculated_field", "update_calculated_field", "delete_calculated_field",
      // BI-10: value groups and hierarchies.
      "create_value_group", "list_hierarchies", "create_hierarchy", "delete_hierarchy",
      // BI-11: parameters.
      "list_parameters", "create_parameter", "update_parameter", "delete_parameter",
      // BI-2 / AI-7: reusable metrics (a tool missing here never reaches the model, see BI-8 R1 above).
      "list_metrics", "describe_metric", "query_metric", "create_metric", "update_metric", "delete_metric",
      // AI-1 / AI-2 / AI-20 (plan 20): rename and delete the board, move tiles,
      // move a chart to another board, set the view's filters (read-only, so
      // Ask mode can offer it too) and save the board's default filters.
      "rename_board", "delete_board", "arrange_board", "move_chart", "set_board_view_filters", "save_board_filters",
      // BI-1 / AI-10: a download link for a dashboard (PDF) or a chart's data (Excel, CSV). Read-only, so Ask mode can offer them too.
      "export_dashboard", "export_chart",
      // BI-37 D8: the dashboard's comments, read through the route's own list (read-only, so Ask mode can offer it too).
      "list_dashboard_comments",
      // RPT-1 / AI-10: scheduled reports by email. Creating one for the person alone waits for the Confirm button;
      // naming anyone else, and every delete, waits in Approvals (the composer sends this list as the allowlist, see BI-8 R1).
      "list_report_subscriptions",
      // AI-30: the report picker's people, read-only.
      "find_report_recipients",
      "create_report_subscription", "update_report_subscription", "delete_report_subscription",
      // BI-16 part C2 / AI-5: the maps a map chart can use, built-in and uploaded (read-only).
      "list_maps",
      // BI-26 slice 2 D4/D10 (AI-11-AC3): signed embedding. `enable_embed` and
      // `set_embed_filter_modes` wait in Approvals, `withdraw_embed_tokens`
      // needs the chat's Confirm, and `get_embed_snippet` is a read (it is on
      // Query Data for Ask mode too). None of them signs or shows a token: the
      // customer's server does, with the embedding secret.
      "enable_embed", "set_embed_filter_modes", "withdraw_embed_tokens", "get_embed_snippet",
      // AI-11: sharing a dashboard with the world. Making or re-expiring the
      // public link waits in Approvals and ending it needs the chat's Confirm;
      // both live here (the composer sends this list as the allowlist, see
      // BI-8 R1). Saying who can see a dashboard is a read, on Query Data for
      // Ask mode too. No tool here changes the access rules — Share > People
      // does, and the server's guard test pins that absence.
      "create_public_link", "revoke_public_link", "list_dashboard_access",
      // BI-18 part D (T4): written reports with live charts, and dashboard templates. Writing
      // a report and starting from a template wait for the Confirm button; deleting either
      // waits in Approvals. Listing templates is a read, but needs `dashboard:write` like
      // its route, so it lives here and not in Query Data.
      "list_reports", "create_report", "update_report", "delete_report",
      "list_templates", "create_dashboard_from_template", "delete_template",
      // AI-21 follow-up: "undo that" takes the dashboard back. Without this entry
      // the console never offered the tool, whatever the words said.
      "undo_last_change"],
    // Ask mode sends these: the reads of this capability (see the type's `readTools`).
    readTools: [
      "describe_mart", "suggest_join", "list_sql_sources", "list_charts", "list_boards", "suggest_dashboard",
      "list_formula_functions", "list_calculated_fields", "validate_formula", "list_hierarchies", "list_parameters",
      "list_metrics", "describe_metric", "query_metric", "set_board_view_filters", "export_dashboard",
      "export_chart", "list_dashboard_comments", "list_report_subscriptions", "find_report_recipients", "list_maps",
      "get_embed_snippet", "list_dashboard_access", "list_reports",
    ],
  },
  {
    key: "pipeline",
    label: "Pipeline Builder",
    desc: "Build/refresh Bronze→Silver→Gold, and manage individual pipelines & runs",
    icon: GitBranch,
    write: true,
    module: "pipelines",
    tools: [
      "get_build_status",
      "trigger_lakehouse_build",
      "list_pipelines",
      "list_pipeline_runs",
      "get_pipeline_run_logs",
      "trigger_pipeline",
      "retry_pipeline_run",
      "pause_pipeline",
      "resume_pipeline",
      "cancel_pipeline_run",
      // AI-16 follow-up: creating and reading one pipeline and its target lag.
      "create_pipeline", "get_pipeline", "mark_pipeline_ready", "set_pipeline_target_lag",
    ],
    // Ask mode sends these: the reads of this capability (see the type's `readTools`).
    readTools: [
      "get_build_status", "list_pipelines", "list_pipeline_runs", "get_pipeline", "get_pipeline_run_logs",
    ],
  },
  {
    key: "alerts",
    label: "Alerts",
    desc: "View, create & run threshold alerts and digests",
    icon: Bell,
    write: true,
    module: "alerts",
    tools: [
      "list_alert_rules",
      "create_alert_rule",
      "update_alert_rule",
      "delete_alert_rule",
      "run_alert_rule",
    ],
    // Ask mode sends these: the reads of this capability (see the type's `readTools`).
    readTools: [
      "list_alert_rules",
    ],
  },
  {
    key: "connectors",
    label: "Connectors",
    desc: "Register, test & remove source/sink connectors",
    icon: Plug,
    write: true,
    tools: [
      "list_connectors", "create_connector", "test_connector", "delete_connector",
      // AI-16 follow-up: the connector flow the assistant builds (`discover_source`
      // reads the saved dial, `set_ingest_spec` saves the spec, `run_ingest` loads).
      // Missing here, the console never offered them.
      "discover_source", "get_ingest_spec", "set_ingest_spec", "run_ingest", "list_ingest_runs",
      "rotate_connector_credential",
    ],
    // Ask mode sends these: the reads of this capability (see the type's `readTools`).
    readTools: [
      "list_connectors", "discover_source", "get_ingest_spec", "list_ingest_runs",
    ],
  },
  {
    key: "queries",
    label: "Saved Queries",
    desc: "Save & re-run named SQL queries",
    icon: Bookmark,
    write: true,
    module: "query_studio",
    tools: ["save_query", "list_saved_queries", "run_saved_query"],
    // Ask mode sends these: the reads of this capability (see the type's `readTools`).
    readTools: [
      "list_saved_queries", "run_saved_query",
    ],
  },
  {
    key: "governance",
    label: "Governance",
    desc: "Audit history, quality/classification rules, CDC & maintenance health, draft new policies/rules",
    icon: ShieldCheck,
    write: true,
    module: "governance",
    tools: [
      "get_audit_history",
      "list_classification_rules",
      "list_quality_rules",
      "list_quality_incidents",
      "get_cdc_health",
      "get_maintenance_metrics",
      "run_bronze_maintenance",
      "draft_policy",
      "draft_classification_rule",
      "draft_quality_rule",
    ],
    // Ask mode sends these: the reads of this capability (see the type's `readTools`).
    readTools: [
      "get_audit_history", "list_classification_rules", "list_quality_rules", "list_quality_incidents",
      "get_cdc_health", "get_maintenance_metrics",
    ],
  },
  {
    key: "operations",
    label: "Operations",
    desc: "Inspect running workloads, kill queries, export & read back Gold marts",
    icon: Server,
    write: true,
    tools: [
      "list_workloads", "kill_query", "export_gold_mart", "get_gold_export",
      // AI-16 follow-up: Iceberg tables, their maintenance and the capacity and overview reads.
      "list_iceberg_tables", "describe_iceberg_table", "get_table_maintenance", "set_table_maintenance",
      "get_capacity", "lakehouse_overview",
    ],
    // Ask mode sends these: the reads of this capability (see the type's `readTools`).
    readTools: [
      "list_workloads", "get_gold_export", "list_iceberg_tables", "describe_iceberg_table", "get_table_maintenance",
      "get_capacity", "lakehouse_overview",
    ],
  },
];

/**
 * Capabilities available for a mode (Ask hides the write-capable ones), and
 * `ADM-5` D13 hides menu groups whose module is switched off.
 */
export function capsForMode(mode: Mode, disabledModules: readonly string[] = []): Capability[] {
  return CAPABILITIES.filter(
    (c) => (mode === "build" || !c.write) && !isModuleDisabledIn(disabledModules, c.module),
  );
}

/**
 * The tool names a request carries for the enabled capabilities. Build mode
 * sends every tool of each one; Ask mode sends the read-only tools of the
 * write capabilities too (`readTools`), so a question about saved queries or
 * connectors reaches the model. The menu (`capsForMode`) still hides the
 * write capabilities in Ask mode. `ADM-5` D13: a switched-off module's group
 * sends no tools; the server's `run_tool` refuses any it is handed anyway.
 */
export function toolsFromCaps(enabled: Set<string>, mode: Mode, disabledModules: readonly string[] = []): string[] {
  const names = new Set<string>();
  for (const cap of CAPABILITIES) {
    if (!enabled.has(cap.key)) continue;
    if (isModuleDisabledIn(disabledModules, cap.module)) continue;
    if (mode === "build" || !cap.write) cap.tools.forEach((t) => names.add(t));
    else (cap.readTools ?? []).forEach((t) => names.add(t));
  }
  return [...names];
}

export const ALL_CAP_KEYS = CAPABILITIES.map((c) => c.key);
