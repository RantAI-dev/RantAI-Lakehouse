import {
  BarChart3,
  BellRing,
  Boxes,
  Building2,
  ClipboardCheck,
  Database,
  FileText,
  GitBranch,
  HeartPulse,
  Home,
  KeyRound,
  Library,
  ListChecks,
  MessagesSquare,
  Plug,
  SearchCode,
  Settings,
  SlidersHorizontal,
  ShieldCheck,
  Users,
  type LucideIcon,
} from "lucide-react"

import { PRODUCT_NAME } from "@/lib/product-branding"
import { isModuleDisabledIn } from "@/lib/modules"
import type { ModuleKey } from "@/services"

export type NavItem = {
  title: string
  href: string
  icon: LucideIcon
  /**
   * A second destination for this entry, shown as an icon button at the
   * right end of its row (where a section's chevron sits). The row itself
   * still goes to `href`. Only rendered for a single-page entry in the
   * expanded sidebar. With `href` the part is a link; with `opens: "chats"`
   * (Home, `WEB-18`) it is a button that slides the sidebar to the chat list
   * in place, on any page, without navigating.
   */
  action?: { title: string; icon: LucideIcon } & ({ href: string; opens?: never } | { opens: "chats"; href?: never })
  /** Permissions required to open this nav entry (any-of). Empty means any authenticated user. */
  requires: readonly string[]
  /**
   * The switchable module this entry belongs to (`ADM-5` D14). Absent on the
   * core entries decision 2 says can never be switched off (Home, Catalog,
   * Sources, Administration, health, audit).
   */
  module?: ModuleKey
}

export type NavGroup = {
  label: string
  /** Section icon — for the flyout button in the sidebar. */
  icon?: LucideIcon
  items: NavItem[]
  /**
   * This group starts open on first visit (before any saved user choice).
   * A group containing the active page is always open regardless, so this
   * flag only affects the first impression.
   */
  defaultOpen?: boolean
}

/**
 * Single source of truth for the product information architecture.
 * The sidebar and navbar page titles are both derived from this config.
 * To add a top-level page, add an entry to the appropriate group.
 *
 * Grouping rationale (the console is agentic-first, so it opens on the
 * AI-first Home and the conversations sit right under it, not in a section):
 * - Home: where work starts — the Copilot composer, and what needs you.
 *   It is the one place a conversation is started; there is no separate
 *   "Ask AI" entry, which used to open a second, near-identical composer.
 * - The conversations already had have no entry of their own (`WEB-18`,
 *   owner 2026-11-14): on a conversation (`/copilot?id=…`) the sidebar itself
 *   lists them, as in a chat app (`SidebarChats`), and elsewhere they are
 *   reached from Home and the navbar's AI Copilot panel.
 * - Dashboards: always top level, right under Home — it is where most
 *   people spend their time, not a sub-page of Data.
 * - Data: where data lives and how it is read (catalog, queries).
 * - Build: author and operate data movement and outbound exports.
 * - Governance: the rules applied to the data (policies, quality) and the
 *   human approval queue. Lineage is still a page, but it is reached from a
 *   table, chart, pipeline or run rather than the sidebar (`WEB-3` D8).
 * - Monitoring: whether the platform is healthy, and what happened — the
 *   old "Overview" dashboard lives here as Health, next to alerts and the
 *   audit trail, instead of being the landing page.
 * - Administration: identity and workspace configuration. Sign-in (SSO)
 *   lives inside Settings (`WEB-3` D6).
 */
