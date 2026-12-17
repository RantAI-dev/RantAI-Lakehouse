// DATA-12: the certified / deprecated mark in the asset page's header. The
// page is rendered whole, with `fetch` stubbed: the mark must come from the
// asset the API sent, and an asset without one must show nothing.
mock.module("next/navigation", () => ({
  usePathname: () => "/data/assets/silver.orders",
  useParams: () => ({ assetId: "silver.orders" }),
  useSearchParams: () => new URLSearchParams(""),
  useRouter: () => ({
    push: () => {},
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import * as React from "react"
import { AuthProvider } from "@/features/auth/auth-provider"
import { CopilotProvider, useCopilot } from "@/features/copilot/use-copilot"
import type { PageContext } from "@/features/copilot/page-context"
import type { AssetDetail } from "@/services/contracts/assets"
import { AssetDetailPage } from "./asset-detail-page"

afterEach(() => {
  cleanup()
  mock.restore()
})

const ASSET: AssetDetail = {
  id: "silver.orders",
  name: "Orders Silver",
  namespace: "silver",
  type: "table",
  layer: "silver",
  tier: "hot",
  classification: "internal",
  owner: "Data Platform",
  domain: "sales",
  description: "One row per order.",
  format: "MergeTree",
  engine: "hot-store",
  rows: 10,
  sizeBytes: 100,
  columnCount: 1,
  freshnessLagSeconds: 60,
  lastUpdated: "2026-10-01T00:00:00Z",
  health: "healthy",
  residency: "id-jakarta",
  schema: [{ name: "id", dataType: "Int64" }],
  sample: [],
  qualityChecks: [],
  policySummary: [],
  usage: null,
  recentQueries: [],
  dependents: [],
  changeHistory: [],
  snapshots: [],
  schemaVersions: [],
  upstream: [],
  downstream: [],
} as unknown as AssetDetail

/** UX-8: Certification moved from a header button into the header's ⋯. */
async function openCertification() {
  fireEvent.pointerDown(await screen.findByRole("button", { name: "More actions for this asset" }))
  fireEvent.click(await screen.findByRole("menuitem", { name: "Certification…" }))
}

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } })
}

function stubApi(
  asset: Partial<AssetDetail>,
  permissions = ["catalog:read"],
  certification: () => Response = () => json({ ok: true })
) {
  return spyOn(globalThis, "fetch").mockImplementation((async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input)
    if (init?.method === "PUT" && path.endsWith("/certification")) return certification()
    if (path.includes("/api/auth/me")) {
      return json({ id: "u1", name: "Reader", email: null, roles: [], permissions, tenants: [] })
    }
    if (path === "/api/catalog/silver.orders") return json({ ...ASSET, ...asset })
    return json({ error: "not stubbed" }, 404)
  }) as unknown as typeof fetch)
}

function renderPage() {
  return render(
    <AuthProvider>
      <AssetDetailPage />
    </AuthProvider>
  )
}

describe("AssetDetailPage certification", () => {
  it.each([
    ["certified", "Certified"],
    ["deprecated", "Deprecated"],
  ])("shows the %s mark in the header", async (certification, label) => {
    stubApi({ certification })
    renderPage()
    expect(await screen.findByText("Orders Silver")).toBeTruthy()
    expect(screen.getByText(label)).toBeTruthy()
  })

  it("shows no mark for an asset that has none", async () => {
    stubApi({})
    renderPage()
    expect(await screen.findByText("Orders Silver")).toBeTruthy()
    await waitFor(() => expect(screen.queryByText("Certified")).toBeNull())
    expect(screen.queryByText("Deprecated")).toBeNull()
  })
})

/** The `[method, path, body]` of every write the page sent. */
function writes(fetchSpy: ReturnType<typeof stubApi>) {
  return fetchSpy.mock.calls
    .filter((c) => (c[1]?.method ?? "GET") !== "GET")
    .map((c) => [c[1]?.method, String(c[0]), c[1]?.body ? JSON.parse(String(c[1].body)) : undefined])
}

