/**
 * Which page-shaped placeholder `ShellMainPlaceholder` draws for a route
 * (`src/app/loading.tsx` and the pages' own loading states).
 *
 * The rule (owner QA 2026-11-14, "kenapa kita punya dua skeleton page?"): a
 * route that has its own loading placeholder gets that same component here,
 * so loading shows one continuous state: the page keeps drawing the same
 * shapes until its data lands. A route without one gets the generic list
 * skeleton, as before.
 *
 * - `dashboard-list`: `/dashboards` and its earlier address
 *   `/dashboards/browse`, the Dashboards page (`DashboardListPageSkeleton`).
 * - `dashboard`: one dashboard, `/dashboards/<id>` (`DashboardPageSkeleton`).
 * - `home`: Home, `/` (`HomePlaceholder`, `WEB-17`): the lake band (or none,
 *   when this browser chose Background Off), the greeting, the composer,
 *   the chips and the bento's widgets in their loading look.
 * - `page`: everything else, including the dashboard routes that are not a
 *   board (`/dashboards/metrics`, `/dashboards/reports/…`, a chart's builder
 *   under `/dashboards/<id>/charts/…`).
 */
export type ShellPlaceholder = "home" | "dashboard-list" | "dashboard" | "page"

/** The `/dashboards/<segment>` routes that are pages of their own, not a board id. */
const DASHBOARD_PAGES: ReadonlySet<string> = new Set(["browse", "metrics", "reports"])

export function shellPlaceholderFor(pathname: string): ShellPlaceholder {
  const path = pathname.split(/[?#]/)[0].replace(/\/+$/, "") || "/"
  if (path === "/") return "home"
  if (path === "/dashboards/browse" || path === "/dashboards") return "dashboard-list"
  const board = /^\/dashboards\/([^/]+)$/.exec(path)?.[1]
  if (board !== undefined && !DASHBOARD_PAGES.has(board)) return "dashboard"
  return "page"
}
