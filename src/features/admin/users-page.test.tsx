// ADM-3 D6: the invite MUST show the server-generated temporary password
// in a Dialog exactly once, MUST clear it when the dialog closes, MUST
// never persist it to localStorage, and the "Reset password" action MUST
// show a new one the same way.
//
// `AuthProvider` (the parent of `useAuth()`) calls `usePathname()` and
// `useRouter()` at the top of its component (auth-provider.tsx:140-141).
// Both hooks throw or expect a Next.js AppRouter context in a bare
// happy-dom environment, so stub `next/navigation` at the module boundary
// before any import resolves. `mock.module` is hoisted to the top of the
// file by bun's test runner, so the stub is in place before the `import`
// statements below pull in `AuthProvider`.
//
// `useSearchParams` is stubbed too: the Advanced Data Table's
// `useTableUrlState` reads it for page/sort/filter state, and the real
// hook returns `null` outside a Router context, which crashed every test
// in this file at `searchParams.get`.
// WEB-3 S3-D7: `search` is the address's query, so a test can open `?tab=sessions`.
let search = new URLSearchParams()
mock.module("next/navigation", () => ({
  usePathname: () => "/admin/users",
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
import { afterEach, beforeEach, describe, expect, it, mock, spyOn } from "bun:test"
import { toast } from "sonner"
import { AuthProvider } from "@/features/auth/auth-provider"
import { TableProviders } from "@/components/app-shell/table-providers"
import type { User } from "@/services"
import { rememberInvitePassword, takeInvitePassword } from "./invite-password"
import { UsersPage } from "./users-page"

const originalFetch = global.fetch

type FetchCall = {
  url: string
  method: string
  /** The request body, when there was one (ADM-4 D1's role change). */
  body?: string
}

let fetchCalls: FetchCall[] = []

// These stand in for the server-generated passwords the API hands out.
// They are deliberately low-entropy and obviously fake: a random-looking
// value here reads as a credential to the secret scanner (`generic-api-key`
// on the `PASSWORD` keyword), and a test fixture must never look like a
// leaked secret. PR #341 gitleaks.
const TEMPORARY_PASSWORD = "test-only-temporary-password"
const RESET_PASSWORD = "test-only-reset-password"

// The row every test starts from. Typed as the contract's `User` so a test
// can flip `status` (ADM-4 D3's inactive user) without widening a literal.
const ROW: User = {
  id: "11111111-1111-4111-8111-000000000001",
  name: "Rina Wijaya",
  username: "rina",
  email: "rina@meridian.example",
  status: "active",
  roles: ["Analyst"],
  tenants: ["Meridian Retail"],
  lastActivity: null,
}

/**
 * The roles that exist (ADM-4 D7: the role editor offers every role the
 * deployment has, not only the ones this user holds).
 */
const ROLES = [
  {
    id: "22222222-2222-4222-8222-000000000001",
    name: "Analyst",
    members: 24,
    permissions: "query:read",
    description: "Read governed data.",
  },
  {
    id: "22222222-2222-4222-8222-000000000002",
    name: "Approver",
    members: 4,
    permissions: "agent:approve",
    description: "Approve agent actions.",
  },
]

/**
 * The tenants that exist (ADM-4 D2/D7: the user carries tenant NAMES,
 * and the route needs the id behind each one).
 */
const TENANTS = [
  {
    id: "11111111-1111-4111-8111-000000000002",
    name: "Meridian Retail",
    slug: "meridian-retail",
    plan: "Enterprise",
    residency: "Jakarta (ID)",
    users: 3,
    agents: 0,
    storageBytes: 0,
    quotaCompute: 0,
    usedCompute: 0,
  },
  // ADM-23 / QA LH-EXTRA-06: the tenant the add dialog offers, and one the
  // caller does not manage (used by the narrowed-picker test).
  {
    id: "11111111-1111-4111-8111-000000000001",
    name: "Meridian Group",
    slug: "meridian-group",
    plan: "Enterprise",
    residency: "Jakarta (ID)",
    users: 3,
    agents: 0,
    storageBytes: 0,
    quotaCompute: 0,
    usedCompute: 0,
  },
  {
    id: "11111111-1111-4111-8111-000000000004",
    name: "Meridian Labs (sandbox)",
    slug: "meridian-labs",
    plan: "Trial",
    residency: "Singapore (SG)",
    users: 0,
    agents: 0,
    storageBytes: 0,
    quotaCompute: 0,
    usedCompute: 0,
  },
]

afterEach(() => {
  // Same caveat as `sessions-page.test.tsx`: testing-library v16 stopped
  // auto-cleaning between tests, so the previous `it`'s `<UsersPage />`
  // (and its `<Dialog>` portal) would otherwise still be in the DOM when
  // the next `it` rendered — `getByRole("button", { name: /user actions/i })`
  // would then find two matching buttons and throw "Found multiple
  // elements".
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

/**
 * Stubs every fetch the page actually issues:
 * - GET  /api/auth/me            → AuthProvider's load() (we need a
 *                                  principal with `identity:write` so
 *                                  the invite and reset actions are
 *                                  enabled)
 * - GET  /api/identity/users     → the table's list call
 * - GET  /api/identity/roles     → the role editor's list (ADM-4 D7)
 * - GET  /api/identity/tenants   → the tenant remover's list (ADM-4 D2)
 * - POST /api/identity/users     → the invite; the response carries the
 *                                  server-generated temporary password
 * - POST /api/identity/users/{id}/reset-password
 *                                → the reset; the response carries a
 *                                  NEW temporary password
 * - PUT  /api/identity/users/{id}/roles
 *                                → the role change (ADM-4 D1)
 * - PUT  /api/identity/users/{id}/tenants/{tenant_id}
 *                                → giving a user a tenant (ADM-23)
 * - DELETE /api/identity/users/{id}/tenants/{tenant_id}
 *                                → the tenant removal (ADM-4 D2)
 * - POST /api/identity/users/{id}/deactivate and /reactivate
 *                                → the status switch (ADM-4 D3)
 *
 * Other paths return an empty 200 so a stray fetch from a future
 * contributor surfaces in the failure message rather than a swallowed
 * `undefined`.
 */
function setupFetch(opts: {
  inviteStatus?: number
  resetStatus?: number
  rolesStatus?: number
  tenantsStatus?: number
  setRolesStatus?: number
  addTenantStatus?: number
  /** ADM-30: the DELETE refusal (last tenant) the confirmation shows. */
  removeTenantStatus?: number
  removeTenantError?: string
  deactivateStatus?: number
  /** QA LH-ADM-11-04 (ADM-20): the identity edit's answer (409 duplicates). */
  updateStatus?: number
  row?: typeof ROW
  /** The caller's permissions (`GET /api/auth/me`); `*:*` by default. */
  permissions?: string[]
  /** The tenants the caller belongs to — the only ones it may add to
   *  without `*:*` (ADM-23 / QA LH-EXTRA-06). */
  principalTenantIds?: string[]
} = {}): void {
  const row = opts.row ?? ROW
  fetchCalls = []
  global.fetch = mock(
    async (input: RequestInfo | URL, init?: RequestInit) => {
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
          name: "Test",
          email: null,
          roles: ["admin"],
          permissions: opts.permissions ?? ["identity:write", "*:*"],
          tenants: TENANTS.filter(
            (tenant) => (opts.principalTenantIds ?? []).includes(tenant.id)
          ).map((tenant) => ({ id: tenant.id, name: tenant.name, slug: tenant.slug })),
        })
      }

      // ADM-4 D1: the role change. The body carries the user's COMPLETE
      // role set, so the answer echoes it back.
      if (method === "PUT" && url.includes("/roles")) {
        const status = opts.setRolesStatus ?? 200
        if (status >= 400) {
          return jsonResponse({ error: "role change failed" }, status)
        }
        const body = JSON.parse(String(init?.body ?? "{}")) as { roles?: string[] }
        return jsonResponse({ ...row, roles: body.roles ?? row.roles }, status)
      }

      // ADM-4 D2 / ADM-30: the tenant removal. The answer no longer lists
      // the tenant.
      if (method === "DELETE" && url.includes("/tenants/")) {
        const status = opts.removeTenantStatus ?? 200
        if (status >= 400) {
          return jsonResponse(
            { error: opts.removeTenantError ?? "remove failed" },
            status
          )
        }
        const tenantId = url.split("/tenants/")[1]
        const removedName = TENANTS.find((tenant) => tenant.id === tenantId)?.name
        return jsonResponse(
          { ...row, tenants: row.tenants.filter((name) => name !== removedName) },
          status
        )
      }

      // ADM-23 / QA LH-EXTRA-06: giving a user a tenant. The answer lists
      // the tenant it was given.
      if (method === "PUT" && url.includes("/tenants/")) {
        const status = opts.addTenantStatus ?? 200
        if (status >= 400) {
          return jsonResponse({ error: "add failed" }, status)
        }
        return jsonResponse(
          { ...row, tenants: [...row.tenants, "Meridian Group"] },
          status
        )
      }

      // ADM-4 D3: the status switch.
      if (method === "POST" && url.endsWith("/deactivate")) {
        const status = opts.deactivateStatus ?? 200
        if (status >= 400) {
          return jsonResponse({ error: "deactivate failed" }, status)
        }
        return jsonResponse({ ...row, status: "inactive" }, status)
      }
      if (method === "POST" && url.endsWith("/reactivate")) {
        return jsonResponse({ ...row, status: "active" }, 200)
      }

      if (method === "GET" && url.includes("/api/identity/roles")) {
        const status = opts.rolesStatus ?? 200
        if (status >= 400) {
          return jsonResponse({ error: "roles failed" }, status)
        }
        return jsonResponse(ROLES, status)
      }
      if (method === "GET" && url.includes("/api/identity/tenants")) {
        const status = opts.tenantsStatus ?? 200
        if (status >= 400) {
          return jsonResponse({ error: "tenants failed" }, status)
        }
        return jsonResponse(TENANTS, status)
      }

      if (url.includes("/api/auth/password-rules")) {
        return jsonResponse({ minLength: 8, maxLength: 1024 })
      }

      if (method === "PATCH" && url.includes("/api/identity/users/")) {
        const status = opts.updateStatus ?? 200
        if (status >= 400) {
          // The server's own sentence for a duplicate identifier
          // (`lakehouse_store::identity::update_user_identity_in_tx`).
          return jsonResponse({ error: "Username already in use" }, status)
        }
        const body = JSON.parse(String(init?.body ?? "{}")) as {
          username?: string
          email?: string | null
        }
        return jsonResponse({ ...row, ...body }, status)
      }

      if (method === "POST" && url.endsWith("/reset-password")) {
        const status = opts.resetStatus ?? 200
        if (status >= 400) {
          return jsonResponse({ error: "reset failed" }, status)
        }
        return jsonResponse({ temporaryPassword: RESET_PASSWORD }, status)
      }

      if (method === "POST" && url.endsWith("/api/identity/users")) {
        const status = opts.inviteStatus ?? 200
        if (status >= 400) {
          return jsonResponse({ error: "invite failed" }, status)
        }
        const body = JSON.parse(String(init?.body ?? "{}")) as {
          name?: string
          username?: string
          email?: string | null
          roles?: string[]
          tenants?: string[]
          password?: { mode?: string; value?: string }
          mustChangePassword?: boolean
        }
        const tempPassword =
          body.password?.mode === "set" ? null : TEMPORARY_PASSWORD
        return jsonResponse(
          {
            ...ROW,
            id: "22222222-2222-4222-8222-000000000002",
            name: body.name ?? "New User",
            username: body.username ?? "newuser",
            email: body.email ?? null,
            temporaryPassword: tempPassword,
          },
          status
        )
      }

      if (url.includes("/api/identity/users")) {
        return jsonResponse([row])
      }

      // WEB-3 S3-D7: the Sessions tab's list.
      if (method === "GET" && url.includes("/api/auth/sessions")) {
        return jsonResponse([
          {
            id: "s1",
            userId: "u1",
            userName: "Sesi Pengguna",
            createdAt: "2026-01-01T00:00:00.000Z",
            expiresAt: "2026-01-02T00:00:00.000Z",
            createdIp: null,
            userAgent: null,
          },
        ])
      }

      return new Response("{}", { status: 200 })
    }
  ) as unknown as typeof fetch
}

function renderPage() {
  // `TableProviders` (normally mounted once in the root layout) supplies
  // the `NuqsAdapter` the Advanced Data Table's URL-backed state needs —
  // without it, `useTableMemory`'s `useQueryStates` throws "nuqs requires
  // an adapter" outside a real Next.js app tree.
  return render(
    <TableProviders>
      <AuthProvider>
        <UsersPage />
      </AuthProvider>
    </TableProviders>
  )
}

/** Open the row actions menu and click "Reset password". */
async function resetPassword() {
  // The row menu is a Radix dropdown (`@rantai/design-system/ui/dropdown-menu`),
  // and it opens on the pointer PRESS, not on the click that follows it —
  // a bare `fireEvent.click` is dropped as a stray mouse click.
  fireEvent.pointerDown(screen.getByRole("button", { name: /user actions/i }))
  const item = await screen.findByRole("menuitem", { name: /reset password/i })
  fireEvent.click(item)
}

/** Open the row actions menu and click the item whose name matches. */
async function openRowAction(name: RegExp) {
  fireEvent.pointerDown(screen.getByRole("button", { name: /user actions/i }))
  const item = await screen.findByRole("menuitem", { name })
  fireEvent.click(item)
}

describe("UsersPage reset password (a new password shown once)", () => {
  it("the reset action calls POST /api/identity/users/{id}/reset-password with the row id and shows the new password", async () => {
    setupFetch({})
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await resetPassword()

    const password = await screen.findByTestId("revealed-password")
    expect(password.textContent).toBe(RESET_PASSWORD)
    expect(screen.getByText(/shown once/i)).toBeDefined()
    const call = fetchCalls.find(
      (c) =>
        c.method === "POST" &&
        c.url.endsWith(`/api/identity/users/${ROW.id}/reset-password`)
    )
    expect(call).toBeDefined()
  })

  it("copies the once-shown password over plain http, from inside the dialog", async () => {
    setupFetch({})
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await resetPassword()
    const password = await screen.findByTestId("revealed-password")

    // The staging console is opened by IP over http, where
    // `navigator.clipboard` does not exist (`UX-6`). The copy must fall back
    // to the textarea, and the textarea must be appended inside the open
    // dialog: everything outside it is inert, so a textarea on `document.body`
    // would not be selectable and the copy would fail.
    const clipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard")
    const execCommand = Object.getOwnPropertyDescriptor(document, "execCommand")
    Object.defineProperty(navigator, "clipboard", {
      value: undefined,
      configurable: true,
      writable: true,
    })
    const captured: { value: string; inDialog: boolean }[] = []
    Object.defineProperty(document, "execCommand", {
      value: mock((command: string) => {
        const area = document.activeElement as HTMLTextAreaElement | null
        captured.push({
          value: area?.value ?? "",
          inDialog: area?.closest('[role="dialog"]') !== null,
        })
        return command === "copy"
      }),
      configurable: true,
      writable: true,
    })

    try {
      // `fireEvent.click` does not move focus in happy-dom, while a real
      // click on the button does (Chrome and Firefox focus a button on
      // mousedown), and the helper picks the textarea's host from the active
      // element. Focusing first reproduces the real click.
      const copyButton = screen.getByRole("button", { name: "Copy" })
      copyButton.focus()
      fireEvent.click(copyButton)
      await waitFor(() => expect(captured).toHaveLength(1))
      expect(captured[0]).toEqual({ value: RESET_PASSWORD, inDialog: true })
    } finally {
      if (clipboard) Object.defineProperty(navigator, "clipboard", clipboard)
      else delete (navigator as unknown as Record<string, unknown>).clipboard
      if (execCommand) Object.defineProperty(document, "execCommand", execCommand)
      else delete (document as unknown as Record<string, unknown>).execCommand
    }
    // The password is still on screen with the dialog open.
    expect(password.textContent).toBe(RESET_PASSWORD)
  })

  it("a failed reset does NOT open the dialog", async () => {
    setupFetch({ resetStatus: 500 })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await resetPassword()
    await waitFor(() => {
      const posts = fetchCalls.filter(
        (c) => c.method === "POST" && c.url.endsWith("/reset-password")
      )
      expect(posts.length).toBeGreaterThan(0)
    })
    expect(screen.queryByTestId("revealed-password")).toBeNull()
  })
})

describe("UsersPage edit roles (ADM-4 D1/D7)", () => {
  it("the role editor lists every role, ticks the ones the user holds, and saves the whole set", async () => {
    setupFetch({})
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/edit roles/i)

    // The editor offers every role the deployment has...
    const analyst = await screen.findByLabelText("Analyst")
    const approver = await screen.findByLabelText("Approver")
    // ...with the ones the user already holds ticked.
    expect(analyst.getAttribute("aria-checked")).toBe("true")
    expect(approver.getAttribute("aria-checked")).toBe("false")

    fireEvent.click(approver)
    fireEvent.click(screen.getByRole("button", { name: /save roles/i }))

    await waitFor(() => {
      const put = fetchCalls.find(
        (c) => c.method === "PUT" && c.url.endsWith(`/api/identity/users/${ROW.id}/roles`)
      )
      expect(put).toBeDefined()
      // The body carries the user's COMPLETE role set, not a delta.
      expect(JSON.parse(put?.body ?? "{}")).toEqual({ roles: ["Analyst", "Approver"] })
    })
  })

  it("a failed role change leaves the dialog open", async () => {
    setupFetch({ setRolesStatus: 500 })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/edit roles/i)
    await screen.findByLabelText("Analyst")
    fireEvent.click(screen.getByRole("button", { name: /save roles/i }))

    await waitFor(() => {
      const puts = fetchCalls.filter(
        (c) => c.method === "PUT" && c.url.includes("/roles")
      )
      expect(puts.length).toBeGreaterThan(0)
    })
    expect(screen.getByRole("button", { name: /save roles/i })).toBeDefined()
  })
})

