// Ten tabs became seven, and the open one lives in `?tab=` so a refresh or
// a shared link lands on it. Each tab shows what is recorded about the
// asset rather than a list the API always sends empty: Lineage draws the
// recorded graph (and says so when there is none), Activity lists the
// Iceberg table's snapshots with a query for each, Schema is one table in
// the table's own order, and Quality never invents a verdict for a rule
// nothing has run.
//
// UX-8 (mockup A): "Schema" reads "Columns" and Lineage follows Sample; the
// Overview reads like a readme (the columns, "Start a query", Details and a
// short lineage list), storage moved to Activity, and Edit details,
// Certification and Drop table moved to the page header's ⋯ — the tests for
// those render the header with the tabs (`renderPage`).
const url = { search: "" }
mock.module("next/navigation", () => ({
  usePathname: () => "/data/assets/demo-orders",
  useSearchParams: () => new URLSearchParams(url.search),
  useRouter: () => ({
    push: () => {},
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import { toast } from "sonner"
import { chooseOption } from "@/components/patterns/select-field.testing"
import { AuthProvider } from "@/features/auth/auth-provider"
import { NO_READABLE_TABLE } from "@/lib/asset-query"
import { formatDate, formatDateTime } from "@/lib/format"
import { assetService, governanceService } from "@/services"
import type { AssetDetail } from "@/services/contracts/assets"
import { ServiceError } from "@/services/errors"
import { AssetDetailTabs, AssetDetailTabsView } from "./asset-detail-tabs"
import { AssetHeader } from "./asset-header"
import { useIcebergTable } from "./asset-storage"
import type { MeaningState } from "./asset-meaning"
import type { SemanticEntry } from "@/services/contracts/semantic"
import { relatedTables } from "./asset-lineage"

afterEach(() => {
  cleanup()
  mock.restore()
  url.search = ""
})

const BRONZE: AssetDetail = {
  id: "demo-orders",
  name: "Demo Orders",
  namespace: "primer",
  type: "iceberg-table",
  layer: "raw",
  tier: "warm",
  classification: "internal",
  owner: "dagster",
  domain: "pariwisata",
  description: "Orders ingested from Postgres.",
  format: "Apache Iceberg (Parquet)",
  engine: "hot-store",
  rows: 2000,
  sizeBytes: 40287,
  columnCount: 2,
  freshnessLagSeconds: 3600,
  lastUpdated: "2026-09-23T04:57:42Z",
  health: "unknown",
  residency: "id-jakarta",
  // Registry order: alphabetical. The table's own order is id, amount.
  schema: [
    { name: "amount", dataType: "Decimal(12, 2)" },
    { name: "id", dataType: "Int64" },
  ],
  sample: [{ id: "1", amount: "1.5" }],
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
  tableName: "demo_orders",
  tableKey: "bronze.demo_orders",
  queryTarget: { engine: "clickhouse", table: "icecat_api.`bronze.demo_orders`" },
}

const TABLE = {
  schema: [
    { id: 1, name: "id", type: "long", required: true },
    { id: 2, name: "amount", type: "decimal(12, 2)", required: false },
    { id: 3, name: "_ingested_at", type: "timestamptz", required: false },
  ],
  schemaVersions: [
    {
      schemaId: 0,
      sinceMs: Date.parse("2026-09-20T00:00:00Z"),
      current: false,
      fields: [
        { id: 1, name: "id", type: "long", required: true },
        { id: 3, name: "_ingested_at", type: "timestamptz", required: false },
      ],
    },
    {
      schemaId: 1,
      sinceMs: Date.parse("2026-09-23T03:37:39Z"),
      current: true,
      fields: [
        { id: 1, name: "id", type: "long", required: true },
        { id: 2, name: "amount", type: "decimal(12, 2)", required: false },
        { id: 3, name: "_ingested_at", type: "timestamptz", required: false },
      ],
    },
  ],
  partitionSpec: [{ sourceId: 3, transform: "day", name: "_ingested_at_day" }],
  properties: {},
  snapshots: [
    {
      id: "248842615326512766",
      parentId: null,
      timestampMs: Date.parse("2026-09-23T03:37:39Z"),
      operation: "append",
      author: null,
      summary: { addedRecords: 2000, deletedRecords: null, totalRecords: 2000, totalDataFiles: 1 },
    },
  ],
  stats: {
    fileCount: 1,
    smallFileCount: null,
    smallFileThresholdBytes: null,
    recordCount: 2000,
    totalBytes: 40287,
    snapshotCount: 1,
    metadataLogCount: 1,
  },
  compactionAvailable: false,
}

/**
 * connector → bronze.demo_orders → silver.orders_clean, in the shape
 * `routes/lineage.rs` answers: the asked-about node is `kind: "focus"`, and
 * an authored pipeline is an edge named in its `evidence`.
 */
const GRAPH = {
  focus: "bronze.demo_orders",
  nodes: [
    { id: "connector:conn-pg", label: "Postgres", kind: "connector" },
    { id: "bronze:demo_orders", label: "bronze.demo_orders", kind: "focus" },
    { id: "table:silver.orders_clean", label: "silver.orders_clean", kind: "silver" },
  ],
  edges: [
    { id: "e0", from: "connector:conn-pg", to: "bronze:demo_orders", kind: "ingest", evidence: "ingest spec (sql adapter)" },
    {
      id: "e1",
      from: "bronze:demo_orders",
      to: "table:silver.orders_clean",
      kind: "pipeline",
      evidence: "authored pipeline orders_clean (pl-clean)",
    },
  ],
  columnMappings: [],
  supported: true,
  coverage: ["only edges the platform recorded are drawn"],
}

const NO_LINEAGE = {
  ...GRAPH,
  nodes: [],
  edges: [],
  note: "no recorded lineage mentions bronze.demo_orders",
}

const PROFILE = {
  supported: true,
  source: "bronze.demo_orders",
  sourceKind: "iceberg",
  rowsProfiled: 2000,
  rowLimit: 100000,
  sampled: false,
  columnsCapped: false,
  columns: [
    { name: "id", dataType: "Int64", profiled: true, nullFraction: 0, distinctCount: 2000, min: "1", max: "2000", topValues: [] },
    { name: "amount", dataType: "Decimal(12, 2)", profiled: true, nullFraction: 0.25, distinctCount: 40, min: "1.5", max: "99", topValues: [] },
  ],
}

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  })
}

const LEARNING = {
  asset: "bronze.demo_orders",
  learned: false,
  days: 3,
  loads: 7,
  requiredDays: 14,
  requiredLoads: 5,
  message: "learning: 3 days and 7 loads so far; anomalies start after 14 days and 5 loads",
  firstLoadAt: "2026-10-13T09:00:00.000Z",
  lastLoadAt: "2026-10-16T09:00:00.000Z",
}

const INCIDENT = {
  id: "inc-1",
  asset: "bronze.demo_orders",
  ruleId: "q2",
  ruleName: "id_unique",
  kind: "check",
  openedAt: "2026-10-15T09:00:00.000Z",
  lastSeenAt: "2026-10-16T09:00:00.000Z",
  detail: "id_unique — 3 repeated values in 50 rows (threshold: id unique)",
  status: "open",
  resolvedAt: null,
  resolvedBy: null,
  resolution: null,
}

/** What the sample route answers for a `limit`: the rows, or a response of its own (a failure). */
type SampleAnswer = (limit: number) => Record<string, string | null>[] | Response

/** How many times the incidents read was asked (`DATA-54`). */
let incidentReads = 0

function stubApi({
  permissions = ["*:*"],
  lineage = GRAPH,
  profile = PROFILE,
  sample = (limit) => Array.from({ length: limit }, (_, i) => ({ id: String(i + 1), amount: "1.5" })),
  tagKeys = [],
  annotationRefusal,
  grants = [],
  grantRefusal,
  tableMissing = false,
  tablePending = false,
  snapshotAuthor = null,
  restoreRefusal,
  revokeRefusal,
  restore = { restorable: false, reason: "no dropped copy of this table is kept" },
  drop,
  incidents = [],
  incidentsAfterRun,
  schedules = [],
  learning = LEARNING,
  roles,
  grammar,
}: {
  permissions?: string[]
  lineage?: unknown
  profile?: unknown
  sample?: SampleAnswer
  /** The governed tag keys `GET /api/governance/tag-keys` answers. */
  tagKeys?: unknown[]
  /** When set, `PUT .../annotation` is refused with this sentence (400). */
  annotationRefusal?: string
  /** The grants `GET .../grants` answers (`DATA-15`). */
  grants?: unknown[]
  /** When set, `POST .../grants` is refused with this status and sentence. */
  grantRefusal?: { status: number; error: string }
  /** The Iceberg table is gone (404), as after a drop (`DATA-15`). */
  tableMissing?: boolean
  /** The Iceberg table's detail never arrives, so the page stays loading. */
  tablePending?: boolean
  /** The author the table's one snapshot recorded (`DATA-15`); `null` when it recorded none. */
  snapshotAuthor?: string | null
  /** When set, `POST .../restore` is refused with this status and sentence. */
  restoreRefusal?: { status: number; error: string }
  /** When set, `DELETE .../grants` is refused with this status and sentence. */
  revokeRefusal?: { status: number; error: string }
  /** What `GET .../restore` answers. */
  restore?: unknown
  /** What `GET .../drop` answers (`DATA-55`); absent means "not stubbed" (404). */
  drop?: unknown
  /** The quality incidents `GET /api/governance/quality/incidents` answers. */
  incidents?: unknown[]
  /** What it answers from the second read on (`DATA-54`): after a run. */
  incidentsAfterRun?: unknown[]
  /** The quality schedules `GET /api/governance/quality/schedules` answers. */
  schedules?: unknown[]
  /** What `GET /api/governance/quality/learning/{asset}` answers. */
  learning?: unknown
  /** The roles `GET /api/identity/roles` answers; absent means the read fails.
   * A `Promise` lets a test hold the read open while the dialog is used. */
  roles?: unknown[] | Promise<unknown[]>
  /** The row filter grammar `GET /api/governance/row-filter-grammar` answers; absent means it fails. */
  grammar?: unknown
} = {}) {
  incidentReads = 0
  return spyOn(globalThis, "fetch").mockImplementation((async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input)
    const method = init?.method ?? "GET"
    if (method === "PUT" && path.endsWith("/annotation")) {
      return annotationRefusal ? json({ error: annotationRefusal }, 400) : json({ ok: true })
    }
    // `DATA-55`: the drop status and the drop itself. Absent, it stays the
    // file's "not stubbed" 404, as every other unlisted route.
    if (path.endsWith("/api/catalog/demo-orders/drop")) {
      if (drop === undefined) return json({ error: "not stubbed" }, 404)
      return method === "POST" ? json({ ok: true, table: "bronze.demo_orders", rowCount: 1, droppedAt: "2026-11-13T08:00:00Z", expiresAt: "2026-11-20T08:00:00Z" }) : json(drop)
    }
    if (path.endsWith("/restore")) {
      if (method === "GET") return json(restore)
      if (restoreRefusal) return json({ error: restoreRefusal.error }, restoreRefusal.status)
      return json({ ok: true })
    }
    if (path.includes("/grants")) {
      if (method === "GET") return json({ grants })
      if (method === "POST") {
        return grantRefusal ? json({ error: grantRefusal.error }, grantRefusal.status) : json({ ok: true, id: "grant-new" })
      }
      if (method === "DELETE") {
        return revokeRefusal ? json({ error: revokeRefusal.error }, revokeRefusal.status) : json({ ok: true })
      }
    }
    // WEB-8 D8: the roles the Add policy dialog offers as checkboxes. Left
    // out, the read fails and the field stays free text.
    if (method === "GET" && path.endsWith("/api/identity/roles") && roles !== undefined) {
      return roles instanceof Promise ? roles.then((list) => json(list)) : json(roles)
    }
    // WEB-8 S2 T8 (D8): the row filter grammar the dialog's help line names.
    // Left out, the read fails and no help line is shown.
    if (method === "GET" && path.endsWith("/api/governance/row-filter-grammar") && grammar !== undefined) {
      return json(grammar)
    }
    if (method === "GET" && path.endsWith("/api/governance/tag-keys")) return json(tagKeys)
    // DATA-14: the Quality tab's incidents, schedule and learning state.
    if (method === "GET" && path.includes("/api/governance/quality/incidents")) {
      incidentReads += 1
      const answer = incidentReads > 1 && incidentsAfterRun ? incidentsAfterRun : incidents
      return json({ incidents: answer })
    }
    if (method === "GET" && path.endsWith("/api/governance/quality/schedules")) {
      return json({ schedules, defaultIntervalMinutes: 60 })
    }
    if (method === "PUT" && path.includes("/api/governance/quality/schedules/")) {
      return json({ asset: "bronze.demo_orders", updatedBy: "Reader", updatedAt: "2026-10-16T09:00:00.000Z", ...JSON.parse(String(init?.body)) })
    }
    if (method === "GET" && path.includes("/api/governance/quality/learning/")) return json(learning)
    if (method === "POST" && path.includes("/api/governance/quality/incidents/")) {
      return json({ ...INCIDENT, status: "resolved", resolution: JSON.parse(String(init?.body)).resolution, resolvedBy: "Reader", resolvedAt: "2026-10-16T10:00:00.000Z" })
    }
    if (method === "PUT" && path.endsWith("/api/governance/sla")) return json({ ok: true })
    if (method === "DELETE" && path.includes("/api/governance/quality/")) return json({ ok: true })
    if (method === "DELETE" && path.includes("/api/governance/sla/")) return json({ ok: true })
    if (method === "DELETE" && path.includes("/api/governance/classification/")) return json({ ok: true })
    if (method === "PUT" && path.includes("/api/governance/quality/")) {
      return json({ id: "q3", name: "email_complete", ...JSON.parse(String(init?.body)), dimension: "completeness", lastStatus: null, lastRunAt: null, evaluable: true, hint: null })
    }
    if (method === "POST" && path.endsWith("/api/governance/policies")) return json({ id: "p-new" }, 201)
    if (method === "PUT" && path.includes("/api/governance/policies/")) return json({ id: "p1", status: JSON.parse(String(init?.body)).status })
    if (method === "DELETE" && path.includes("/api/governance/policies/")) return json({ ok: true })
    if (path.includes("/sample?limit=")) {
      const limit = Number(path.split("limit=")[1])
      const answer = sample(limit)
      return answer instanceof Response ? answer : json({ rows: answer, limit })
    }
    if (method === "POST" && path.endsWith("/run")) return json({ id: "q2", status: "passed", value: "0 repeated values in 50 rows" })
    if (method === "POST" && path.endsWith("/api/governance/quality")) return json({ id: "new" }, 201)
    if (method === "POST" && path.endsWith("/api/governance/classification")) return json({ id: "c1" }, 201)
    if (path.includes("/api/auth/me")) {
      return json({ id: "u1", name: "Reader", email: null, roles: ["Analyst"], permissions, tenants: [] })
    }
    // BI-14: "Used by" on the Lineage tab (no chart reads the stubbed table).
    if (path.includes("/api/governance/lineage/used-by")) return json({ supported: true, table: "bronze.demo_orders", charts: [], hiddenCount: 0 })
    if (path.includes("/api/governance/lineage")) return json(lineage)
    if (path.endsWith("/profile")) return profile instanceof Response ? profile.clone() : json(profile)
    if (path.endsWith("/maintenance")) return json({ configured: false })
    if (method === "GET" && path.includes("/api/semantic/")) return json({ entries: [] })
    if (path.includes("/api/lakehouse/tables/bronze/demo_orders")) {
      if (tableMissing) return json({ error: "table not found" }, 404)
      if (tablePending) return new Promise<Response>(() => {})
      return json({ ...TABLE, snapshots: TABLE.snapshots.map((snap) => ({ ...snap, author: snapshotAuthor })) })
    }
    return json({ error: "not stubbed" }, 404)
  }) as unknown as typeof fetch)
}

function renderTabs(asset: AssetDetail = BRONZE, onAssetChanged: () => void = () => {}, meanings?: MeaningState) {
  return render(
    <AuthProvider>
      <AssetDetailTabs asset={asset} onAssetChanged={onAssetChanged} meanings={meanings} />
    </AuthProvider>
  )
}

/** The page's header (with its ⋯) above the tabs, sharing one Iceberg read, as the page draws them. */
function HeaderAndTabs({ asset, onAssetChanged }: { asset: AssetDetail; onAssetChanged: () => void }) {
  const iceberg = useIcebergTable(asset)
  return (
    <>
      <AssetHeader
        asset={asset}
        iceberg={iceberg}
        meanings={{ kind: "none" }}
        missingPermissions={[]}
        onRequestAccess={() => {}}
        onChanged={onAssetChanged}
      />
      <AssetDetailTabsView asset={asset} iceberg={iceberg} onAssetChanged={onAssetChanged} />
    </>
  )
}

function renderPage(asset: AssetDetail = BRONZE, onAssetChanged: () => void = () => {}) {
  return render(
    <AuthProvider>
      <HeaderAndTabs asset={asset} onAssetChanged={onAssetChanged} />
    </AuthProvider>
  )
}

/** Opens the header's ⋯ and returns its menu. */
async function openAssetMenu() {
  fireEvent.pointerDown(await screen.findByRole("button", { name: "More actions for this asset" }))
  return screen.findByRole("menu")
}

/** Opens Edit details from the header's ⋯ (it was the About card's Edit). */
async function openEditDetails() {
  const menu = await openAssetMenu()
  fireEvent.click(await within(menu).findByRole("menuitem", { name: "Edit details…" }))
}

/** The Schema tab's Columns card (the tab is called Columns too). */
async function columnsCard() {
  const found = (await screen.findAllByText("Columns"))
    .map((el) => el.closest("[data-slot=card]"))
    .find((el): el is HTMLElement => el instanceof HTMLElement)
  if (!found) throw new Error("no Columns card")
  return found
}

/** The `[method, path, body]` of every write the page sent. */
function writes(fetchSpy: ReturnType<typeof stubApi>) {
  return fetchSpy.mock.calls
    .filter((c) => (c[1]?.method ?? "GET") !== "GET")
    .map((c) => [c[1]?.method, String(c[0]), c[1]?.body ? JSON.parse(String(c[1].body)) : undefined])
}

function tabNames() {
  return screen.getAllByRole("tab").map((t) => t.textContent)
}

describe("AssetDetailTabs", () => {
  it("shows seven tabs, counting only what has a count", async () => {
    stubApi()
    renderTabs()

    // The connector upstream, the Silver table downstream, and the
    // pipeline that reads it as a dependent.
    await waitFor(() =>
      expect(tabNames()).toEqual([
        "Overview",
        "Columns2",
        "Sample",
        "Lineage3",
        "Quality0",
        "Access0",
        "Activity",
      ])
    )
  })

  it("opens the tab the URL names, and falls back to the overview for one it does not know", () => {
    stubApi()
    url.search = "tab=access"
    renderTabs()
    expect(screen.getByRole("tab", { name: /Access/ }).getAttribute("aria-selected")).toBe("true")
    cleanup()

    url.search = "tab=snapshots"
    renderTabs()
    expect(screen.getByRole("tab", { name: "Overview" }).getAttribute("aria-selected")).toBe("true")
  })

  it("writes the picked tab to the URL, and drops it for the overview", () => {
    stubApi()
    const replace = spyOn(window.history, "replaceState")
    renderTabs()

    fireEvent.click(screen.getByRole("tab", { name: /Access/ }))
    expect(replace).toHaveBeenLastCalledWith(null, "", "/data/assets/demo-orders?tab=access")
    expect(screen.getByText("No policy binds this asset")).toBeTruthy()

    fireEvent.click(screen.getByRole("tab", { name: "Overview" }))
    expect(replace).toHaveBeenLastCalledWith(null, "", "/data/assets/demo-orders")
  })
})

