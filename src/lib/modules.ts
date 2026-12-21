import type { ModuleKey } from "@/services/contracts/auth"

/**
 * Pure rules for the installation-wide module switch (`ADM-5` D2, D6, D9,
 * D14). The API owns the names and the route/tool map; the console only
 * reads the effective list from `GET /api/auth/me` and applies the same
 * dependencies here so a page, nav row or palette entry is never shown for a
 * feature the server refuses.
 */

/**
 * The fixed sentence a switched-off module shows (`ADM-5` decision 3,
 * `ADM-5-AC3`) — the same words the API's 404 `module_disabled` body carries.
 */
export const MODULE_DISABLED_MESSAGE = "This feature is switched off on this installation."

/** The twelve canonical keys decision 2 allows an operator to switch off. */
export const KNOWN_MODULE_KEYS = [
  "assistant",
  "dashboards",
  "reports",
  "embed",
  "query_studio",
  "pipelines",
  "uploads",
  "governance",
  "lineage",
  "alerts",
  "gold_exports",
  "intelligence",
] as const

/**
 * Whether `module` is switched off in `disabledModules`.
 *
 * Decision 6: switching `dashboards` off also switches `reports` and `embed`
 * off, because both show dashboards. The API expands the list at start too
 * (`ADM-5` `Config`); applying it here as well keeps the console honest if a
 * test or an older server sends only the operator's own keys.
 */
export function isModuleDisabledIn(
  disabledModules: readonly string[] | undefined,
  module: string | undefined,
): boolean {
  if (!module || !disabledModules || disabledModules.length === 0) return false
  if (disabledModules.includes(module)) return true
  return (module === "reports" || module === "embed") && disabledModules.includes("dashboards")
}

/**
 * The switchable module a console route belongs to (`ADM-5` D9's console
 * column). Core routes — Home (`/`), Data Explorer/catalog, Sources,
 * Administration, Monitoring health and audit — deliberately return
 * `undefined`: decision 2 says they cannot be switched off. `/` is omitted on
 * purpose; when `assistant` is off Home shows the Data Explorer search
 * instead of the chat (decision 5), never a switched-off page.
 */
export function moduleForPath(pathname: string): ModuleKey | undefined {
  const path = pathname.split(/[?#]/)[0].replace(/\/+$/, "") || "/"
  if (path === "/copilot" || path.startsWith("/copilot/")) return "assistant"
  if (path === "/dashboards/reports" || path.startsWith("/dashboards/reports/")) return "reports"
  if (path === "/dashboards" || path.startsWith("/dashboards/")) return "dashboards"
  if (path === "/query-studio" || path.startsWith("/query-studio/")) return "query_studio"
  if (path === "/pipelines" || path.startsWith("/pipelines/")) return "pipelines"
  if (path === "/connectors/upload" || path.startsWith("/connectors/upload/")) return "uploads"
  if (path === "/governance" || path.startsWith("/governance/")) return "governance"
  // `ADM-5` D9 puts the approvals queue (including its legacy redirect) under governance.
  if (path === "/agents/approvals" || path.startsWith("/agents/approvals/")) return "governance"
  if (path === "/lineage" || path.startsWith("/lineage/")) return "lineage"
  if (path === "/alerts" || path.startsWith("/alerts/")) return "alerts"
  if (path === "/gold-exports" || path.startsWith("/gold-exports/")) return "gold_exports"
  if (path === "/agents" || path.startsWith("/agents/")) return "intelligence"
  if (path === "/embed" || path.startsWith("/embed/")) return "embed"
  if (path === "/public" || path.startsWith("/public/")) return "embed"
  return undefined
}