describe("UsersPage remove from tenant (ADM-4 D2/D7, ADM-30)", () => {
  const ROW_IN_TWO_TENANTS: User = {
    ...ROW,
    tenants: ["Meridian Retail", "Meridian Group"],
  }

  it("asks for confirmation naming the user and tenant before removing the one pressed", async () => {
    setupFetch({ row: ROW_IN_TWO_TENANTS })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/remove from tenant/i)

    fireEvent.click(
      await screen.findByRole("button", { name: "Remove from Meridian Retail" })
    )
    // ADM-30 / QA LH-EXTRA-06: nothing is deleted until the confirmation
    // names the user and the tenant and is accepted.
    expect(
      await screen.findByText("Rina Wijaya will be removed from Meridian Retail.")
    ).toBeDefined()
    expect(fetchCalls.some((c) => c.method === "DELETE")).toBe(false)

    fireEvent.click(screen.getByRole("button", { name: "Remove from tenant" }))

    await waitFor(() => {
      const del = fetchCalls.find(
        (c) =>
          c.method === "DELETE" &&
          c.url.endsWith(
            `/api/identity/users/${ROW.id}/tenants/${TENANTS[0].id}`
          )
      )
      expect(del).toBeDefined()
    })
  })

  it("does not offer Remove from tenant for a user's last tenant (ADM-30)", async () => {
    setupFetch({}) // ROW is in exactly one tenant.
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())

    fireEvent.pointerDown(screen.getByRole("button", { name: /user actions/i }))
    expect(
      await screen.findByRole("menuitem", { name: /add to tenant/i })
    ).toBeDefined()
    expect(
      screen.queryByRole("menuitem", { name: /remove from tenant/i })
    ).toBeNull()
  })

  it("shows the API's refusal in the confirmation dialog and keeps it open", async () => {
    setupFetch({
      row: ROW_IN_TWO_TENANTS,
      removeTenantStatus: 409,
      removeTenantError: "A user's last tenant cannot be removed.",
    })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/remove from tenant/i)
    fireEvent.click(
      await screen.findByRole("button", { name: "Remove from Meridian Retail" })
    )
    fireEvent.click(screen.getByRole("button", { name: "Remove from tenant" }))

    const alert = await screen.findByRole("alert")
    expect(alert.textContent).toBe("A user's last tenant cannot be removed.")
    expect(
      screen.getByRole("button", { name: "Remove from tenant" })
    ).toBeDefined()
  })
})