describe("Lineage tab", () => {
  it("draws the recorded graph around the asset, by its table key", async () => {
    const fetchSpy = stubApi()
    url.search = "tab=lineage"
    renderTabs()

    const graph = await screen.findByRole("list", { name: "Lineage graph" })
    // Left to right: where it comes from, the asset, then what is built
    // from it — the pipeline as a stop of its own on the way.
    // A name drops the schema its caption already states; the full name is its tooltip.
    expect(within(graph).getAllByRole("listitem").map((n) => n.textContent)).toEqual([
      "ConnectorPostgres",
      "Bronzedemo_orders",
      "Pipelineorders_clean",
      "Silverorders_clean",
    ])
    expect(within(graph).getByTitle("orders_clean").closest("a")?.getAttribute("href")).toBe("/pipelines/pl-clean")
    // Its neighbours open their own pages; the asset itself is not a link to itself.
    expect(within(graph).getByText("Postgres").closest("a")?.getAttribute("href")).toBe("/connectors/conn-pg")
    expect(within(graph).getByTitle("silver.orders_clean").closest("a")?.getAttribute("href")).toBe(
      "/data/assets/silver.orders_clean"
    )
    expect(within(graph).getByTitle("bronze.demo_orders").closest("a")).toBeNull()
    expect(fetchSpy.mock.calls.some((c) => String(c[0]).endsWith("?focus=bronze.demo_orders"))).toBe(true)

    expect(screen.getByText("Open lineage graph").closest("a")?.getAttribute("href")).toBe(
      "/lineage?focus=bronze.demo_orders"
    )
    // What the graph cannot show is said under it.
    expect(screen.getByText("only edges the platform recorded are drawn")).toBeTruthy()
    // The pipeline that reads it is a dependent, named by the edge's evidence.
    const dependents = screen.getByText("Dependents").closest("[data-slot=card]") as HTMLElement
    expect(within(dependents).getByText("orders_clean").closest("a")?.getAttribute("href")).toBe(
      "/pipelines/pl-clean"
    )
  })

  it("offers the table's columns for column lineage, and asks for none until one is picked", async () => {
    const fetchSpy = stubApi()
    url.search = "tab=lineage"
    renderTabs()

    const card = (await screen.findByText("Column lineage")).closest("[data-slot=card]") as HTMLElement
    // WEB-9 D2: "Pick a column" is the placeholder, not an option.
    const column = within(card).getByRole("combobox", { name: "Column" })
    expect(column.querySelector('[data-slot="select-value"]')?.textContent).toBe("Pick a column")
    fireEvent.click(column)
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual(["amount", "id"])
    expect(fetchSpy.mock.calls.some((c) => String(c[0]).includes("/api/governance/lineage/columns"))).toBe(false)
  })

  it("has no column lineage to offer without lineage:read", async () => {
    stubApi({ permissions: ["catalog:read", "query:read"] })
    url.search = "tab=lineage"
    renderTabs()

    expect(await screen.findByText("Lineage needs lineage access")).toBeTruthy()
    expect(screen.queryByText("Column lineage")).toBeNull()
  })

  it("says nothing is recorded, and why, instead of drawing an empty graph", async () => {
    stubApi({ lineage: NO_LINEAGE })
    url.search = "tab=lineage"
    renderTabs()

    expect(await screen.findByText("No lineage recorded for bronze.demo_orders")).toBeTruthy()
    expect(screen.getByText(NO_LINEAGE.note)).toBeTruthy()
    expect(screen.getByRole("tab", { name: /Lineage/ }).textContent).toBe("Lineage0")
  })

  it("asks for nothing, and says what is missing, without lineage:read", async () => {
    const fetchSpy = stubApi({ permissions: ["catalog:read", "query:read"] })
    url.search = "tab=lineage"
    renderTabs()

    expect(await screen.findByText("Lineage needs lineage access")).toBeTruthy()
    expect(fetchSpy.mock.calls.some((c) => String(c[0]).includes("/api/governance/lineage"))).toBe(false)
  })

  it("opens the asset's query on Trino once its Iceberg table is there", async () => {
    stubApi()
    url.search = "tab=lineage"
    renderTabs()

    const href = () => screen.getByText("Query this asset").closest("a")?.getAttribute("href") ?? ""
    // The engine follows the Iceberg table, so it is Trino only once the
    // table's own detail has loaded.
    await waitFor(() => expect(new URL(href(), "http://x").searchParams.get("engine")).toBe("trino"))
  })

  it("opens the asset's query on ClickHouse when its Iceberg table is not there", async () => {
    stubApi({ tableMissing: true })
    url.search = "tab=lineage"
    renderTabs()

    const link = await screen.findByText("Query this asset")
    const href = link.closest("a")?.getAttribute("href") ?? ""
    expect(new URL(href, "http://x").searchParams.get("engine")).toBe("clickhouse")
  })
})

describe("Activity tab", () => {
  it("lists the Iceberg table's snapshots, each with a query pinned to it", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs()

    const row = (await screen.findByText("append")).closest("tr") as HTMLElement
    expect(within(row).getByText("+2,000")).toBeTruthy()
    expect(within(row).getByText("248842615326512766")).toBeTruthy()
    const href = within(row).getByText("Query this version").closest("a")?.getAttribute("href") ?? ""
    // A Bronze table opens on Trino, pinned on its own reference.
    const params = new URL(href, "http://x").searchParams
    expect(params.get("engine")).toBe("trino")
    expect(params.get("sql")).toContain("FROM iceberg.bronze.demo_orders FOR VERSION AS OF 248842615326512766")
  })

  it("says how far back versions go from the list itself, with no day count (DATA-16 D2)", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs()

    await screen.findByText("append")
    // UX-8: scoped to the Snapshots card, which says how far back versions
    // go; the Storage card now sits on this tab too, with its own times.
    const card = screen
      .getAllByText("Snapshots")
      .map((el) => el.closest("[data-slot=card]"))
      .find((el): el is HTMLElement => el instanceof HTMLElement && /One per load/.test(el.textContent ?? ""))
    if (!card) throw new Error("no Snapshots card")
    expect(within(card).getByText(/1 version, from /)).toBeTruthy()
    expect(within(card).queryByText(/\bdays?\b/i)).toBeNull()
  })

  it("says a ClickHouse table keeps no snapshots, rather than that it has none", () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({
      ...BRONZE,
      id: "silver.orders",
      type: "table",
      layer: "silver",
      tableName: undefined,
      tableKey: "silver.orders",
      queryTarget: undefined,
    })

    expect(screen.getByText("Only Iceberg tables keep snapshots")).toBeTruthy()
  })
})

describe("Schema tab", () => {
  it("lists columns in the table's order with their statistics, and system columns apart", async () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs()

    await screen.findByText("System columns")
    const columns = await columnsCard()
    await waitFor(() => expect(within(columns).getByText("25.0%")).toBeTruthy())
    // One row per column after the header, each led by the button that names it.
    const names = within(columns)
      .getAllByRole("row")
      .slice(1)
      .map((r) => within(r).getByRole("button").textContent)
    expect(names).toEqual(["id", "amount"])
    // `amount` is optional in Iceberg; `id` is required. The row has no Nullable column any
    // more: whether a column can be null is a fact of the opened column.
    const canBeNull = (name: string) => {
      const button = within(columns).getByRole("button", { name })
      fireEvent.click(button)
      const panel = document.getElementById(button.getAttribute("aria-controls") ?? "") as HTMLElement
      return within(panel).getByText("Can be null").nextElementSibling?.textContent
    }
    expect(canBeNull("amount")).toBe("Yes")
    expect(canBeNull("id")).toBe("No")

    const system = screen.getByText("System columns").closest("[data-slot=card]") as HTMLElement
    expect(within(system).getByText("_ingested_at")).toBeTruthy()
    expect(within(system).getByText("partition · day")).toBeTruthy()

    // The table's own schema history, newest first, in words.
    const versions = screen.getByText("Schema versions").closest("[data-slot=card]") as HTMLElement
    expect(within(versions).getAllByRole("listitem").map((li) => li.textContent)).toEqual([
      expect.stringContaining("v1currentAdded amount (decimal(12, 2))"),
      expect.stringContaining("v0Created with 2 columns"),
    ])
  })
})

describe("Quality tab", () => {
  const checks: AssetDetail["qualityChecks"] = [
    { id: "q1", name: "row_count", dimension: "completeness", status: "failed", lastRun: "2026-09-30T00:00:00Z", origin: "observed" },
    { id: "q2", name: "orders_uniqueness", dimension: "uniqueness", status: null, lastRun: null, threshold: "id unique", severity: "high", origin: "rule" },
  ]

  it("turns the count red when a check fails", async () => {
    stubApi()
    renderTabs({ ...BRONZE, qualityChecks: checks })

    const count = screen.getByRole("tab", { name: /Quality/ }).querySelector("span:last-child")
    expect(count?.textContent).toBe("2")
    expect(count?.className).toContain("text-destructive")
  })

  it("shows a rule nothing has run as not evaluated, never as a verdict", () => {
    stubApi()
    url.search = "tab=quality"
    renderTabs({ ...BRONZE, qualityChecks: checks })

    const rule = screen.getByText("orders_uniqueness").closest("tr") as HTMLElement
    expect(within(rule).getByText("Not run yet")).toBeTruthy()
    expect(within(rule).getByText("Never")).toBeTruthy()
    expect(screen.getByText("1 failed · 1 without a result")).toBeTruthy()
  })

  it("marks a rule the evaluator cannot read, with how to rewrite it", () => {
    stubApi()
    url.search = "tab=quality"
    renderTabs({
      ...BRONZE,
      qualityChecks: [
        { id: "q3", name: "email_complete", dimension: "completeness", status: null, lastRun: null, threshold: ">= 95%", origin: "rule", evaluable: false, hint: "Write the threshold as one of: …" },
      ],
    })

    const rule = screen.getByText("email_complete").closest("tr") as HTMLElement
    expect(within(rule).getByText("Can't be run")).toBeTruthy()
    expect(within(rule).getByText("Write the threshold as one of: …")).toBeTruthy()
    // Nothing runnable: no button to run nothing.
    expect(screen.queryByText("Run checks")).toBeNull()
  })

  it("runs the authored rules that can be run, then reloads the asset", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=quality"
    renderTabs({ ...BRONZE, qualityChecks: checks }, reloaded)

    fireEvent.click(await screen.findByText("Run checks"))
    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    // The observed check (q1) is the quality job's to run, not this page's.
    expect(writes(fetchSpy)).toEqual([["POST", "/api/governance/quality/q2/run", undefined]])
  })

  it("adds a rule in the form the evaluator reads, against the table key", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=quality"
    renderTabs(BRONZE, reloaded)

    // The button waits for the session: it shows only with governance:write (SEC-23).
    fireEvent.click(await screen.findByText("Add rule"))
    chooseOption(screen.getByRole("combobox", { name: "Check" }), "Column has no repeated values")
    chooseOption(await screen.findByRole("combobox", { name: "Column" }), "id")
    expect(screen.getByText("id unique")).toBeTruthy()
    // Bronze is append-only: what "unique" means there is said up front.
    expect(screen.getByText(/only when it repeats within\s+one load/)).toBeTruthy()
    fireEvent.click(screen.getByRole("button", { name: "Add rule" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    // DATA-14 (AC1): the new rule is run once at once (the stub's answer to the
    // create carries no `evaluable: false`), so a check that already fails opens
    // its incident without waiting for the schedule. This test pinned the POST alone.
    expect(writes(fetchSpy)).toEqual([
      [
        "POST",
        "/api/governance/quality",
        { name: "demo_orders_id_unique", asset: "bronze.demo_orders", dimension: "uniqueness", threshold: "id unique", severity: "medium" },
      ],
      ["POST", "/api/governance/quality/new/run", undefined],
    ])
  })
})

describe("Quality tab: incidents, schedule and learning (DATA-14)", () => {
  it("lists the table's open incidents and resolves one with a reason", async () => {
    const fetchSpy = stubApi({ incidents: [INCIDENT] })
    url.search = "tab=quality"
    renderTabs(BRONZE)

    expect(await screen.findByText(/3 repeated values in 50 rows \(threshold: id unique\)/)).toBeTruthy()
    expect(screen.getByText("Check failed")).toBeTruthy()
    const incidentsRequest = fetchSpy.mock.calls.map((c) => String(c[0])).find((p) => p.includes("/quality/incidents"))
    expect(incidentsRequest).toBe("/api/governance/quality/incidents?status=open&asset=bronze.demo_orders")

    // The Resolve button waits for the session (governance:write), a separate request.
    fireEvent.click(await screen.findByRole("button", { name: "Resolve" }))
    const confirm = screen.getAllByRole("button", { name: "Resolve" }).at(-1) as HTMLButtonElement
    // A reason is required.
    expect(confirm.disabled).toBe(true)
    fireEvent.change(screen.getByLabelText("Why is it resolved?"), { target: { value: "  Source fixed  " } })
    expect(confirm.disabled).toBe(false)
    fireEvent.click(confirm)

    await waitFor(() =>
      expect(writes(fetchSpy)).toEqual([
        ["POST", "/api/governance/quality/incidents/inc-1/resolve", { resolution: "Source fixed" }],
      ])
    )
  })

  // QA `LH-DATA-14-01` F1 (`DATA-54`): the page keeps the tab mounted while
  // the asset reloads, so the panel has to be told to read again.
  it("reads the incidents again after the checks ran", async () => {
    stubApi({ incidents: [], incidentsAfterRun: [INCIDENT] })
    url.search = "tab=quality"
    renderTabs({
      ...BRONZE,
      qualityChecks: [
        { id: "q2", name: "orders_uniqueness", dimension: "uniqueness", status: null, lastRun: null, threshold: "id unique", severity: "high", origin: "rule" },
      ],
    })

    fireEvent.click(await screen.findByText("Run checks"))
    expect(
      await screen.findByText(/3 repeated values in 50 rows \(threshold: id unique\)/)
    ).toBeTruthy()
    expect(incidentReads).toBeGreaterThanOrEqual(2)
  })

  it("offers no Resolve without governance:write", async () => {
    stubApi({ permissions: ["catalog:read", "query:read"], incidents: [INCIDENT] })
    url.search = "tab=quality"
    renderTabs(BRONZE)

    await screen.findByText(/3 repeated values in 50 rows/)
    expect(screen.queryByRole("button", { name: "Resolve" })).toBeNull()
  })

  it("says honestly when the incidents could not be loaded", async () => {
    spyOn(globalThis, "fetch").mockImplementation((async (input: RequestInfo | URL) => {
      const path = String(input)
      if (path.includes("/api/auth/me")) {
        return json({ id: "u1", name: "Reader", email: null, roles: [], permissions: ["*:*"], tenants: [] })
      }
      if (path.includes("/quality/incidents")) return json({ error: "boom" }, 503)
      return json({ error: "not stubbed" }, 404)
    }) as unknown as typeof fetch)
    url.search = "tab=quality"
    renderTabs(BRONZE)

    expect(await screen.findByText(/The incidents could not be loaded/)).toBeTruthy()
  })

  it("says a table is still learning, and how far along it is", async () => {
    stubApi()
    url.search = "tab=quality"
    renderTabs(BRONZE)

    expect(
      await screen.findByText("learning: 3 days and 7 loads so far; anomalies start after 14 days and 5 loads")
    ).toBeTruthy()
    // No schedule is saved: the default is said.
    // The schedule is its own request, so it may land after the learning state.
    expect(await screen.findByText("Every 1 hour (the default).")).toBeTruthy()
  })

  it("says a learned table is watched", async () => {
    stubApi({ learning: { ...LEARNING, learned: true, days: 20, loads: 40, message: null } })
    url.search = "tab=quality"
    renderTabs(BRONZE)

    expect(await screen.findByText(/Learned from 20 days and 40 loads/)).toBeTruthy()
  })

  it("saves a schedule: on every load, with the backstop interval", async () => {
    const fetchSpy = stubApi()
    url.search = "tab=quality"
    renderTabs(BRONZE)

    const mode = await screen.findByRole("combobox", { name: "Run the checks" })
    // The panel seeds the control from the saved schedule in an effect; let it
    // run, or it would put the mode back after the change below (CI race).
    await act(async () => {})
    chooseOption(mode, "On every load")
    chooseOption(await screen.findByRole("combobox", { name: "And at least every" }), "6 hours")
    fireEvent.click(screen.getByRole("button", { name: "Save schedule" }))

    await waitFor(() =>
      expect(writes(fetchSpy)).toEqual([
        ["PUT", "/api/governance/quality/schedules/bronze.demo_orders", { mode: "on_load", intervalMinutes: 360 }],
      ])
    )
  })

  it("shows the saved schedule, and no control without governance:write", async () => {
    stubApi({
      permissions: ["catalog:read", "query:read"],
      schedules: [{ asset: "bronze.demo_orders", mode: "interval", intervalMinutes: 180, updatedBy: "Rina", updatedAt: "2026-10-15T09:00:00.000Z" }],
    })
    url.search = "tab=quality"
    renderTabs(BRONZE)

    expect(await screen.findByText("Every 3 hours.")).toBeTruthy()
    expect(screen.queryByRole("button", { name: "Save schedule" })).toBeNull()
  })
})

describe("Access tab", () => {
  it("shows what the reader may do and the policies bound to the asset", async () => {
    stubApi({ permissions: ["catalog:read", "query:read"] })
    url.search = "tab=access"
    renderTabs({
      ...BRONZE,
      schema: [{ name: "email", dataType: "String", masked: true }],
      policySummary: [
        { id: "p1", name: "mask-email", effect: "Permit with obligation", kind: "Row filter", status: "ready", table: "bronze.demo_orders", appliesToYou: true, mask: ["email"] },
      ],
    })

    const lineage = (await screen.findByText("lineage:read")).closest("li") as HTMLElement
    expect(within(lineage).getByText("Not granted")).toBeTruthy()
    await waitFor(() => {
      const rows = screen.getByText("query:read").closest("li") as HTMLElement
      expect(within(rows).getByText("Granted")).toBeTruthy()
    })

    const policy = screen.getByText("mask-email").closest("li") as HTMLElement
    expect(within(policy).getByText("Applies to you")).toBeTruthy()
    // No `policy:read`: the name is not a link into the policies page.
    expect(screen.getByText("mask-email").closest("a")).toBeNull()
  })
})

/** A usage answer: the figures given, and nothing else listed. */
function usageOf(figures: Partial<NonNullable<AssetDetail["usage"]>>): NonNullable<AssetDetail["usage"]> {
  return {
    days: 30,
    queries: 0,
    users: 0,
    avgLatencyMs: 0,
    basedOn: 0,
    truncated: false,
    frequentUsers: [],
    frequentQueries: [],
    unparsed: 0,
    joinedTables: [],
    columns: [],
    columnsNote: "Counted from the queries that read only this table.",
    ...figures,
  }
}

describe("Activity tab: usage and history", () => {
  it("counts everyone's queries, lists only the reader's own, and shows who changed what", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({
      ...BRONZE,
      usage: usageOf({ queries: 12, users: 3, avgLatencyMs: 240 }),
      recentQueries: [
        { id: "q-9", sql: "SELECT count() FROM bronze.demo_orders", user: "Reader", at: "2026-09-30T08:00:00Z", status: "completed", auditEventId: "audit-77" },
      ],
      changeHistory: [{ id: "audit-1", at: "2026-09-30T09:00:00Z", actor: "Rina", summary: "Edited description, owner" }],
    })

    const usage = screen.getByText("Usage (30d)").closest("[data-slot=card]") as HTMLElement
    expect(within(usage).getByText("12")).toBeTruthy()
    expect(within(usage).getByText("240 ms")).toBeTruthy()
    const mine = within(usage).getByText("SELECT count() FROM bronze.demo_orders").closest("li") as HTMLElement
    expect(within(mine).getByText("Audit").getAttribute("href")).toBe("/audit?event=audit-77")

    const history = screen.getByText("Change history").closest("[data-slot=card]") as HTMLElement
    expect(within(history).getByText("Rina")).toBeTruthy()
    expect(within(history).getByText("Edited description, owner")).toBeTruthy()
  })

  // QA `LH-DATA-12-01` F2 (`DATA-54`): "just now" alone says nothing; the
  // date and time are on hover.
  it("shows a change's date and time on hover", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({
      ...BRONZE,
      changeHistory: [
        { id: "audit-1", at: "2026-06-12T09:41:00Z", actor: "Rina", summary: "Edited description" },
      ],
    })
    const history = (await screen.findByText("Change history")).closest("[data-slot=card]") as HTMLElement
    const at = within(history).getByTitle(formatDateTime("2026-06-12T09:41:00Z"))
    expect(at.className).toContain("ml-auto")
  })

  it("lists frequent users, frequent queries without values, joined tables and column popularity over 30 days", () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({
      ...BRONZE,
      usage: usageOf({
        queries: 340,
        users: 4,
        avgLatencyMs: 90,
        basedOn: 5000,
        truncated: true,
        unparsed: 2,
        frequentUsers: [{ name: "Rina Wijaya", queries: 210 }],
        frequentQueries: [{ sql: "SELECT id FROM bronze.demo_orders WHERE x = ?", runs: 77, lastAt: "2026-09-30T08:00:00Z" }],
        joinedTables: [
          { table: "silver.customers", assetId: "silver.customers", queries: 31 },
          { table: "bronze.unlisted", assetId: null, queries: 3 },
        ],
        columns: [{ name: "amount", queries: 55 }],
        columnsNote: "Counted from the queries that read only this table. 4 queries that read several tables are not counted.",
      }),
    })

    const usage = screen.getByText("Usage (30d)").closest("[data-slot=card]") as HTMLElement
    expect(within(usage).getByText(/Based on the newest 5,000 queries/)).toBeTruthy()
    expect(within(usage).getByText("Rina Wijaya")).toBeTruthy()
    expect(within(usage).getByText("210 queries")).toBeTruthy()
    expect(within(usage).getByText("SELECT id FROM bronze.demo_orders WHERE x = ?")).toBeTruthy()
    expect(within(usage).getByText("77 runs")).toBeTruthy()
    expect(within(usage).getByText(/2 queries could not be read as SQL and are left out/)).toBeTruthy()
    // A joined table that is a catalog asset links to its page; one that is not is plain text.
    expect(within(usage).getByText("silver.customers").closest("a")?.getAttribute("href")).toBe("/data/assets/silver.customers")
    expect(within(usage).getByText("bronze.unlisted").closest("a")).toBeNull()
    expect(within(usage).getByText("amount")).toBeTruthy()
    expect(within(usage).getByText(/4 queries that read several tables are not counted/)).toBeTruthy()
  })

  it("lists two frequent users who share a name as two rows", async () => {
    // `DATA-52` (QA `LH-DATA-12-01` F3): the API sends display names, which are not
    // unique, so the rows must be keyed by more than the name.
    const errors = spyOn(console, "error")
    stubApi()
    url.search = "tab=activity"
    renderTabs({
      ...BRONZE,
      usage: usageOf({
        queries: 5,
        users: 2,
        frequentUsers: [
          { name: "Rina Wijaya", queries: 3 },
          { name: "Rina Wijaya", queries: 2 },
        ],
      }),
    })

    const usage = screen.getByText("Usage (30d)").closest("[data-slot=card]") as HTMLElement
    expect(within(usage).getAllByText("Rina Wijaya")).toHaveLength(2)
    expect(within(usage).getByText("3 queries")).toBeTruthy()
    expect(within(usage).getByText("2 queries")).toBeTruthy()
    expect(errors.mock.calls.flat().join(" ")).not.toContain("same key")
  })

  it("says nobody queried the table, rather than that usage is unknown", () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({ ...BRONZE, usage: usageOf({ queries: 0, users: 0, avgLatencyMs: 0 }) })
    expect(screen.getByText("No Query Studio or AI Copilot query in the last 30 days")).toBeTruthy()
    expect(screen.queryByText(/Not counted/)).toBeNull()
  })

  // A mart read only by dashboards said "No queries", as if nothing used it.
  it("says which reads the count leaves out, when dashboards use the asset", () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({
      ...BRONZE,
      usage: usageOf({ queries: 0, users: 0, avgLatencyMs: 0 }),
      dependents: [
        { id: "default", name: "default", kind: "dashboard", detail: "2 charts" },
        { id: "b_42", name: "Sales board", kind: "dashboard" },
      ],
    })
    expect(screen.getByText("Not counted: reads by the 2 dashboards that use this asset.")).toBeTruthy()
  })
})

