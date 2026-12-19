// `BI-85` (QA `LH-BI-6-25`): adding a chart in edit mode must keep the
// dashboard's unsaved filter in the URL so the chip and the reloaded board
// still apply it. Renders the real page, like `dashboard-header.test.tsx`.
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"

const pushed: string[] = []
let search = ""
mock.module("next/navigation", () => ({
  usePathname: () => "/dashboards/b_1",
  useSearchParams: () => new URLSearchParams(search),
  useRouter: () => ({
    push: (href: string) => { pushed.push(href) },
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { TableProviders } from "@/components/app-shell/table-providers"
import { AuthProvider } from "@/features/auth/auth-provider"
import { DashboardPage } from "./dashboard-page"

afterEach(() => {
  cleanup()
  mock.restore()
  window.localStorage.clear()
  search = ""
  pushed.length = 0
})

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } })

describe("DashboardPage edit mode: Add chart keeps the unsaved filter (BI-85)", () => {
  it("pushes the chart builder URL with the dashboard's ?f= filter and applied parameters", async () => {
    const filters = JSON.stringify([{ column: "region", values: ["Bali"] }])
    search = `f=${encodeURIComponent(filters)}`
    spyOn(globalThis, "fetch").mockImplementation(((input: RequestInfo | URL) => {
      const path = String(input)
      if (path.includes("/api/auth/me")) {
        return Promise.resolve(json({ id: "u1", name: "Editor", email: null, roles: [], permissions: ["dashboard:read"], tenants: [] }))
      }
      if (path.startsWith("/api/dashboard?")) {
        return Promise.resolve(json({
          board: "b_1", boards: [{ id: "b_1", name: "Quarterly Sales" }],
          charts: [], kpis: [], filterColumns: ["region"], filterFields: [],
          filters: JSON.parse(filters), defaultFilters: [],
          appliedParams: { year: "2026" },
          results: {}, layout: {}, access: { level: "edit" }, canDownload: true,
        }))
      }
      if (path.startsWith("/api/dashboard/boards")) {
        return Promise.resolve(json({ boards: [{ id: "b_1", name: "Quarterly Sales" }] }))
      }
      if (path.includes("/api/dashboard/folders")) return Promise.resolve(json({ folders: [] }))
      if (path.includes("/api/dashboard/shortcuts")) return Promise.resolve(json({ favourites: [], recent: [] }))
      if (path.includes("/api/dashboard/comments")) return Promise.resolve(json({ comments: [], truncated: false }))
      return Promise.resolve(json({}))
    }) as unknown as typeof fetch)

    render(
      <AuthProvider>
        <TableProviders>
          <DashboardPage boardId="b_1" />
        </TableProviders>
      </AuthProvider>,
    )

    await screen.findByText("Quarterly Sales")
    fireEvent.click(await screen.findByRole("button", { name: "Edit layout" }))
    const actions = document.querySelector("[data-slot='dashboard-header-actions']") as HTMLElement
    await waitFor(() => expect(within(actions).getByRole("button", { name: "Add chart" })).toBeTruthy())
    fireEvent.click(within(actions).getByRole("button", { name: "Add chart" }))

    await waitFor(() => expect(pushed).toHaveLength(1))
    expect(pushed[0]).toContain("/dashboards/b_1/charts/new?")
    expect(pushed[0]).toContain(`params=${encodeURIComponent('{"year":"2026"}')}`)
    expect(pushed[0]).toContain(`f=${encodeURIComponent(filters)}`)
  })
})