describe("UsersPage add to tenant (ADM-23, QA LH-EXTRA-06)", () => {
  // The row carries both tenants the picker would otherwise offer, so the
  // dialogs below have exactly one `Add` button to press.
  const ROW_IN_TWO_TENANTS: User = {
    ...ROW,
    tenants: ["Meridian Retail", "Meridian Labs (sandbox)"],
  }

  it("adds the user to the tenant picked in the dialog with the PUT the invite form uses", async () => {
    setupFetch({ row: ROW_IN_TWO_TENANTS })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/add to tenant/i)

    const add = await screen.findByRole("button", { name: "Add to Meridian Group" })
    fireEvent.click(add)

    await waitFor(() => {
      const put = fetchCalls.find(
        (c) =>
          c.method === "PUT" &&
          c.url.endsWith(`/api/identity/users/${ROW.id}/tenants/${TENANTS[1].id}`)
      )
      expect(put).toBeDefined()
      // The route takes no body; the tenant is named in the path.
      expect(put?.body).toBeUndefined()
    })
    // The success is reported in the dialog, which stays open for a second
    // tenant, and the tenant it was added to is no longer offered.
    expect(await screen.findByText(/Added to Meridian Group/)).toBeDefined()
    expect(screen.queryByRole("button", { name: /^Add to / })).toBeNull()
  })

  it("shows the failure in the dialog and leaves it open to retry", async () => {
    setupFetch({ row: ROW_IN_TWO_TENANTS, addTenantStatus: 500 })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/add to tenant/i)

    fireEvent.click(await screen.findByRole("button", { name: "Add to Meridian Group" }))

    const alert = await screen.findByRole("alert")
    expect(alert.textContent).toContain("add failed")
    // The picker is still there: a failed add is not a closed dialog.
    expect(
      screen.getByRole("button", { name: "Add to Meridian Group" })
    ).toBeDefined()
  })

  it("offers only the tenants the caller may manage", async () => {
    // No `*:*`: the route accepts only tenants the caller belongs to, so
    // the picker must not offer the others either.
    setupFetch({
      row: { ...ROW, tenants: [] },
      permissions: ["identity:write"],
      principalTenantIds: [TENANTS[1].id],
    })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/add to tenant/i)

    expect(await screen.findByText("Meridian Group")).toBeDefined()
    expect(screen.queryByText("Meridian Labs (sandbox)")).toBeNull()
  })

  it("hides Remove from tenant for a user who is in no tenant", async () => {
    setupFetch({ row: { ...ROW, tenants: [] } })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())

    fireEvent.pointerDown(screen.getByRole("button", { name: /user actions/i }))
    expect(
      await screen.findByRole("menuitem", { name: /add to tenant/i })
    ).toBeDefined()
    expect(
      screen.queryByRole("menuitem", { name: /remove from tenant/i })
    ).toBeNull()
  })
})