describe("A page opened with a table grant (GOV-11, review round 1 R2)", () => {
  const NOTE = "Shown with a table grant: related tables and usage are hidden"

  it("says the connections are hidden on the overview instead of reading them as zero", () => {
    stubApi()
    renderTabs({ ...BRONZE, shownWithTableGrant: true })
    expect(screen.getByText(NOTE)).toBeTruthy()
  })

  it("says it on the Lineage tab, where the related panels are drawn", async () => {
    stubApi({ lineage: NO_LINEAGE })
    url.search = "tab=lineage"
    renderTabs({ ...BRONZE, shownWithTableGrant: true })
    expect(screen.getByText(NOTE)).toBeTruthy()
    expect(await screen.findByText("Dependents")).toBeTruthy()
  })

  it("says it on the Activity tab, above the usage it was withheld from", () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({ ...BRONZE, shownWithTableGrant: true, usage: usageOf({ queries: 0 }) })
    expect(screen.getByText(NOTE)).toBeTruthy()
  })

  // The server decides: a `catalog:read` body carries no flag, so the page
  // draws the panels it was given and says nothing about hiding.
  it("says nothing for a catalog reader", () => {
    stubApi()
    renderTabs(BRONZE)
    expect(screen.queryByText(NOTE)).toBeNull()
  })
})

describe("Lineage tab: dependents", () => {
  it("links a saved query and a dashboard that read the asset", async () => {
    stubApi({ lineage: NO_LINEAGE })
    url.search = "tab=lineage"
    renderTabs({
      ...BRONZE,
      dependents: [
        { id: "sq-1", name: "Orders by day", kind: "saved query" },
        { id: "b_42", name: "Sales board", kind: "dashboard", detail: "3 charts" },
      ],
    })

    const card = (await screen.findByText("Dependents")).closest("[data-slot=card]") as HTMLElement
    expect(within(card).getByText("Orders by day").closest("a")?.getAttribute("href")).toBe("/query-studio?saved=sq-1")
    expect(within(card).getByText("Sales board").closest("a")?.getAttribute("href")).toBe("/dashboards/b_42")
    expect(within(card).getByText("3 charts")).toBeTruthy()
    await waitFor(() => expect(screen.getByRole("tab", { name: /Lineage/ }).textContent).toBe("Lineage2"))
  })
})

describe("About card", () => {
  it("lets someone with catalog:write edit the details, and reloads the asset", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    renderPage(
      {
        ...BRONZE,
        owner: "Data Platform",
        steward: "Rina",
        tags: ["finance"],
        annotation: { owner: "Data Platform", steward: "Rina", tags: ["finance"], description: null },
        registry: { owner: "dagster", description: "Orders ingested from Postgres." },
      },
      reloaded
    )

    expect(screen.getByText("finance")).toBeTruthy()
    await openEditDetails()
    // The form holds the annotation; the registry's words are the placeholder.
    expect((screen.getByLabelText("Owner") as HTMLInputElement).value).toBe("Data Platform")
    expect(screen.getByLabelText("Description").getAttribute("placeholder")).toBe("Orders ingested from Postgres.")
    fireEvent.change(screen.getByLabelText("Description"), { target: { value: " One row per order. " } })
    fireEvent.change(screen.getByLabelText("Tags"), { target: { value: "finance, monthly-report" } })
    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([
      [
        "PUT",
        "/api/catalog/demo-orders/annotation",
        { description: "One row per order.", owner: "Data Platform", steward: "Rina", tags: ["finance", "monthly-report"] },
      ],
    ])
  })

  const DOMAIN_KEY = {
    key: "data_domain",
    allowedValues: ["finance", "ops"],
    createdBy: "Rina",
    createdAt: "2026-10-14T10:00:00Z",
    updatedAt: "2026-10-14T10:00:00Z",
  }

  it("shows governed tags beside the free tags as key: value", async () => {
    stubApi()
    renderPage({ ...BRONZE, tags: ["finance"], governedTags: { data_domain: "finance" } })
    expect(await screen.findByText("data_domain: finance")).toBeTruthy()
    expect(screen.getByText("finance")).toBeTruthy()
  })

  it("offers one select per tag key with its allowed values and None, and saves the choice", async () => {
    const fetchSpy = stubApi({ tagKeys: [DOMAIN_KEY] })
    const reloaded = mock(() => {})
    renderPage(
      { ...BRONZE, annotation: { owner: null, steward: null, tags: [], description: null } },
      reloaded
    )

    await openEditDetails()
    const select = await screen.findByRole("combobox", { name: "data_domain" })
    // WEB-9 D2: "None" is a real choice whose value is "".
    expect(select.querySelector('[data-slot="select-value"]')?.textContent).toBe("None")
    fireEvent.click(select)
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual([
      "None",
      "finance",
      "ops",
    ])
    chooseOption(select, "ops")
    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([
      [
        "PUT",
        "/api/catalog/demo-orders/annotation",
        { description: null, owner: null, steward: null, tags: [], governedTags: { data_domain: "ops" } },
      ],
    ])
  })

  it("starts from the stored value and takes the key off the table when None is chosen", async () => {
    const fetchSpy = stubApi({ tagKeys: [DOMAIN_KEY] })
    renderPage({
      ...BRONZE,
      governedTags: { data_domain: "finance" },
      annotation: { owner: null, steward: null, tags: ["pii"], description: null, governedTags: { data_domain: "finance" } },
    })

    await openEditDetails()
    const select = await screen.findByRole("combobox", { name: "data_domain" })
    expect(select.querySelector('[data-slot="select-value"]')?.textContent).toBe("finance")
    chooseOption(select, "None")
    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    await waitFor(() => expect(writes(fetchSpy).length).toBe(1))
    expect(writes(fetchSpy)[0][2]).toMatchObject({ tags: ["pii"], governedTags: {} })
  })

  it("shows the API's sentence when the allowed values changed under the editor", async () => {
    stubApi({
      tagKeys: [DOMAIN_KEY],
      annotationRefusal:
        'governedTags: "ops" is not an allowed value for "data_domain"; allowed values: finance',
    })
    renderPage({ ...BRONZE, annotation: { owner: null, steward: null, tags: [], description: null } })

    await openEditDetails()
    chooseOption(await screen.findByRole("combobox", { name: "data_domain" }), "ops")
    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    expect(await screen.findByText(/"ops" is not an allowed value for "data_domain"; allowed values: finance/)).toBeTruthy()
  })

  it("sends no governed tags when the keys cannot be read, so a save never wipes them", async () => {
    const fetchSpy = stubApi()
    fetchSpy.mockImplementation((async (input: RequestInfo | URL, init?: RequestInit) => {
      const path = String(input)
      if (path.endsWith("/api/governance/tag-keys")) return json({ error: "unavailable" }, 503)
      if ((init?.method ?? "GET") === "PUT") return json({ ok: true })
      if (path.includes("/api/auth/me")) {
        return json({ id: "u1", name: "Writer", email: null, roles: [], permissions: ["*:*"], tenants: [] })
      }
      return json({ error: "not stubbed" }, 404)
    }) as unknown as typeof fetch)
    renderPage({
      ...BRONZE,
      governedTags: { data_domain: "finance" },
      annotation: { owner: null, steward: null, tags: [], description: null, governedTags: { data_domain: "finance" } },
    })

    await openEditDetails()
    expect(await screen.findByText(/governed tag keys could not be loaded/)).toBeTruthy()
    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    await waitFor(() => expect(writes(fetchSpy).length).toBe(1))
    expect(writes(fetchSpy)[0][2]).not.toHaveProperty("governedTags")
  })

  it("refuses a tag the API would refuse, before sending anything", async () => {
    const fetchSpy = stubApi()
    renderPage()

    await openEditDetails()
    fireEvent.change(screen.getByLabelText("Tags"), { target: { value: "Finance Team" } })
    expect(screen.getByText(/"Finance" is not a valid tag/)).toBeTruthy()
    expect((screen.getByRole("button", { name: "Save" }) as HTMLButtonElement).disabled).toBe(true)
    expect(writes(fetchSpy)).toEqual([])
  })

  it("offers no edit without catalog:write", async () => {
    stubApi({ permissions: ["catalog:read"] })
    renderPage()
    await screen.findByRole("region", { name: "Details" })
    const menu = await openAssetMenu()
    // The copies are there for anyone; Edit details needs catalog:write.
    expect(within(menu).getByRole("menuitem", { name: "Copy table name" })).toBeTruthy()
    expect(within(menu).queryByRole("menuitem", { name: "Edit details…" })).toBeNull()
  })
})