const GOVERNOR = ["catalog:read", "governance:write"]

describe("AssetDetailPage deprecation notice", () => {
  it("says the table is deprecated, with the note and a link to the replacement", async () => {
    stubApi({
      certification: "deprecated",
      certificationNote: "Superseded by the monthly mart.",
      replacementAssetId: "serving.monthly_orders",
    })
    renderPage()
    const notice = await screen.findByRole("note")
    expect(notice.textContent).toContain("This table is deprecated.")
    expect(notice.textContent).toContain("Superseded by the monthly mart.")
    const link = screen.getByRole("link", { name: "serving.monthly_orders" })
    expect(link.getAttribute("href")).toBe("/data/assets/serving.monthly_orders")
  })

  // DATA-12 review SHOULD-FIX 1: the note is its own sentence.
  it("adds a full stop to a note that has none, so it does not run into the next sentence", async () => {
    stubApi({
      certification: "deprecated",
      certificationNote: "Old load, use the customers table",
      replacementAssetId: "serving.monthly_orders",
    })
    renderPage()
    const notice = await screen.findByRole("note")
    expect(notice.textContent).toBe(
      "This table is deprecated. Old load, use the customers table. Use serving.monthly_orders instead.",
    )
  })

  it("does not double the full stop of a note that ends a sentence", async () => {
    stubApi({
      certification: "deprecated",
      certificationNote: "Superseded!",
      replacementAssetId: "serving.monthly_orders",
    })
    renderPage()
    const notice = await screen.findByRole("note")
    expect(notice.textContent).toContain("Superseded! Use")
    expect(notice.textContent).not.toContain("!.")
  })

  it("names the replacement when the API sent its name, with the id as the link title", async () => {
    stubApi({
      certification: "deprecated",
      replacementAssetId: "serving.monthly_orders",
      replacementName: "Monthly orders",
    })
    renderPage()
    const link = await screen.findByRole("link", { name: "Monthly orders" })
    expect(link.getAttribute("href")).toBe("/data/assets/serving.monthly_orders")
    expect(link.getAttribute("title")).toBe("serving.monthly_orders")
  })

  // QA `LH-DATA-12-05` F1 (`DATA-54`): a replacement is optional, so the
  // notice says when there is none.
  it("says no replacement is named for a deprecated table without one", async () => {
    stubApi({ certification: "deprecated", certificationNote: "Old" })
    renderPage()
    const notice = await screen.findByRole("note")
    expect(notice.textContent).toContain("No replacement is named.")
  })

  it("does not say so when a replacement is named, or when the page is opened with a table grant", async () => {
    stubApi({
      certification: "deprecated",
      certificationNote: "Old",
      replacementAssetId: "silver.orders_v2",
    })
    renderPage()
    const notice = await screen.findByRole("note")
    expect(notice.textContent).not.toContain("No replacement is named.")
    cleanup()

    // A grant hides the replacement rather than there being none.
    stubApi({ certification: "deprecated", certificationNote: "Old", shownWithTableGrant: true })
    renderPage()
    const granted = await screen.findByRole("note")
    expect(granted.textContent).not.toContain("No replacement is named.")
  })

  it("shows no notice for a certified table or one without a mark", async () => {
    stubApi({ certification: "certified" })
    renderPage()
    expect(await screen.findByText("Orders Silver")).toBeTruthy()
    expect(screen.queryByRole("note")).toBeNull()
  })
})

