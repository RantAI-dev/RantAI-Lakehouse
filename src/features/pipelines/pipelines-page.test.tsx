import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import { act, cleanup, render, screen, waitFor } from "@testing-library/react"
import { NuqsTestingAdapter } from "nuqs/adapters/testing"
import { AuthProvider } from "@/features/auth/auth-provider"
import type { Pipeline } from "@/services/contracts/pipelines"
import { notifyPipelinesChanged } from "./pipeline-events"

mock.module("next/navigation", () => ({
  useRouter: () => ({ push: () => {}, replace: () => {} }),
  usePathname: () => "/pipelines",
  useSearchParams: () => new URLSearchParams(),
}))

const { PipelinesPage } = await import("./pipelines-page")

const PIPELINES: Pipeline[] = [
  {
    id: "pl-orders-1",
    name: "Orders clean",
    kind: "batch",
    status: "ready",
    owner: "data-eng",
    source: "bronze.orders_raw",
    target: "silver.orders_clean",
    schedule: "0 * * * *",
    lastRunAt: "2026-10-23T04:00:00.000Z",
    slaOk: null,
    freshnessLagSeconds: null,
  },
  {
    id: "legacy_dagster_job",
    name: "Legacy job",
    kind: "batch",
    status: "completed",
    owner: "orchestrator",
    source: null,
    target: null,
    schedule: "manual",
    lastRunAt: null,
    slaOk: null,
    freshnessLagSeconds: null,
  },
]

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } })
}

let fetchSpy: ReturnType<typeof spyOn> | null = null

function stubApi({
  permissions,
  pipelines = PIPELINES,
  onList,
}: {
  permissions: string[]
  pipelines?: Pipeline[]
  onList?: () => void
}) {
  fetchSpy = spyOn(globalThis, "fetch").mockImplementation((async (input: RequestInfo | URL) => {
    const path = String(input)
    if (path.includes("/api/auth/me")) {
      return json({ id: "u1", name: "User", email: null, roles: [], permissions, tenants: [] })
    }
    if (path.endsWith("/api/pipelines")) {
      onList?.()
      return json({ pipelines })
    }
    return json({})
  }) as typeof fetch)
}

afterEach(() => {
  cleanup()
  fetchSpy?.mockRestore()
  fetchSpy = null
})

function renderPage() {
  return render(
    <NuqsTestingAdapter>
      <AuthProvider>
        <PipelinesPage />
      </AuthProvider>
    </NuqsTestingAdapter>
  )
}

describe("PipelinesPage permissions and refresh (BLD-27, LH-BLD-1-11, LH-BLD-2-07)", () => {
  it("hides Create Pipeline and Agentic Builder when caller lacks pipeline:write", async () => {
    stubApi({ permissions: ["pipeline:read"] })
    renderPage()

    expect(await screen.findByText("Orders clean")).toBeTruthy()
    expect(screen.getByRole("button", { name: /refresh/i })).toBeTruthy()
    expect(screen.queryByText(/create pipeline/i)).toBeNull()
    expect(screen.queryByRole("button", { name: /agentic builder/i })).toBeNull()
  })

  it("hides empty-state Create Pipeline CTA when caller lacks pipeline:write", async () => {
    stubApi({ permissions: ["pipeline:read"], pipelines: [] })
    renderPage()

    expect(await screen.findByText("No pipelines")).toBeTruthy()
    expect(screen.queryByText(/create pipeline/i)).toBeNull()
  })

  it("shows Create Pipeline and Agentic Builder when caller has pipeline:write", async () => {
    stubApi({ permissions: ["pipeline:read", "pipeline:write"] })
    renderPage()

    expect(await screen.findByText("Orders clean")).toBeTruthy()
    expect(screen.getByText(/create pipeline/i).closest("a")).toBeTruthy()
    expect(screen.getByRole("button", { name: /agentic builder/i })).toBeTruthy()
  })

  it("reloads the pipelines list when notifyPipelinesChanged fires", async () => {
    let calls = 0
    stubApi({ permissions: ["pipeline:read", "pipeline:write"], onList: () => { calls += 1 } })
    renderPage()

    expect(await screen.findByText("Orders clean")).toBeTruthy()
    const before = calls
    act(() => {
      notifyPipelinesChanged()
    })
    await waitFor(() => expect(calls).toBeGreaterThan(before))
  })
})
