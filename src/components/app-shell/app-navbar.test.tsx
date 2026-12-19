// BI-19 owner QA 2026-10-28, QA-2: the bell's mention list is a notification panel (heading,
// newest first, relative time, "Mark all as read", footer link) whose rows open the Comments.
// The navbar's page title depends on the path, so the mocked pathname is a
// variable a test sets (ADM-2 decision 13).
let pathname = "/dashboards/default"

mock.module("next/navigation", () => ({
  usePathname: () => pathname,
  useSearchParams: () => new URLSearchParams(),
  useRouter: () => ({
    push: () => {},
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import { notifyMentionsRead } from "@/lib/mention-events"
import { AuthProvider, useAuth } from "@/features/auth/auth-provider"
import { CopilotProvider } from "@/features/copilot/use-copilot"
import { SidebarProvider } from "@/components/ui/sidebar"
import { notificationsService } from "@/services"
import { AppNavbar } from "./app-navbar"
import { UserMenu } from "./user-menu"
import { CONSOLE_VERSION } from "@/features/version/console-version"

afterEach(() => {
  cleanup()
  mock.restore()
  pathname = "/dashboards/default"
})

const json = (body: unknown) =>
  new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } })

describe("AppNavbar notification panel (BI-19 QA-2)", () => {
  it("lists mentions newest first with a time, a heading, Mark all as read and the Alerts link", async () => {
    spyOn(globalThis, "fetch").mockImplementation(((input: RequestInfo | URL) => {
      const path = String(input)
      if (path.includes("/api/auth/me")) {
        return Promise.resolve(json({ id: "u1", name: "Analyst", email: null, roles: [], permissions: ["alert:read"], tenants: [] }))
      }
      return Promise.resolve(json({}))
    }) as unknown as typeof fetch)
    const recent = new Date(Date.now() - 5 * 60_000).toISOString()
    const older = new Date(Date.now() - 3 * 3_600_000).toISOString()
    spyOn(notificationsService, "list").mockResolvedValue({
      supported: true,
      openAlerts: [],
      pendingApprovals: [],
      unreadMentions: [
        { id: "c1", board: "b_old", title: "Ann mentioned you on Old", at: older },
        { id: "c2", board: "b_new", title: "Bob mentioned you on New", at: recent },
      ],
      unreadMentionsUnavailable: null,
      reportFailures: [],
    } as never)
    const markRead = spyOn(notificationsService, "markMentionsRead").mockResolvedValue(undefined as never)

    render(
      <AuthProvider>
        <CopilotProvider>
          <SidebarProvider>
            <AppNavbar />
          </SidebarProvider>
        </CopilotProvider>
      </AuthProvider>,
    )

    // Until the list arrives the bell is a plain link to /alerts; it becomes the menu trigger after.
    await waitFor(() => expect(screen.getByRole("button", { name: "Notifications" }).getAttribute("aria-haspopup")).toBe("menu"))
    fireEvent.click(screen.getByRole("button", { name: "Notifications" }))
    const rows = await screen.findAllByRole("menuitem")
    // Newest first: Bob (5m) before Ann (3h), then the footer link.
    expect(rows[0].textContent).toContain("Bob mentioned you on New")
    expect(rows[0].textContent).toContain("5m ago")
    expect(rows[0].getAttribute("href")).toBe("/dashboards/b_new?comments=1")
    expect(rows[1].textContent).toContain("3h ago")
    expect(rows[2].textContent).toBe("Alerts and approvals")
    expect(screen.getByText("Notifications", { selector: "span" })).toBeTruthy()

    fireEvent.click(screen.getByRole("button", { name: "Mark all as read" }))
    await waitFor(() => expect(markRead).toHaveBeenCalledTimes(1))
  })

  it("shows a failed report subscription in the bell for its owner (RPT-4, LH-RPT-1-06)", async () => {
    spyOn(globalThis, "fetch").mockImplementation(((input: RequestInfo | URL) => {
      if (String(input).includes("/api/auth/me")) {
        return Promise.resolve(json({ id: "u1", name: "Analyst", email: null, roles: [], permissions: ["dashboard:read"], tenants: [] }))
      }
      return Promise.resolve(json({}))
    }) as unknown as typeof fetch)
    const at = new Date(Date.now() - 2 * 60_000).toISOString()
    spyOn(notificationsService, "list").mockResolvedValue({
      supported: true,
      openAlerts: [],
      pendingApprovals: [],
      unreadMentions: [],
      unreadMentionsUnavailable: null,
      reportFailures: [{
        id: "d1", subscriptionId: "s1", board: "b1",
        title: "A scheduled report could not be sent",
        reason: "The email was not sent: the mail server could not be reached.",
        at,
      }],
    } as never)

    render(
      <AuthProvider>
        <CopilotProvider>
          <SidebarProvider>
            <AppNavbar />
          </SidebarProvider>
        </CopilotProvider>
      </AuthProvider>,
    )
    await waitFor(() => expect(screen.getByRole("button", { name: "Notifications" }).getAttribute("aria-haspopup")).toBe("menu"))
    fireEvent.click(screen.getByRole("button", { name: "Notifications" }))
    const item = await screen.findByRole("menuitem")
    expect(item.textContent).toContain("A scheduled report could not be sent")
    expect(item.textContent).toContain("The email was not sent: the mail server could not be reached.")
    expect(item.textContent).toContain("2m ago")
    expect(item.getAttribute("href")).toBe("/dashboards/b1")
    expect(screen.queryByText("Alerts and approvals")).toBeNull()
  })

  // BI-38 D6: opening a dashboard's comments marks that dashboard read from a
  // feature, far from the navbar; the bell reloads from the event.
  it("reloads its notifications when a mention is marked read elsewhere", async () => {
    spyOn(globalThis, "fetch").mockImplementation(((input: RequestInfo | URL) => {
      const path = String(input)
      if (path.includes("/api/auth/me")) {
        return Promise.resolve(json({ id: "u1", name: "Analyst", email: null, roles: [], permissions: ["alert:read"], tenants: [] }))
      }
      return Promise.resolve(json({}))
    }) as unknown as typeof fetch)
    const list = spyOn(notificationsService, "list").mockResolvedValue({
      supported: true,
      openAlerts: [],
      pendingApprovals: [],
      unreadMentions: [],
      unreadMentionsUnavailable: null,
      reportFailures: [],
    } as never)

    render(
      <AuthProvider>
        <CopilotProvider>
          <SidebarProvider>
            <AppNavbar />
          </SidebarProvider>
        </CopilotProvider>
      </AuthProvider>,
    )
    await waitFor(() => expect(list).toHaveBeenCalledTimes(1))
    act(() => notifyMentionsRead())
    await waitFor(() => expect(list).toHaveBeenCalledTimes(2))
  })
})

/**
 * The account menu says which build the console is (REL-2 S1-T5): a
 * person reporting a problem, or an operator checking what a host runs,
 * needs the number without opening a console page.
 */
describe("the account menu", () => {
  afterEach(() => cleanup())

  it("shows the console's version", () => {
    render(<UserMenu userName="Ada" userEmail="ada@example.com" onLogout={() => {}} />)
    fireEvent.click(screen.getByRole("button", { name: /Account menu/ }))
    expect(screen.getByText(`Version ${CONSOLE_VERSION}`)).toBeTruthy()
  })

  it("capitalises every word of a role name (owner decision 2026-11-15)", () => {
    render(<UserMenu userName="Ada" userEmail="ada@example.com" roles={["data_analyst"]} onLogout={() => {}} />)
    fireEvent.click(screen.getByRole("button", { name: /Account menu/ }))
    expect(screen.getByText("Data Analyst")).toBeTruthy()
  })

  it("heads the menu with the role above the email, muted, and ends with Sign out", () => {
    render(<UserMenu userName="Ada Lovelace" userEmail="ada@example.com" roles={["platform_admin", "viewer", "editor"]} onLogout={() => {}} />)
    fireEvent.click(screen.getByRole("button", { name: /Account menu/ }))
    expect(screen.getByText("ada@example.com")).toBeTruthy()
    expect(screen.getByText("Platform Admin, Viewer +1")).toBeTruthy()
    // Owner QA 2026-11-15: the role comes first, the email below it.
    const role = screen.getByText("Platform Admin, Viewer +1")
    expect(role.nextElementSibling?.textContent).toBe("ada@example.com")
    const items = screen.getAllByRole("menuitem")
    expect(items[items.length - 1].textContent).toBe("Sign out")
  })
})

// Owner 2026-11-14 ("AI ini bisa ditempatkan di paling kanan dan kasih label dong"): the AI Copilot
// is the navbar's last item, named, with the assistant's mark, and pressed while its panel is open.
describe("AppNavbar AI Copilot entry", () => {
  // PR #541 review 1: the click below opens the Copilot, and `setExpanded`
  // persists `copilot-dock-exp=1`. localStorage is shared by every file in a
  // `bun test` process, so a later file that renders the dock (per-role
  // navigation) would mount with it open and fail on the pill-to-box handover.
  // Clear what this describe left behind, as `dashboard-refused-param.test.tsx` does.
  afterEach(() => {
    window.localStorage.clear()
  })

  it("is the last button, labelled, and toggles its pressed state", async () => {
    spyOn(globalThis, "fetch").mockImplementation(((input: RequestInfo | URL) => {
      if (String(input).includes("/api/auth/me")) {
        return Promise.resolve(json({ id: "u1", name: "Analyst", email: null, roles: [], permissions: ["assistant:use"], tenants: [] }))
      }
      return Promise.resolve(json({}))
    }) as unknown as typeof fetch)
    spyOn(notificationsService, "list").mockResolvedValue({
      supported: true, openAlerts: [], pendingApprovals: [], unreadMentions: [], unreadMentionsUnavailable: null, reportFailures: [],
    } as never)

    render(
      <AuthProvider>
        <CopilotProvider>
          <SidebarProvider>
            <AppNavbar />
          </SidebarProvider>
        </CopilotProvider>
      </AuthProvider>,
    )

    const copilot = await screen.findByRole("button", { name: "Open AI Copilot" })
    expect(copilot.textContent).toContain("AI Copilot")
    expect(copilot.getAttribute("aria-pressed")).toBe("false")
    const header = copilot.closest("header") as HTMLElement
    const controls = header.querySelectorAll("button, a[href]")
    expect(controls[controls.length - 1]).toBe(copilot)
    fireEvent.click(copilot)
    await waitFor(() => expect(screen.getByRole("button", { name: "Collapse AI Copilot" }).getAttribute("aria-pressed")).toBe("true"))
  })
})

/**
 * ADM-2 decision 13: a page the menu does not name is not called after the
 * product any more — it is called after the workspace.
 */
describe("the navbar's page title", () => {
  it("falls back to the workspace name for a page no menu item names, not a fixed product name", async () => {
    pathname = "/no/such/page"
    spyOn(globalThis, "fetch").mockImplementation(((input: RequestInfo | URL) => {
      const path = String(input)
      if (path.includes("/api/auth/me")) {
        return Promise.resolve(json({ id: "u1", name: "Analyst", email: null, roles: [], permissions: [], tenants: [] }))
      }
      // The public branding route: the workspace's own name.
      if (path.includes("/api/branding")) {
        return Promise.resolve(json({ workspaceName: "Acme Data", logo: null, logoDark: null, icon: null }))
      }
      return Promise.resolve(json({}))
    }) as unknown as typeof fetch)
    spyOn(notificationsService, "list").mockResolvedValue({
      supported: true,
      openAlerts: [],
      pendingApprovals: [],
      unreadMentions: [],
      unreadMentionsUnavailable: null,
      reportFailures: [],
    } as never)

    render(
      <AuthProvider>
        <CopilotProvider>
          <SidebarProvider>
            <AppNavbar />
          </SidebarProvider>
        </CopilotProvider>
      </AuthProvider>,
    )

    expect(await screen.findByText("Acme Data")).toBeTruthy()
    // The product's own name is not the fallback any more: a workspace that
    // set a name must not be called RantAI Lakehouse.
    expect(screen.queryByText("RantAI Lakehouse")).toBeNull()
  })
})

/**
 * QA `LH-ADM-13-04` (ADM-22): the bell's /alerts parts are drawn only for a
 * caller the route guard lets into `/alerts`; it follows the same table
 * (`canOpen`) the guard and the sidebar read. Review 1 on ADM-22: only those
 * parts — the @mention rows open a dashboard's comments, so a role without
 * alert access keeps them.
 */
describe("the notifications bell follows /alerts' permission (ADM-22)", () => {
  type Mention = {
    id: string
    board: string
    title: string
    at: string
  }

  function mockMe(permissions: string[], unreadMentions: Mention[] = []) {
    spyOn(globalThis, "fetch").mockImplementation(((input: RequestInfo | URL) => {
      const path = String(input)
      if (path.includes("/api/auth/me")) {
        return Promise.resolve(
          json({ id: "u1", name: "Analyst", email: null, roles: [], permissions, tenants: [] }),
        )
      }
      return Promise.resolve(json({}))
    }) as unknown as typeof fetch)
    const list = spyOn(notificationsService, "list").mockResolvedValue({
      supported: true,
      openAlerts: [],
      pendingApprovals: [],
      unreadMentions,
      unreadMentionsUnavailable: null,
      reportFailures: [],
    } as never)
    return list
  }

  function renderNavbar() {
    return render(
      <AuthProvider>
        <CopilotProvider>
          <SidebarProvider>
            <AppNavbar />
            {/* Proves the principal has loaded before the bell is asserted:
                before `/me` answers, a "no bell" check would pass because
                nobody is signed in yet, not because of the permission. */}
            <PermissionsProbe />
          </SidebarProvider>
        </CopilotProvider>
      </AuthProvider>,
    )
  }

  function PermissionsProbe() {
    const { user } = useAuth()
    return <span data-testid="principal">{user ? "loaded" : "waiting"}</span>
  }

  it("does not draw the bell for a role that cannot open /alerts", async () => {
    mockMe(["dashboard:read"])
    renderNavbar()
    expect(await screen.findByText("loaded")).toBeTruthy()
    expect(screen.queryByLabelText("Notifications")).toBeNull()
  })

  it("draws the bell for a role that may open /alerts", async () => {
    mockMe(["alert:read"])
    renderNavbar()
    expect(await screen.findByText("loaded")).toBeTruthy()
    expect(screen.getByLabelText("Notifications")).toBeTruthy()
  })

  it("keeps the mention panel for a role without alert access, without the Alerts item", async () => {
    mockMe(["dashboard:read"], [
      {
        id: "c1",
        board: "b_new",
        title: "Bob mentioned you on New",
        at: new Date().toISOString(),
      },
    ])
    renderNavbar()
    expect(await screen.findByText("loaded")).toBeTruthy()
    // Mentions make the bell a dropdown, whoever the caller is: its rows open
    // a dashboard's comments, not /alerts.
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "Notifications" }).getAttribute("aria-haspopup"),
      ).toBe("menu"),
    )
    fireEvent.click(screen.getByRole("button", { name: "Notifications" }))
    const items = await screen.findAllByRole("menuitem")
    expect(items).toHaveLength(1)
    expect(items[0].textContent).toContain("Bob mentioned you on New")
    expect(items[0].getAttribute("href")).toBe("/dashboards/b_new?comments=1")
    // The one row that leaves for /alerts is not offered.
    expect(screen.queryByText("Alerts and approvals")).toBeNull()
  })
})