describe("AssetDetailPage certification control", () => {
  it("offers no control without governance:write", async () => {
    stubApi({}, ["catalog:read", "catalog:write"])
    renderPage()
    expect(await screen.findByText("Orders Silver")).toBeTruthy()
    // The permission list arrives after the asset; wait for it to settle.
    fireEvent.pointerDown(await screen.findByRole("button", { name: "More actions for this asset" }))
    const menu = await screen.findByRole("menu")
    expect(within(menu).getByRole("menuitem", { name: "Copy asset ID" })).toBeTruthy()
    await waitFor(() => expect(within(menu).queryByRole("menuitem", { name: "Certification…" })).toBeNull())
  })

  it("sends the note and the replacement when the mark is deprecated, then reloads the asset", async () => {
    const fetchSpy = stubApi({}, GOVERNOR)
    renderPage()
    await openCertification()
    fireEvent.click(screen.getByLabelText("Deprecated"))
    fireEvent.change(screen.getByLabelText("Note"), { target: { value: " Superseded " } })
    fireEvent.change(screen.getByLabelText("Replacement table id (optional)"), {
      target: { value: "serving.monthly_orders" },
    })
    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    await waitFor(() => expect(writes(fetchSpy)).toHaveLength(1))
    expect(writes(fetchSpy)).toEqual([
      [
        "PUT",
        "/api/catalog/silver.orders/certification",
        { status: "deprecated", note: "Superseded", replacementAssetId: "serving.monthly_orders" },
      ],
    ])
    const loads = () => fetchSpy.mock.calls.filter((c) => String(c[0]) === "/api/catalog/silver.orders")
    await waitFor(() => expect(loads().length).toBeGreaterThan(1))
  })

  it("sends status null when the choice is no mark", async () => {
    const fetchSpy = stubApi({ certification: "certified" }, GOVERNOR)
    renderPage()
    await openCertification()
    // The dialog opens on the saved mark.
    expect((screen.getByLabelText("Certified") as HTMLInputElement).checked).toBe(true)
    fireEvent.click(screen.getByLabelText("No mark"))
    fireEvent.click(screen.getByRole("button", { name: "Save" }))
    await waitFor(() => expect(writes(fetchSpy)).toHaveLength(1))
    expect(writes(fetchSpy)).toEqual([["PUT", "/api/catalog/silver.orders/certification", { status: null }]])
  })

  it("shows the API's sentence and keeps the dialog open on a refusal", async () => {
    stubApi({}, GOVERNOR, () => json({ error: "the replacement is itself deprecated" }, 400))
    renderPage()
    await openCertification()
    fireEvent.click(screen.getByLabelText("Deprecated"))
    fireEvent.change(screen.getByLabelText("Replacement table id (optional)"), { target: { value: "serving.old" } })
    fireEvent.click(screen.getByRole("button", { name: "Save" }))
    expect(await screen.findByText("the replacement is itself deprecated")).toBeTruthy()
    expect(screen.getByLabelText("Replacement table id (optional)")).toBeTruthy()
  })
})


describe("AssetDetailPage row count (QA LH-DATA-15-07)", () => {
  it("shows no row count when the Iceberg table is not there", async () => {
    // The stub answers every address it does not know with 404, which is what
    // the table read gets here.
    stubApi({ layer: "bronze", type: "iceberg-table", tableName: "orders", tableKey: "bronze.orders", rows: 720 })
    renderPage()
    expect(await screen.findByText("Orders Silver")).toBeTruthy()
    // The header stops showing the registry's count once the read says the
    // table is gone.
    expect(
      await screen.findByTitle(
        "No Iceberg table for this asset: the count the registry recorded is not shown."
      )
    ).toBeTruthy()
    expect(screen.queryByText("720")).toBeNull()
  })

  it("keeps the row count of a table that is not an Iceberg table", async () => {
    stubApi({})
    renderPage()
    expect(await screen.findByText("Orders Silver")).toBeTruthy()
    await waitFor(() => expect(screen.getByText("10")).toBeTruthy())
  })

  it("keeps the row count when the table read fails for another reason", async () => {
    const fetchSpy = stubApi({
      layer: "bronze",
      type: "iceberg-table",
      tableName: "orders",
      tableKey: "bronze.orders",
      rows: 720,
    })
    // A 503 is not a 404: it does not prove the table is gone.
    const base = fetchSpy.getMockImplementation()
    fetchSpy.mockImplementation((async (input: RequestInfo | URL, init?: RequestInit) => {
      const path = String(input)
      if (path.includes("/api/lakehouse/tables/bronze/orders")) {
        return json({ error: "unavailable" }, 503)
      }
      return base ? base(input, init) : json({ error: "not stubbed" }, 404)
    }) as unknown as typeof fetch)
    renderPage()
    await waitFor(() => expect(screen.getByText("720")).toBeTruthy())
    const rows = screen.getByText("Rows").parentElement as HTMLElement
    expect(rows.textContent).not.toContain("—")
  })
})