describe("UsersPage deactivate and reactivate (ADM-4 D3/D7)", () => {
  it("deactivating asks for confirmation first, and then switches the user off", async () => {
    setupFetch({})
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/deactivate/i)

    // The confirmation comes first: nothing is called before it.
    const confirm = await screen.findByRole("button", { name: "Deactivate" })
    expect(
      fetchCalls.some((c) => c.method === "POST" && c.url.endsWith("/deactivate"))
    ).toBe(false)

    fireEvent.click(confirm)
    await waitFor(() => {
      const post = fetchCalls.find(
        (c) => c.method === "POST" && c.url.endsWith(`/api/identity/users/${ROW.id}/deactivate`)
      )
      expect(post).toBeDefined()
    })
  })

  it("an inactive user is offered Reactivate instead", async () => {
    setupFetch({ row: { ...ROW, status: "inactive" } })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/reactivate/i)

    const confirm = await screen.findByRole("button", { name: "Reactivate" })
    fireEvent.click(confirm)
    await waitFor(() => {
      const post = fetchCalls.find(
        (c) => c.method === "POST" && c.url.endsWith(`/api/identity/users/${ROW.id}/reactivate`)
      )
      expect(post).toBeDefined()
    })
  })
})

describe("UsersPage tabs (WEB-3 S3-D7)", () => {
  it("opens on People, offers Invite, and does not read the sessions", async () => {
    setupFetch()
    renderPage()
    expect(await screen.findByText("Rina Wijaya")).toBeTruthy()
    expect(screen.getByRole("tab", { name: "People" }).getAttribute("aria-selected")).toBe("true")
    // WEB-7 D2: the invite form is its own page, so this opens its address.
    expect(
      screen.getByRole("button", { name: /invite user/i }).getAttribute("href")
    ).toBe("/admin/users/invite")
    expect(fetchCalls.some((c) => c.url.includes("/api/auth/sessions"))).toBe(false)
  })

  it("opens on Sessions for ?tab=sessions, lists them, and offers no Invite there", async () => {
    search = new URLSearchParams("tab=sessions")
    setupFetch()
    renderPage()
    expect(await screen.findByText("Sesi Pengguna")).toBeTruthy()
    expect(screen.getByRole("tab", { name: "Sessions" }).getAttribute("aria-selected")).toBe("true")
    expect(screen.queryByRole("button", { name: /invite user/i })).toBeNull()
    expect(screen.getByRole("button", { name: "Revoke" })).toBeTruthy()
  })
})

