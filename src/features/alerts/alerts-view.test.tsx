// BI-65 (owner QA): the Alerts tab lives in the address.
let search = new URLSearchParams()
const replaced: string[] = []
mock.module("next/navigation", () => ({
  usePathname: () => "/alerts",
  useSearchParams: () => search,
  useRouter: () => ({
    push: () => {},
    replace: (href: string) => {
      replaced.push(href)
    },
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))
// bun's mock.module outlives the file: keep the real modules to put back in afterAll.
import * as realIncidents from "@/features/overview/alerts-page"
import * as realRules from "@/features/alerts/alerts-page"
const real = { incidents: { ...realIncidents }, rules: { ...realRules } }
mock.module("@/features/overview/alerts-page", () => ({ PlatformAlertsPage: () => <p>incidents body</p> }))
mock.module("@/features/alerts/alerts-page", () => ({
  AlertRulesPage: () => <p>rules body</p>,
  RunAlertsNotice: real.rules.RunAlertsNotice,
}))

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react"
import { afterAll, afterEach, beforeEach, describe, expect, it, mock } from "bun:test"
import { AlertsView } from "./alerts-view"

const NOTICE = "Run alerts are not being reported: PIPELINE_RUN_TOKEN is not set on the API."

afterAll(() => {
  mock.module("@/features/overview/alerts-page", () => real.incidents)
  mock.module("@/features/alerts/alerts-page", () => real.rules)
})

const originalFetch = global.fetch

/** `GET /api/alerts/status`, the one request the view itself makes (SRC-83). */
function stubStatus(body: unknown, status = 200): string[] {
  const calls: string[] = []
  global.fetch = mock(async (input: RequestInfo | URL) => {
    calls.push(String(input))
    return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } })
  }) as unknown as typeof fetch
  return calls
}

beforeEach(() => {
  stubStatus({ runEventsConfigured: true })
})

afterEach(() => {
  cleanup()
  global.fetch = originalFetch
  search = new URLSearchParams()
  replaced.length = 0
})

describe("AlertsView tab in the address", () => {
  it("opens Rules & Digests on ?tab=rules", () => {
    search = new URLSearchParams("tab=rules")
    render(<AlertsView />)
    expect(screen.getByRole("tab", { name: /Rules/ }).getAttribute("aria-selected")).toBe("true")
    expect(screen.getByText("rules body")).toBeTruthy()
  })

  it("opens Active Incidents with no tab, or any other value", () => {
    search = new URLSearchParams("tab=nonsense")
    render(<AlertsView />)
    expect(screen.getByRole("tab", { name: /Active Incidents/ }).getAttribute("aria-selected")).toBe("true")
    expect(screen.getByText("incidents body")).toBeTruthy()
  })

  it("replaces the address when the tab changes", () => {
    render(<AlertsView />)
    fireEvent.click(screen.getByRole("tab", { name: /Rules/ }))
    expect(replaced).toEqual(["/alerts?tab=rules"])
  })
})

/** Lets the status answer arrive: an absent notice proves nothing before it does. */
const settle = () => act(() => new Promise<void>((resolve) => setTimeout(resolve, 20)))

// SRC-83 (QA LH-SRC-7-11): the page opens on Active Incidents, so the notice is above the tabs.
describe("AlertsView run-alerts notice", () => {
  for (const [name, query] of [["Active Incidents", ""], ["Rules & Digests", "tab=rules"]] as const) {
    it(`shows it once on ${name} when the run token is not set`, async () => {
      search = new URLSearchParams(query)
      stubStatus({ runEventsConfigured: false })
      render(<AlertsView />)
      expect(await screen.findByText(NOTICE)).toBeTruthy()
      expect(screen.getAllByText(NOTICE)).toHaveLength(1)
    })
  }

  it("shows nothing when reports can arrive", async () => {
    const calls = stubStatus({ runEventsConfigured: true })
    render(<AlertsView />)
    await settle()
    expect(calls).toHaveLength(1)
    expect(screen.queryByText(NOTICE)).toBeNull()
  })

  it("shows nothing when the status cannot be read", async () => {
    const calls = stubStatus({ error: "database error" }, 500)
    render(<AlertsView />)
    await settle()
    expect(calls).toHaveLength(1)
    expect(screen.queryByText(NOTICE)).toBeNull()
  })
})