/** An Iceberg table detail, as the API sends it, whose current version holds `recordCount` rows. */
function icebergDetail(recordCount: number | null, extra: Record<string, unknown> = {}) {
  return {
    schema: [{ id: 1, name: "id", type: "long", required: true }],
    schemaVersions: [],
    partitionSpec: [],
    properties: {},
    snapshots: [],
    stats: {
      fileCount: 1,
      smallFileCount: 0,
      smallFileThresholdBytes: 1024,
      recordCount,
      totalBytes: 2048,
      snapshotCount: 0,
      metadataLogCount: 0,
    },
    compactionAvailable: false,
    ...extra,
  }
}

const BRONZE = {
  layer: "bronze",
  type: "iceberg-table",
  tableName: "orders",
  tableKey: "bronze.orders",
  rows: 3000,
  lastUpdated: "2026-10-01T00:00:00Z",
} as const

/** Answers the table read with `answer`, everything else as `stubApi` does. */
function stubTableRead(fetchSpy: ReturnType<typeof stubApi>, answer: () => Promise<Response> | Response) {
  const base = fetchSpy.getMockImplementation()
  fetchSpy.mockImplementation((async (input: RequestInfo | URL, init?: RequestInit) => {
    if (String(input).includes("/api/lakehouse/tables/bronze/orders")) return answer()
    return base ? base(input, init) : json({ error: "not stubbed" }, 404)
  }) as unknown as typeof fetch)
}

describe("AssetDetailPage Bronze row count (DATA-72, QA LH-DATA-58-01)", () => {
  it("shows the current version's count, not the registry's", async () => {
    const fetchSpy = stubApi({ ...BRONZE })
    stubTableRead(fetchSpy, () => json(icebergDetail(201000)))
    renderPage()
    expect(await screen.findByText("201,000")).toBeTruthy()
    expect(screen.queryByText("3,000")).toBeNull()
    expect(screen.queryByText(/^as of /)).toBeNull()
  })

  it("shows the registry's count with its date while the Iceberg read runs", async () => {
    const fetchSpy = stubApi({ ...BRONZE })
    stubTableRead(fetchSpy, () => new Promise<Response>(() => {}))
    renderPage()
    expect(await screen.findByText("3,000")).toBeTruthy()
    expect(screen.getByText(/^as of .*2026/)).toBeTruthy()
  })
})