describe("UsersPage shown-once invite password (ADM-3, WEB-7 D3)", () => {
  it("opens the dialog for the password the invite page left in memory, then forgets it", async () => {
    rememberInvitePassword(
      {
        password: TEMPORARY_PASSWORD,
        mustChangePassword: false,
      },
      "u1"
    )
    setupFetch()
    const { unmount } = renderPage()

    const password = await screen.findByTestId("revealed-password")
    expect(password.textContent).toBe(TEMPORARY_PASSWORD)
    expect(screen.getByText(/Shown once\.$/)).toBeTruthy()
    expect(JSON.stringify(localStorage)).not.toContain(TEMPORARY_PASSWORD)
    expect(JSON.stringify(sessionStorage)).not.toContain(TEMPORARY_PASSWORD)
    // The store was read once; nothing is left to reopen it.
    expect(takeInvitePassword("u1")).toBeNull()

    // Leaving and coming back does not show it again. (The dialog's own
    // close button starts a Base UI exit animation that happy-dom never
    // settles, so the property is asserted by a remount instead.)
    unmount()
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    expect(screen.queryByTestId("revealed-password")).toBeNull()
  })

  // WEB-7 S1 review round 1, S1: signing out is a client-side push, so a
  // value left by a different administrator in this tab must not reach the
  // one who signs in next.
  it("does not show a password another user left in this tab, and forgets it", async () => {
    rememberInvitePassword(
      {
        password: TEMPORARY_PASSWORD,
        mustChangePassword: false,
      },
      "u-other"
    )
    setupFetch()
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    expect(screen.queryByTestId("revealed-password")).toBeNull()
    // Cleared by the mismatched read, not kept for a later visit.
    expect(takeInvitePassword("u-other")).toBeNull()
  })
})