export const NAV_GROUPS: NavGroup[] = [
  {
    label: "Home",
    icon: Home,
    items: [
      {
        title: "Home",
        href: "/",
        icon: Home,
        // The icon slides the sidebar to the chat list (`WEB-18`, owner QA 2026-11-14).
        action: { title: "AI chats", opens: "chats", icon: MessagesSquare },
        requires: ["assistant:use", "assistant:ask"],
      },
    ],
  },
  {
    label: "Dashboards",
    icon: BarChart3,
    items: [
      {
        title: "Dashboards",
        href: "/dashboards",
        icon: BarChart3,
        // BI-78 (QA `LH-BI-59-01`): the row opens the Dashboards list, never
        // the last board opened and never named after it. The list is the
        // home of the module (`BI-59`); a board's own address is `/dashboards/<id>`.
        requires: ["dashboard:read"],
        module: "dashboards",
      },
    ],
  },
  {
    label: "Data",
    icon: Database,
    defaultOpen: true,
    items: [
      { title: "Catalog", href: "/catalog", icon: Library, requires: ["catalog:read"] },
      { title: "Query Studio", href: "/query-studio", icon: SearchCode, requires: ["query:read"], module: "query_studio" },
      { title: "Sources", href: "/connectors", icon: Plug, requires: ["connector:manage"] },
    ],
  },
  {
    label: "Build",
    icon: GitBranch,
    items: [
      { title: "Pipelines", href: "/pipelines", icon: GitBranch, requires: ["pipeline:read"], module: "pipelines" },
    ],
  },
  {
    label: "Governance",
    icon: ShieldCheck,
    items: [
      // WEB-3 S3-D3, S3-D6: a column's sensitivity and masks are set on the
      // column (a table's Schema tab), and Tag keys is a section of Settings;
      // their old addresses redirect. S3-D4: Policies is "Access rules", at
      // the same address.
      // ADM-13 review round 1, S4: policy:read only
      {
        title: "Access rules",
        href: "/governance/policies",
        icon: ShieldCheck,
        requires: ["policy:read"],
        module: "governance",
      },
      {
        title: "Data Quality",
        href: "/governance/data-quality",
        icon: ListChecks,
        requires: ["governance:read"],
        module: "governance",
      },
      // Copilot's destructive tools and catalog access requests queue here.
      {
        title: "Approvals",
        href: "/governance/approvals",
        icon: ClipboardCheck,
        requires: ["access:approve", "agent:approve"],
        module: "governance",
      },
    ],
  },
  {
    label: "Monitoring",
    icon: HeartPulse,
    items: [
      // WEB-3 S2-D2: Services, Capacity, Ingestion (CDC) and Table
      // Maintenance are sections of System status; their old addresses
      // redirect to `/health#<section>`.
      { title: "System status", href: "/health", icon: HeartPulse, requires: ["ops:read"] },
      { title: "Alerts", href: "/alerts", icon: BellRing, requires: ["alert:read", "alert:write"], module: "alerts" },
      // GOV-1 Decision 9: the API answers 403 on `GET /api/governance/audit`
      // without `audit:read`, so the menu follows it (every role holds
      // `governance:read`, only Governance Admin holds `audit:read`).
      { title: "Audit Log", href: "/audit", icon: FileText, requires: ["audit:read"] },
      // OPS-8 part B: `GET /api/usage/queries` answers 403 without `usage:read`.
      { title: "Usage", href: "/usage", icon: BarChart3, requires: ["usage:read"] },
    ],
  },
  {
    label: "Administration",
    icon: Settings,
    items: [
      { title: "Users", href: "/admin/users", icon: Users, requires: ["identity:read"] },
      // WEB-3 S3-D8: the page holds roles only, so it is named for them.
      { title: "Roles", href: "/admin/roles", icon: Building2, requires: ["identity:read"] },
      { title: "Tenants", href: "/admin/tenants", icon: Boxes, requires: ["identity:read"] },
      {
        title: "Service Identities",
        href: "/admin/service-identities",
        icon: KeyRound,
        requires: ["identity:read"],
      },
      // WEB-3 S3-D6, S3-D7: Sessions is a tab of Users and Maps a section
      // of Settings; their old addresses redirect.
      { title: "Settings", href: "/admin/settings", icon: SlidersHorizontal, requires: ["settings:write", "identity:read"] },
    ],
  },
]

/** Flat list of every sidebar nav item, used for active-state and command search. */
export const ALL_NAV_ITEMS: NavItem[] = NAV_GROUPS.flatMap((g) => g.items)

