import { describe, expect, it } from "bun:test"
import * as fs from "node:fs"
import * as path from "node:path"
import { GitBranch } from "lucide-react"
import {
  activeNavHref,
  canOpen,
  filterNavSectionsForDisabledModules,
  filterNavSectionsForInstallMode,
  isHiddenInBiOnly,
  NAV_GROUPS,
  pageTitleFor,
  ROUTE_ACCESS,
  routeMatches,
  visibleNavGroups,
  type NavGroup,
} from "./nav-config"

/**
 * Normalizes a file path from `src/app` into its App Router route pattern:
 * - strips `src/app/`
 * - strips `page.tsx`
 * - removes Next.js route groups like `(admin)`, `(data)`, etc.
 */
function fileToRoutePattern(filePath: string): string {
  const relative = path.relative("src/app", filePath)
  const segments = relative
    .replace(/\\/g, "/")
    .replace(/\/page\.tsx$/, "")
    .replace(/^page\.tsx$/, "")
    .split("/")
    .filter((seg) => !seg.startsWith("(") || !seg.endsWith(")"))
    .filter(Boolean)

  return "/" + segments.join("/")
}

function findPageFiles(dir: string): string[] {
  let pages: string[] = []
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      pages = pages.concat(findPageFiles(full))
    } else if (entry.name === "page.tsx") {
      pages.push(full)
    }
  }
  return pages
}

const PUBLIC_PREFIXES = ["/login", "/public", "/embed", "/render"]

function isPublicRoute(pattern: string): boolean {
  return PUBLIC_PREFIXES.some((p) => pattern === p || pattern.startsWith(`${p}/`))
}

function isRedirectPage(filePath: string): boolean {
  const content = fs.readFileSync(filePath, "utf-8")
  return content.includes("redirect(")
}

