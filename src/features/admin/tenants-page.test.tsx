// ADM-30 / QA LH-EXTRA-06: the Tenants page row menu gains Add member —
// pick an active console user not already in the tenant, add them through
// the existing identity tenant route, and report a refusal honestly.
//
// `AuthProvider` reaches `next/navigation`; mock it at the module boundary
// before the imports resolve, exactly as `users-page.test.tsx` does.
let search = new URLSearchParams()
mock.module("next/navigation", () => ({
  usePathname: () => "/admin/tenants",
  useSearchParams: () => search,
  useRouter: () => ({
    push: () => {},
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, it, mock } from "bun:test"
import { TableProviders } from "@/components/app-shell/table-providers"
import { AuthProvider } from "@/features/auth/auth-provider"
import type { Tenant, User } from "@/services/contracts/identity"
import { TenantsPage } from "./tenants-page"

const originalFetch = global.fetch

type FetchCall = {
  url: string
  method: string
  body?: string
}

let fetchCalls: FetchCall[] = []

const MERIDIAN_RETAIL_ID = "11111111-1111-4111-8111-000000000002"
const MERIDIAN_GROUP_ID = "11111111-1111-4111-8111-000000000001"

const TENANTS: Tenant[] = [
  {
    id: MERIDIAN_RETAIL_ID,
    name: "Meridian Retail",
    slug: "meridian-retail",
    plan: "Enterprise",
    residency: "Jakarta (ID)",
    users: 1,
    agents: 0,
    storageBytes: 0,
    quotaCompute: 0,
    usedCompute: 0,
  },
  {
    id: MERIDIAN_GROUP_ID,
    name: "Meridian Group",
    slug: "meridian-group",
    plan: "Enterprise",
    residency: "Jakarta (ID)",
    users: 1,
    agents: 0,
    storageBytes: 0,
    quotaCompute: 0,
    usedCompute: 0,
  },
]

const USERS: User[] = [
  {
    id: "u-existing",
    name: "Fajar Nugroho",
    username: "fajar",
    email: "fajar@meridian.example",
    status: "active",
    roles: [],
    tenants: ["Meridian Retail"],
    lastActivity: null,
  },
  {
    id: "u-active",
    name: "Budi Santoso",
    username: "budi",
    email: "budi@meridian.example",
    status: "active",
    roles: [],
    tenants: [],
    lastActivity: null,
  },
  {
    id: "u-inactive",
    name: "Sari Nonaktif",
    username: "sari",
    email: "sari@meridian.example",
    status: "inactive",
    roles: [],
    tenants: [],
    lastActivity: null,
  },
  {
    id: "u-other",
    name: "Rina Wijaya",
    username: "rina",
    email: null,
    status: "active",
    roles: [],
    tenants: ["Meridian Labs (sandbox)"],
    lastActivity: null,
  },
]

afterEach(() => {
  cleanup()
  global.fetch = originalFetch
  fetchCalls = []
  localStorage.clear()
  search = new URLSearchParams()
})

beforeEach(() => {
  fetchCalls = []
  localStorage.clear()
})

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  })
}

function setupFetch(opts: {
  permissions?: string[]
  addMemberStatus?: number
  addMemberError?: string
  tenantsStatus?: number
} = {}): void {
  fetchCalls = []
  global.fetch = mock(
    async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url
      const method = init?.method ?? "GET"
      fetchCalls.push({
        url,
        method,
        body: init?.body === undefined ? undefined : String(init.body),
      })

      if (url.includes("/api/auth/me")) {
        return jsonResponse({
          id: "u1",
          name: "Test Admin",
          email: null,
          roles: ["admin"],
          permissions: opts.permissions ?? ["identity:write", "*:*"],
          tenants: [{ id: MERIDIAN_RETAIL_ID, name: "Meridian Retail", slug: "meridian-retail" }],
        })
      }

      if (method === "PUT" && url.includes("/api/identity/users/") && url.includes("/tenants/")) {
        const status = opts.addMemberStatus ?? 200
        if (status >= 400) {
          return jsonResponse({ error: opts.addMemberError ?? "add failed" }, status)
        }
        const userId = url.split("/users/")[1]?.split("/tenants/")[0]
        const user = USERS.find((candidate) => candidate.id === userId)
        return jsonResponse(
          user ? { ...user, tenants: [...user.tenants, "Meridian Retail"] } : USERS[1],
          status
        )
      }

      if (method === "GET" && url.includes("/api/identity/tenants")) {
        const status = opts.tenantsStatus ?? 200
        if (status >= 400) {
          return jsonResponse({ error: "tenants failed" }, status)
        }
        return jsonResponse(TENANTS, status)
      }

      if (method === "GET" && url.includes("/api/identity/users")) {
        return jsonResponse(USERS, 200)
      }

      return new Response("{}", { status: 200 })
    }
  ) as unknown as typeof fetch
}