describe("UsersPage edit username and email (ADM-11 D8/D11)", () => {
  it("editing username and email calls PATCH /api/identity/users/{id} and reloads", async () => {
    setupFetch({})
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/edit username and email/i)

    const usernameInput = await screen.findByLabelText("Username")
    const emailInput = screen.getByLabelText("Email")
    fireEvent.change(usernameInput, { target: { value: "rinanew" } })
    fireEvent.change(emailInput, { target: { value: "rinanew@meridian.example" } })

    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    await waitFor(() => {
      const patch = fetchCalls.find(
        (c) => c.method === "PATCH" && c.url.endsWith(`/api/identity/users/${ROW.id}`)
      )
      expect(patch).toBeDefined()
      expect(JSON.parse(patch?.body ?? "{}")).toEqual({
        username: "rinanew",
        email: "rinanew@meridian.example",
      })
    })
  })

  // QA LH-ADM-11-04 (ADM-20) TEMUAN 1: a 409 from the server used to leave the
  // dialog open and silent, unlike the invite form which names the taken
  // identifier. The dialog now says what the server said, keeps the entered
  // values for fixing, and drops the sentence once they are edited.
  it("says why the server refused an edit, keeps the dialog, and clears on the next edit (LH-ADM-11-04)", async () => {
    setupFetch({ updateStatus: 409 })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    await openRowAction(/edit username and email/i)

    const usernameInput = await screen.findByLabelText("Username")
    fireEvent.change(usernameInput, { target: { value: "taken" } })
    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    const alert = await screen.findByRole("alert")
    expect(alert.textContent).toBe("Username already in use")
    // Still the same dialog, the value still there to correct.
    expect(screen.getByLabelText("Username").getAttribute("value")).toBe("taken")

    fireEvent.change(screen.getByLabelText("Username"), { target: { value: "taken2" } })
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull())
  })
})