describe("ADM-13 D7: nav-config access map and drift tests", () => {
  it("globs src/app/**/page.tsx and every non-public, non-redirect page has a ROUTE_ACCESS entry", () => {
    const pages = findPageFiles("src/app")
    expect(pages.length).toBeGreaterThan(0)

    const missingEntries: { file: string; pattern: string }[] = []

    for (const pageFile of pages) {
      if (isRedirectPage(pageFile)) continue

      const routePattern = fileToRoutePattern(pageFile)
      if (isPublicRoute(routePattern)) continue

      const exists = ROUTE_ACCESS.some((entry) => entry.pattern === routePattern)
      if (!exists) {
        missingEntries.push({ file: pageFile, pattern: routePattern })
      }
    }

    expect(missingEntries).toEqual([])
  })

  it("validates that every permission in requires exists in permissions.json", () => {
    const permissionsPath = path.resolve(
      "rust/crates/lakehouse-api/tests/fixtures/permissions.json"
    )
    const raw = fs.readFileSync(permissionsPath, "utf-8")
    const catalog: { name: string }[] = JSON.parse(raw)
    const validPerms = new Set(catalog.map((p) => p.name))

    const allRequires: string[] = []

    for (const entry of ROUTE_ACCESS) {
      allRequires.push(...entry.requires)
    }
    for (const group of NAV_GROUPS) {
      for (const item of group.items) {
        allRequires.push(...item.requires)
      }
    }

    const invalid = allRequires.filter((p) => !validPerms.has(p))
    expect(invalid).toEqual([])
  })

  describe("canOpen function", () => {
    it("fails closed on unlisted routes", () => {
      const hasAll = () => true
      expect(canOpen("/some/random/unlisted/route", hasAll)).toBe(false)
      expect(canOpen("/admin/nonexistent", hasAll)).toBe(false)
    })

    it("allows any signed-in user on routes with requires: []", () => {
      const hasNone = () => false
      expect(canOpen("/account/change-password", hasNone)).toBe(true)
    })

    it("requires specific permission for gated routes", () => {
      const viewerPerms = (p: string) => p === "dashboard:read"
      expect(canOpen("/dashboards", viewerPerms)).toBe(true)
      expect(canOpen("/dashboards/browse", viewerPerms)).toBe(true)
      expect(canOpen("/dashboards/metrics", viewerPerms)).toBe(true)
      expect(canOpen("/dashboards/sales-123", viewerPerms)).toBe(true)

      expect(canOpen("/catalog", viewerPerms)).toBe(false)
      expect(canOpen("/query-studio", viewerPerms)).toBe(false)
      expect(canOpen("/admin/users", viewerPerms)).toBe(false)
    })

    it("matches dynamic route patterns correctly", () => {
      const catalogPerms = (p: string) => p === "catalog:read"
      expect(canOpen("/data/assets/customers", catalogPerms)).toBe(true)
      expect(canOpen("/lakehouse/tables/bronze/events", catalogPerms)).toBe(true)

      const pipelinePerms = (p: string) => p === "pipeline:read"
      expect(canOpen("/pipelines/orders-etl", pipelinePerms)).toBe(true)
      expect(canOpen("/pipelines/orders-etl/edit", (p: string) => p === "pipeline:write")).toBe(
        true
      )
    })

    // QA LH-DATA-15-03 F2 (GOV-11, DEC-20): a `query:read` grant made from a
    // table opens that table's page; the API decides which table, so the
    // console lets the permission through and the catalog list stays as it
    // was.
    it("opens a table's page for query:read, and not the catalog", () => {
      const queryReader = (p: string) => p === "query:read"
      expect(canOpen("/data/assets/customers", queryReader)).toBe(true)
      expect(canOpen("/catalog", queryReader)).toBe(false)

      const dashboardViewer = (p: string) => p === "dashboard:read"
      expect(canOpen("/data/assets/customers", dashboardViewer)).toBe(false)
      expect(canOpen("/catalog", dashboardViewer)).toBe(false)
    })

    it("gates the WEB-7 form pages with the permission their submit route needs", () => {
      const reader = (p: string) => p === "identity:read" || p === "catalog:read"
      const identityWriter = (p: string) => p === "identity:write"
      const governanceWriter = (p: string) => p === "governance:write"
      const queryReader = (p: string) => p === "query:read"
      const sqlAuthor = (p: string) => p === "dashboard:sql"

      // A reader who may open the list cannot reach the form ...
      expect(canOpen("/admin/users/invite", reader)).toBe(false)
      expect(canOpen("/admin/roles/new", reader)).toBe(false)
      expect(canOpen("/admin/roles/r1/edit", reader)).toBe(false)
      expect(canOpen("/admin/tenants/new", reader)).toBe(false)
      expect(canOpen("/admin/service-identities/new", reader)).toBe(false)
      expect(canOpen("/admin/settings/tag-keys/new", reader)).toBe(false)
      expect(canOpen("/admin/settings/tag-keys/data_domain/edit", reader)).toBe(false)
      expect(canOpen("/governance/data-quality/rules/new", reader)).toBe(false)
      // ... and a writer can, on the permission the API route takes.
      expect(canOpen("/admin/users/invite", identityWriter)).toBe(true)
      expect(canOpen("/admin/roles/new", identityWriter)).toBe(true)
      expect(canOpen("/admin/roles/r1/edit", identityWriter)).toBe(true)
      expect(canOpen("/admin/tenants/new", identityWriter)).toBe(true)
      expect(canOpen("/admin/service-identities/new", identityWriter)).toBe(true)
      expect(canOpen("/admin/settings/tag-keys/new", governanceWriter)).toBe(true)
      expect(canOpen("/admin/settings/tag-keys/data_domain/edit", governanceWriter)).toBe(true)
      expect(canOpen("/governance/data-quality/rules/new", governanceWriter)).toBe(true)

      // WEB-7 T5: saving a query is `query:read` (POST /api/query/saved), and
      // saving an SQL source is `dashboard:sql` (POST /api/dashboard/sources).
      expect(canOpen("/query-studio/save", queryReader)).toBe(true)
      expect(canOpen("/query-studio/save", sqlAuthor)).toBe(false)
      expect(canOpen("/query-studio/save-source", sqlAuthor)).toBe(true)
      expect(canOpen("/query-studio/save-source", queryReader)).toBe(false)
    })

    // GOV-1 Decision 9: `GET /api/governance/audit` answers 403 without
    // `audit:read`, so the menu entry and the route follow that permission.
    // `governance:read` (every role holds it) no longer opens the audit page.
    it("shows the Audit Log entry and opens /audit only with audit:read", () => {
      const menuEntries = (hasPermission: (p: string) => boolean) =>
        NAV_GROUPS.flatMap((g) => g.items)
          .filter((it) => canOpen(it.href, hasPermission))
          .map((it) => it.title)
      const analyst = (p: string) => p === "governance:read"
      const auditor = (p: string) => p === "governance:read" || p === "audit:read"

      expect(menuEntries(analyst)).not.toContain("Audit Log")
      expect(canOpen("/audit", analyst)).toBe(false)

      expect(menuEntries(auditor)).toContain("Audit Log")
      expect(canOpen("/audit", auditor)).toBe(true)
    })

    it("lists the Audit Log menu item under audit:read", () => {
      const item = NAV_GROUPS.flatMap((g) => g.items).find((it) => it.href === "/audit")
      expect(item?.requires).toEqual(["audit:read"])
    })

    // OPS-8 part B: `GET /api/usage/queries` answers 403 without `usage:read`,
    // so the menu entry and the route follow that permission.
    it("shows the Usage entry and opens /usage only with usage:read", () => {
      const menuEntries = (hasPermission: (p: string) => boolean) =>
        NAV_GROUPS.flatMap((g) => g.items)
          .filter((it) => canOpen(it.href, hasPermission))
          .map((it) => it.title)
      const analyst = (p: string) => p === "governance:read"
      const reader = (p: string) => p === "governance:read" || p === "usage:read"

      expect(menuEntries(analyst)).not.toContain("Usage")
      expect(canOpen("/usage", analyst)).toBe(false)

      expect(menuEntries(reader)).toContain("Usage")
      expect(canOpen("/usage", reader)).toBe(true)
    })

    it("lists the Usage menu item in Monitoring under usage:read", () => {
      const monitoring = NAV_GROUPS.find((g) => g.label === "Monitoring")
      const item = monitoring?.items.find((it) => it.href === "/usage")
      expect(item?.title).toBe("Usage")
      expect(item?.requires).toEqual(["usage:read"])
    })

    // SEC-66: these two pages used to be `requires: []`, so any signed-in
    // user — a Dashboard Viewer included — could open them by address while
    // the API moved behind gold:read / agent:read. The map must follow the
    // API, not the old sidebar omission.
    it("opens the Gold and agent run pages only with their SEC-66 read grants", () => {
      const dashboardViewer = (p: string) => p === "dashboard:read"
      const goldReader = (p: string) => p === "gold:read"
      const agentReader = (p: string) => p === "agent:read"

      for (const path of ["/gold-exports", "/agents/runs/run-x"]) {
        expect(canOpen(path, dashboardViewer)).toBe(false)
      }

      expect(canOpen("/gold-exports", goldReader)).toBe(true)
      expect(canOpen("/gold-exports", agentReader)).toBe(false)
      expect(canOpen("/agents/runs/run-x", agentReader)).toBe(true)
      expect(canOpen("/agents/runs/run-x", goldReader)).toBe(false)
    })

    it("supports any-of permission checks", () => {
      const hasAlertWrite = (p: string) => p === "alert:write"
      const hasAlertRead = (p: string) => p === "alert:read"
      const hasNeither = (p: string) => p === "query:read"

      expect(canOpen("/alerts", hasAlertWrite)).toBe(true)
      expect(canOpen("/alerts", hasAlertRead)).toBe(true)
      expect(canOpen("/alerts", hasNeither)).toBe(false)
    })
  })

  describe("the page title of a path no menu item names", () => {
    // ADM-2 decision 13: the navbar passes the workspace's own name as the
    // fallback, so a page the menu does not name is not called after the
    // product. The function stays pure: the fallback comes in as an
    // argument, never from a hook inside it.
    it("falls back to the caller's fallback, and a named page still reads its menu title", () => {
      // Without a fallback the product's own name stands in.
      expect(pageTitleFor("/no/such/page")).toBe("RantAI Lakehouse")
      expect(pageTitleFor("/no/such/page", "Acme Data")).toBe("Acme Data")
      // A page a menu item does name still reads that item's title.
      expect(pageTitleFor("/catalog", "Acme Data")).toBe("Catalog")
      expect(pageTitleFor("/dashboards/browse", "Acme Data")).toBe("All Dashboards")
    })
  })

  describe("routeMatches helper", () => {
    it("matches exact paths", () => {
      expect(routeMatches("/catalog", "/catalog")).toBe(true)
      expect(routeMatches("/catalog", "/catalog/")).toBe(true)
      expect(routeMatches("/catalog", "/query-studio")).toBe(false)
    })

    it("matches parameterized paths", () => {
      expect(routeMatches("/dashboards/[id]", "/dashboards/my-board")).toBe(true)
      expect(
        routeMatches(
          "/lakehouse/tables/[namespace]/[table]",
          "/lakehouse/tables/db/tbl"
        )
      ).toBe(true)
      expect(routeMatches("/dashboards/[id]", "/dashboards/my-board/extra")).toBe(
        false
      )
    })
  })
})