/**
 * Pages that move data INTO the warehouse (`BI-44`). A `bi-only`
 * installation has no Dagster, object store, upload or Gold export service;
 * a link to one of these pages would open a dead end. The extra names are
 * pages other sections link to (`/lakehouse/tables`, `/gold-exports`): a
 * child route is hidden with its parent. Home, History, Dashboards,
 * Catalog, Query Studio, Sources, Governance and Settings stay visible:
 * they read the customer's tables in place through the installed engine.
 */
export const BI_ONLY_HIDDEN_HREFS: ReadonlySet<string> = new Set([
  "/pipelines",
  "/storage",
  "/lakehouse",
  "/uploads",
  "/gold",
  "/gold-exports",
])

/**
 * Whether a nav href belongs to a warehouse-only page in a `bi-only`
 * installation. Child routes count as part of their parent, but a prefix
 * must end at a path boundary so `/pipelines-extra` is not swallowed.
 */
export function isHiddenInBiOnly(href: string): boolean {
  for (const hidden of BI_ONLY_HIDDEN_HREFS) {
    if (href === hidden || href.startsWith(`${hidden}/`)) return true
  }
  return false
}

/**
 * The sidebar sections a `bi-only` installation can actually open.
 *
 * Pure by design: the caller owns the deployment answer, so this never
 * fetches anything and can be tested on its own. With `full`, an absent or
 * a loading `installMode`, the SAME array is returned untouched — no
 * refetch, no flash of a shorter menu, no guess from a health probe. Only
 * an affirmative `"bi-only"` hides anything; empty groups drop out so the
 * sidebar does not draw an empty section header.
 */
export function filterNavSectionsForInstallMode(
  sections: NavGroup[],
  installMode?: string
): NavGroup[] {
  if (installMode !== "bi-only") return sections
  return sections
    .map((group) => ({
      ...group,
      items: group.items.filter((item) => !isHiddenInBiOnly(item.href)),
    }))
    .filter((group) => group.items.length > 0)
}

/**
 * `ADM-5` D14: drops sidebar entries whose module is switched off, and drops
 * a group left with no entries. Core entries carry no `module` and are never
 * removed here (decision 2).
 */
export function filterNavSectionsForDisabledModules(
  sections: NavGroup[],
  disabledModules?: readonly string[]
): NavGroup[] {
  if (!disabledModules || disabledModules.length === 0) return sections
  return sections
    .map((group) => ({
      ...group,
      items: group.items.filter((item) => !isModuleDisabledIn(disabledModules, item.module)),
    }))
    .filter((group) => group.items.length > 0)
}

/**
 * The sidebar / command-palette sections a person may actually see: the
 * `BI-44` install-mode filter (`full`, absent or unknown leaves the menu as
 * it is), the `ADM-5` switched-off-module filter, and the `ADM-13`
 * permission filter, in one pure call. The sidebar and the palette both read
 * this so the two can never disagree about what is visible.
 */
export function visibleNavGroups(
  sections: NavGroup[],
  options: {
    installMode?: string
    disabledModules?: readonly string[]
    hasPermission?: (permission: string) => boolean
  } = {}
): NavGroup[] {
  let visible = filterNavSectionsForInstallMode(sections, options.installMode)
  visible = filterNavSectionsForDisabledModules(visible, options.disabledModules)
  if (options.hasPermission) {
    const hasPermission = options.hasPermission
    visible = visible
      .map((group) => ({
        ...group,
        items: group.items.filter((item) => canOpen(item.href, hasPermission)),
      }))
      .filter((group) => group.items.length > 0)
  }
  return visible
}

/** The group (section) that contains the active page — for bottom-nav & sub-navigation. */
export function activeNavGroup(pathname: string): NavGroup | undefined {
  const href = activeNavHref(pathname)
  return NAV_GROUPS.find((g) => g.items.some((it) => it.href === href))
}

/** Sub-pages of the active section (empty when there's only 1 item). */
export function subNavItems(pathname: string): NavItem[] {
  const g = activeNavGroup(pathname)
  return g && g.items.length > 1 ? g.items : []
}