describe("AssetDetailPage withheld counts (GOV-27, QA LH-UX-8-03)", () => {
  const HINT = "Hidden: a row filter applies to you"

  it("shows a dash with the reason where the API withheld Rows and Size", async () => {
    stubApi({ rows: null, sizeBytes: null, countsWithheld: "row_filter" })
    renderPage()
    expect(await screen.findByText("Orders Silver")).toBeTruthy()
    await waitFor(() => expect(screen.getAllByTitle(HINT)).toHaveLength(2))
    expect(screen.getByText("Rows").nextElementSibling?.textContent).toContain("—")
    expect(screen.getByText("Size").nextElementSibling?.textContent).toContain("—")
  })

  it("keeps a withheld Bronze count withheld whatever the Iceberg read says", async () => {
    const fetchSpy = stubApi({ ...BRONZE, rows: null, sizeBytes: null, countsWithheld: "row_filter" })
    // The table detail withholds its own count for the same caller.
    stubTableRead(fetchSpy, () => json(icebergDetail(null, { countsWithheld: "row_filter" })))
    renderPage()
    expect(await screen.findByText("Orders Silver")).toBeTruthy()
    await waitFor(() => expect(screen.getAllByTitle(HINT).length).toBeGreaterThanOrEqual(2))
    expect(screen.queryByText("3,000")).toBeNull()
  })

  it("shows a caller with no row filter the counts as before", async () => {
    stubApi({})
    renderPage()
    expect(await screen.findByText("Orders Silver")).toBeTruthy()
    await waitFor(() => expect(screen.getByText("10")).toBeTruthy())
    expect(screen.queryByTitle(HINT)).toBeNull()
  })
})

describe("AssetDetailPage Copilot page context (AI-26)", () => {
  const observed: { current: PageContext | null } = { current: null }
  const currentContext = (): PageContext | null => observed.current

  function ContextSpy() {
    const ctx = useCopilot().pageContext
    React.useEffect(() => {
      observed.current = ctx
    }, [ctx])
    return null
  }

  function Harness({ showPage }: { showPage: boolean }) {
    return (
      <CopilotProvider>
        <AuthProvider>
          {showPage ? <AssetDetailPage /> : null}
          <ContextSpy />
        </AuthProvider>
      </CopilotProvider>
    )
  }

  it("sets this table as the chat's page context and clears the override on unmount", async () => {
    observed.current = null
    stubApi({ tableKey: "silver.orders" })
    const view = render(<Harness showPage />)
    await waitFor(() => expect(currentContext()?.key).toBe("asset-detail"))
    expect(currentContext()?.system).toContain("Orders Silver")
    expect(currentContext()?.system).toContain("silver.orders")

    // Keep the observer mounted: `setPageContext(null)` drops the override,
    // so the chat falls back to the route's own context, not to this table.
    view.rerender(<Harness showPage={false} />)
    await waitFor(() => expect(currentContext()?.key).toBe("data"))
    expect(currentContext()?.system).not.toContain("Orders Silver")
  })
})

describe("AssetDetailPage connect dialog (reczz28d1eZjrBAZ)", () => {
  it("opens a compact Connect dialog with the governed REST tab", async () => {
    stubApi({})
    renderPage()
    expect(await screen.findByText("Orders Silver")).toBeTruthy()
    fireEvent.click(screen.getByRole("button", { name: "Connect" }))
    expect(await screen.findByRole("dialog")).toBeTruthy()
    expect(screen.getByText("Connect to Orders Silver")).toBeTruthy()
    expect(screen.getByRole("tab", { name: "Governed REST API" })).toBeTruthy()
    // Silver is not published in Iceberg, so there is no second tab.
    expect(screen.queryByRole("tab", { name: "Iceberg REST Catalog" })).toBeNull()
    expect(screen.getByText(/POST \/api\/query\/run/)).toBeTruthy()
  })
})

describe("AssetDetailPage unregistered Bronze table (DATA-67)", () => {
  it("renders rows: null as an em-dash instead of fabricating 0", async () => {
    stubApi({
      id: "raw-invoices",
      name: "Raw Invoices",
      namespace: "primer",
      type: "iceberg-table",
      layer: "raw",
      tier: "warm",
      format: "Apache Iceberg (Parquet)",
      rows: null,
      sizeBytes: null,
      freshnessLagSeconds: null,
      lastUpdated: null,
      tableName: "raw_invoices",
      tableKey: "bronze.raw_invoices",
    })
    renderPage()
    expect(await screen.findByText("Raw Invoices")).toBeTruthy()
    const rowsTerm = screen.getByText("Rows")
    const rowsDef = rowsTerm.nextElementSibling
    expect(rowsDef?.textContent).toBe("—")
  })
})