// WEB-18 (owner 2026-11-14): the chats are listed in a conversation's sidebar, so History has
// no entry and no page; its old address is a redirect, open to whoever reaches it.
describe("WEB-18: no History page", () => {
  it("has no History entry, and a conversation highlights no menu row", () => {
    const hrefs = NAV_GROUPS.flatMap((g) => g.items.map((it) => it.href))
    expect(hrefs).not.toContain("/copilot/history")
    expect(NAV_GROUPS.map((g) => g.label)).not.toContain("History")
    expect(activeNavHref("/copilot")).toBeUndefined()
  })

  it("keeps /copilot/history only as an HTTP redirect to the newest conversation", async () => {
    // A page calling `redirect()` would be swallowed by `RouteGuard` for an unlisted address,
    // so the redirect is the server's (`next.config.ts`), and there is no page and no entry.
    const { default: nextConfig } = await import("../../../next.config")
    const redirects = (await nextConfig.redirects?.()) ?? []
    expect(redirects).toContainEqual({ source: "/copilot/history", destination: "/copilot?open=latest", permanent: false })
    expect(fs.existsSync("src/app/copilot/history/page.tsx")).toBe(false)
    expect(ROUTE_ACCESS.some((e) => e.pattern === "/copilot/history")).toBe(false)
  })

  // BLD-34: `/pipelines/new` is an address people and old links still type;
  // it opens the create page instead of the "Service unavailable" dynamic
  // pipeline page. Same HTTP redirect as `/copilot/history`, so RouteGuard
  // never mounts the dynamic route with id `new`.
  it("keeps /pipelines/new as an HTTP redirect to /pipelines/create", async () => {
    const { default: nextConfig } = await import("../../../next.config")
    const redirects = (await nextConfig.redirects?.()) ?? []
    expect(redirects).toContainEqual({ source: "/pipelines/new", destination: "/pipelines/create", permanent: false })
    expect(fs.existsSync("src/app/(build)/pipelines/new/page.tsx")).toBe(false)
  })
})