/**
 * Routes that live under a sidebar entry but have their own page title
 * (for example Query Studio workspace tabs). They never appear in the sidebar;
 * the parent nav item stays highlighted while these titles win the lookup.
 */
const SECONDARY_ROUTES: { title: string; href: string }[] = [
  { title: "Saved Queries", href: "/query-studio/saved" },
  { title: "All Dashboards", href: "/dashboards/browse" },
  // One conversation with Copilot. Not a sidebar entry: it is opened from
  // Home (a new one) or from the sidebar's chat list (an old one, `WEB-18`).
  { title: "Conversation", href: "/copilot" },
  // Table detail pages, opened from System status's maintenance runs or
  // an asset's Snapshots tab. Their nav entry was removed, so without this the
  // title would fall back to the product name.
  { title: "Iceberg Table", href: "/lakehouse/tables" },
]

function bestMatch<T extends { href: string }>(
  pathname: string,
  candidates: T[]
): T | undefined {
  return candidates
    .filter((item) =>
      item.href === "/"
        ? pathname === "/"
        : pathname === item.href || pathname.startsWith(`${item.href}/`)
    )
    .sort((a, b) => b.href.length - a.href.length)[0]
}

/**
 * Resolves which sidebar item should be highlighted for a pathname.
 * Longest-match semantics so nested routes highlight their closest parent.
 * A conversation (`/copilot`) highlights none: its sidebar is the chat
 * list, and the menu's "AI chats" row stands for it there (`WEB-18`).
 */
export function activeNavHref(pathname: string): string | undefined {
  return bestMatch(pathname, ALL_NAV_ITEMS)?.href
}

/**
 * Resolves the product page title for a pathname by longest matching href.
 * Secondary routes win over their parent nav item. A path no item names
 * falls back to `fallback`: the workspace's own name (`ADM-2` decision 13),
 * or the product's own name when the caller passes none.
 *
 * The function stays pure: the fallback comes in as an argument, never from
 * a hook inside it, so the caller decides whose name it is.
 */
export function pageTitleFor(pathname: string, fallback: string = PRODUCT_NAME): string {
  const match = bestMatch(pathname, [
    ...SECONDARY_ROUTES,
    ...ALL_NAV_ITEMS.map(({ title, href }) => ({ title, href })),
  ])
  return match?.title ?? fallback
}

export type RouteAccessEntry = {
  pattern: string
  requires: readonly string[]
}

/**
 * Access map covering every non-public, non-redirect page in src/app.
 * Gated by requires (any-of permissions). An empty array means any signed-in user.
 * Verified against src/app/** /page.tsx and permissions.json by nav-config.test.ts.
 */