describe("UsersPage SSO-mapped roles (SEC-93, QA LH-ADM-12-01)", () => {
  it("shows an SSO-mapped administrator as a via SSO role instead of roles \"—\"", async () => {
    setupFetch({ row: { ...ROW, roles: [], ssoRoles: ["Platform Admin"] } })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())

    // The local role set is empty, but the mapped role is named and marked
    // as the provider's, not as an editable local role.
    expect(screen.getByText(/Platform Admin/)).toBeDefined()
    expect(screen.getByText("via SSO")).toBeDefined()
  })

  it("names the SSO roles in the detail drawer as read-only", async () => {
    setupFetch({ row: { ...ROW, roles: [], ssoRoles: ["Platform Admin"] } })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    fireEvent.click(screen.getByText("Rina Wijaya"))
    expect(
      await screen.findByText(/come from the identity provider and cannot be edited/)
    ).toBeDefined()
  })
})

describe("UsersPage email display (ADM-11 D2/D11)", () => {
  it("a user with null email displays an em dash in the email column", async () => {
    setupFetch({ row: { ...ROW, email: null } })
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    expect(screen.getAllByText("—").length).toBeGreaterThanOrEqual(1)
  })
})

describe("UsersPage row-menu copy (UX-13, QA LH-EXTRA-02)", () => {
  const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard")
  const originalExec = document.execCommand
  const originalSecure = Object.getOwnPropertyDescriptor(globalThis, "isSecureContext")

  const COPY_CASES = [
    { name: /copy email/i, value: ROW.email ?? "", message: "Email copied" },
    { name: /copy username/i, value: ROW.username, message: "Username copied" },
    { name: /copy user id/i, value: ROW.id, message: "User ID copied" },
  ]

  afterEach(() => {
    if (originalClipboard) Object.defineProperty(navigator, "clipboard", originalClipboard)
    else delete (navigator as unknown as Record<string, unknown>).clipboard
    if (originalExec) document.execCommand = originalExec
    else delete (document as unknown as Record<string, unknown>).execCommand
    if (originalSecure) Object.defineProperty(globalThis, "isSecureContext", originalSecure)
    else delete (globalThis as unknown as Record<string, unknown>).isSecureContext
  })

  async function openCopyAction(name: RegExp) {
    fireEvent.pointerDown(screen.getByRole("button", { name: /user actions/i }))
    const item = await screen.findByRole("menuitem", { name })
    // A real click focuses the item, so focus is held in the menu while
    // its onClick runs.
    item.focus()
    fireEvent.click(item)
  }

  it("copies email, username and user ID with the async clipboard API and confirms each", async () => {
    setupFetch({})
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())

    const writeText = mock(async (text: string) => {
      void text
    })
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
      writable: true,
    })
    Object.defineProperty(globalThis, "isSecureContext", {
      value: true,
      configurable: true,
    })
    const exec = mock(() => true)
    ;(document as unknown as Record<string, unknown>).execCommand = exec
    const successes = spyOn(toast, "success").mockImplementation(() => 1)
    const errors = spyOn(toast, "error").mockImplementation(() => 1)
    try {
      for (const action of COPY_CASES) {
        writeText.mockClear()
        successes.mockClear()
        await openCopyAction(action.name)
        await waitFor(() => expect(writeText.mock.calls).toEqual([[action.value]]))
        await waitFor(() =>
          expect(successes.mock.calls.map((call) => call[0])).toEqual([action.message])
        )
      }
      expect(exec).not.toHaveBeenCalled()
      expect(errors).not.toHaveBeenCalled()
    } finally {
      successes.mockRestore()
      errors.mockRestore()
    }
  })

  it("copies the same values over plain http via the textarea fallback inside the open menu, with a success toast", async () => {
    setupFetch({})
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())

    Object.defineProperty(navigator, "clipboard", {
      value: undefined,
      configurable: true,
      writable: true,
    })
    Object.defineProperty(globalThis, "isSecureContext", {
      value: false,
      configurable: true,
    })
    const captured: { value: string; inMenu: boolean }[] = []
    ;(document as unknown as Record<string, unknown>).execCommand = mock(
      (command: string) => {
        const area = document.activeElement as HTMLTextAreaElement | null
        captured.push({
          value: area?.value ?? "",
          inMenu: area?.closest('[role="menu"]') !== null,
        })
        return command === "copy"
      }
    )
    const successes = spyOn(toast, "success").mockImplementation(() => 1)
    const errors = spyOn(toast, "error").mockImplementation(() => 1)
    try {
      for (const action of COPY_CASES) {
        successes.mockClear()
        await openCopyAction(action.name)
        await waitFor(() =>
          expect(successes.mock.calls.map((call) => call[0])).toEqual([action.message])
        )
        expect(captured.at(-1)).toEqual({ value: action.value, inMenu: true })
      }
      expect(captured.map((entry) => entry.value)).toEqual(
        COPY_CASES.map((action) => action.value)
      )
      expect(errors).not.toHaveBeenCalled()
    } finally {
      successes.mockRestore()
      errors.mockRestore()
    }
  })

  it("shows the honest failure toast when the browser refuses the row-menu copy", async () => {
    setupFetch({})
    renderPage()
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())

    Object.defineProperty(navigator, "clipboard", {
      value: undefined,
      configurable: true,
      writable: true,
    })
    Object.defineProperty(globalThis, "isSecureContext", {
      value: false,
      configurable: true,
    })
    ;(document as unknown as Record<string, unknown>).execCommand = mock(() => false)
    const successes = spyOn(toast, "success").mockImplementation(() => 1)
    const errors = spyOn(toast, "error").mockImplementation(() => 1)
    try {
      await openCopyAction(/copy user id/i)
      await waitFor(() => expect(errors).toHaveBeenCalledTimes(1))
      expect(errors.mock.calls[0]?.[0]).toBe("Could not copy")
      expect(errors.mock.calls[0]?.[1]?.description).toBe(
        "The browser refused the copy. Select the text and copy it by hand."
      )
      expect(successes).not.toHaveBeenCalled()
    } finally {
      successes.mockRestore()
      errors.mockRestore()
    }
  })
})