describe("BI-44: navigation in a bi-only installation", () => {
  it("recognises warehouse-only hrefs, including their child routes", () => {
    for (const href of ["/pipelines", "/storage", "/lakehouse", "/uploads", "/gold", "/gold-exports"]) {
      expect(isHiddenInBiOnly(href)).toBe(true)
    }
    expect(isHiddenInBiOnly("/pipelines/create")).toBe(true)
    expect(isHiddenInBiOnly("/lakehouse/tables/db/orders")).toBe(true)
  })

  it("keeps the BI, governance and administration hrefs visible", () => {
    // WEB-18 removed the History nav entry (its redirect is covered above), so it is not
    // in NAV_GROUPS any more; the other BI-visible hrefs stay.
    for (const href of [
      "/",
      "/dashboards",
      "/catalog",
      "/query-studio",
      "/connectors",
      "/governance/policies",
      "/admin/settings",
    ]) {
      expect(isHiddenInBiOnly(href)).toBe(false)
    }
    // A path boundary matters: a different page that merely starts with
    // a hidden word is not the hidden page.
    expect(isHiddenInBiOnly("/pipelines-extra")).toBe(false)
    expect(isHiddenInBiOnly("/")).toBe(false)
  })

  it("returns the very same sections for full, absent, empty and unknown modes", () => {
    for (const mode of ["full", undefined, "", "something-else"]) {
      expect(filterNavSectionsForInstallMode(NAV_GROUPS, mode)).toBe(NAV_GROUPS)
    }
  })

  it("hides only the warehouse-only pages in bi-only, without changing the source groups", () => {
    const filtered = filterNavSectionsForInstallMode(NAV_GROUPS, "bi-only")
    const hrefs = filtered.flatMap((group) => group.items.map((item) => item.href))

    expect(hrefs).not.toContain("/pipelines")
    expect(hrefs).not.toContain("/gold-exports")
    expect(filtered.some((group) => group.label === "Build")).toBe(false)
    for (const kept of [
      "/",
      "/dashboards",
      "/catalog",
      "/query-studio",
      "/connectors",
      "/governance/policies",
      "/admin/settings",
    ]) {
      expect(hrefs).toContain(kept)
    }
    expect(NAV_GROUPS.some((group) => group.label === "Build")).toBe(true)
    expect(NAV_GROUPS.flatMap((group) => group.items).some((item) => item.href === "/pipelines")).toBe(true)
  })

  it("drops a group that would be left with no items", () => {
    const section: NavGroup = {
      label: "Build",
      items: [{ title: "Pipelines", href: "/pipelines", icon: GitBranch, requires: [] }],
    }
    expect(filterNavSectionsForInstallMode([section], "bi-only")).toEqual([])
  })
})