// WEB-3 S3-T5a (slice 3b review round 1, decision 1): S3-D2 removed the
// Access tab's Classify dialog, which was the only way to classify the whole
// table. It moves to the About card, with the same calls and no column.
describe("About card: sensitivity of the whole table (WEB-3 S3-T5a)", () => {
  function tableSection() {
    return screen.getByRole("region", { name: "Sensitivity (whole table)" })
  }

  it("sets the whole table's sensitivity with a rule for the table key and no column, then reloads", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    renderTabs(BRONZE, reloaded)
    const section = tableSection()
    expect(within(section).getByText("Not set for the whole table.")).toBeTruthy()
    fireEvent.click(await within(section).findByRole("button", { name: "Set" }))
    chooseOption(
      within(section).getByRole("combobox", { name: "Sensitivity of the whole table" }),
      "Internal"
    )
    fireEvent.click(within(section).getByRole("button", { name: "Save" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([
      ["POST", "/api/governance/classification", { asset: "bronze.demo_orders", classification: "internal" }],
    ])
  })

  it("changes the table rule by removing it, then adding the new one, and leaves column rules alone", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    renderTabs(
      {
        ...BRONZE,
        classification: "confidential",
        classificationSource: "rule",
        classificationRules: [
          { id: "rule-amount", column: "amount", classification: "public" },
          { id: "rule-asset", classification: "confidential" },
        ],
      },
      reloaded
    )
    const section = tableSection()
    fireEvent.click(await within(section).findByRole("button", { name: "Change" }))
    chooseOption(
      within(section).getByRole("combobox", { name: "Sensitivity of the whole table" }),
      "Restricted"
    )
    fireEvent.click(within(section).getByRole("button", { name: "Save" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([
      ["DELETE", "/api/governance/classification/rule-asset", undefined],
      ["POST", "/api/governance/classification", { asset: "bronze.demo_orders", classification: "restricted" }],
    ])
  })

  it("removes the table rule after saying what applies instead", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    renderTabs(
      {
        ...BRONZE,
        classification: "confidential",
        classificationSource: "rule",
        classificationRules: [{ id: "rule-asset", classification: "confidential" }],
      },
      reloaded
    )
    fireEvent.click(await within(tableSection()).findByRole("button", { name: "Remove" }))
    expect(screen.getByText("Remove the Confidential classification of the whole table?")).toBeTruthy()
    expect(screen.getByText(/Otherwise the table takes its most restrictive column's level, or the default/)).toBeTruthy()
    fireEvent.click(screen.getByRole("button", { name: "Remove" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([["DELETE", "/api/governance/classification/rule-asset", undefined]])
  })

  it("says in one line why the header is stricter than the table rule", async () => {
    stubApi()
    renderTabs({
      ...BRONZE,
      classification: "restricted",
      classificationSource: "rule",
      schema: [
        { name: "amount", dataType: "Decimal(12, 2)", classification: "restricted" },
        { name: "id", dataType: "Int64" },
      ],
      classificationRules: [
        { id: "rule-asset", classification: "public" },
        { id: "rule-amount", column: "amount", classification: "restricted" },
      ],
    })
    const section = tableSection()
    expect(within(section).getByText("Public")).toBeTruthy()
    expect(
      within(section).getByText(
        "The header shows Restricted because column amount is Restricted: a table is never less restrictive than its most restrictive column."
      )
    ).toBeTruthy()
  })

  it("adds no line when the table rule is the strictest level", async () => {
    stubApi()
    renderTabs({
      ...BRONZE,
      classification: "restricted",
      classificationSource: "rule",
      schema: [
        { name: "amount", dataType: "Decimal(12, 2)", classification: "restricted" },
        { name: "id", dataType: "Int64" },
      ],
      classificationRules: [
        { id: "rule-asset", classification: "restricted" },
        { id: "rule-amount", column: "amount", classification: "restricted" },
      ],
    })
    expect(within(tableSection()).queryByText(/The header shows/)).toBeNull()
  })

  it("shows the level without the buttons without governance:write", async () => {
    stubApi({ permissions: ["catalog:read", "catalog:write"] })
    renderTabs({
      ...BRONZE,
      classification: "confidential",
      classificationSource: "rule",
      classificationRules: [{ id: "rule-asset", classification: "confidential" }],
    })
    // The session has loaded once the Columns tab counts its columns; the
    // section's buttons would need governance:write, which it lacks.
    await waitFor(() => expect(tableSection()).toBeTruthy())
    await act(async () => {})
    const section = tableSection()
    expect(within(section).getByText("Confidential")).toBeTruthy()
    expect(within(section).queryByRole("button")).toBeNull()
  })
})

describe("Health and classification", () => {
  // UX-8: the Overview's Health tile is gone; the header's health badge
  // carries what the status rests on, as its title.
  it("says what the health rests on, signal by signal", async () => {
    stubApi()
    renderPage({
      ...BRONZE,
      health: "degraded",
      healthReasons: ["Late: written 8d 3h ago, expected within 36h 00m", "1 of 2 quality checks passed"],
    })

    const badge = (await screen.findByText("Degraded")).closest("[title]") as HTMLElement
    expect(badge.getAttribute("title")).toBe(
      "Late: written 8d 3h ago, expected within 36h 00m\n1 of 2 quality checks passed"
    )
  })

  it("says nothing measures the asset, rather than leaving Unknown unexplained", async () => {
    stubApi()
    renderPage({ ...BRONZE, health: "unknown", healthReasons: [] })

    const badge = (await screen.findByText("Unknown")).closest("[title]") as HTMLElement
    expect(badge.getAttribute("title")).toMatch(/Nothing measures this asset yet/)
  })
})

describe("Quality tab: deleting a rule", () => {
  const checks: AssetDetail["qualityChecks"] = [
    { id: "q1", name: "row_count", dimension: "completeness", status: "passed", lastRun: "2026-09-30T00:00:00Z", origin: "observed" },
    { id: "q3", name: "email_complete", dimension: "completeness", status: null, lastRun: null, threshold: ">= 95%", origin: "rule", evaluable: false, hint: "Write the threshold as one of: …" },
  ]

  it("deletes an authored rule after a confirmation, then reloads the asset", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=quality"
    renderTabs({ ...BRONZE, qualityChecks: checks }, reloaded)

    // The observed check is the quality job's own: nothing to delete.
    expect(screen.queryByLabelText("Delete rule row_count")).toBeNull()
    fireEvent.click(await screen.findByLabelText("Delete rule email_complete"))
    expect(writes(fetchSpy)).toEqual([])
    fireEvent.click(screen.getByRole("button", { name: "Delete rule" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([["DELETE", "/api/governance/quality/q3", undefined]])
  })

  it("offers no delete without governance:write", async () => {
    stubApi({ permissions: ["catalog:read", "query:read", "governance:read"] })
    url.search = "tab=quality"
    renderTabs({ ...BRONZE, qualityChecks: checks })

    await screen.findByText("email_complete")
    await waitFor(() => expect(screen.queryByLabelText("Delete rule email_complete")).toBeNull())
  })
})

// SEC-23 (F4): the API refuses adding a rule without governance:write, so the
// buttons that add one show only with it, as Edit and Delete beside them do.
describe("Quality tab: adding a rule needs governance:write", () => {
  const without = ["catalog:read", "query:read", "policy:read"]
  const runnableRule: AssetDetail["qualityChecks"] = [
    { id: "q2", name: "email_complete", dimension: "completeness", status: null, lastRun: null, threshold: "email not null", origin: "rule", evaluable: true },
  ]

  it("hides Add rule on the Quality tab without governance:write, and shows it with", async () => {
    const fetchSpy = stubApi({ permissions: without })
    url.search = "tab=quality"
    renderTabs({ ...BRONZE, qualityChecks: runnableRule })

    // QA LH-DATA-14-04 (GOV-10, DEC-17): "Run checks" takes
    // `governance:write` now, so it no longer appears for this person and
    // cannot be the proof that the session loaded. Wait for the stub to
    // answer /api/auth/me, then one tick for React to apply it —
    // `sessionSettled`'s idiom in data-quality-page.test.tsx.
    await waitFor(() =>
      expect(
        fetchSpy.mock.calls.some(([input]) => String(input).includes("/api/auth/me"))
      ).toBe(true)
    )
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(screen.queryByRole("button", { name: "Add rule" })).toBeNull()
    expect(screen.queryByRole("button", { name: "Run checks" })).toBeNull()
    cleanup()
    mock.restore()

    stubApi({ permissions: [...without, "governance:write"] })
    renderTabs({ ...BRONZE, qualityChecks: runnableRule })
    expect(await screen.findByRole("button", { name: "Add rule" })).toBeTruthy()
    expect(await screen.findByRole("button", { name: "Run checks" })).toBeTruthy()
  })

})

describe("Activity tab: freshness target", () => {
  it("says no target is set, and sets one as an SLA on the table key", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=activity"
    renderTabs(BRONZE, reloaded)

    expect(screen.getByText(/No target is set/)).toBeTruthy()
    fireEvent.click(await screen.findByText("Set target"))
    fireEvent.change(screen.getByLabelText("New data at least every"), { target: { value: "0" } })
    expect((screen.getByRole("button", { name: "Save target" }) as HTMLButtonElement).disabled).toBe(true)
    fireEvent.change(screen.getByLabelText("New data at least every"), { target: { value: "6" } })
    chooseOption(screen.getByRole("combobox", { name: "Unit" }), "hours")
    fireEvent.click(screen.getByRole("button", { name: "Save target" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([
      ["PUT", "/api/governance/sla", { tableName: "bronze.demo_orders", expectedIntervalMinutes: 360 }],
    ])
  })

  it("says where the target comes from, and opens on the one already set", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({ ...BRONZE, freshnessTargetSeconds: 172800, freshnessTargetSource: "sla" })

    expect(screen.getByText(/by its freshness SLA/)).toBeTruthy()
    fireEvent.click(await screen.findByText("Change target"))
    expect((screen.getByLabelText("New data at least every") as HTMLInputElement).value).toBe("2")
    // WEB-9 D2: the trigger shows the chosen option's label.
    expect(
      screen.getByRole("combobox", { name: "Unit" }).querySelector('[data-slot="select-value"]')
        ?.textContent
    ).toBe("days")
  })
})

describe("Sample tab", () => {
  /** The `limit` of every request the page made to the sample route, in order. */
  const sampleLimits = (fetchSpy: ReturnType<typeof stubApi>) =>
    fetchSpy.mock.calls
      .map((c) => String(c[0]))
      .filter((path) => path.includes("/sample?limit="))
      .map((path) => Number(path.split("limit=")[1]))

  it("asks for 1,000 rows once on opening, and shows the rows the page carries until they arrive", async () => {
    const fetchSpy = stubApi()
    url.search = "tab=sample"
    renderTabs()

    // `DATA-15` F1: the size choice (25/50/100) is gone; there is one read and a pager.
    expect(screen.queryByRole("group", { name: "Rows to show" })).toBeNull()
    // The detail body's one row is on screen at once (the header row and that row) while 1,000 load.
    expect(screen.getAllByRole("row")).toHaveLength(2)
    expect(screen.getByText(/Loading 1,000 rows… showing the first 1 row,/)).toBeTruthy()

    // 1,000 rows come back; the grid shows the first 100 (and its header row).
    await waitFor(() => expect(screen.getAllByRole("row")).toHaveLength(101))
    expect(screen.getByText(/The first 1,000 rows, as you would read them/)).toBeTruthy()
    expect(screen.getByRole("status").textContent).toBe("Rows 1–100 of 1,000")
    expect(sampleLimits(fetchSpy)).toEqual([1000])
    expect(fetchSpy.mock.calls.some((c) => String(c[0]).endsWith("/api/catalog/demo-orders/sample?limit=1000"))).toBe(true)
  })

  it("pages the 1,000 rows 100 at a time without asking the API again", async () => {
    const fetchSpy = stubApi()
    url.search = "tab=sample"
    renderTabs()
    await waitFor(() => expect(screen.getAllByRole("row")).toHaveLength(101))
    const previous = screen.getByRole("button", { name: "Previous" }) as HTMLButtonElement
    const next = screen.getByRole("button", { name: "Next" }) as HTMLButtonElement
    expect(previous.disabled).toBe(true)

    fireEvent.click(next)
    expect(screen.getByRole("status").textContent).toBe("Rows 101–200 of 1,000")
    // The gutter keeps counting from the first row loaded.
    expect(document.querySelector("tbody tr th")?.textContent).toBe("101")
    expect(document.querySelector("tbody tr td")?.textContent).toBe("101")
    expect(previous.disabled).toBe(false)

    fireEvent.click(previous)
    expect(screen.getByRole("status").textContent).toBe("Rows 1–100 of 1,000")
    for (let i = 0; i < 9; i++) fireEvent.click(next)
    expect(screen.getByRole("status").textContent).toBe("Rows 901–1,000 of 1,000")
    expect(next.disabled).toBe(true)
    expect(sampleLimits(fetchSpy)).toEqual([1000])
  })

  it("sorts all the rows loaded, not only the page on screen, and says so", async () => {
    stubApi()
    url.search = "tab=sample"
    renderTabs()
    await waitFor(() => expect(screen.getAllByRole("row")).toHaveLength(101))

    fireEvent.click(screen.getByRole("button", { name: "Next" }))
    fireEvent.click(screen.getByRole("button", { name: "Sort id ascending" }))
    fireEvent.click(screen.getByRole("button", { name: "Sort id descending" }))
    // A new sort starts at the first page, and its first row is the largest of all 1,000.
    expect(screen.getByRole("status").textContent).toBe("Rows 1–100 of 1,000")
    expect(document.querySelector("tbody tr td")?.textContent).toBe("1000")
    expect(screen.getByText(/among the 1,000 rows loaded, all pages\./)).toBeTruthy()
  })

  it("shows the rows the page carries, with no size to choose, where the deployment cannot fetch more", () => {
    const fetchSpy = stubApi()
    const fetchMore = assetService.getAssetSample
    // PR #106 review R2 SHOULD-FIX 6 (PR #106 review R3 SHOULD-FIX 19)
    ;(assetService as Partial<typeof assetService>).getAssetSample = undefined
    try {
      url.search = "tab=sample"
      renderTabs()

      expect(screen.queryByRole("button", { name: "Next" })).toBeNull()
      expect(screen.getAllByRole("row")).toHaveLength(2)
      expect(screen.getByText(/The first 1 row, as you would read them/)).toBeTruthy()
      expect(screen.queryByText(/Loading/)).toBeNull()
      expect(sampleLimits(fetchSpy)).toEqual([])
    } finally {
      assetService.getAssetSample = fetchMore
    }
  })

  it("offers no row count to a reader who may not read rows, and asks for no rows", () => {
    const fetchSpy = stubApi()
    url.search = "tab=sample"
    renderTabs({ ...BRONZE, sample: [], sampleRestricted: true })

    expect(screen.getByText("Sample rows need query access")).toBeTruthy()
    expect(screen.queryByRole("group", { name: "Rows to show" })).toBeNull()
    expect(sampleLimits(fetchSpy)).toEqual([])
  })

  it("says there are no rows when the table has none, and why when the rows cannot be read", async () => {
    stubApi({ sample: () => [] })
    url.search = "tab=sample"
    renderTabs({ ...BRONZE, sample: [] })

    expect(await screen.findByText("No sample rows available")).toBeTruthy()
    expect(screen.queryByRole("grid")).toBeNull()
    cleanup()

    // No rows at all: the error stands alone.
    stubApi({ sample: () => json({ error: "sample read failed" }, 502) })
    renderTabs({ ...BRONZE, sample: [] })
    expect(await screen.findByText(/sample read failed/)).toBeTruthy()
    expect(screen.getByRole("button", { name: /Retry/ })).toBeTruthy()
    expect(screen.queryByRole("grid")).toBeNull()
  })

  it("keeps the rows the page has when the larger sample fails, and says so above them with Retry", async () => {
    const fetchSpy = stubApi({ sample: () => json({ error: "sample read failed" }, 502) })
    url.search = "tab=sample"
    renderTabs()

    const alert = await screen.findByRole("alert")
    expect(alert.textContent).toContain("The larger sample could not be loaded. Showing the 1 row the page already has.")
    // Upstream text is not repeated, and the grid and its description say only what is shown.
    expect(alert.textContent).not.toContain("sample read failed")
    expect(document.querySelectorAll("table[role=grid] tbody tr")).toHaveLength(1)
    expect(screen.getByText(/^The first 1 row, as you would read them/)).toBeTruthy()
    fireEvent.click(within(alert).getByRole("button", { name: "Retry" }))
    await waitFor(() => expect(fetchSpy.mock.calls.filter((c) => String(c[0]).includes("/sample?limit=")).length).toBe(2))
  })

  it("puts Query Studio in the card's body, not the header slot that cannot shrink", async () => {
    stubApi()
    url.search = "tab=sample"
    renderTabs()

    const card = screen.getByText("Sample rows").closest("[data-slot=card]") as HTMLElement
    const studio = await within(card).findByText("Open in Query Studio")
    expect(card.querySelector("[data-slot=card-header]")?.contains(studio)).toBe(false)
  })
})

describe("Sample tab: the data preview", () => {
  const LONG = "a-value-of-sixty-characters-that-no-column-is-wide-enough-for-"
  /**
   * Three rows over a number column, a text column that can be null, a number
   * column with a gap, a masked column, and `free`, which the schema does not
   * list. The ids are as stored: `0250161` is not 250,161.
   */
  const ROWS: Record<string, string | null>[] = [
    { id: "10", city: "Jakarta", amount: "9.5", email: "***", free: "NULL" },
    { id: "9", city: null, amount: "100", email: "***", free: "" },
    { id: "0250161", city: "", amount: null, email: "***", free: LONG },
  ]
  const PREVIEW: AssetDetail = {
    ...BRONZE,
    schema: [
      { name: "id", dataType: "Int64" },
      { name: "city", dataType: "Nullable(String)" },
      { name: "amount", dataType: "Decimal(12, 2)" },
      { name: "email", dataType: "String", masked: true },
    ],
    sample: ROWS,
  }

  // The grid's structure is read through the DOM, not role queries: a role query walks every
  // ancestor's computed style, and a few hundred of them over a 15-cell grid time the test out.
  // The roles themselves are asserted once, in the first tests.
  const grid = () => document.querySelector("table[role=grid]") as HTMLElement
  const headers = () => Array.from(grid().querySelectorAll<HTMLElement>("thead th[scope=col]")).slice(1)
  const nameOf = (h: HTMLElement) => h.querySelector("[data-head=name]")?.textContent
  const headerOf = (name: string) => headers().find((h) => nameOf(h) === name) as HTMLElement
  const bodyRows = () => Array.from(grid().querySelectorAll<HTMLElement>("tbody tr"))
  const cellsOf = (row: HTMLElement) => Array.from(row.querySelectorAll<HTMLElement>("td[role=gridcell]"))
  const cellOf = (row: number, name: string) => cellsOf(bodyRows()[row])[headers().indexOf(headerOf(name))]
  const columnOf = (name: string) => {
    const at = headers().indexOf(headerOf(name))
    return bodyRows().map((r) => cellsOf(r)[at].textContent)
  }
  const rowNumbers = () => bodyRows().map((r) => r.querySelector("th")?.textContent)
  const amountSort = (name: string) => within(headerOf("amount")).getByRole("button", { name }) as HTMLElement
  const inspector = () => document.querySelector<HTMLElement>("[data-slot=sample-inspector]")
  const profileRequests = (fetchSpy: ReturnType<typeof stubApi>) =>
    fetchSpy.mock.calls.filter((c) => String(c[0]).endsWith("/profile")).length

  /** Opens the tab on `PREVIEW` and waits until the 25-row answer has replaced the page's own rows. */
  async function openPreview(api: Parameters<typeof stubApi>[0] = {}, asset: AssetDetail = PREVIEW) {
    const fetchSpy = stubApi({ sample: () => ROWS, ...api })
    url.search = "tab=sample"
    renderTabs(asset)
    // The card's description says "The first 3 rows" once the 25-row answer is in.
    await screen.findByText(/^The first 3 rows, as you would read them/)
    return fetchSpy
  }

  it("heads each column with a glyph, its name and its type, and a column the schema does not list with the name alone", async () => {
    await openPreview()

    expect(screen.getByRole("grid", { name: "Sample rows" })).toBe(grid())
    // The grid's sticky z-indexes stay inside its frame, under the page's own sticky tab bar.
    expect(grid().closest(".isolate")).not.toBeNull()
    expect(headers().map(nameOf)).toEqual(["id", "city", "amount", "email", "free"])
    const amount = headerOf("amount")
    expect(within(amount).getByRole("img", { name: "Number" })).toBeTruthy()
    expect(within(amount).getByText("Decimal(12, 2)")).toBeTruthy()
    expect(within(headerOf("city")).getByRole("img", { name: "Text" })).toBeTruthy()
    expect(within(headerOf("city")).getByText("Nullable(String)")).toBeTruthy()
    // Not listed: no glyph, no type, never a guess from the values.
    const free = headerOf("free")
    expect(within(free).queryByRole("img")).toBeNull()
    expect(free.textContent).toBe("free")
  })

  it("writes NULL and an empty text out, right-aligns numbers, and shows a masked value and an id as they come", async () => {
    await openPreview()

    expect(columnOf("city")).toEqual(["Jakarta", "NULL", "(empty)"])
    const nullCell = cellOf(1, "city")
    expect(nullCell.querySelector(".italic")?.textContent).toBe("NULL")
    expect(cellOf(2, "city").querySelector(".italic")?.textContent).toBe("(empty)")
    // The text "NULL" in a cell is a value, not the absence of one: it is not set in the quiet tone.
    expect(cellOf(0, "free").textContent).toBe("NULL")
    expect(cellOf(0, "free").querySelector(".italic")).toBeNull()
    expect(columnOf("email")).toEqual(["***", "***", "***"])
    // An id is not reformatted.
    expect(columnOf("id")).toEqual(["10", "9", "0250161"])
    // Numbers are right-aligned (in a number column, `NULL` too); text and an unlisted column are not.
    expect(cellOf(0, "amount").className).toContain("text-right")
    expect(cellOf(0, "amount").firstElementChild?.className).toContain("tabular-nums")
    expect(cellOf(2, "amount").className).toContain("text-right")
    expect(cellOf(0, "city").className).not.toContain("text-right")
    expect(cellOf(0, "free").className).not.toContain("text-right")
  })

  it("gives a long value its whole as a title, since the cell cuts it", async () => {
    await openPreview()

    expect(cellOf(2, "free").textContent).toBe(LONG)
    expect(cellOf(2, "free").firstElementChild?.getAttribute("title")).toBe(LONG)
    // A short value needs no title.
    expect(cellOf(0, "city").firstElementChild?.getAttribute("title")).toBeNull()
  })

  it("numbers the rows from 1, and the numbers follow the order the rows are shown in", async () => {
    await openPreview()
    expect(rowNumbers()).toEqual(["1", "2", "3"])

    fireEvent.click(within(headerOf("id")).getByRole("button", { name: "Sort id ascending" }))
    expect(columnOf("id")).toEqual(["9", "10", "0250161"])
    expect(rowNumbers()).toEqual(["1", "2", "3"])
    // The row that was second is first now.
    expect(within(bodyRows()[0]).getByText("NULL", { selector: ".italic" })).toBeTruthy()
  })

  it("sorts the rows loaded, ascending, descending, then back to the table's order, and says so", async () => {
    const fetchSpy = await openPreview()
    // The page's other loads (the signed-in user, the table, the lineage) are
    // still settling when the rows arrive, so the total request count is not
    // steady here. What a sort must not ask for is rows or the profile.
    const dataRequests = () =>
      fetchSpy.mock.calls.filter((c) => /\/sample\?limit=|\/profile$/.test(String(c[0]))).length
    const calls = dataRequests()
    const idHeader = headerOf("id")
    expect(idHeader.getAttribute("aria-sort")).toBeNull()

    fireEvent.click(within(idHeader).getByRole("button", { name: "Sort id ascending" }))
    // Numbers as numbers: 9 before 10 before 250,161, and the id as stored.
    expect(columnOf("id")).toEqual(["9", "10", "0250161"])
    expect(idHeader.getAttribute("aria-sort")).toBe("ascending")
    expect(screen.getByText(/Sorted by id \(ascending\), among the 3 rows loaded, all pages\./)).toBeTruthy()

    fireEvent.click(within(idHeader).getByRole("button", { name: "Sort id descending" }))
    expect(columnOf("id")).toEqual(["0250161", "10", "9"])
    expect(idHeader.getAttribute("aria-sort")).toBe("descending")
    expect(screen.getByText(/Sorted by id \(descending\), among the 3 rows loaded, all pages\./)).toBeTruthy()

    fireEvent.click(within(idHeader).getByRole("button", { name: "Stop sorting by id" }))
    expect(columnOf("id")).toEqual(["10", "9", "0250161"])
    expect(idHeader.getAttribute("aria-sort")).toBeNull()
    expect(screen.queryByText(/Sorted by/)).toBeNull()
    // Sorting orders what is on screen: it asks the API for no rows and no profile.
    expect(dataRequests()).toBe(calls)
  })

  it("starts another column at ascending, and puts NULL last either way", async () => {
    await openPreview()

    fireEvent.click(within(headerOf("id")).getByRole("button", { name: "Sort id ascending" }))
    fireEvent.click(amountSort("Sort amount ascending"))
    expect(headerOf("id").getAttribute("aria-sort")).toBeNull()
    expect(headerOf("amount").getAttribute("aria-sort")).toBe("ascending")
    expect(columnOf("amount")).toEqual(["9.5", "100", "NULL"])
    fireEvent.click(amountSort("Sort amount descending"))
    expect(columnOf("amount")).toEqual(["100", "9.5", "NULL"])
  })

  it("keeps a picked row picked when a sort moves it", async () => {
    await openPreview()

    // The NULL city is the second row; sorted by id it is the first.
    fireEvent.click(cellOf(1, "city"))
    expect(cellOf(1, "city").getAttribute("aria-selected")).toBe("true")
    fireEvent.click(within(headerOf("id")).getByRole("button", { name: "Sort id ascending" }))
    expect(cellOf(0, "city").getAttribute("aria-selected")).toBe("true")
    expect(cellOf(1, "city").getAttribute("aria-selected")).toBe("false")
    const panel = inspector() as HTMLElement
    expect(within(panel).getByText("Row").nextElementSibling?.textContent).toBe("1")
  })

  describe("the inspector", () => {
    const clipboard = { writeText: mock(async (value: string) => void value) }
    const original = Object.getOwnPropertyDescriptor(navigator, "clipboard")
    const withClipboard = () => {
      clipboard.writeText.mockClear()
      Object.defineProperty(navigator, "clipboard", { value: clipboard, configurable: true })
    }
    afterEach(() => {
      if (original) Object.defineProperty(navigator, "clipboard", original)
      else Reflect.deleteProperty(navigator, "clipboard")
    })

    it("is closed until something is picked, and a pressed cell opens it on its row, column, whole value and Copy", async () => {
      const fetchSpy = await openPreview()
      expect(inspector()).toBeNull()
      // Nothing is asked of the table's data for a profile until a column is shown.
      expect(profileRequests(fetchSpy)).toBe(0)

      fireEvent.click(cellOf(2, "free"))
      const panel = inspector() as HTMLElement
      expect(within(panel).getByText("Cell")).toBeTruthy()
      expect(within(panel).getByText("Row").nextElementSibling?.textContent).toBe("3")
      expect(within(panel).getByText("Column").nextElementSibling?.textContent).toBe("free")
      // The whole value, not the cell's cut of it.
      expect(within(panel).getByText(LONG)).toBeTruthy()
      expect(within(panel).getByRole("button", { name: "Copy value" })).toBeTruthy()
      expect(cellOf(2, "free").getAttribute("aria-selected")).toBe("true")
    })

    it("copies the value, and says it did", async () => {
      withClipboard()
      const toasts = spyOn(toast, "success").mockImplementation(() => 1)
      await openPreview()

      fireEvent.click(cellOf(2, "free"))
      fireEvent.click(within(inspector() as HTMLElement).getByRole("button", { name: "Copy value" }))

      await waitFor(() => expect(toasts).toHaveBeenCalled())
      expect(clipboard.writeText.mock.calls).toEqual([[LONG]])
      expect(toasts.mock.calls[0][0]).toBe("Copied value")
    })

    it("explains NULL and an empty text in a sentence, and offers Copy for a value only", async () => {
      await openPreview()

      fireEvent.click(cellOf(1, "city"))
      let panel = inspector() as HTMLElement
      expect(within(panel).getByText(/the table holds no value in this cell/)).toBeTruthy()
      expect(within(panel).queryByRole("button", { name: "Copy value" })).toBeNull()

      fireEvent.click(cellOf(2, "city"))
      panel = inspector() as HTMLElement
      expect(within(panel).getByText(/the cell holds an empty text/)).toBeTruthy()
      // Nothing to copy in an empty text either.
      expect(within(panel).queryByRole("button", { name: "Copy value" })).toBeNull()

      // A masked value and the text "NULL" are values.
      fireEvent.click(cellOf(0, "email"))
      expect(within(inspector() as HTMLElement).getByRole("button", { name: "Copy value" })).toBeTruthy()
      fireEvent.click(cellOf(0, "free"))
      expect(within(inspector() as HTMLElement).getByRole("button", { name: "Copy value" })).toBeTruthy()
    })

    it("opens on a column when its name is pressed, asking for the profile then and not before", async () => {
      const fetchSpy = await openPreview()
      expect(profileRequests(fetchSpy)).toBe(0)

      fireEvent.click(within(headerOf("amount")).getByRole("button", { name: "amount" }))
      const panel = inspector() as HTMLElement
      expect(within(panel).getByText("Column")).toBeTruthy()
      expect(within(panel).queryByText("Cell")).toBeNull()
      // The loading state is in words while the profile is on its way.
      expect(within(panel).getByText("Profiling columns…")).toBeTruthy()
      // The same opened column the Schema tab shows: the facts, from the table's own profile.
      await waitFor(() => expect(within(panel).getByText(/Statistics over 2,000 rows of/)).toBeTruthy())
      expect(within(panel).getByText("1.5 – 99")).toBeTruthy()
      expect(within(panel).getByText("Can be null").nextElementSibling?.textContent).toBe("Yes")
      expect(within(panel).getByText("Decimal(12, 2)")).toBeTruthy()
      expect(profileRequests(fetchSpy)).toBe(1)
      // The picked column's cells are tinted all the way down.
      expect(cellOf(0, "amount").className).toContain("color-mix")
      expect(cellOf(0, "city").className).not.toContain("color-mix")
    })

    it("shows the column of a picked cell too, and reads the profile once however many are picked", async () => {
      const fetchSpy = await openPreview()

      fireEvent.click(cellOf(0, "amount"))
      const panel = inspector() as HTMLElement
      expect(within(panel).getByText("About the column")).toBeTruthy()
      await waitFor(() => expect(within(panel).getByText("1.5 – 99")).toBeTruthy())
      fireEvent.click(within(panel).getByRole("button", { name: "Close inspector" }))
      expect(inspector()).toBeNull()
      fireEvent.click(cellOf(1, "id"))
      await waitFor(() => expect(within(inspector() as HTMLElement).getByText("1 – 2000", { exact: false })).toBeTruthy())
      expect(profileRequests(fetchSpy)).toBe(1)
    })

    it("opens a column the schema does not list, on the facts that need no schema", async () => {
      await openPreview()

      fireEvent.click(within(headerOf("free")).getByRole("button", { name: "free" }))
      const panel = inspector() as HTMLElement
      expect(within(panel).getByText("Not in the schema")).toBeTruthy()
      await waitFor(() => expect(within(panel).getByText("This column is not in the profile.")).toBeTruthy())
    })

    it("says in words that the profile needs query:read, and asks for none, yet opens the column", async () => {
      const fetchSpy = await openPreview({ permissions: ["catalog:read"] })

      fireEvent.click(within(headerOf("amount")).getByRole("button", { name: "amount" }))
      const panel = inspector() as HTMLElement
      expect(within(panel).getByText(/need the query:read permission/)).toBeTruthy()
      expect(within(panel).getByText("Type")).toBeTruthy()
      expect(profileRequests(fetchSpy)).toBe(0)
    })

    it("says in words when the table cannot be profiled", async () => {
      await openPreview({ profile: { supported: false, reason: "this table's engine cannot be profiled" } })

      fireEvent.click(within(headerOf("amount")).getByRole("button", { name: "amount" }))
      expect(await within(inspector() as HTMLElement).findByRole("button", { name: /this table's engine cannot be profiled/ })).toBeTruthy()
    })

    it("says in words when the profile failed to load, with a way to try again", async () => {
      await openPreview({ profile: json({ error: "profile read failed" }, 502) })

      fireEvent.click(within(headerOf("amount")).getByRole("button", { name: "amount" }))
      const panel = inspector() as HTMLElement
      expect(await within(panel).findByText(/Column statistics failed to load: profile read failed/)).toBeTruthy()
      expect(within(panel).getByRole("button", { name: "Retry" })).toBeTruthy()
    })

    it("closes on its button and on Escape, and puts the focus back on the grid", async () => {
      await openPreview()

      fireEvent.click(cellOf(0, "id"))
      fireEvent.click(within(inspector() as HTMLElement).getByRole("button", { name: "Close inspector" }))
      expect(inspector()).toBeNull()
      expect(document.activeElement).toBe(cellOf(0, "id"))

      fireEvent.click(cellOf(0, "id"))
      expect(inspector()).not.toBeNull()
      fireEvent.keyDown(cellOf(0, "id"), { key: "Escape" })
      expect(inspector()).toBeNull()
      expect(cellOf(0, "id").getAttribute("aria-selected")).toBe("false")
      // Escape with nothing open does nothing.
      fireEvent.keyDown(cellOf(0, "id"), { key: "Escape" })
      expect(inspector()).toBeNull()
    })

    it("closes on Escape pressed inside the panel, and gives the focus to the grid", async () => {
      await openPreview()

      // A real press focuses the cell, which moves the grid's tab stop to it; `fireEvent.click`
      // alone does not, so the focus is given here.
      cellOf(1, "id").focus()
      fireEvent.click(cellOf(1, "id"))
      const copy = within(inspector() as HTMLElement).getByRole("button", { name: "Copy value" })
      copy.focus()
      fireEvent.keyDown(copy, { key: "Escape" })
      expect(inspector()).toBeNull()
      // PR #160 CI fix: compared as a boolean. `toBe` on two different happy-dom elements walked
      // both trees for ~75 s (and the old expectation named a cell the tab stop was not on).
      expect(document.activeElement === cellOf(1, "id")).toBe(true)
    })

    it("drops a picked cell when another page is shown, and keeps a picked column", async () => {
      // `DATA-15` F1: the size choice became a pager; a cell is a place on the page that goes away.
      const many = Array.from({ length: 150 }, (_, i) => ({ ...ROWS[0], id: String(i + 1) }))
      stubApi({ sample: () => many })
      url.search = "tab=sample"
      renderTabs(PREVIEW)
      await screen.findByText(/^The first 150 rows, as you would read them/)

      fireEvent.click(cellOf(0, "id"))
      fireEvent.click(screen.getByRole("button", { name: "Next" }))
      expect(inspector()).toBeNull()

      fireEvent.click(within(headerOf("amount")).getByRole("button", { name: "amount" }))
      fireEvent.click(screen.getByRole("button", { name: "Previous" }))
      expect(inspector()).not.toBeNull()
    })
  })

  describe("the keyboard", () => {
    const tabStops = () => bodyRows().flatMap(cellsOf).filter((c) => c.getAttribute("tabindex") === "0")

    it("makes the grid one tab stop, and the header two", async () => {
      await openPreview()

      // 3 rows of 5 cells, and exactly one of them can be tabbed to: the first.
      expect(within(grid()).getAllByRole("gridcell")).toHaveLength(15)
      expect(tabStops()).toEqual([cellOf(0, "id")])
      // The header's tab stops are the active column's name and sort control, not one per column.
      const stops = Array.from(grid().querySelectorAll<HTMLElement>("thead button")).filter(
        (b) => b.getAttribute("tabindex") === "0"
      )
      expect(stops.map((b) => b.getAttribute("data-head"))).toEqual(["name", "sort"])
    })

    it("moves the picked cell with the arrow keys, Home and End, and the inspector follows", async () => {
      await openPreview()

      fireEvent.click(cellOf(0, "id"))
      const panel = () => inspector() as HTMLElement
      const at = () => [
        within(panel()).getByText("Row").nextElementSibling?.textContent,
        within(panel()).getByText("Column").nextElementSibling?.textContent,
      ]
      expect(at()).toEqual(["1", "id"])

      fireEvent.keyDown(cellOf(0, "id"), { key: "ArrowRight" })
      expect(at()).toEqual(["1", "city"])
      expect(document.activeElement).toBe(cellOf(0, "city"))
      // The tab stop moved with the focus.
      expect(tabStops()).toEqual([cellOf(0, "city")])
      fireEvent.keyDown(cellOf(0, "city"), { key: "ArrowDown" })
      expect(at()).toEqual(["2", "city"])
      fireEvent.keyDown(cellOf(1, "city"), { key: "End" })
      expect(at()).toEqual(["2", "free"])
      fireEvent.keyDown(cellOf(1, "free"), { key: "ArrowRight" })
      expect(at()).toEqual(["2", "free"])
      fireEvent.keyDown(cellOf(1, "free"), { key: "Home" })
      expect(at()).toEqual(["2", "id"])
      fireEvent.keyDown(cellOf(1, "id"), { key: "ArrowUp" })
      fireEvent.keyDown(cellOf(0, "id"), { key: "ArrowUp" })
      expect(at()).toEqual(["1", "id"])
    })

    it("moves the focus without opening the inspector, and opens it on Enter", async () => {
      const fetchSpy = await openPreview()

      fireEvent.keyDown(cellOf(0, "id"), { key: "ArrowRight" })
      expect(document.activeElement).toBe(cellOf(0, "city"))
      // Passing through the grid changes nothing on the page and reads nothing.
      expect(inspector()).toBeNull()
      expect(profileRequests(fetchSpy)).toBe(0)

      fireEvent.keyDown(cellOf(0, "city"), { key: "Enter" })
      expect(within(inspector() as HTMLElement).getByText("Column").nextElementSibling?.textContent).toBe("city")
    })

    it("moves along the header with the arrow keys, one column's two controls at a time", async () => {
      await openPreview()

      const idName = within(headerOf("id")).getByRole("button", { name: "id" })
      fireEvent.keyDown(idName, { key: "ArrowRight" })
      const cityName = within(headerOf("city")).getByRole("button", { name: "city" })
      expect(document.activeElement).toBe(cityName)
      expect(cityName.getAttribute("tabindex")).toBe("0")
      expect(idName.getAttribute("tabindex")).toBe("-1")
      fireEvent.keyDown(cityName, { key: "End" })
      expect(document.activeElement).toBe(within(headerOf("free")).getByRole("button", { name: "free" }))
    })
  })
})

describe("Activity tab: who made each version", () => {
  it("shows the author a commit recorded, and unknown where it recorded none", async () => {
    stubApi({ snapshotAuthor: "connector conn-pg, run 1a2b" })
    url.search = "tab=activity"
    renderTabs()
    expect(await screen.findByText("connector conn-pg, run 1a2b")).toBeTruthy()
    expect(screen.getByRole("columnheader", { name: "Author" })).toBeTruthy()
    cleanup()

    stubApi({ snapshotAuthor: null })
    renderTabs()
    expect(await screen.findByText("unknown")).toBeTruthy()
  })
})

describe("Activity tab: a dropped table", () => {
  const DROPPED = { restorable: true, droppedAt: "2026-10-16T08:00:00Z", expiresAt: "2026-10-23T08:00:00Z" }

  it("says when the table was dropped and offers Restore until the window ends, then reloads the table", async () => {
    const fetchSpy = stubApi({ tableMissing: true, restore: DROPPED })
    url.search = "tab=activity"
    renderTabs()

    expect(await screen.findByText("No Iceberg table for this asset")).toBeTruthy()
    expect(await screen.findByText("It was dropped on October 16, 2026. It can be restored until October 23, 2026.")).toBeTruthy()
    fireEvent.click(screen.getByRole("button", { name: "Restore (until October 23, 2026)" }))
    await waitFor(() =>
      expect(writes(fetchSpy).some((w) => w[0] === "POST" && w[1] === "/api/catalog/demo-orders/restore")).toBe(true)
    )
    // The table is read again after the restore.
    await waitFor(() =>
      expect(fetchSpy.mock.calls.filter((c) => String(c[0]).includes("/api/lakehouse/tables/bronze/demo_orders")).length).toBeGreaterThan(1)
    )
  })

  it("offers no Restore to a reader without governance:write, but still says when it was dropped", async () => {
    stubApi({ tableMissing: true, restore: DROPPED, permissions: ["catalog:read"] })
    url.search = "tab=activity"
    renderTabs()

    expect(await screen.findByText(/It was dropped on October 16, 2026/)).toBeTruthy()
    expect(screen.queryByRole("button", { name: /^Restore/ })).toBeNull()
  })

  it("shows only the reason where nothing can be restored", async () => {
    stubApi({ tableMissing: true })
    url.search = "tab=activity"
    renderTabs()

    expect(await screen.findByText("no dropped copy of this table is kept")).toBeTruthy()
    expect(screen.queryByRole("button", { name: /^Restore/ })).toBeNull()
  })

  // PR #106 review R1 SHOULD-FIX DATA-15 1
  it("toasts the server's refusal sentence when restore fails", async () => {
    stubApi({
      tableMissing: true,
      restore: DROPPED,
      restoreRefusal: { status: 410, error: "A dropped copy of this table has expired and cannot be restored." },
    })
    const toasts = spyOn(toast, "error").mockImplementation(() => 1)
    url.search = "tab=activity"
    renderTabs()

    fireEvent.click(await screen.findByRole("button", { name: "Restore (until October 23, 2026)" }))
    await waitFor(() => expect(toasts).toHaveBeenCalled())
    expect(toasts.mock.calls[0][0]).toBe("Failed to restore the table")
    expect(toasts.mock.calls[0][1]?.description).toContain("A dropped copy of this table has expired and cannot be restored.")
  })
})

describe("Dropping a table (DATA-55), from the header's ⋯ (UX-8)", () => {
  const DROPPABLE = { droppable: true, table: "bronze.demo_orders", keptDays: 7 }

  it("offers Drop table in the ⋯ for a table an upload made", async () => {
    stubApi({ drop: DROPPABLE })
    renderPage()

    await waitFor(async () => {
      cleanupMenus()
      const menu = await openAssetMenu()
      expect(within(menu).getByRole("menuitem", { name: "Drop table…" })).toBeTruthy()
    })
    fireEvent.click(screen.getByRole("menuitem", { name: "Drop table…" }))
    expect(await screen.findByText("Drop bronze.demo_orders?")).toBeTruthy()
  })

  it("offers no Drop table, and asks the API nothing about it, without governance:write", async () => {
    const fetchSpy = stubApi({ permissions: ["catalog:read"], drop: DROPPABLE })
    renderPage()

    const menu = await openAssetMenu()
    await act(async () => {})
    expect(within(menu).queryByRole("menuitem", { name: "Drop table…" })).toBeNull()
    expect(fetchSpy.mock.calls.some((c) => String(c[0]).endsWith("/drop"))).toBe(false)
  })
})

/** Closes an open menu, so a retried look opens it fresh. */
function cleanupMenus() {
  const open = document.querySelector("[role=menu]")
  if (open) fireEvent.keyDown(open, { key: "Escape" })
}

describe("Access tab: grants", () => {
  const GRANT = {
    id: "grant-1",
    user: "Bayu Pratama",
    userEmail: "bayu@meridian.example",
    permission: "query:read",
    grantedAt: "2026-10-16T08:00:00.000Z",
    expiresAt: "2026-11-15T08:00:00.000Z",
    via: "direct",
    grantedBy: "Rina Wijaya",
  }

  it("lists the grants made from the asset, with who granted and when it ends, and says what a grant is", async () => {
    stubApi({ grants: [GRANT, { ...GRANT, id: "grant-2", permission: "lineage:read", via: "request", grantedBy: null }] })
    url.search = "tab=access"
    renderTabs()

    const card = (await screen.findByText("Grants")).closest("[data-slot=card]") as HTMLElement
    expect(within(card).getByText(/gives this permission for every table, for 30 days/)).toBeTruthy()
    expect(await within(card).findAllByText("Bayu Pratama")).toHaveLength(2)
    expect(within(card).getByText("Granted here")).toBeTruthy()
    expect(within(card).getByText("Approved request")).toBeTruthy()
    expect(within(card).getByText(/by Rina Wijaya, until November 15, 2026/)).toBeTruthy()
  })

  it("gives a permission by e-mail and reloads the list", async () => {
    const fetchSpy = stubApi({ grants: [] })
    url.search = "tab=access"
    renderTabs()

    const card = (await screen.findByText("Grants")).closest("[data-slot=card]") as HTMLElement
    await within(card).findByText("No grant has been made from this asset.")
    fireEvent.change(within(card).getByLabelText("E-mail of the user"), { target: { value: " bayu@meridian.example " } })
    chooseOption(within(card).getByRole("combobox", { name: "Permission" }), "lineage:read")
    fireEvent.click(within(card).getByRole("button", { name: "Grant" }))

    await waitFor(() => expect(writes(fetchSpy).some((w) => w[0] === "POST" && String(w[1]).endsWith("/grants"))).toBe(true))
    const post = writes(fetchSpy).find((w) => w[0] === "POST" && String(w[1]).endsWith("/grants"))
    expect(post?.[1]).toBe("/api/catalog/demo-orders/grants")
    expect(post?.[2]).toEqual({ email: "bayu@meridian.example", permission: "lineage:read" })
    await waitFor(() =>
      expect(fetchSpy.mock.calls.filter((c) => (c[1]?.method ?? "GET") === "GET" && String(c[0]).endsWith("/grants")).length).toBe(2)
    )
  })

  it("shows the server's reason for a refused grant, without the code", async () => {
    stubApi({ grantRefusal: { status: 403, error: "permission_denied: you cannot grant access to yourself" } })
    url.search = "tab=access"
    renderTabs()

    const card = (await screen.findByText("Grants")).closest("[data-slot=card]") as HTMLElement
    fireEvent.change(within(card).getByLabelText("E-mail of the user"), { target: { value: "me@meridian.example" } })
    fireEvent.click(within(card).getByRole("button", { name: "Grant" }))
    expect((await within(card).findByRole("alert")).textContent).toBe(
      "You don't have access. Reason given: you cannot grant access to yourself."
    )
  })

  it("revokes after a confirmation", async () => {
    const fetchSpy = stubApi({ grants: [GRANT] })
    url.search = "tab=access"
    renderTabs()

    fireEvent.click(await screen.findByRole("button", { name: "Revoke query:read from Bayu Pratama" }))
    fireEvent.click(await screen.findByRole("button", { name: "Revoke" }))
    await waitFor(() =>
      expect(writes(fetchSpy).some((w) => w[0] === "DELETE" && w[1] === "/api/catalog/demo-orders/grants/grant-1")).toBe(true)
    )
  })

  // PR #106 review R1 SHOULD-FIX DATA-15 1
  it("toasts the server's refusal sentence when revoke fails", async () => {
    stubApi({
      grants: [GRANT],
      revokeRefusal: { status: 409, error: "The grant has already been revoked." },
    })
    const toasts = spyOn(toast, "error").mockImplementation(() => 1)
    url.search = "tab=access"
    renderTabs()

    fireEvent.click(await screen.findByRole("button", { name: "Revoke query:read from Bayu Pratama" }))
    fireEvent.click(await screen.findByRole("button", { name: "Revoke" }))
    await waitFor(() => expect(toasts).toHaveBeenCalled())
    expect(toasts.mock.calls[0][0]).toBe("Failed to revoke the grant")
    expect(toasts.mock.calls[0][1]?.description).toContain("The grant has already been revoked.")
  })

  it("shows no Grants card, and asks for no grants, to a reader without access:approve", async () => {
    const fetchSpy = stubApi({ permissions: ["catalog:read"] })
    url.search = "tab=access"
    renderTabs()

    await screen.findByText("Your access")
    expect(screen.queryByText("Grants")).toBeNull()
    expect(fetchSpy.mock.calls.some((c) => String(c[0]).endsWith("/grants"))).toBe(false)
  })
})

describe("Access tab: adding a policy", () => {
  it("adds a masking policy bound to the table its rows are read from", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=access"
    renderTabs(BRONZE, reloaded)

    fireEvent.click(await screen.findByText("Add policy"))
    // Nothing to enforce yet: no role, no column, no filter.
    const save = () => screen.getByRole("button", { name: "Save draft" }) as HTMLButtonElement
    expect(save().disabled).toBe(true)
    fireEvent.change(screen.getByLabelText("Roles it applies to"), { target: { value: "Analyst, Dashboard Viewer" } })
    expect(save().disabled).toBe(true)
    fireEvent.click(screen.getByLabelText("amount"))
    fireEvent.click(save())

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([
      [
        "POST",
        "/api/governance/policies",
        {
          name: "govern_bronze_demo_orders",
          kind: "Column mask",
          subjects: "Analyst, Dashboard Viewer",
          resources: "bronze.demo_orders",
          effect: "Permit with obligation",
          conditions: JSON.stringify({ roles: ["Analyst", "Dashboard Viewer"], table: "bronze.demo_orders", mask: ["amount"] }),
          activate: false,
        },
      ],
    ])
  })

  it("offers the deployment's roles as checkboxes and sends the ones ticked (WEB-8 D8)", async () => {
    const fetchSpy = stubApi({
      roles: [
        { id: "r1", name: "Analyst", members: 2, permissions: "", description: "" },
        { id: "r2", name: "Dashboard Viewer", members: 1, permissions: "", description: "" },
      ],
    })
    const reloaded = mock(() => {})
    url.search = "tab=access"
    renderTabs(BRONZE, reloaded)

    fireEvent.click(await screen.findByText("Add policy"))
    // Once the roles are read, each one is a checkbox and the comma-separated
    // text field is gone.
    fireEvent.click(await screen.findByRole("checkbox", { name: "Analyst" }))
    expect(screen.queryByLabelText("Roles it applies to")).toBeNull()
    fireEvent.click(screen.getByRole("checkbox", { name: "Dashboard Viewer" }))
    fireEvent.click(screen.getByLabelText("amount"))
    fireEvent.click(screen.getByRole("button", { name: "Save draft" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)[0]?.[2]).toMatchObject({
      kind: "Column mask",
      subjects: "Analyst, Dashboard Viewer",
    })
  })

  it("shows a role the deployment no longer has as Not recognised, and keeps it on save (WEB-8 S2 review round 1, S1)", async () => {
    let resolveRoles!: (roles: unknown[]) => void
    const pending = new Promise<unknown[]>((resolve) => {
      resolveRoles = resolve
    })
    const fetchSpy = stubApi({ roles: pending })
    const reloaded = mock(() => {})
    url.search = "tab=access"
    renderTabs(BRONZE, reloaded)

    fireEvent.click(await screen.findByText("Add policy"))
    // Before the roles arrive the field is the free text fallback; a name
    // typed there is not in the deployment's list once it does.
    fireEvent.change(await screen.findByLabelText("Roles it applies to"), {
      target: { value: "Retired Role" },
    })
    resolveRoles([{ id: "r1", name: "Analyst", members: 1, permissions: "", description: "" }])

    // The checkboxes appear, and the name they do not cover is still on
    // screen, marked, not silently kept.
    expect(await screen.findByText("Not recognised")).toBeTruthy()
    expect(screen.queryByLabelText("Roles it applies to")).toBeNull()
    fireEvent.click(screen.getByLabelText("amount"))
    fireEvent.click(screen.getByRole("button", { name: "Save draft" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)[0]?.[2]).toMatchObject({
      kind: "Column mask",
      subjects: "Retired Role",
      conditions: JSON.stringify({
        roles: ["Retired Role"],
        table: "bronze.demo_orders",
        mask: ["amount"],
      }),
    })
  })

  it("removes a Not recognised role only when the person asks (WEB-8 S2 review round 1, S1)", async () => {
    let resolveRoles!: (roles: unknown[]) => void
    const pending = new Promise<unknown[]>((resolve) => {
      resolveRoles = resolve
    })
    stubApi({ roles: pending })
    url.search = "tab=access"
    renderTabs()

    fireEvent.click(await screen.findByText("Add policy"))
    fireEvent.change(await screen.findByLabelText("Roles it applies to"), {
      target: { value: "Retired Role" },
    })
    resolveRoles([{ id: "r1", name: "Analyst", members: 1, permissions: "", description: "" }])

    fireEvent.click(await screen.findByRole("button", { name: "Remove Retired Role" }))
    await waitFor(() => expect(screen.queryByText("Retired Role")).toBeNull())
    expect(screen.queryByText("Not recognised")).toBeNull()
  })

  it("falls back to typing the roles, with the reason, when they cannot be read (WEB-8 D8)", async () => {
    stubApi()
    url.search = "tab=access"
    renderTabs()

    fireEvent.click(await screen.findByText("Add policy"))
    expect(await screen.findByText(/Could not read the roles; type them as a comma-separated list/)).toBeTruthy()
    fireEvent.change(screen.getByLabelText("Roles it applies to"), {
      target: { value: "Analyst" },
    })
    expect((screen.getByLabelText("Roles it applies to") as HTMLInputElement).value).toBe("Analyst")
  })

  it("names the functions, operators and forms the row filter accepts (WEB-8 T8, D8; S2 review round 1, S2)", async () => {
    stubApi({
      grammar: {
        functions: ["lower", "upper"],
        operators: ["=", "AND"],
        forms: ["LIKE", "ILIKE", "BETWEEN", "IN", "IS NULL", "IS NOT NULL"],
      },
    })
    url.search = "tab=access"
    renderTabs()

    fireEvent.click(await screen.findByText("Add policy"))
    const help = await screen.findByText(
      "Functions: lower, upper. Operators: =, AND. Forms: LIKE, ILIKE, BETWEEN, IN, IS NULL, IS NOT NULL."
    )
    expect(help).toBeTruthy()
    expect(screen.getByLabelText("Row filter (optional)").getAttribute("aria-describedby")).toBe(
      "policy-filter-help"
    )
  })

  it("shows no row filter help line when the grammar cannot be read (WEB-8 T8, D8)", async () => {
    stubApi()
    url.search = "tab=access"
    renderTabs()

    fireEvent.click(await screen.findByText("Add policy"))
    // The roles read fails too; waiting for its sentence proves the dialog's
    // reads have settled before the absence is asserted.
    await screen.findByText(/Could not read the roles; type them as a comma-separated list/)
    expect(screen.queryByText(/Functions:/)).toBeNull()
    expect(screen.getByLabelText("Row filter (optional)").getAttribute("aria-describedby")).toBeNull()
  })

  it("offers no policy form without policy:write", async () => {
    stubApi({ permissions: ["catalog:read", "policy:read"] })
    url.search = "tab=access"
    renderTabs()

    await screen.findByText("Open access rules")
    expect(screen.queryByText("Add policy")).toBeNull()
  })
})

describe("Quality tab: rewriting a rule", () => {
  const checks: AssetDetail["qualityChecks"] = [
    { id: "q3", name: "email_complete", asset: "bronze.demo_orders", dimension: "completeness", status: null, lastRun: null, threshold: ">= 95%", severity: "high", origin: "rule", evaluable: false, hint: "Write the threshold as one of: …" },
  ]

  it("rewrites the threshold of a rule that cannot be run, then reloads the asset", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=quality"
    renderTabs({ ...BRONZE, qualityChecks: checks }, reloaded)

    fireEvent.click(await screen.findByLabelText("Edit rule email_complete"))
    // The form opens on the rule as it is; saving it unchanged is nothing to save.
    expect((screen.getByLabelText("Table") as HTMLInputElement).value).toBe("bronze.demo_orders")
    expect(
      screen.getByRole("combobox", { name: "Severity" }).querySelector('[data-slot="select-value"]')
        ?.textContent
    ).toBe("High")
    const save = screen.getByRole("button", { name: "Save rule" }) as HTMLButtonElement
    expect(save.disabled).toBe(true)
    fireEvent.change(screen.getByLabelText("Threshold"), { target: { value: " amount not null >= 95% " } })
    expect(screen.getByText(/results recorded for this rule are kept in its history/)).toBeTruthy()
    fireEvent.click(save)

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([
      ["PUT", "/api/governance/quality/q3", { asset: "bronze.demo_orders", threshold: "amount not null >= 95%", severity: "high" }],
    ])
  })

  it("offers no edit without governance:write", async () => {
    stubApi({ permissions: ["catalog:read", "query:read", "governance:read"] })
    url.search = "tab=quality"
    renderTabs({ ...BRONZE, qualityChecks: checks })

    await screen.findByText("email_complete")
    await waitFor(() => expect(screen.queryByLabelText("Edit rule email_complete")).toBeNull())
  })
})

describe("Activity tab: one history of changes", () => {
  it("places the table's schema versions among what people changed, newest first", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({
      ...BRONZE,
      changeHistory: [
        { id: "audit-2", at: "2026-09-30T09:00:00Z", actor: "Rina", summary: "Edited description" },
        { id: "audit-1", at: "2026-09-21T09:00:00Z", actor: "Budi", summary: "Added quality rule orders_id_unique" },
      ],
    })

    const history = screen.getByText("Change history").closest("[data-slot=card]") as HTMLElement
    await waitFor(() => expect(within(history).getAllByRole("listitem")).toHaveLength(4))
    expect(within(history).getAllByRole("listitem").map((li) => li.textContent)).toEqual([
      expect.stringContaining("RinaEdited description"),
      expect.stringContaining("Schema v1Added amount (decimal(12, 2))"),
      expect.stringContaining("BudiAdded quality rule orders_id_unique"),
      expect.stringContaining("Schema v0Created with 2 columns"),
    ])
  })
})

describe("Access tab: enforcing and deleting a policy", () => {
  const policy = (status: string): AssetDetail["policySummary"][number] => ({
    id: "p1",
    name: "mask-amount",
    effect: "Permit with obligation",
    kind: "Column mask",
    status,
    table: "bronze.demo_orders",
    appliesToYou: false,
    roles: ["Analyst"],
    mask: ["amount"],
  })

  it("enforces a draft after saying what that changes, then reloads the asset", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=access"
    renderTabs({ ...BRONZE, policySummary: [policy("draft")] }, reloaded)

    const item = screen.getByText("mask-amount").closest("li") as HTMLElement
    expect(within(item).getByText("draft · not enforced")).toBeTruthy()
    fireEvent.click(await within(item).findByRole("button", { name: "Enforce" }))
    expect(screen.getByText(/read its masked columns as \*\*\*/)).toBeTruthy()
    expect(writes(fetchSpy)).toEqual([])
    fireEvent.click(screen.getByRole("button", { name: "Enforce" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([["PUT", "/api/governance/policies/p1/status", { status: "ready" }]])
  })

  // WEB-6: reading `run.error` on the line after `await run.run(...)` saw the
  // closure's stale value, so the first refused change produced a toast with
  // no API sentence. `getError()` is written inside `run` before it resolves.
  it("shows the API's sentence in the toast when enforcing is refused", async () => {
    stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=access"
    spyOn(governanceService, "setPolicyStatus").mockRejectedValue(
      new ServiceError("invalid_request", "This policy masks a column that no longer exists.")
    )
    const errors = spyOn(toast, "error").mockImplementation(() => 1)
    renderTabs({ ...BRONZE, policySummary: [policy("draft")] }, reloaded)

    const item = screen.getByText("mask-amount").closest("li") as HTMLElement
    fireEvent.click(await within(item).findByRole("button", { name: "Enforce" }))
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Enforce" }))

    await waitFor(() => expect(errors).toHaveBeenCalledTimes(1))
    expect(errors.mock.calls[0]?.[0]).toBe("Enforce policy failed")
    expect((errors.mock.calls[0]?.[1] as { description?: string })?.description).toContain(
      "This policy masks a column that no longer exists."
    )
    expect(reloaded).not.toHaveBeenCalled()
  })

  it("stops enforcing a policy back to a draft", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=access"
    renderTabs({ ...BRONZE, policySummary: [policy("ready")] }, reloaded)

    fireEvent.click(await screen.findByRole("button", { name: "Stop enforcing" }))
    expect(screen.getByText(/read unmasked and unfiltered\. The policy is kept as a draft/)).toBeTruthy()
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Stop enforcing" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([["PUT", "/api/governance/policies/p1/status", { status: "draft" }]])
  })

  it("deletes a policy, warning when it is the one being enforced", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=access"
    renderTabs({ ...BRONZE, policySummary: [policy("ready")] }, reloaded)

    fireEvent.click(await screen.findByLabelText("Delete policy mask-amount"))
    expect(screen.getByText(/It is being enforced/)).toBeTruthy()
    fireEvent.click(screen.getByRole("button", { name: "Delete policy" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([["DELETE", "/api/governance/policies/p1", undefined]])
  })

  it("offers neither without policy:write", async () => {
    stubApi({ permissions: ["catalog:read", "policy:read"] })
    url.search = "tab=access"
    renderTabs({ ...BRONZE, policySummary: [policy("draft")] })

    await screen.findByText("Open access rules")
    expect(screen.queryByRole("button", { name: "Enforce" })).toBeNull()
    expect(screen.queryByLabelText("Delete policy mask-amount")).toBeNull()
  })
})

describe("Overview: the starter query", () => {
  const useData = async () => screen.findByRole("region", { name: "Start a query" })
  /** The engine the card's link opens Query Studio on. */
  const engineOf = (card: HTMLElement) => {
    const href = within(card).getByText("Open in Query Studio").closest("a")?.getAttribute("href") ?? ""
    return new URL(href, "http://x").searchParams
  }

  it("says Trino and opens Query Studio on Trino for a Bronze table the API can read", async () => {
    stubApi()
    renderTabs()

    const card = await useData()
    // The engine follows the Iceberg table, so it is Trino only once the
    // table's own detail has loaded.
    await waitFor(() => expect(within(card).getByText(/^A starter query for Trino\./)).toBeTruthy())
    const params = engineOf(card)
    expect(params.get("engine")).toBe("trino")
    expect(within(card).getByText(/FROM iceberg\.bronze\.demo_orders/)).toBeTruthy()
  })

  it("says ClickHouse and opens Query Studio on ClickHouse for a Bronze asset whose Iceberg table is not there", async () => {
    stubApi({ tableMissing: true })
    renderTabs()

    const card = await useData()
    await waitFor(() => expect(within(card).getByText(/^A starter query for ClickHouse\./)).toBeTruthy())
    const params = engineOf(card)
    expect(params.get("engine")).toBe("clickhouse")
    // The table the API proved the console can read, not the Iceberg one.
    expect(params.get("sql")).toContain("FROM icecat_api.`bronze.demo_orders`")
  })

  it("says it is still checking, with no Query Studio link, while the Iceberg table is loading (QS-16)", async () => {
    stubApi({ tablePending: true })
    renderTabs()

    const card = await useData()
    expect(within(card).getByRole("status").textContent).toContain(
      "Checking whether this table is available on Trino…"
    )
    // The engine follows the Iceberg read: no link opens the ClickHouse
    // fallback while that answer is still on its way.
    expect(within(card).queryByText("Open in Query Studio")).toBeNull()
    expect(within(card).queryByText(/^A starter query for ClickHouse\./)).toBeNull()
  })

  it("says ClickHouse for the Silver model that stands in for a Bronze table", async () => {
    stubApi()
    renderTabs({
      ...BRONZE,
      queryTarget: { engine: "clickhouse", table: "silver.`demo_orders`", policyTable: "silver.demo_orders" },
    })

    const card = await useData()
    expect(within(card).getByText(/^A starter query for ClickHouse\./)).toBeTruthy()
    const href = within(card).getByText("Open in Query Studio").closest("a")?.getAttribute("href") ?? ""
    expect(new URL(href, "http://x").searchParams.get("engine")).toBe("clickhouse")
  })

  it("shows one sentence and no link for an asset with no readable table", async () => {
    stubApi({ tableMissing: true })
    renderTabs({ ...BRONZE, queryTarget: undefined })

    const card = await useData()
    expect(await within(card).findByText(NO_READABLE_TABLE)).toBeTruthy()
    // Nothing to copy and nowhere to go: the link and the starter query go
    // with the sentence.
    expect(within(card).queryByText("Open in Query Studio")).toBeNull()
    expect(within(card).queryByText("Copy")).toBeNull()
    expect(within(card).queryByText(/FROM /)).toBeNull()
  })

  it("says it is still checking while the Iceberg table is loading, not that there is no table", async () => {
    stubApi({ tablePending: true })
    renderTabs({ ...BRONZE, queryTarget: undefined })

    const card = await useData()
    // The sentence waits for the read: until it has answered, the card says
    // the check is still running and shows neither the wrong engine nor the
    // no-readable-table verdict.
    expect(within(card).getByText(/Checking whether this table is available on Trino/)).toBeTruthy()
    expect(within(card).queryByText(NO_READABLE_TABLE)).toBeNull()
  })
})

describe("Sample and Lineage tabs: the Query Studio link", () => {
  /** The link the tab offers, and the engine it opens Query Studio on. */
  const hrefOf = (text: string) =>
    screen.getByText(text).closest("a")?.getAttribute("href") ?? ""

  it("offers no Query Studio link on the Sample tab for an asset with no readable table", async () => {
    stubApi({ tableMissing: true })
    url.search = "tab=sample"
    renderTabs({ ...BRONZE, queryTarget: undefined })

    expect(await screen.findByText("Sample rows")).toBeTruthy()
    // The read answered "no table": the link is gone and no checking state
    // is left behind.
    await waitFor(() => expect(screen.queryByText("Open in Query Studio") === null).toBe(true))
    expect(screen.queryByRole("button", { name: "Checking…" })).toBeNull()
  })

  it("offers no Query Studio link on the Lineage tab for an asset with no readable table", async () => {
    stubApi({ tableMissing: true })
    url.search = "tab=lineage"
    renderTabs({ ...BRONZE, queryTarget: undefined })

    expect(await screen.findByText("Open lineage graph")).toBeTruthy()
    await waitFor(() => expect(screen.queryByText("Query this asset") === null).toBe(true))
    expect(screen.queryByRole("button", { name: "Checking…" })).toBeNull()
  })

  it("holds the Sample and Lineage links as checking while the Iceberg read is pending (QS-16)", async () => {
    stubApi({ tablePending: true })
    url.search = "tab=sample"
    renderTabs()

    const sampleCheck = await screen.findByRole("button", { name: "Checking…" })
    expect((sampleCheck as HTMLButtonElement).disabled).toBe(true)
    expect(screen.queryByText("Open in Query Studio")).toBeNull()
    cleanup()

    stubApi({ tablePending: true })
    url.search = "tab=lineage"
    renderTabs()
    expect(await screen.findByText("Open lineage graph")).toBeTruthy()
    const lineageCheck = await screen.findByRole("button", { name: "Checking…" })
    expect((lineageCheck as HTMLButtonElement).disabled).toBe(true)
    expect(screen.queryByText("Query this asset")).toBeNull()
  })

  it("keeps the link on the Sample tab for an asset whose Iceberg table is there", async () => {
    stubApi()
    url.search = "tab=sample"
    renderTabs({ ...BRONZE, queryTarget: undefined })

    // The link names Trino only once the Iceberg table has loaded, so the
    // engine in it is also the sign that the read has settled.
    await waitFor(() => expect(hrefOf("Open in Query Studio")).toContain("engine=trino"))
  })
})

describe("Storage (Activity tab), and saying things once", () => {
  const GOLD: AssetDetail = {
    ...BRONZE,
    id: "serving.mart_orders",
    name: "Mart Orders",
    namespace: "serving",
    type: "table",
    layer: "gold",
    tier: "hot",
    format: "ClickHouse ReplacingMergeTree",
    tableName: undefined,
    tableKey: "serving.mart_orders",
    queryTarget: undefined,
    storage: {
      table: "serving.mart_orders",
      engine: "ReplacingMergeTree",
      partitionKey: null,
      sortingKey: "plnt, material",
      parts: 3,
      partitions: 1,
      bytesOnDisk: 807944,
      uncompressedBytes: 8000498,
      tableColumns: 18,
    },
  }

  it("shows how ClickHouse holds a Gold table, which used to have no storage card", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs(GOLD)

    const card = (await screen.findByText("Storage")).closest("[data-slot=card]") as HTMLElement
    expect(within(card).getByText("ClickHouse table serving.mart_orders")).toBeTruthy()
    expect(within(card).getByText("ReplacingMergeTree")).toBeTruthy()
    expect(within(card).getByText("plnt, material")).toBeTruthy()
    expect(within(card).getByText("Unpartitioned")).toBeTruthy()
    expect(within(card).getByText(/collapsed into the newest one when parts merge/)).toBeTruthy()
    // One partition of an unpartitioned table is not a count worth a row.
    expect(within(card).queryByText("Partitions")).toBeNull()
  })

  it("says a view stores nothing, rather than listing zeroes for it", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({
      ...GOLD,
      type: "view",
      storage: { ...GOLD.storage!, engine: "View", sortingKey: null, parts: 0, bytesOnDisk: 0, uncompressedBytes: 0 },
    })

    const card = (await screen.findByText("Storage")).closest("[data-slot=card]") as HTMLElement
    expect(within(card).getByText(/A view stores no rows of its own/)).toBeTruthy()
    expect(within(card).queryByText("Size on disk")).toBeNull()
  })

  it("leaves a key it could not read unknown, instead of calling the table unsorted", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({ ...GOLD, storage: { ...GOLD.storage!, engine: null, sortingKey: null, parts: null, bytesOnDisk: null } })

    const card = (await screen.findByText("Storage")).closest("[data-slot=card]") as HTMLElement
    expect(within(card).queryByText("Unsorted")).toBeNull()
    expect(within(card).queryByText("Unpartitioned")).toBeNull()
  })

  it("does not repeat the description the page header already shows", async () => {
    stubApi()
    renderTabs()

    const about = await screen.findByRole("region", { name: "Details" })
    expect(within(about).queryByText("Orders ingested from Postgres.")).toBeNull()
    expect(within(about).queryByText(/No description yet/)).toBeNull()
  })

  it("asks for a description when there is none", async () => {
    stubApi()
    renderTabs({ ...BRONZE, description: "" })

    const about = await screen.findByRole("region", { name: "Details" })
    expect(within(about).getByText(/No description yet/)).toBeTruthy()
  })

  it("drops the schema row for a table that records no schema version", async () => {
    stubApi()
    renderTabs(GOLD)

    const about = await screen.findByRole("region", { name: "Details" })
    expect(within(about).queryByText("Schema")).toBeNull()
    // UX-8: the column count is the Columns tab's own; the list keeps the rows.
    expect(within(about).getByText("Rows")).toBeTruthy()
  })
})

describe("Lineage tab: related tables", () => {
  const silver = { id: "silver.demo_orders", name: "silver.demo_orders" }
  const graphWith = (nodes: { id: string; label: string; kind: string }[]) => ({
    focus: "bronze.demo_orders",
    nodes,
    edges: [],
    columnMappings: [],
    supported: true,
  })

  it("leaves out a table the graph already draws, whose id there carries its kind", () => {
    const asset = { ...BRONZE, downstream: [silver] }
    const drawn = graphWith([
      { id: "bronze:demo_orders", label: "bronze.demo_orders", kind: "focus" },
      { id: "table:silver.demo_orders", label: "silver.demo_orders", kind: "silver" },
    ])
    expect(relatedTables(asset, drawn)).toEqual([])
  })

  it("lists a table the catalog relates to the asset when the graph does not record it", () => {
    const asset = { ...BRONZE, downstream: [silver] }
    const alone = graphWith([{ id: "bronze:demo_orders", label: "bronze.demo_orders", kind: "focus" }])
    expect(relatedTables(asset, alone).map((t) => t.id)).toEqual(["silver.demo_orders"])
    expect(relatedTables(asset, null).map((t) => t.id)).toEqual(["silver.demo_orders"])
  })
})

describe("A Bronze dataset is shown as its own table", () => {
  it("says nothing when the page reads the dataset's own Bronze table", async () => {
    stubApi()
    url.search = "tab=sample"
    renderTabs({
      ...BRONZE,
      queryTarget: { engine: "clickhouse", table: "icecat_api.`bronze.demo_orders`", policyTable: "bronze.demo_orders" },
    })

    await screen.findByText("Sample rows")
    expect(screen.queryByRole("note")).toBeNull()
  })

  it("says so when the Silver model stands in for a Bronze table that cannot be read", async () => {
    stubApi()
    url.search = "tab=sample"
    renderTabs({
      ...BRONZE,
      queryTarget: { engine: "clickhouse", table: "silver.`demo_orders`", policyTable: "silver.demo_orders" },
    })

    const note = await screen.findByRole("note")
    expect(note.textContent).toContain("Read from silver.demo_orders, this dataset's Silver model")
  })

  it("says the same above the columns, whose statistics come from that model", async () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs({
      ...BRONZE,
      queryTarget: { engine: "clickhouse", table: "silver.`demo_orders`", policyTable: "silver.demo_orders" },
    })

    expect((await screen.findByRole("note")).textContent).toContain("silver.demo_orders")
  })

  it("has no stand-in for a Silver asset, which is read as itself", async () => {
    stubApi()
    url.search = "tab=sample"
    renderTabs({
      ...BRONZE,
      id: "silver.demo_orders",
      type: "table",
      layer: "silver",
      tableName: undefined,
      tableKey: "silver.demo_orders",
      queryTarget: { engine: "clickhouse", table: "silver.`demo_orders`", policyTable: "silver.demo_orders" },
    })

    await screen.findByText("Sample rows")
    expect(screen.queryByRole("note")).toBeNull()
  })
})

describe("Schema tab: a wide table", () => {
  const WIDE: AssetDetail = {
    ...BRONZE,
    tableName: undefined,
    schema: Array.from({ length: 59 }, (_, i) => ({
      name: `col_${String(i + 1).padStart(2, "0")}`,
      dataType: "Nullable(String)",
      ...(i === 40 ? { description: "Net weight in kilograms" } : {}),
    })),
  }
  const columnRows = (card: HTMLElement) => within(card).getAllByRole("row").length - 1

  it("shows the first 25 columns and says so, with the sizes that would cut this table short", async () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs(WIDE)

    const card = await columnsCard()
    expect(columnRows(card)).toBe(25)
    expect(within(card).getByText("Showing the first 25 of 59 columns, in table order.")).toBeTruthy()
    const sizes = within(card).getByRole("group", { name: "Columns to show" })
    // 100 would be all 59, so it is not offered beside "All".
    expect(within(sizes).getAllByRole("button").map((b) => b.textContent)).toEqual(["25", "50", "All"])

    fireEvent.click(within(sizes).getByText("50"))
    expect(columnRows(card)).toBe(50)
    fireEvent.click(within(sizes).getByText("All"))
    expect(columnRows(card)).toBe(59)
    expect(within(card).getByText("59 columns, in table order.")).toBeTruthy()
  })

  it("filters columns by name or description, across the whole table", async () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs(WIDE)

    const card = await columnsCard()
    // col_41 is past the first 25, and is found by what it is described as.
    fireEvent.change(within(card).getByLabelText("Filter columns"), { target: { value: "weight" } })
    expect(columnRows(card)).toBe(1)
    expect(within(card).getByText("col_41")).toBeTruthy()
    expect(within(card).getByText('1 of 59 columns match "weight".')).toBeTruthy()

    fireEvent.change(within(card).getByLabelText("Filter columns"), { target: { value: "nothing-like-this" } })
    expect(within(card).getByText('No column matches "nothing-like-this"')).toBeTruthy()
  })

  it("offers neither control for a table that fits the first page", async () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs()

    const card = await columnsCard()
    expect(within(card).queryByRole("group", { name: "Columns to show" })).toBeNull()
    expect(within(card).queryByLabelText("Filter columns")).toBeNull()
  })
})

describe("Schema tab: the column explorer", () => {
  const SILVER_ORDERS: AssetDetail = {
    ...BRONZE,
    id: "silver.orders",
    name: "orders",
    namespace: "silver",
    type: "table",
    layer: "silver",
    tier: "hot",
    format: "ClickHouse MergeTree",
    tableName: undefined,
    tableKey: "silver.orders",
    queryTarget: undefined,
    schema: [
      { name: "city", dataType: "Nullable(String)", description: "Where the order shipped" },
      { name: "plnt", dataType: "String" },
      { name: "d", dataType: "Date" },
    ],
    storage: {
      table: "silver.orders",
      engine: "MergeTree",
      partitionKey: null,
      sortingKey: "toYYYYMM(d), plnt",
      parts: 1,
      partitions: 1,
      bytesOnDisk: 1000,
      uncompressedBytes: 4000,
      tableColumns: 3,
    },
  }
  const WITH_VALUES = {
    ...PROFILE,
    columns: [
      {
        name: "city",
        dataType: "Nullable(String)",
        profiled: true,
        nullCount: 100,
        nullFraction: 0.05,
        distinctCount: 4,
        topValues: [
          { value: "Jakarta", count: 1200 },
          { value: "Bandung", count: 500 },
        ],
      },
      { name: "plnt", dataType: "String", profiled: true, nullCount: 0, nullFraction: 0, distinctCount: 9, topValues: [] },
      { name: "d", dataType: "Date", profiled: true, nullCount: 0, nullFraction: 0, distinctCount: 30, min: "2026-09-01", max: "2026-09-30", topValues: [] },
    ],
  }
  const rowOf = (card: HTMLElement, name: string) =>
    within(card).getByRole("button", { name }).closest("[role=row]") as HTMLElement

  it("draws each column's most frequent values from the profile route, and opens the column", async () => {
    stubApi({ profile: WITH_VALUES })
    url.search = "tab=schema"
    renderTabs(SILVER_ORDERS)

    const card = await columnsCard()
    const city = rowOf(card, "city")
    await waitFor(() => expect(within(city).getByText("Jakarta")).toBeTruthy())
    expect(within(city).getByText("60.0%")).toBeTruthy()
    expect(within(city).getByText("≈ 4")).toBeTruthy()
    // The description is in the opened column, not under the name.
    expect(within(card).queryByText("Where the order shipped")).toBeNull()

    fireEvent.click(within(city).getByRole("button", { name: "city" }))
    const panel = city.nextElementSibling as HTMLElement
    expect(within(panel).getAllByRole("listitem").map((li) => li.textContent)).toEqual([
      "Jakarta1,20060.0%",
      "Bandung50025.0%",
      "Other values20010.0%",
      "Null1005.0%",
    ])
    expect(within(panel).getByText("Where the order shipped")).toBeTruthy()
  })

  it("marks the column the storage card's sorting key names, and not the one inside an expression", async () => {
    stubApi({ profile: WITH_VALUES })
    url.search = "tab=schema"
    renderTabs(SILVER_ORDERS)

    const card = await columnsCard()
    // A row renders its marks twice, beside the name and on the type's line (CSS shows one), so
    // one marked column is two "sort key" and an unmarked column none.
    expect(within(rowOf(card, "plnt")).getAllByText("sort key")).toHaveLength(2)
    expect(within(rowOf(card, "d")).queryByText("sort key")).toBeNull()
    expect(within(card).getAllByText("sort key")).toHaveLength(2)
  })

  it("marks no sort key for a table that has no storage card", async () => {
    stubApi({ profile: WITH_VALUES })
    url.search = "tab=schema"
    renderTabs({ ...SILVER_ORDERS, storage: undefined })

    await columnsCard()
    expect(screen.queryByText("sort key")).toBeNull()
  })

  it("asks for no statistics, and says why, without query:read, yet still opens a column", async () => {
    const fetchSpy = stubApi({ permissions: ["catalog:read"], profile: WITH_VALUES })
    url.search = "tab=schema"
    renderTabs(SILVER_ORDERS)

    const card = await columnsCard()
    expect(within(card).getByText(/they need the query:read permission/)).toBeTruthy()
    expect(within(card).queryByRole("columnheader", { name: "Nulls" })).toBeNull()
    expect(fetchSpy.mock.calls.some((c) => String(c[0]).endsWith("/profile"))).toBe(false)

    const city = within(card).getByRole("button", { name: "city" })
    fireEvent.click(city)
    const panel = document.getElementById(city.getAttribute("aria-controls") ?? "") as HTMLElement
    expect(within(panel).getByText("Nullable(String)")).toBeTruthy()
    expect(within(panel).getByText("Where the order shipped")).toBeTruthy()
  })
})

describe("Activity tab: taking a target back, and long lists", () => {
  it("removes a freshness SLA, which could only be changed before", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=activity"
    renderTabs({ ...BRONZE, freshnessTargetSeconds: 172800, freshnessTargetSource: "sla" }, reloaded)

    fireEvent.click(await screen.findByText("Change target"))
    fireEvent.click(screen.getByRole("button", { name: "Remove target" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([["DELETE", "/api/governance/sla/bronze.demo_orders", undefined]])
  })

  it("offers no removal for a target that is not an SLA", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({ ...BRONZE, freshnessTargetSeconds: 129600, freshnessTargetSource: "frequency" })

    fireEvent.click(await screen.findByText("Set target"))
    expect(screen.queryByRole("button", { name: "Remove target" })).toBeNull()
  })

  it("lists the newest ten changes of a long history, with the rest one click away", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({
      ...BRONZE,
      tableName: undefined,
      changeHistory: Array.from({ length: 12 }, (_, i) => ({
        id: `audit-${i}`,
        at: `2026-09-${String(30 - i).padStart(2, "0")}T09:00:00Z`,
        actor: "Rina",
        summary: `Change number ${i + 1}`,
      })),
    })

    const card = (await screen.findByText("Change history")).closest("[data-slot=card]") as HTMLElement
    expect(within(card).getAllByRole("listitem")).toHaveLength(10)
    expect(within(card).getByText(/Showing the newest 10 of 12\./)).toBeTruthy()
    const sizes = within(card).getByRole("group", { name: "Changes to show" })
    expect(within(sizes).getAllByRole("button").map((b) => b.textContent)).toEqual(["10", "All"])
    fireEvent.click(within(sizes).getByText("All"))
    expect(within(card).getAllByRole("listitem")).toHaveLength(12)
  })

  it("shows no size control for a short history", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({ ...BRONZE, changeHistory: [{ id: "a1", at: "2026-09-30T09:00:00Z", actor: "Rina", summary: "Edited owner" }] })

    await screen.findByText("Change history")
    expect(screen.queryByRole("group", { name: "Changes to show" })).toBeNull()
  })
})

// ADR 0015: ClickHouse keeps only a table's current columns, so the console
// records each version it sees (`routes/schema_versions.rs`) and the page
// shows them where a raw table shows its Iceberg ones — saying since when,
// and never calling the list the table's whole history.
describe("Schema versions of a Silver or Gold table", () => {
  const FIRST = "2026-10-01T12:00:00Z"
  const SECOND = "2026-10-03T12:00:00Z"
  const SILVER: AssetDetail = {
    ...BRONZE,
    id: "silver.orders",
    name: "orders",
    namespace: "silver",
    type: "table",
    layer: "silver",
    tier: "hot",
    format: "ClickHouse MergeTree",
    tableName: undefined,
    tableKey: "silver.orders",
    queryTarget: undefined,
    schemaVersions: [
      { version: 2, at: SECOND, change: "Added email (String)", current: true },
      { version: 1, at: FIRST, change: "First recorded with 2 columns", current: false },
    ],
  }

  it("lists the recorded versions newest first, marks the current one, and says since when", () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs(SILVER)

    const card = screen.getByText("Schema versions").closest("[data-slot=card]") as HTMLElement
    expect(within(card).getAllByRole("listitem").map((li) => li.textContent)).toEqual([
      expect.stringContaining("v2currentAdded email (String)recorded"),
      expect.stringContaining("v1First recorded with 2 columns"),
    ])
    // Only the newest carries the pill.
    expect(within(card).getAllByText("current")).toHaveLength(1)
    expect(
      within(card).getByText(
        `Recorded by the console each time this table's columns change, since ${formatDate(FIRST, { month: "short" })}. ` +
          "Changes before that are not known, and a renamed column shows as one dropped and one added."
      )
    ).toBeTruthy()
    // The sentence that an engine table keeps no history is gone.
    expect(screen.queryByText("Only Iceberg tables record schema history")).toBeNull()
  })

  it("says no version is recorded yet, and when the console records one, for a table it has not looked at", () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs({ ...SILVER, schemaVersions: [] })

    const card = screen.getByText("Schema versions").closest("[data-slot=card]") as HTMLElement
    expect(within(card).getByText("No schema version recorded yet")).toBeTruthy()
    expect(
      within(card).getByText(/records a version the next time it looks at this table: when a run finishes, and on a schedule/)
    ).toBeTruthy()
    expect(within(card).queryByRole("listitem")).toBeNull()
    expect(screen.queryByText("Only Iceberg tables record schema history")).toBeNull()
  })

  it("places each recorded version among what people changed in the change history", async () => {
    stubApi()
    url.search = "tab=activity"
    renderTabs({
      ...SILVER,
      changeHistory: [
        { id: "audit-2", at: "2026-10-04T09:00:00.000Z", actor: "Rina", summary: "Edited description" },
        { id: "audit-1", at: "2026-10-02T09:00:00.000Z", actor: "Budi", summary: "Added quality rule orders_id_unique" },
      ],
    })

    const history = screen.getByText("Change history").closest("[data-slot=card]") as HTMLElement
    expect(within(history).getAllByRole("listitem").map((li) => li.textContent)).toEqual([
      expect.stringContaining("RinaEdited description"),
      expect.stringContaining("Schema v2Added email (String)"),
      expect.stringContaining("BudiAdded quality rule orders_id_unique"),
      expect.stringContaining("Schema v1First recorded with 2 columns"),
    ])
  })

  it("shows the current version in Details as recorded, not as the table's age", async () => {
    stubApi()
    renderTabs(SILVER)

    const about = await screen.findByRole("region", { name: "Details" })
    expect(within(about).getByText("Schema")).toBeTruthy()
    expect(within(about).getByText(/^v2 · recorded /)).toBeTruthy()
  })

  it("leaves Details without a schema row until a version is recorded", async () => {
    stubApi()
    renderTabs({ ...SILVER, schemaVersions: [] })

    const about = await screen.findByRole("region", { name: "Details" })
    expect(within(about).queryByText("Schema")).toBeNull()
  })

  it("leaves a raw table's cards as they were: its versions come from the catalog", async () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs()

    const card = (await screen.findByText("Schema versions")).closest("[data-slot=card]") as HTMLElement
    await waitFor(() => expect(within(card).getAllByRole("listitem")).toHaveLength(2))
    expect(within(card).getByText("Every schema the table has had, most recent first.")).toBeTruthy()
    expect(within(card).queryByText(/recorded/i)).toBeNull()
  })

  it("still says a raw table has no schema history when the catalog has none, not that none is recorded", async () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs({ ...BRONZE, tableName: "missing_table", tableKey: "bronze.missing_table" })

    expect(await screen.findByText("No schema history available")).toBeTruthy()
    expect(screen.queryByText("No schema version recorded yet")).toBeNull()
  })
})

describe("Schema tab: the meaning the page passes in", () => {
  it("shows the Meaning card of the state the page holds, without a request of its own", () => {
    const fetchSpy = stubApi()
    const table: SemanticEntry = {
      asset: "bronze.demo_orders",
      column: null,
      description: "Orders as confirmed by a person",
      synonyms: [],
      role: null,
      status: "confirmed",
      writtenBy: null,
      model: null,
      updatedAt: new Date().toISOString(),
    }
    const meanings: MeaningState = {
      kind: "ready",
      table,
      byColumn: new Map(),
      canEdit: false,
      save: async () => {},
      reload: () => {},
    }
    renderTabs(BRONZE, () => {}, meanings)
    fireEvent.click(screen.getByRole("tab", { name: /Columns/ }))

    expect(screen.getByText("Orders as confirmed by a person")).toBeTruthy()
    expect(fetchSpy.mock.calls.some((c) => String(c[0]).includes("/api/semantic/"))).toBe(false)
  })
})

// WEB-3 S3-D1: how sensitive a column is and for whom it is masked are set
// on the column itself, in the opened column on the Schema tab. The Access
// tab's Classify dialog and classification card are gone (S3-D2).
describe("Schema tab: a column's sensitivity and masking (WEB-3 S3-D1)", () => {
  const CLASSIFIED: AssetDetail = {
    ...BRONZE,
    classification: "restricted",
    classificationSource: "rule",
    schema: [
      { name: "amount", dataType: "Decimal(12, 2)", classification: "restricted" },
      { name: "id", dataType: "Int64" },
    ],
    classificationRules: [
      { id: "rule-asset", classification: "public" },
      { id: "rule-amount", column: "amount", classification: "restricted" },
    ],
  }
  const mask = (over: Partial<AssetDetail["policySummary"][number]>): AssetDetail["policySummary"][number] => ({
    id: "p1",
    name: "mask_amount",
    effect: "Permit with obligation",
    kind: "Column mask",
    status: "ready",
    table: "bronze.demo_orders",
    roles: ["Analyst"],
    mask: ["amount"],
    rowFilter: null,
    ...over,
  })

  function openColumn(name: string) {
    url.search = "tab=schema"
    fireEvent.click(screen.getByRole("button", { name }))
    return screen.getByRole("region", { name: `Sensitivity and masking of ${name}` })
  }

  it("has no classification card on the Access tab any more", async () => {
    stubApi()
    url.search = "tab=access"
    renderTabs(CLASSIFIED)
    await screen.findAllByText("Granted")
    expect(screen.queryByText("Classification")).toBeNull()
    expect(screen.queryByText("Classify")).toBeNull()
  })

  it("sets a column's sensitivity with a rule for the table key, then reloads", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=schema"
    renderTabs(BRONZE, reloaded)
    const section = openColumn("amount")
    expect(within(section).getByText(/Not set for this column\. The table as a whole is Internal\./)).toBeTruthy()
    // The button waits for the session: it shows only with governance:write (SEC-23).
    fireEvent.click(await within(section).findByRole("button", { name: "Set" }))
    chooseOption(
      within(section).getByRole("combobox", { name: "Sensitivity of amount" }),
      "Restricted"
    )
    fireEvent.click(within(section).getByRole("button", { name: "Save" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([
      ["POST", "/api/governance/classification", { asset: "bronze.demo_orders", column: "amount", classification: "restricted" }],
    ])
  })

  it("changes a sensitivity by removing the rule in force, then adding the new one", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=schema"
    renderTabs(CLASSIFIED, reloaded)
    const section = openColumn("amount")
    expect(within(section).getByText("Restricted")).toBeTruthy()
    fireEvent.click(await within(section).findByRole("button", { name: "Change" }))
    chooseOption(
      within(section).getByRole("combobox", { name: "Sensitivity of amount" }),
      "Confidential"
    )
    fireEvent.click(within(section).getByRole("button", { name: "Save" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([
      ["DELETE", "/api/governance/classification/rule-amount", undefined],
      ["POST", "/api/governance/classification", { asset: "bronze.demo_orders", column: "amount", classification: "confidential" }],
    ])
  })

  it("removes the column's rule after saying what applies instead", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=schema"
    renderTabs(CLASSIFIED, reloaded)
    const section = openColumn("amount")
    fireEvent.click(await within(section).findByRole("button", { name: "Remove" }))
    expect(screen.getByText("Remove the Restricted classification of column amount?")).toBeTruthy()
    expect(screen.getByText(/An older rule for the column applies again if there is one/)).toBeTruthy()
    expect(writes(fetchSpy)).toEqual([])
    fireEvent.click(screen.getByRole("button", { name: "Remove" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([["DELETE", "/api/governance/classification/rule-amount", undefined]])
  })

  it("shows the facts without the buttons to a reader", async () => {
    stubApi({ permissions: ["catalog:read", "policy:read"] })
    url.search = "tab=schema"
    renderTabs({ ...CLASSIFIED, policySummary: [mask({})] })
    const section = openColumn("amount")
    expect(within(section).getByText("Restricted")).toBeTruthy()
    expect(within(section).getByText("Analyst")).toBeTruthy()
    // The policy link needs policy:read, so its appearing proves the session loaded.
    expect(await within(section).findByRole("link", { name: "mask_amount" })).toBeTruthy()
    expect(within(section).queryByRole("button")).toBeNull()
  })

  it("lists the roles of each enforced mask on the column, linking to its policy, and leaves out drafts", async () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs({ ...BRONZE, policySummary: [mask({}), mask({ id: "p2", name: "draft_mask", status: "draft", roles: ["Viewer"] })] })
    const section = openColumn("amount")
    expect(within(section).getByText("Analyst")).toBeTruthy()
    expect((await within(section).findByRole("link", { name: "mask_amount" })).getAttribute("href")).toBe("/governance/policies?id=p1")
    expect(within(section).queryByText("draft_mask")).toBeNull()
  })

  it("removes a policy that masks only this column", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=schema"
    renderTabs({ ...BRONZE, policySummary: [mask({})] }, reloaded)
    const section = openColumn("amount")
    fireEvent.click(await within(section).findByRole("button", { name: "Remove the mask mask_amount" }))
    expect(screen.getByText(/From the next query on, those roles read amount unmasked/)).toBeTruthy()
    fireEvent.click(screen.getByRole("button", { name: "Remove mask" }))

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([["DELETE", "/api/governance/policies/p1", undefined]])
  })

  it("does not delete a policy that also masks other columns, and points to the Access tab", async () => {
    stubApi()
    url.search = "tab=schema"
    renderTabs({ ...BRONZE, policySummary: [mask({ name: "pii", mask: ["amount", "id"] })] })
    const section = openColumn("amount")
    expect(await within(section).findByText(/Part of pii, which also masks id\./)).toBeTruthy()
    expect(within(section).queryByRole("button", { name: /Remove the mask/ })).toBeNull()
    expect(within(section).getByRole("link", { name: "Change it on the Access tab" }).getAttribute("href")).toBe(
      "/data/assets/demo-orders?tab=access"
    )
  })

  it("adds an enforced column mask with the Access tab's condition for the table its reads go to", async () => {
    const fetchSpy = stubApi()
    const reloaded = mock(() => {})
    url.search = "tab=schema"
    renderTabs(BRONZE, reloaded)
    const section = openColumn("amount")
    fireEvent.click(await within(section).findByRole("button", { name: "Add a mask" }))
    const add = within(section).getByRole("button", { name: "Add mask" }) as HTMLButtonElement
    expect(add.disabled).toBe(true)
    fireEvent.change(within(section).getByLabelText("Mask amount for these roles"), { target: { value: "Analyst, Viewer" } })
    expect((within(section).getByLabelText("Policy name") as HTMLInputElement).value).toBe(
      "mask_bronze_demo_orders_amount_for_analyst_viewer"
    )
    fireEvent.click(add)

    await waitFor(() => expect(reloaded).toHaveBeenCalled())
    expect(writes(fetchSpy)).toEqual([
      [
        "POST",
        "/api/governance/policies",
        {
          name: "mask_bronze_demo_orders_amount_for_analyst_viewer",
          kind: "Column mask",
          subjects: "Analyst, Viewer",
          resources: "bronze.demo_orders",
          effect: "Permit with obligation",
          conditions: JSON.stringify({ roles: ["Analyst", "Viewer"], table: "bronze.demo_orders", mask: ["amount"] }),
          activate: true,
        },
      ],
    ])
  })

  it("says who it is masked for only as far as the caller may see it", async () => {
    stubApi({ permissions: ["catalog:read"] })
    url.search = "tab=schema"
    renderTabs({ ...BRONZE, schema: [{ name: "amount", dataType: "Decimal(12, 2)", masked: true }, { name: "id", dataType: "Int64" }] })
    const section = openColumn("amount")
    expect(await within(section).findByText("You. Who else it is masked for is shown with policy:read.")).toBeTruthy()
  })
})

describe("UX-8: the header, the lineage at a glance and the Overview", () => {
  it("opens Query Studio from the header's Query for a reader with query:read", async () => {
    stubApi()
    renderPage()
    const query = await screen.findByRole("button", { name: "Query" })
    await waitFor(() => expect(query.getAttribute("href")).toContain("engine=trino"))
  })

  it("disables the header's Query as checking while a Bronze table's Iceberg read is pending (QS-16)", async () => {
    stubApi({ tablePending: true })
    renderPage()

    const checking = await screen.findByRole("button", { name: "Checking…" })
    expect((checking as HTMLButtonElement).disabled).toBe(true)
    expect(checking.closest("a")).toBeNull()
    expect(screen.queryByRole("button", { name: "Query" })).toBeNull()
  })

  it("offers Open in Query Studio on the Overview only with query:read, like the header's Query (review)", async () => {
    stubApi()
    renderTabs()
    const start = await screen.findByRole("region", { name: "Start a query" })
    await waitFor(() => expect(within(start).getByText("Open in Query Studio")).toBeTruthy())
    cleanup()

    stubApi({ permissions: ["catalog:read"] })
    renderTabs()
    const noRun = await screen.findByRole("region", { name: "Start a query" })
    await act(async () => {})
    expect(within(noRun).queryByText("Open in Query Studio")).toBeNull()
    // The SQL itself can still be read and copied.
    expect(within(noRun).getByText("Copy")).toBeTruthy()
    expect(within(noRun).getByText(/FROM /)).toBeTruthy()
  })

  it("offers no Query to a reader without query:read", async () => {
    stubApi({ permissions: ["catalog:read"] })
    renderPage()
    await screen.findByRole("region", { name: "Details" })
    await act(async () => {})
    expect(screen.queryByRole("button", { name: "Query" })).toBeNull()
  })

  it("draws the strip from the source to what reads it, above the map", async () => {
    stubApi()
    url.search = "tab=lineage"
    renderTabs()
    const strip = await screen.findByRole("region", { name: "Lineage at a glance" })
    expect(within(strip).getByText("Postgres")).toBeTruthy()
    expect(within(strip).getByText("This table")).toBeTruthy()
    expect(within(strip).getByText("silver.orders_clean")).toBeTruthy()
  })

  it("draws no strip when nothing is recorded either side", async () => {
    stubApi({ lineage: NO_LINEAGE })
    url.search = "tab=lineage"
    renderTabs()
    expect(await screen.findByText("Open lineage graph")).toBeTruthy()
    expect(screen.queryByRole("region", { name: "Lineage at a glance" })).toBeNull()
  })

  it("lists where it comes from and what reads it on the Overview, with the way to the Lineage tab", async () => {
    stubApi()
    renderTabs()
    const lineage = await screen.findByRole("region", { name: "Lineage" })
    expect(await within(lineage).findByText("Postgres")).toBeTruthy()
    expect(within(lineage).getByText("Comes from")).toBeTruthy()
    expect(within(lineage).getByText("Read by")).toBeTruthy()
    fireEvent.click(within(lineage).getByRole("button", { name: /Open Lineage/ }))
    expect(screen.getByRole("tab", { name: /Lineage/ }).getAttribute("aria-selected")).toBe("true")
  })

  it("shows the Overview's columns with the way to all of them, and no Storage card there", async () => {
    stubApi()
    renderTabs()
    const columns = await screen.findByRole("region", { name: "Columns" })
    expect(within(columns).getByRole("table", { name: "Columns" })).toBeTruthy()
    expect(screen.queryByText("Storage")).toBeNull()
  })
})