function renderPage() {
  return render(
    <TableProviders>
      <AuthProvider>
        <TenantsPage />
      </AuthProvider>
    </TableProviders>
  )
}

/** Open the first tenant row's actions menu. */
async function openTenantMenu() {
  fireEvent.click(screen.getAllByRole("button", { name: /tenant actions/i })[0])
}

function menuItemDisabled(item: HTMLElement): boolean {
  return item.getAttribute("aria-disabled") === "true" || item.hasAttribute("data-disabled")
}

describe("TenantsPage Add member (ADM-30, QA LH-EXTRA-06)", () => {
  it("offers Add member and adds an active user not already in the tenant with the existing PUT", async () => {
    setupFetch()
    renderPage()
    await waitFor(() => expect(screen.getByText("Meridian Retail")).toBeDefined())

    await openTenantMenu()
    fireEvent.click(await screen.findByRole("menuitem", { name: /add member/i }))

    const dialog = await screen.findByRole("dialog")
    expect(dialog.textContent).toContain("Add an active user to Meridian Retail.")

    // Only active users not already in the tenant are offered.
    expect(screen.getByText("Budi Santoso")).toBeDefined()
    expect(screen.getByText("Rina Wijaya")).toBeDefined()
    expect(screen.queryByText("Fajar Nugroho")).toBeNull()
    expect(screen.queryByText("Sari Nonaktif")).toBeNull()

    fireEvent.click(screen.getByRole("button", { name: "Add Budi Santoso" }))

    await waitFor(() => {
      const put = fetchCalls.find(
        (c) =>
          c.method === "PUT" &&
          c.url.endsWith(`/api/identity/users/u-active/tenants/${MERIDIAN_RETAIL_ID}`)
      )
      expect(put).toBeDefined()
      // The route takes no body; the user and tenant are in the path.
      expect(put?.body).toBeUndefined()
    })
    expect(await screen.findByText("Added Budi Santoso.")).toBeDefined()
    // The added user is no longer offered in the same dialog.
    expect(screen.queryByRole("button", { name: "Add Budi Santoso" })).toBeNull()
    // The tenant list reloads so the row's derived user count refreshes.
    await waitFor(() =>
      expect(
        fetchCalls.filter(
          (c) => c.method === "GET" && c.url.includes("/api/identity/tenants")
        ).length
      ).toBeGreaterThanOrEqual(2)
    )
  })

  it("shows the API's refusal in the dialog and leaves the user in the picker", async () => {
    setupFetch({ addMemberStatus: 404, addMemberError: "tenant not found" })
    renderPage()
    await waitFor(() => expect(screen.getByText("Meridian Retail")).toBeDefined())

    await openTenantMenu()
    fireEvent.click(await screen.findByRole("menuitem", { name: /add member/i }))
    fireEvent.click(await screen.findByRole("button", { name: "Add Budi Santoso" }))

    const alert = await screen.findByRole("alert")
    expect(alert.textContent).toBe("tenant not found")
    expect(screen.getByRole("button", { name: "Add Budi Santoso" })).toBeDefined()
  })

  it("disables Add member without identity:write", async () => {
    setupFetch({ permissions: ["identity:read"] })
    renderPage()
    await waitFor(() => expect(screen.getByText("Meridian Retail")).toBeDefined())

    await openTenantMenu()
    const item = await screen.findByRole("menuitem", { name: /add member/i })
    expect(menuItemDisabled(item)).toBe(true)
  })
})