export const ROUTE_ACCESS: readonly RouteAccessEntry[] = [
  // Home and AI
  { pattern: "/", requires: ["assistant:use", "assistant:ask"] },
  { pattern: "/copilot", requires: ["assistant:use", "assistant:ask"] },

  // Dashboards
  { pattern: "/dashboards", requires: ["dashboard:read"] },
  { pattern: "/dashboards/browse", requires: ["dashboard:read"] },
  { pattern: "/dashboards/metrics", requires: ["dashboard:read"] },
  { pattern: "/dashboards/[id]", requires: ["dashboard:read"] },
  // WEB-7 D6: the chart builder's pages. `POST`/`PUT /api/dashboard/specs`
  // are `RequiresAuth` with the level resolved in the handler
  // (`policy.rs`), and a person can hold edit on one dashboard through a
  // rule without `dashboard:write`; so the entry opens to any signed-in
  // person and the page says "You don't have access" below edit.
  { pattern: "/dashboards/[id]/charts/new", requires: [] },
  { pattern: "/dashboards/[id]/charts/[chartId]/edit", requires: [] },
  // BI-18 part D (T5): a report is read with `dashboard:read` (its routes
  // resolve the folder's access in the handler), and written with
  // `dashboard:write`, which `POST`/`PUT /api/dashboard/reports` require at
  // the router.
  { pattern: "/dashboards/reports/[reportId]", requires: ["dashboard:read"] },
  { pattern: "/dashboards/reports/[reportId]/edit", requires: ["dashboard:write"] },
  { pattern: "/dashboards/reports/new", requires: ["dashboard:write"] },

  // Data & Catalog
  { pattern: "/catalog", requires: ["catalog:read"] },
  // QA LH-DATA-15-03 F2 (GOV-11, DEC-20): a `query:read` grant made from a
  // table opens that table's page, so the route needs `catalog:read` OR
  // `query:read`; the API decides which table (a grant on A opens A and not
  // B). The sidebar entry and `/catalog` stay `catalog:read`.
  { pattern: "/data/assets/[assetId]", requires: ["catalog:read", "query:read"] },
  { pattern: "/lakehouse/tables/[namespace]/[table]", requires: ["catalog:read"] },
  // SEC-66: GET /api/gold/* is no longer RequiresAuth — the same gold:read
  // grant the API checks now opens the page. A Dashboard Viewer must not be
  // able to open it by address.
  { pattern: "/gold-exports", requires: ["gold:read"] },

  // Query Studio
  { pattern: "/query-studio", requires: ["query:read"] },
  // WEB-7 D2/D5: the save forms left the editor. Both take the permission
  // their submit route takes: `POST /api/query/saved` is `query:read`
  // (`policy.rs:475`), and `POST /api/dashboard/sources` is `dashboard:sql`
  // (`policy.rs:680`), the same grant the editor's button is shown for.
  { pattern: "/query-studio/save", requires: ["query:read"] },
  { pattern: "/query-studio/save-source", requires: ["dashboard:sql"] },
  { pattern: "/query-studio/saved", requires: ["query:read"] },
  { pattern: "/query-studio/history", requires: ["query:read"] },

  // Sources / Connectors
  { pattern: "/connectors", requires: ["connector:manage"] },
  { pattern: "/connectors/create", requires: ["connector:manage"] },
  { pattern: "/connectors/upload", requires: ["connector:manage"] },
  { pattern: "/connectors/[id]", requires: ["connector:manage"] },
  { pattern: "/connectors/[id]/edit", requires: ["connector:manage"] },

  // Build / Pipelines
  { pattern: "/pipelines", requires: ["pipeline:read"] },
  // ADM-13 review round 1, S4: pipeline:write only
  { pattern: "/pipelines/create", requires: ["pipeline:write"] },
  { pattern: "/pipelines/[pipelineId]", requires: ["pipeline:read"] },
  { pattern: "/pipelines/[pipelineId]/edit", requires: ["pipeline:write"] },

  // Governance
  // ADM-13 review round 1, S4: policy:read only
  { pattern: "/governance/policies", requires: ["policy:read"] },
  { pattern: "/governance/data-quality", requires: ["governance:read"] },
  // WEB-7 D2: adding a rule is the `governance:write` the API takes
  // (`POST /api/governance/quality`).
  { pattern: "/governance/data-quality/rules/new", requires: ["governance:write"] },
  { pattern: "/governance/approvals", requires: ["access:approve", "agent:approve"] },
  // GOV-1 Decision 9: same permission as the API's audit list.
  { pattern: "/audit", requires: ["audit:read"] },
  { pattern: "/lineage", requires: ["lineage:read"] },

  // Monitoring
  { pattern: "/health", requires: ["ops:read"] },
  { pattern: "/alerts", requires: ["alert:read", "alert:write"] },
  // OPS-8 part B: same permission as the API's usage reads.
  { pattern: "/usage", requires: ["usage:read"] },
  // WEB-7 D2/D7: the rule form left the list's dialog. `POST`/`PUT
  // /api/alerts` are `RequiresAuth` with the handler deciding (an owner's own
  // chart alert needs no `alert:write`, `policy.rs:424`); this page builds the
  // non-chart rules the list shows, whose writes take `alert:write`.
  { pattern: "/alerts/rules/new", requires: ["alert:write"] },
  { pattern: "/alerts/rules/[id]/edit", requires: ["alert:write"] },

  // Intelligence / Agents
  // SEC-66: GET /api/agents/runs* now requires agent:read, so the run detail
  // page follows that grant instead of opening for any signed-in user.
  { pattern: "/agents/runs/[runId]", requires: ["agent:read"] },

  // Administration
  { pattern: "/admin/users", requires: ["identity:read"] },
  // WEB-7 D2: the forms that left the side panel. Each takes the permission
  // its submit route takes (POST/PUT identity writes are `identity:write`,
  // `policy.rs`), so a person who may open the list but not write cannot
  // reach the form.
  { pattern: "/admin/users/invite", requires: ["identity:write"] },
  { pattern: "/admin/roles", requires: ["identity:read"] },
  { pattern: "/admin/roles/new", requires: ["identity:write"] },
  { pattern: "/admin/roles/[id]/edit", requires: ["identity:write"] },
  { pattern: "/admin/tenants", requires: ["identity:read"] },
  { pattern: "/admin/tenants/new", requires: ["identity:write"] },
  { pattern: "/admin/service-identities", requires: ["identity:read"] },
  { pattern: "/admin/service-identities/new", requires: ["identity:write"] },
  { pattern: "/admin/settings", requires: ["settings:write", "identity:read"] },
  // Tag keys are a Settings section; defining or changing one is the
  // governance write the API route takes (`POST`/`PUT /api/governance/tag-keys`).
  { pattern: "/admin/settings/tag-keys/new", requires: ["governance:write"] },
  { pattern: "/admin/settings/tag-keys/[key]/edit", requires: ["governance:write"] },
  { pattern: "/account/change-password", requires: [] },
]