// ADM-5 D14: each switchable nav entry names its module; the core entries
// decision 2 protects carry none and are never hidden.
describe("ADM-5: navigation with modules switched off", () => {
  const items = (groups: NavGroup[]) => groups.flatMap((group) => group.items)

  it("maps each switchable nav entry to its module and leaves the core entries unguarded", () => {
    const byHref = new Map(NAV_GROUPS.flatMap((g) => g.items).map((item) => [item.href, item]))
    expect(byHref.get("/dashboards")?.module).toBe("dashboards")
    expect(byHref.get("/query-studio")?.module).toBe("query_studio")
    expect(byHref.get("/pipelines")?.module).toBe("pipelines")
    expect(byHref.get("/governance/policies")?.module).toBe("governance")
    expect(byHref.get("/governance/data-quality")?.module).toBe("governance")
    expect(byHref.get("/governance/approvals")?.module).toBe("governance")
    expect(byHref.get("/alerts")?.module).toBe("alerts")

    for (const core of ["/", "/catalog", "/connectors", "/health", "/audit", "/admin/users", "/admin/settings"]) {
      expect(byHref.get(core)?.module).toBeUndefined()
    }
  })

  it("hides a switched-off module's entries, drops its empty group, and keeps core entries", () => {
    const visible = visibleNavGroups(NAV_GROUPS, { disabledModules: ["pipelines", "dashboards"] })
    const hrefs = visible.flatMap((group) => group.items.map((item) => item.href))
    expect(hrefs).not.toContain("/pipelines")
    expect(hrefs).not.toContain("/dashboards")
    expect(visible.some((group) => group.label === "Build")).toBe(false)
    for (const kept of ["/", "/catalog", "/connectors", "/health", "/audit", "/admin/settings"]) {
      expect(hrefs).toContain(kept)
    }
    // The source groups are untouched.
    expect(NAV_GROUPS.flatMap((g) => g.items).some((item) => item.href === "/pipelines")).toBe(true)
  })

  it("combines the module filter with the BI-44 install-mode and ADM-13 permission filters", () => {
    const visible = visibleNavGroups(NAV_GROUPS, {
      installMode: "bi-only",
      disabledModules: ["alerts", "governance"],
      hasPermission: (permission) => ["catalog:read", "alert:read", "pipeline:read", "policy:read"].includes(permission),
    })
    const hrefs = items(visible).map((item) => item.href)
    expect(hrefs).toContain("/catalog")
    // Hidden by bi-only, by the module switch, and by permissions respectively.
    expect(hrefs).not.toContain("/pipelines")
    expect(hrefs).not.toContain("/alerts")
    expect(hrefs).not.toContain("/governance/policies")
    expect(hrefs).not.toContain("/dashboards")
  })

  it("drops a group left with no items and returns the same array when nothing is disabled", () => {
    const section: NavGroup = {
      label: "Build",
      items: [{ title: "Pipelines", href: "/pipelines", icon: GitBranch, requires: [], module: "pipelines" }],
    }
    expect(filterNavSectionsForDisabledModules([section], ["pipelines"])).toEqual([])
    expect(filterNavSectionsForDisabledModules(NAV_GROUPS, [])).toBe(NAV_GROUPS)
    expect(filterNavSectionsForDisabledModules(NAV_GROUPS)).toBe(NAV_GROUPS)
  })
})