/**
 * Checks if a route pattern matches a given runtime pathname.
 * Handles exact matches as well as Next.js dynamic segments like `[id]`.
 */
export function routeMatches(pattern: string, pathname: string): boolean {
  const normPath = pathname.split("?")[0].replace(/\/+$/, "") || "/"
  const normPattern = pattern.replace(/\/+$/, "") || "/"
  if (normPattern === normPath) return true
  const patternParts = normPattern.split("/")
  const pathParts = normPath.split("/")
  if (patternParts.length !== pathParts.length) return false
  return patternParts.every((part, i) => {
    if (part.startsWith("[") && part.endsWith("]")) {
      return pathParts[i].length > 0
    }
    return part === pathParts[i]
  })
}

/** The access-map entry for a pathname: an exact entry first, then a parameterized one. */
function routeAccessFor(pathname: string): RouteAccessEntry | undefined {
  const normPath = pathname.split("?")[0].replace(/\/+$/, "") || "/"
  return (
    ROUTE_ACCESS.find((entry) => entry.pattern === normPath) ??
    ROUTE_ACCESS.find((entry) => routeMatches(entry.pattern, normPath))
  )
}

/**
 * Whether the access map names this address at all (`adm-121`, decision 6).
 *
 * `nav-config.test.ts` keeps every page of `src/app` in the map, so an
 * address the map does not name is one no page answers. The route guard uses
 * this to say "not found" for it, and "no access" only for a page that
 * exists. `canOpen` stays fail closed on its own: an unlisted path is still
 * not openable.
 */
export function isKnownRoute(pathname: string): boolean {
  return routeAccessFor(pathname) !== undefined
}

/**
 * ADM-13 (D7): Fail-closed access check for pathnames against ROUTE_ACCESS.
 * Unlisted paths return false.
 * A path with empty `requires` is open to any authenticated user.
 * Otherwise, returns true if the user holds at least one required permission.
 */
export function canOpen(
  pathname: string,
  hasPermission: (perm: string) => boolean
): boolean {
  const match = routeAccessFor(pathname)

  if (!match) {
    return false // Fail closed: unlisted routes return false
  }

  if (match.requires.length === 0) {
    return true // Any signed-in user
  }

  return match.requires.some((perm) => hasPermission(perm))
}

