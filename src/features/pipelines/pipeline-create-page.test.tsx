// The pipeline editor (BLD-1 part 1 D17), rendered: create and edit.
//
// Ported from the five-step wizard's tests: the re-upload switch and the
// source-table suggestions (DATA-19 D3 and D4), the zone and column pickers
// (WEB-8 D8), the connector-page entry (BLD-7 decisions 4 and 5), changing
// the connector (BLD-9) and the plain copy and FBIC (BLD-10). The pure rules
// behind them are pinned in `pipeline-reupload-trigger.test.ts`,
// `pipeline-connector-trigger.test.ts` and `lib/pipeline-editor.test.ts`;
// what is proved HERE is the wiring.
//
// Everything below the fetch is real: the real service clients, the real
// `apiFetch`, the real auth provider, the real component. Only `fetch` is
// stubbed.
const pushed: string[] = []
/** The query string `useSearchParams` answers with; each test sets it. */
let search = ""
mock.module("next/navigation", () => ({
  usePathname: () => "/pipelines/create",
  useSearchParams: () => new URLSearchParams(search),
  useRouter: () => ({
    push: (to: string) => {
      pushed.push(to)
    },
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, it, mock, spyOn } from "bun:test"
import { toast } from "sonner"
import { currentCompletions, startCompletion } from "@codemirror/autocomplete"
import { EditorView } from "@codemirror/view"
import { chooseOption } from "@/components/patterns/select-field.testing"
import { AuthProvider } from "@/features/auth/auth-provider"
import type { PipelineDetail } from "@/services/contracts/pipelines"
import { PipelineEditor } from "./pipeline-editor"

const originalFetch = global.fetch
/** Every body the form sent, by method and path. */
const sent: { method: string; path: string; body: Record<string, unknown> }[] = []

/** The connector a QA report made its pipeline from, and its ingest targets. */
const SEED_CONNECTOR = "conn-pg-lakehouse"
let ingestTargets: { name: string; target: string }[] = []
/** When set, the connector's ingest spec cannot be read (R1-S4). */
let ingestSpecFails = false
let connectorList: { id: string; name: string }[] = []
/** The person signed in (`GET /api/auth/me`). */
const ME = "u-me"
/** What a save answers; a test sets a refusal to see it on the item it names. */
let saveAnswer: { status: number; body: unknown } = { status: 200, body: { id: "pl-1", name: "orders_clean" } }
/** What a preview answers. */
let previewAnswer: { status: number; body: unknown } = {
  status: 200,
  body: { columns: [{ name: "id", type: "Int64" }], rows: [[1], [2]], truncated: false },
}
/**
 * BLD-16 / J6: what `POST /api/pipelines/step-sql` answers — the default is
 * the SQL the API really compiles for `existing()`'s transform step.
 */
let stepSqlAnswer: { status: number; body: unknown } = {
  status: 200,
  body: { sql: "SELECT * FROM `orders_raw` ORDER BY id LIMIT 1 BY id" },
}
/**
 * BLD-16: `bronze/orders_raw`'s schema, when a test needs columns of its
 * own (a column a form's picker must refuse, a column to sum). `null` keeps
 * the shared schema every other test reads.
 */
let ordersRawSchema: { name: string; type: string }[] | null = null

/**
 * The catalog's answer for Silver/Gold inputs (`/api/catalog`), and the
 * schemas keyed by catalog id (`/api/catalog/{id}`). Bronze keeps using the
 * lakehouse listing, so only these two zones need fixtures here.
 */
let catalogAssets: { id: string; name: string; namespace: string }[] = []
let catalogSchemas: Record<string, { name: string; dataType: string }[]> = {}
let catalogRefusals: Record<string, string> = {}
/** BLD-17: what `GET /api/governance/quality` lists. */
let qualityRules: Record<string, unknown>[] = []

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  })
}

/** One Bronze table, the way `/api/lakehouse/tables` answers for it. */
function table(name: string) {
  return {
    namespace: "bronze",
    name,
    formatVersion: { value: 2, measured: true },
    currentSnapshotId: null,
    lastUpdatedAt: null,
    fileCount: { value: 1, measured: true },
    recordCount: { value: 4, measured: true },
    totalBytes: { value: 1024, measured: true },
  }
}

beforeEach(() => {
  sent.length = 0
  pushed.length = 0
  search = ""
  ingestSpecFails = false
  saveAnswer = { status: 200, body: { id: "pl-1", name: "orders_clean" } }
  previewAnswer = {
    status: 200,
    body: { columns: [{ name: "id", type: "Int64" }], rows: [[1], [2]], truncated: false },
  }
  stepSqlAnswer = { status: 200, body: { sql: "SELECT * FROM `orders_raw` ORDER BY id LIMIT 1 BY id" } }
  ordersRawSchema = null
  catalogAssets = []
  catalogSchemas = {}
  catalogRefusals = {}
  qualityRules = []
  ingestTargets = [
    { name: "public.orders", target: "orders" },
    { name: "public.customers", target: "customers" },
  ]
  connectorList = [{ id: SEED_CONNECTOR, name: "Lakehouse OLTP (Postgres)" }]
  global.fetch = mock(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    const method = init?.method ?? "GET"
    let body: Record<string, unknown> = {}
    if (typeof init?.body === "string") body = JSON.parse(init.body)
    sent.push({ method, path: url.split("?")[0] ?? url, body })
    if (url.startsWith("/api/auth/me")) {
      return jsonResponse({ id: ME, name: "Me", email: null, roles: [], permissions: ["pipeline:write"], tenants: [] })
    }
    if (url.includes("/ingest-spec") && ingestSpecFails) {
      return jsonResponse({ error: "connector service unavailable" }, 503)
    }
    if (url.includes("/ingest-spec")) {
      // BLD-7 decision 5: the connector the page already reads through
      // `connectorService` answers with its ingest targets.
      return jsonResponse({
        adapter: "sql",
        ingestMode: "batch",
        dial: {},
        sourceObjects: ingestTargets,
        scheduleCron: null,
        secretRefs: { primary: "env:POSTGRES_PASSWORD", secondary: null },
        nextRunAt: null,
      })
    }
    if (url.startsWith("/api/connectors")) {
      return jsonResponse(connectorList)
    }
    if (url.startsWith("/api/lakehouse/namespaces")) {
      return jsonResponse({
        namespaces: [
          { name: "bronze", tableCount: { value: 2, measured: true } },
          { name: "silver", tableCount: { value: 1, measured: true } },
        ],
      })
    }
    // WEB-8 D8: the source table's own schema, for the column pickers.
    // Only the tables the listing above names have one; anything else is a
    // table this deployment does not have (404), which is the case the
    // free-text fallback covers.
    if (url.startsWith("/api/lakehouse/tables/")) {
      const name = url.split("/api/lakehouse/tables/")[1] ?? ""
      if (name === "bronze/orders_raw" && ordersRawSchema !== null) {
        return jsonResponse({
          schema: ordersRawSchema.map((column, i) => ({ id: i + 1, name: column.name, type: column.type, required: false })),
          partitionSpec: [],
          properties: {},
          snapshots: [],
          stats: {},
        })
      }
      if (!["bronze/orders_raw", "bronze/stock_raw"].includes(name)) {
        return jsonResponse({ error: "table not found" }, 404)
      }
      return jsonResponse({
        schema: [
          { id: 1, name: "id", type: "long", required: true },
          { id: 2, name: "updated_at", type: "timestamp", required: false },
          { id: 3, name: "status", type: "string", required: false },
        ],
        partitionSpec: [],
        properties: {},
        snapshots: [],
        stats: {},
      })
    }
    if (url.startsWith("/api/lakehouse/tables")) {
      return jsonResponse({ tables: [table("stock_raw"), table("orders_raw")] })
    }
    // Silver and Gold (`serving`) tables and their columns come from the
    // catalog, not from Lakekeeper's Iceberg namespaces.
    if (url === "/api/catalog" || url.startsWith("/api/catalog?")) {
      return jsonResponse({ assets: catalogAssets, namespaces: [] })
    }
    if (url.startsWith("/api/catalog/")) {
      const id = decodeURIComponent(url.split("/api/catalog/")[1] ?? "")
      if (catalogRefusals[id]) {
        return jsonResponse({ supported: false, reason: catalogRefusals[id] })
      }
      const schema = catalogSchemas[id]
      if (!schema) return jsonResponse({ error: "asset not found" }, 404)
      return jsonResponse({ id, schema })
    }
    if (url === "/api/governance/quality" && method === "GET") {
      return jsonResponse({ quality: qualityRules })
    }
    if (url.startsWith("/api/pipelines/preview")) {
      return jsonResponse(previewAnswer.body, previewAnswer.status)
    }
    // BLD-16 / J6: the SQL of one form step. Must come before the generic
    // POST /api/pipelines branch, which would swallow the path.
    if (url.startsWith("/api/pipelines/step-sql")) {
      return jsonResponse(stepSqlAnswer.body, stepSqlAnswer.status)
    }
    if (url.startsWith("/api/pipelines") && (method === "POST" || method === "PUT")) {
      return jsonResponse(saveAnswer.body, saveAnswer.status)
    }
    return jsonResponse({})
  }) as unknown as typeof fetch
})

afterEach(() => {
  global.fetch = originalFetch
  cleanup()
})

/** The editor inside the real auth provider, which reads `GET /api/auth/me`. */
function renderEditor(existingPipeline?: PipelineDetail) {
  return render(
    <AuthProvider>
      <PipelineEditor existing={existingPipeline} />
    </AuthProvider>
  )
}

/** A stored authored pipeline made before BLD-1 part 1, as the API returns it now (D3). */
function existing(over: Partial<PipelineDetail> = {}): PipelineDetail {
  return {
    id: "pl-orders-1",
    name: "orders_clean",
    kind: "batch",
    status: "ready",
    owner: "system",
    source: "bronze.orders_raw",
    target: "silver.orders_clean",
    schedule: "manual",
    lastRunAt: null,
    slaOk: null,
    freshnessLagSeconds: { value: null, measured: false },
    engine: "authored",
    description: null,
    graph: null,
    config: [],
    runAs: ME,
    definition: {
      inputs: [{ name: "orders_raw", zone: "bronze", table: "orders_raw" }],
      steps: [{ name: "transformed", kind: "transform", reads: "orders_raw", transforms: ["dedupe(id)"] }],
      sourceZone: "bronze",
      sourceTable: "orders_raw",
      incrementalColumn: "updated_at",
      transforms: ["dedupe(id)"],
      fbicEnabled: false,
      targetZone: "silver",
      targetTable: "orders_clean",
      connectorId: null,
    },
    dependsOn: ["file_ingest_job", "pl-raw-loads-2"],
    ...over,
  } as PipelineDetail
}

/** `existing()` with its first input changed. */
function withInput(input: { name: string; zone: string; table: string }, over: Partial<PipelineDetail> = {}) {
  const base = existing(over)
  const definition = base.definition!
  return {
    ...base,
    definition: {
      ...definition,
      inputs: [input],
      steps: [{ name: "transformed", kind: "transform" as const, reads: input.name, transforms: ["dedupe(id)"] }],
    },
  }
}

const reuploadSwitch = () => screen.queryByRole("switch", { name: /re-uploaded/i })
const saveButton = (name: RegExp) => screen.getByRole("button", { name }) as HTMLButtonElement

/** base-ui's Select commits on the pointer sequence, not on a bare click. */
function pickOption(option: HTMLElement) {
  fireEvent.pointerDown(option, { button: 0, pointerType: "mouse" })
  fireEvent.mouseDown(option, { button: 0 })
  fireEvent.pointerUp(option, { button: 0, pointerType: "mouse" })
  fireEvent.mouseUp(option, { button: 0 })
  fireEvent.click(option)
}

/**
 * BLD-16: chooses an option when another list may still be mounted — the
 * list just opened is the last one in the DOM, and a closed one's options
 * can linger behind base-ui's exit animation.
 */
function chooseLastOption(trigger: HTMLElement, optionName: string | RegExp) {
  fireEvent.click(trigger)
  const options = screen.getAllByRole("option", { name: optionName })
  pickOption(options[options.length - 1])
}

/** Opens one of the editor's tabs. */
async function openTab(name: "Build" | "Schedule and settings" | "Text") {
  const tab = screen.getByRole("tab", { name })
  fireEvent.click(tab)
  await waitFor(() => expect(tab.getAttribute("aria-selected")).toBe("true"))
}

/** Selects an item of the rail by the text it shows. */
function selectRail(label: string | RegExp) {
  const rail = screen.getByRole("navigation", { name: "Pipeline parts" })
  fireEvent.click(within(rail).getByRole("button", { name: label }))
}

/** Selects the output, the one item of the rail's Output group. */
function selectOutput() {
  const group = screen.getByRole("group", { name: "Output" })
  fireEvent.click(within(group).getByRole("button"))
}

/** Saves, once the page allows it, and returns the body sent. */
async function saveAndRead(method: "POST" | "PUT") {
  const button = saveButton(method === "POST" ? /create pipeline/i : /save changes/i)
  await waitFor(() => expect(button.disabled).toBe(false))
  fireEvent.click(button)
  await waitFor(() => expect(sent.some((c) => c.method === method)).toBe(true))
  return sent.find((c) => c.method === method)?.body ?? {}
}

/**
 * Fills a new pipeline with one Bronze input and one form step that dedupes
 * on `id`, picked from the table's own columns (WEB-8 D8), and names the
 * output.
 */
async function fillNewPipeline() {
  fireEvent.change(screen.getByPlaceholderText("orders_curated"), { target: { value: "orders_clean" } })
  fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_raw" } })
  await addDedupeStep()
  selectOutput()
  fireEvent.change(screen.getByPlaceholderText("orders_out"), { target: { value: "orders_clean" } })
}

/** Adds a form step and its one dedupe operation on `id`. */
async function addDedupeStep() {
  fireEvent.click(screen.getByRole("button", { name: "Operations" }))
  fireEvent.click(await screen.findByRole("combobox", { name: "Key column" }))
  pickOption(await screen.findByRole("option", { name: "id" }))
  fireEvent.click(screen.getByRole("button", { name: /add transform/i }))
}

describe("the re-upload switch in the pipeline editor", () => {
  it("is offered, and ON, for a Bronze first input — on a new pipeline and on a stored one", async () => {
    const { unmount } = renderEditor()
    await openTab("Schedule and settings")
    await waitFor(() => expect(reuploadSwitch()).not.toBeNull())
    // A pipeline that was never saved defaults ON: the feature's point.
    expect(reuploadSwitch()?.getAttribute("aria-checked")).toBe("true")
    unmount()

    renderEditor(existing())
    await openTab("Schedule and settings")
    const stored = await screen.findByRole("switch", { name: /re-uploaded/i })
    expect(stored.getAttribute("aria-checked")).toBe("true")
  })

  it("is not offered at all when the first input is not in Bronze", async () => {
    renderEditor(withInput({ name: "orders_clean", zone: "silver", table: "orders_clean" }))
    await screen.findByPlaceholderText("orders_events")
    await openTab("Schedule and settings")
    expect(reuploadSwitch()).toBeNull()
  })

  it("carries every other upstream through a save, and only this one is the switch", async () => {
    renderEditor(existing())
    await openTab("Schedule and settings")
    const stored = await screen.findByRole("switch", { name: /re-uploaded/i })
    expect(stored.getAttribute("aria-checked")).toBe("true")

    const body = await saveAndRead("PUT")
    // `pl-raw-loads-2` is not this switch's business and survives it.
    expect(body.dependsOn).toEqual(["file_ingest_job", "pl-raw-loads-2"])
  })

  it("clears the upload upstream when the switch is turned off, keeping the rest", async () => {
    renderEditor(existing())
    await openTab("Schedule and settings")
    const stored = await screen.findByRole("switch", { name: /re-uploaded/i })
    fireEvent.click(stored)
    expect(stored.getAttribute("aria-checked")).toBe("false")

    const body = await saveAndRead("PUT")
    expect(body.dependsOn).toEqual(["pl-raw-loads-2"])
  })

  it("adds the upload upstream on create, and sends no other upstream", async () => {
    renderEditor()
    await fillNewPipeline()

    const body = await saveAndRead("POST")
    expect(body.dependsOn).toEqual(["file_ingest_job"])
  })
})

describe("table suggestions in the pipeline editor", () => {
  it("offers the zone's real table names and still accepts a typed one", async () => {
    renderEditor()
    const input = await screen.findByPlaceholderText("orders_events")
    // The suggestions come from `/api/lakehouse/tables` for the input's
    // zone, once the zone is one the lakehouse client lists.
    // The console's own list (`UX-7`), not the browser's `datalist`: it opens
    // under the field once the names have loaded.
    await waitFor(() => {
      fireEvent.keyDown(input, { key: "ArrowDown" })
      expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual(["orders_raw", "stock_raw"])
    })
    expect(document.querySelector("datalist")).toBeNull()
    fireEvent.keyDown(input, { key: "Escape" })

    // Typing is still allowed: the list filters, it never narrows.
    fireEvent.change(input, { target: { value: "typed_by_hand" } })
    expect((input as HTMLInputElement).value).toBe("typed_by_hand")
  })
})

// Zones are the product's medallion layers, not Lakekeeper's namespaces, and
// an input's columns are its own schema: Iceberg for Bronze, the catalog for
// Silver and Gold (`serving`).
describe("the zone and column pickers in the pipeline editor", () => {
  it("offers Bronze, Silver and Gold (serving) as an input zone, never `default`", async () => {
    renderEditor()
    const trigger = await screen.findByRole("combobox", { name: "Zone" })
    await waitFor(() => expect(trigger.textContent).toContain("Bronze"))
    fireEvent.click(trigger)
    // `within` the popup: only the open list's own options are read.
    const options = within(await screen.findByRole("listbox")).getAllByRole("option")
    expect(options.map((o) => o.textContent)).toEqual(["Bronze", "Silver", "Gold"])
    expect(options.some((o) => /default/i.test(o.textContent ?? ""))).toBe(false)
  })

  it("saves the exact stored value behind each input zone label", async () => {
    renderEditor()
    await fillNewPipeline()
    selectRail(/^orders_raw/)
    chooseLastOption(screen.getByRole("combobox", { name: "Zone" }), "Gold")
    const body = await saveAndRead("POST")
    expect(body.inputs).toEqual([{ name: "orders_raw", zone: "serving", table: "orders_raw" }])
  })

  it("offers only Silver and Gold as the output zone, never Bronze or `default`", async () => {
    renderEditor(existing())
    selectOutput()
    const trigger = screen.getByRole("combobox", { name: "Output zone" })
    await waitFor(() => expect(trigger.textContent).toContain("Silver"))
    fireEvent.click(trigger)
    const options = within(await screen.findByRole("listbox")).getAllByRole("option")
    expect(options.map((o) => o.textContent)).toEqual(["Silver", "Gold"])
    expect(options.some((o) => /bronze|default/i.test(o.textContent ?? ""))).toBe(false)
    pickOption(options[1])
    const body = await saveAndRead("PUT")
    expect(body.targetZone).toBe("serving")
  })

  it("loads a Silver input's table suggestions and column schema from the catalog", async () => {
    catalogAssets = [
      { id: "silver.orders_clean", name: "orders_clean", namespace: "silver" },
      { id: "serving.mart_customer", name: "mart_customer", namespace: "serving" },
    ]
    catalogSchemas["silver.orders_clean"] = [
      { name: "id", dataType: "Int64" },
      { name: "status", dataType: "String" },
    ]
    renderEditor()
    chooseLastOption(screen.getByRole("combobox", { name: "Zone" }), "Silver")
    const input = screen.getByPlaceholderText("orders_events") as HTMLInputElement
    // Only the chosen namespace's tables are suggested, from `/api/catalog`:
    // the console's own list (`UX-7`), not the browser's `datalist`.
    await waitFor(() => {
      fireEvent.keyDown(input, { key: "ArrowDown" })
      expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual(["orders_clean"])
    })
    expect(document.querySelector("datalist")).toBeNull()
    fireEvent.keyDown(input, { key: "Escape" })
    expect(sent.some((c) => c.path === "/api/catalog")).toBe(true)
    // Base UI puts the field back to the value it closed on once Escape has
    // settled; let that land before typing, or the typed name is overwritten.
    await act(async () => {})
    fireEvent.change(input, { target: { value: "orders_clean" } })
    const list = await screen.findByRole("list", { name: "Columns of this table" })
    expect(within(list).getAllByRole("listitem").map((item) => item.textContent)).toEqual([
      "id Int64",
      "status String",
    ])
    expect(sent.some((c) => c.path === "/api/catalog/silver.orders_clean")).toBe(true)
  })

  it("loads a Gold (serving) input's columns from the catalog, for step pickers too", async () => {
    catalogAssets = [{ id: "serving.mart_customer", name: "mart_customer", namespace: "serving" }]
    catalogSchemas["serving.mart_customer"] = [{ name: "customer_id", dataType: "UInt64" }]
    renderEditor()
    chooseLastOption(screen.getByRole("combobox", { name: "Zone" }), "Gold")
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "mart_customer" } })
    const list = await screen.findByRole("list", { name: "Columns of this table" })
    expect(within(list).getAllByRole("listitem").map((item) => item.textContent)).toEqual(["customer_id UInt64"])
    // A step reading this input picks from the same catalog columns.
    fireEvent.click(screen.getByRole("button", { name: "Operations" }))
    const column = await screen.findByRole("combobox", { name: "Key column" })
    fireEvent.click(column)
    expect(within(await screen.findByRole("listbox")).getAllByRole("option").map((o) => o.textContent)).toEqual([
      "customer_id",
    ])
    expect(sent.some((c) => c.path === "/api/catalog/serving.mart_customer")).toBe(true)
  })

  it("keeps a legacy input zone selectable and marked, and saves it unchanged", async () => {
    renderEditor(withInput({ name: "orders", zone: "gold", table: "mart_x" }))
    const trigger = screen.getByRole("combobox", { name: "Zone" })
    await waitFor(() => expect(trigger.textContent).toContain("gold (legacy zone, not offered here)"))
    fireEvent.click(trigger)
    expect(within(await screen.findByRole("listbox")).getAllByRole("option").map((o) => o.textContent)).toEqual([
      "Bronze",
      "Silver",
      "Gold",
      "gold (legacy zone, not offered here)",
    ])
    const body = await saveAndRead("PUT")
    expect(body.inputs).toEqual([{ name: "orders", zone: "gold", table: "mart_x" }])
  })

  it("keeps a legacy output zone on edit instead of blanking it", async () => {
    const base = existing()
    renderEditor({ ...base, definition: { ...base.definition!, targetZone: "lake" } })
    selectOutput()
    const trigger = screen.getByRole("combobox", { name: "Output zone" })
    await waitFor(() => expect(trigger.textContent).toContain("lake (legacy zone, not offered here)"))
    fireEvent.click(trigger)
    expect(within(await screen.findByRole("listbox")).getAllByRole("option").map((o) => o.textContent)).toEqual([
      "Silver",
      "Gold",
      "lake (legacy zone, not offered here)",
    ])
    const body = await saveAndRead("PUT")
    expect(body.targetZone).toBe("lake")
  })

  it("opens a legacy gold target as serving, the table it actually writes (BLD-33)", async () => {
    const base = existing()
    renderEditor({ ...base, definition: { ...base.definition!, targetZone: "gold" } })
    selectOutput()
    const trigger = screen.getByRole("combobox", { name: "Output zone" })
    await waitFor(() => expect(trigger.textContent).toContain("Gold"))
    expect(trigger.textContent).not.toContain("legacy zone")
    const body = await saveAndRead("PUT")
    expect(body.targetZone).toBe("serving")
  })

  it("takes the columns, with their types, from the input table's schema once the table exists", async () => {
    renderEditor()
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_raw" } })
    // The input pane lists the columns and their types; the line that stood
    // in for them is gone.
    const list = await screen.findByRole("list", { name: "Columns of this table" })
    expect(within(list).getAllByRole("listitem").map((item) => item.textContent)).toEqual([
      "id Int64",
      "updated_at DateTime",
      "status String",
    ])
    expect(screen.queryByText("Columns could not be loaded for this table. Type column names in the step fields instead.")).toBeNull()
    // A form step reading the input picks from those columns, not free text.
    fireEvent.click(screen.getByRole("button", { name: "Operations" }))
    const column = await screen.findByRole("combobox", { name: "Key column" })
    fireEvent.click(column)
    expect(within(await screen.findByRole("listbox")).getAllByRole("option").map((o) => o.textContent)).toEqual([
      "id",
      "updated_at",
      "status",
    ])
  })

  it("keeps the fields free text, and says the columns could not be loaded, while the table does not exist", async () => {
    renderEditor()
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "no_such_table" } })
    // The detail read answers 404: the columns are unknown, so the page says
    // the honest state instead of claiming the table does not exist when it
    // was chosen, and a step's field stays free text.
    const note = "Columns could not be loaded for this table. Type column names in the step fields instead."
    await waitFor(() => expect(screen.getByText(note)).toBeTruthy())
    expect(screen.queryByText("Columns appear here once the table exists")).toBeNull()
    fireEvent.click(screen.getByRole("button", { name: "Operations" }))
    await waitFor(() => expect(screen.getByRole("textbox", { name: "Key column" })).toBeTruthy())
    expect(screen.getByText(note)).toBeTruthy()
    expect(screen.queryByText("Columns appear here once the table exists")).toBeNull()
  })

  it("says a chosen table's columns could not be loaded, not that the table does not exist", async () => {
    catalogAssets = [{ id: "silver.orders_clean", name: "orders_clean", namespace: "silver" }]
    // The table is in the picker (the catalog lists it), but its schema read
    // answers 404: the columns are unknown, and the honest sentence is shown.
    renderEditor()
    chooseLastOption(screen.getByRole("combobox", { name: "Zone" }), "Silver")
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_clean" } })
    const note = "Columns could not be loaded for this table. Type column names in the step fields instead."
    await waitFor(() => expect(screen.getByText(note)).toBeTruthy())
    expect(screen.queryByText("Columns appear here once the table exists")).toBeNull()
    fireEvent.click(screen.getByRole("button", { name: "Operations" }))
    await waitFor(() => expect(screen.getByRole("textbox", { name: "Key column" })).toBeTruthy())
    expect(screen.getByText(note)).toBeTruthy()
    expect(screen.queryByText("Columns appear here once the table exists")).toBeNull()
  })
})

describe("the connector page's Create pipeline entry (BLD-7)", () => {
  const connectorSwitch = () => screen.queryByRole("switch", { name: /connector loads the table/i })
  const fixedZone = () => screen.getByRole("textbox", { name: /^zone, fixed/i }) as HTMLInputElement
  const tablePicker = () => screen.getByRole("combobox", { name: /^table/i })

  beforeEach(() => {
    search = `connectorId=${SEED_CONNECTOR}`
  })

  it("fixes the zone to bronze, offers only that connector's tables, and switches the trigger to its load", async () => {
    renderEditor()

    // Zone: shown, not editable (decision 5).
    await waitFor(() => expect(fixedZone().value).toBe("bronze"))
    expect(fixedZone().disabled).toBe(true)
    expect(fixedZone().readOnly).toBe(true)

    // Table: exactly the connector's ingest targets. The prompt is the
    // placeholder (WEB-9 D2), so the list holds the two tables.
    await waitFor(() => expect(tablePicker().textContent).toContain("Choose one of the connector's tables"))
    await act(async () => {})
    fireEvent.click(tablePicker())
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual(["customers", "orders"])

    // Trigger: the connector's load, ON by default; the upload switch
    // belongs to a table this pipeline uploads, not to a connector's.
    await openTab("Schedule and settings")
    expect(connectorSwitch()?.getAttribute("aria-checked")).toBe("true")
    expect(reuploadSwitch()).toBeNull()
  })

  it("sends the chosen table as the input and the connector's load as the pipeline's upstream", async () => {
    renderEditor()
    fireEvent.change(screen.getByPlaceholderText("orders_curated"), { target: { value: "northwind_orders_clean" } })
    await waitFor(() => expect(tablePicker()).toBeTruthy())
    await act(async () => {})
    chooseOption(tablePicker(), "orders")

    // The connector's table does not exist in the lakehouse listing here,
    // so the key column is typed.
    fireEvent.click(screen.getByRole("button", { name: "Operations" }))
    fireEvent.change(await screen.findByPlaceholderText("order_id"), { target: { value: "id" } })
    fireEvent.click(screen.getByRole("button", { name: /add transform/i }))
    selectOutput()
    fireEvent.change(screen.getByPlaceholderText("orders_out"), { target: { value: "northwind_orders" } })

    const body = await saveAndRead("POST")
    expect(body.inputs).toEqual([{ name: "orders", zone: "bronze", table: "orders" }])
    expect(body.connectorId).toBe(SEED_CONNECTOR)
    // Decision 4: the pipeline runs after that table's load, and the upload
    // job is not part of a connector-fed pipeline.
    expect(body.dependsOn).toEqual(["ingest_job"])
  })

  it("says to run the ingest first, and links to the Ingest tab, when the connector has loaded nothing", async () => {
    ingestTargets = []
    renderEditor()
    expect(await screen.findByText(/has not loaded any table yet/)).not.toBeNull()
    const link = screen.getByRole("link", { name: /open its ingest tab/i })
    expect(link.getAttribute("href")).toBe(`/connectors/${SEED_CONNECTOR}?tab=ingest`)
    // No picker to choose from, so the pipeline cannot be saved.
    expect(screen.queryByRole("combobox", { name: /^table/i })).toBeNull()
    expect(saveButton(/create pipeline/i).disabled).toBe(true)
  })

  it("keeps the plain form when there is no connector in the URL", async () => {
    search = ""
    renderEditor()
    // The zone is the ordinary picker, and the connector-load switch is not
    // offered on a pipeline that has no connector.
    await waitFor(() => expect(screen.getByRole("combobox", { name: "Zone" })).toBeTruthy())
    expect(screen.queryByRole("textbox", { name: /^zone, fixed/i })).toBeNull()
    await openTab("Schedule and settings")
    await waitFor(() => expect(reuploadSwitch()).not.toBeNull())
    expect(connectorSwitch()).toBeNull()
  })
})

describe("changing a pipeline's connector on the edit form (BLD-9)", () => {
  const connectorPicker = () => screen.getByRole("combobox", { name: "Connector" })
  const fixedZone = () => screen.queryByRole("textbox", { name: /^zone, fixed/i }) as HTMLInputElement | null

  it("offers every connector and No connector, and sends null when the connector is cleared", async () => {
    // The connector's own table, as `BLD-7` requires.
    const stored = withInput(
      { name: "orders", zone: "bronze", table: "orders" },
      { dependsOn: ["ingest_job", "pl-raw-loads-2"] }
    )
    stored.definition = { ...stored.definition, connectorId: SEED_CONNECTOR }
    renderEditor(stored)

    // With a connector the zone is fixed to bronze (decision 5).
    await waitFor(() => expect(fixedZone()?.value).toBe("bronze"))
    expect(fixedZone()?.disabled).toBe(true)

    await openTab("Schedule and settings")
    await waitFor(() => expect(connectorPicker().textContent).toContain("Lakehouse OLTP (Postgres)"))
    // WEB-9 D2: "No connector" is a real choice, so it stays an option.
    chooseOption(connectorPicker(), "No connector (read a ClickHouse table directly)")
    fireEvent.click(connectorPicker())
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual([
      "No connector (read a ClickHouse table directly)",
      "Lakehouse OLTP (Postgres)",
    ])
    // "No connector" is a real choice: the zone becomes editable again — a
    // picker over the lakehouse's namespaces (WEB-8 D8).
    await openTab("Build")
    await waitFor(() => expect(screen.getByRole("combobox", { name: "Zone" })).toBeTruthy())

    const body = await saveAndRead("PUT")
    expect(body.connectorId).toBeNull()
    // Clearing the connector does not rewrite the rest of the chain: the form
    // owns one upstream at a time, and `ingest_job` is still accepted on a
    // Bronze first input.
    expect(body.dependsOn).toEqual(["ingest_job", "pl-raw-loads-2"])
  })

  // BLD-1 part 1 S3 review R1-S4: an unread connector table list is not a
  // change; the stored input stays, unflagged, and D17a is not said.
  it("keeps the stored input, flags nothing and counts no change while the connector's tables cannot be read", async () => {
    ingestSpecFails = true
    const stored = withInput(
      { name: "orders", zone: "bronze", table: "orders" },
      { dependsOn: ["ingest_job"], runAs: "u-author", runAsName: "Author" }
    )
    stored.definition = { ...stored.definition, connectorId: SEED_CONNECTOR }
    renderEditor(stored)

    expect(await screen.findByText(/Could not read this connector/)).toBeTruthy()
    await waitFor(() => expect(sent.some((c) => c.path === "/api/auth/me")).toBe(true))
    await act(async () => {})
    const item = within(screen.getByRole("group", { name: /^Inputs/ })).getByRole("button", { name: /orders/ })
    expect(item.textContent).toContain("bronze.orders")
    expect(item.textContent).not.toContain("needs attention")
    expect(screen.queryByText("This pipeline will read as you from now on.")).toBeNull()
  })

  it("sets the connector picked in the edit form", async () => {
    // A Bronze input whose table the connector loads, so the API will accept
    // the pair.
    const stored = withInput({ name: "orders", zone: "bronze", table: "orders" }, { dependsOn: ["file_ingest_job"] })
    renderEditor(stored)

    await openTab("Schedule and settings")
    await waitFor(() =>
      expect(connectorPicker().textContent).toContain("No connector (read a ClickHouse table directly)")
    )
    chooseOption(connectorPicker(), "Lakehouse OLTP (Postgres)")
    // The input switches to the connector's shape as soon as it is picked:
    // zone fixed, table from the connector's own targets.
    await openTab("Build")
    await waitFor(() => expect(fixedZone()?.value).toBe("bronze"))
    expect(fixedZone()?.disabled).toBe(true)
    await waitFor(() => expect(screen.getByRole("combobox", { name: /^table/i }).textContent).toContain("orders"))

    const body = await saveAndRead("PUT")
    expect(body.connectorId).toBe(SEED_CONNECTOR)
    expect(body.inputs).toEqual([{ name: "orders", zone: "bronze", table: "orders" }])
  })
})

// BLD-10: a pipeline with no step is a plain copy chosen on purpose rather
// than a side effect, and FBIC is sent as nothing runs it.
describe("FBIC and the plain copy in the pipeline editor (BLD-10)", () => {
  const plainCopySwitch = () => screen.getByRole("switch", { name: /copy the input as it is/i })

  /** Fills the name, the input and the output; no step. */
  async function fillWithoutStep() {
    fireEvent.change(screen.getByPlaceholderText("orders_curated"), { target: { value: "orders_clean" } })
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_raw" } })
    selectOutput()
    fireEvent.change(screen.getByPlaceholderText("orders_out"), { target: { value: "orders_clean" } })
    await waitFor(() => expect(plainCopySwitch()).toBeTruthy())
  }

  it("keeps Create disabled on a pipeline with no step until the plain copy is switched on", async () => {
    renderEditor()
    await fillWithoutStep()

    const create = saveButton(/create pipeline/i)
    expect(create.disabled).toBe(true)
    // The pane says it, tied to the switch (R1-S10); the rail carries its own copy.
    const sentence = within(screen.getByRole("region", { name: "Output" })).getByText(
      "Add a step, or choose to copy the input as it is."
    )
    expect(plainCopySwitch().getAttribute("aria-describedby")).toBe(sentence.id)

    fireEvent.click(plainCopySwitch())
    await waitFor(() => expect(create.disabled).toBe(false))
  })

  it("switches the plain copy off and disables it when a step is added", async () => {
    renderEditor()
    await fillWithoutStep()

    fireEvent.click(plainCopySwitch())
    await waitFor(() => expect(plainCopySwitch().getAttribute("aria-checked")).toBe("true"))

    fireEvent.click(screen.getByRole("button", { name: "Operations" }))
    selectOutput()
    await waitFor(() => expect(plainCopySwitch().getAttribute("aria-checked")).toBe("false"))
    expect(plainCopySwitch().getAttribute("aria-disabled")).toBe("true")
  })

  // BLD-1 part 1 S3 review R1-B3: what the old Review step asserted, with the
  // plain copy switched on and then off. The line must not be said for a copy
  // nobody chose.
  it("says the output is a copy of the input only while the plain copy is switched on", async () => {
    renderEditor()
    await fillWithoutStep()
    const copyLine = () => screen.queryByText("No steps: the output is a copy of the input.")
    expect(copyLine()).toBeNull()

    fireEvent.click(plainCopySwitch())
    await waitFor(() => expect(copyLine()).not.toBeNull())
    expect(screen.getByText("A copy of orders_raw, unchanged.")).toBeTruthy()

    fireEvent.click(plainCopySwitch())
    await waitFor(() => expect(copyLine()).toBeNull())
    expect(screen.queryByText("A copy of orders_raw, unchanged.")).toBeNull()
  })

  it("sends fbicEnabled false on a create, because nothing runs it", async () => {
    renderEditor()
    await fillWithoutStep()
    fireEvent.click(plainCopySwitch())

    const body = await saveAndRead("POST")
    expect(body.fbicEnabled).toBe(false)
  })

  it("sends a stored fbicEnabled true back on an edit, unchanged", async () => {
    const stored = existing()
    stored.definition = { ...stored.definition!, fbicEnabled: true }
    renderEditor(stored)

    const body = await saveAndRead("PUT")
    expect(body.fbicEnabled).toBe(true)
  })
})

// BLD-1 part 1 S3-T5: what the editor adds over the wizard.
describe("the pipeline editor of inputs and steps (BLD-1 part 1)", () => {
  /** A stored pipeline of two inputs, a form step and a SQL step (plan D1). */
  function twoSteps(over: Partial<PipelineDetail> = {}): PipelineDetail {
    const base = existing(over)
    return {
      ...base,
      definition: {
        ...base.definition!,
        inputs: [
          { name: "orders_raw", zone: "bronze", table: "orders_raw" },
          { name: "stock", zone: "bronze", table: "stock_raw" },
        ],
        steps: [
          { name: "paid", kind: "transform", reads: "orders_raw", transforms: ["filter(status = 'paid')"] },
          { name: "by_stock", kind: "sql", sql: "SELECT * FROM paid JOIN stock ON paid.id = stock.id" },
        ],
      },
    }
  }

  /** Waits until the session is known, so a check of who reads as whom is not made against an unknown user. */
  async function signedIn() {
    await waitFor(() => expect(sent.some((c) => c.path === "/api/auth/me")).toBe(true))
    await act(async () => {})
  }

  it("opens a pipeline made before this change as one input and one form step (BLD-1-AC9)", async () => {
    renderEditor(existing())
    const inputs = screen.getByRole("group", { name: /^Inputs/ })
    expect(within(inputs).getAllByRole("button", { name: /orders_raw/ })).toHaveLength(1)
    const steps = screen.getByRole("group", { name: /^Steps/ })
    expect(within(steps).getByRole("button", { name: /1\. transformed/ })).toBeTruthy()

    selectRail(/1\. transformed/)
    expect(await screen.findByText("Step 1 · Operations")).toBeTruthy()
    expect(screen.getByRole("combobox", { name: "Reads" }).textContent).toContain("orders_raw")
    expect(within(screen.getByRole("list", { name: "Operations of this step" })).getByText("dedupe(id)")).toBeTruthy()
  })

  it("does not offer a sixth input (decision 4)", async () => {
    renderEditor()
    for (let n = 0; n < 4; n += 1) fireEvent.click(screen.getByRole("button", { name: "Add input" }))
    expect(screen.getByRole("group", { name: "Inputs · 5 of 5" })).toBeTruthy()
    expect(screen.queryByRole("button", { name: "Add input" })).toBeNull()
  })

  it("completes a SQL step with the inputs and the earlier steps", async () => {
    renderEditor(existing())
    fireEvent.click(screen.getByRole("button", { name: /^SQL$/ }))
    expect(await screen.findByText("Step 2 · SQL")).toBeTruthy()
    const content = await waitFor(() => {
      const found = document.querySelector(".cm-content")
      if (!found) throw new Error("no editor yet")
      return found as HTMLElement
    })
    const view = EditorView.findFromDOM(content)
    if (!view) throw new Error("no editor view")
    const text = "SELECT * FROM "
    act(() => {
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: text }, selection: { anchor: text.length } })
    })
    startCompletion(view)
    // The editor waits a moment before it asks its sources.
    await new Promise((resolve) => setTimeout(resolve, 250))
    const labels = currentCompletions(view.state).map((completion) => completion.label)
    expect(labels).toContain("orders_raw")
    expect(labels).toContain("transformed")
    // A step does not read itself.
    expect(labels).not.toContain("step_2")
  })

  it("selects the step a 422 names, and shows the message in its pane with 1-based labels (D7, BLD-34)", async () => {
    const wire = "steps[1]: you may not read a table this step reads"
    const message = "Step 2: you may not read a table this step reads"
    saveAnswer = { status: 422, body: { error: wire } }
    renderEditor(twoSteps())
    // The first input is selected when the page opens.
    expect(await screen.findByText("Input 1")).toBeTruthy()

    fireEvent.click(saveButton(/save changes/i))

    expect(await screen.findByText("Step 2 · SQL")).toBeTruthy()
    const alert = screen.getByRole("alert")
    expect(alert.textContent).toBe(message)
    // The wire prefix is only rewritten for display; targeting still selects
    // the item it names, and the rail carries the same 1-based sentence.
    const item = screen.getByRole("button", { name: /2\. by_stock/ })
    expect(item.getAttribute("aria-current")).toBe("true")
    expect(document.getElementById(item.getAttribute("aria-describedby") ?? "")?.textContent).toBe(message)
  })

  it("shows a first-step refusal as Step 1 and selects that step (BLD-34)", async () => {
    saveAnswer = { status: 422, body: { error: "steps[0]: you may not read a table this step reads" } }
    renderEditor(twoSteps())
    fireEvent.click(saveButton(/save changes/i))

    expect(await screen.findByText("Step 1 · Operations")).toBeTruthy()
    expect(screen.getByRole("alert").textContent).toBe("Step 1: you may not read a table this step reads")
    expect(screen.getByRole("button", { name: /1\. paid/ }).getAttribute("aria-current")).toBe("true")
  })

  it("shows a second-input refusal as Input 2 and selects that input (BLD-34)", async () => {
    saveAnswer = { status: 422, body: { error: "inputs[1]: you may not read this table" } }
    renderEditor(twoSteps())
    fireEvent.click(saveButton(/save changes/i))

    expect(await screen.findByText("Input 2")).toBeTruthy()
    expect(screen.getByRole("alert").textContent).toBe("Input 2: you may not read this table")
    expect(screen.getByRole("button", { name: /^stock/ }).getAttribute("aria-current")).toBe("true")
  })

  it("clears a stale refusal when the definition changes, without another submit (BLD-34)", async () => {
    saveAnswer = { status: 422, body: { error: "steps[0]: this transform is not in the supported grammar" } }
    const stored = existing()
    stored.definition = {
      ...stored.definition!,
      steps: [{ name: "copy", kind: "sql", sql: "SELECT * FROM orders_raw" }],
    }
    renderEditor(stored)
    await waitFor(() => expect(sent.some((c) => c.path === "/api/lakehouse/tables/bronze/orders_raw")).toBe(true))
    fireEvent.click(saveButton(/save changes/i))
    expect(await screen.findByRole("alert")).toBeTruthy()
    expect(screen.getByRole("alert").textContent).toBe("Step 1: this transform is not in the supported grammar")

    // Changing the SQL the refusal was about clears the stale sentence.
    const content = await waitFor(() => {
      const found = document.querySelector(".cm-content")
      if (!found) throw new Error("no editor yet")
      return found as HTMLElement
    })
    const view = EditorView.findFromDOM(content)
    if (!view) throw new Error("no editor view")
    act(() => {
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: "SELECT 1" } })
    })
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull())
  })

  it("formats the create-failure toast description with 1-based labels (BLD-34)", async () => {
    saveAnswer = {
      status: 422,
      body: { error: "inputs[0]: Table not found or not available to your organisation: bronze.orders" },
    }
    const errorToast = spyOn(toast, "error").mockImplementation(() => 1)
    try {
      renderEditor()
      await fillNewPipeline()
      const create = saveButton(/create pipeline/i)
      await waitFor(() => expect(create.disabled).toBe(false))
      fireEvent.click(create)

      await waitFor(() => expect(errorToast).toHaveBeenCalled())
      expect(errorToast.mock.calls[0]?.[0]).toBe("Failed to create pipeline")
      const description = (errorToast.mock.calls[0]?.[1] as { description?: string } | undefined)?.description
      expect(description).toBe(
        "Input 1: Table not found or not available to your organisation: bronze.orders Check the input before sending it again."
      )
      expect((await screen.findByRole("alert")).textContent).toBe(
        "Input 1: Table not found or not available to your organisation: bronze.orders"
      )
    } finally {
      errorToast.mockRestore()
    }
  })

  it("previews the selected input, and marks the preview stale after an edit", async () => {
    renderEditor(existing())
    fireEvent.click(screen.getByRole("button", { name: "Preview" }))
    expect(await screen.findByText("First 2 rows.")).toBeTruthy()
    const call = sent.find((c) => c.path === "/api/pipelines/preview")
    expect(call?.body).toEqual({
      inputs: [{ name: "orders_raw", zone: "bronze", table: "orders_raw" }],
      steps: [],
      upTo: "orders_raw",
    })
    expect(screen.queryByText("Stale: the definition changed since this preview ran.")).toBeNull()

    fireEvent.change(screen.getByLabelText("Name in this pipeline"), { target: { value: "orders" } })
    expect(await screen.findByText("Stale: the definition changed since this preview ran.")).toBeTruthy()
  })

  it("shows the preview's refusal where the preview is, with 1-based labels", async () => {
    previewAnswer = { status: 400, body: { error: "inputs[0]: a zone and a table must be plain names" } }
    renderEditor(existing())
    fireEvent.click(screen.getByRole("button", { name: "Preview" }))
    expect((await screen.findByRole("alert")).textContent).toBe("Input 1: a zone and a table must be plain names")
  })

  // BLD-1-AC11, WEB-11: the shared refusal sentence, and no item selected
  // for it, because it names none.
  it("shows the shared sentence when the person may not preview", async () => {
    previewAnswer = { status: 403, body: { error: "permission_denied: pipeline:write" } }
    renderEditor(existing())
    fireEvent.click(screen.getByRole("button", { name: "Preview" }))
    expect((await screen.findByRole("alert")).textContent).toBe(
      "You don't have access. This needs the pipeline:write permission."
    )
  })

  it("creates with inputs, steps and kind batch, and none of the fields of before (D3, decision 18)", async () => {
    renderEditor()
    await fillNewPipeline()

    const body = await saveAndRead("POST")
    expect(body.kind).toBe("batch")
    expect(body.inputs).toEqual([{ name: "orders_raw", zone: "bronze", table: "orders_raw" }])
    expect(body.steps).toEqual([{ name: "step_1", kind: "transform", reads: "orders_raw", transforms: ["dedupe(id)"] }])
    for (const old of ["sourceZone", "sourceTable", "transforms", "incrementalColumn"]) {
      expect(Object.keys(body)).not.toContain(old)
    }
  })

  // BLD-1 part 1 S3 review R1-B1: the API overwrites the column with what it
  // is given, so an edit sends the stored value back; the field is off the
  // page (decision 18), not out of the row.
  it("sends the stored kind and incremental column back on an edit, unchanged (decision 18)", async () => {
    renderEditor(existing({ kind: "incremental" }))

    const body = await saveAndRead("PUT")
    expect(body.kind).toBe("incremental")
    expect(body.incrementalColumn).toBe("updated_at")
    expect(body.inputs).toEqual([{ name: "orders_raw", zone: "bronze", table: "orders_raw" }])
    expect(body.steps).toEqual([{ name: "transformed", kind: "transform", reads: "orders_raw", transforms: ["dedupe(id)"] }])
    for (const old of ["sourceZone", "sourceTable", "transforms"]) {
      expect(Object.keys(body)).not.toContain(old)
    }
  })

  it("says before saving that the pipeline will read as you, when its steps change and it reads as someone else (D17a)", async () => {
    renderEditor(existing({ runAs: "u-author", runAsName: "Author" }))
    await signedIn()
    // A change to the schedule only does not move the reader (D10).
    await openTab("Schedule and settings")
    fireEvent.click(screen.getByRole("radio", { name: "Hourly" }))
    expect(screen.queryByText("This pipeline will read as you from now on.")).toBeNull()

    await openTab("Build")
    fireEvent.click(screen.getByRole("button", { name: /^SQL$/ }))
    expect(await screen.findByText("This pipeline will read as you from now on.")).toBeTruthy()
  })

  it("does not say so when the pipeline already reads as you", async () => {
    renderEditor(existing({ runAs: ME }))
    await signedIn()
    fireEvent.click(screen.getByRole("button", { name: /^SQL$/ }))
    expect(await screen.findByText("Step 2 · SQL")).toBeTruthy()
    expect(screen.queryByText("This pipeline will read as you from now on.")).toBeNull()
  })

  it("says the preview is what you may see when the pipeline reads as someone else (decision 13)", async () => {
    renderEditor(existing({ runAs: "u-author", runAsName: "Author" }))
    await signedIn()
    expect(
      await screen.findByText(/The pipeline reads as Author, so what it writes can differ\./)
    ).toBeTruthy()
  })

  // BLD-1 part 1 S3 review R1-S2: shown, not editable, saved back as stored.
  it("shows a step of a kind it does not know, and saves it back exactly as stored", async () => {
    const join = { name: "joined", kind: "join", left: "orders_raw", on: [["id", "id"]] }
    const stored = existing()
    stored.definition = { ...stored.definition!, steps: [join] }
    renderEditor(stored)

    selectRail(/1\. joined/)
    expect(await screen.findByText("Step 1 · join")).toBeTruthy()
    expect(screen.getByText(/cannot edit yet/)).toBeTruthy()
    expect(screen.queryByLabelText("Name in this pipeline")).toBeNull()

    const body = await saveAndRead("PUT")
    expect(body.steps).toEqual([join])
  })

  // BLD-1 part 1 S3 review R1-S1: a table change does not rename an input a
  // SQL step reads by name, and a name the SQL reads that is not an input is
  // said on the step.
  it("keeps an input's name under a SQL step when its table changes, and says when the SQL names no input", async () => {
    const stored = existing()
    stored.definition = {
      ...stored.definition!,
      steps: [{ name: "copy", kind: "sql", sql: "SELECT * FROM orders_raw" }],
    }
    renderEditor(stored)
    fireEvent.change(await screen.findByPlaceholderText("orders_events"), { target: { value: "stock_raw" } })
    expect((screen.getByLabelText("Name in this pipeline") as HTMLInputElement).value).toBe("orders_raw")

    fireEvent.change(screen.getByLabelText("Name in this pipeline"), { target: { value: "stock" } })
    selectRail(/1\. copy/)
    expect(
      await screen.findByText("This step reads orders_raw, which is not an input or an earlier step.")
    ).toBeTruthy()
  })

  // BLD-1 part 1 S3 review R1-S6, QA LH-WEB-13-01 (WEB-20) finding 2: each
  // input's columns are read on their own, and a name being typed is read once
  // it rests instead of once per keystroke — the old read asked the API for
  // `bronze/stock_ra`, `bronze/stock_r`, … and got a 404 for each one.
  it("reads one input's columns again only when that input's table changes, once the typing stops", async () => {
    renderEditor(twoSteps())
    const reads = (path: string) => sent.filter((c) => c.method === "GET" && c.path === path).length
    await waitFor(() => expect(reads("/api/lakehouse/tables/bronze/orders_raw")).toBe(1))
    selectRail(/^stock/)
    const table = await screen.findByDisplayValue("stock_raw")
    for (const typed of ["stock_ra", "stock_r", "stock_rx"]) fireEvent.change(table, { target: { value: typed } })
    // The name it stopped on is the one read, and it is read once.
    await waitFor(() => expect(reads("/api/lakehouse/tables/bronze/stock_rx")).toBe(1))
    // No read for a name that was only a prefix on the way there.
    expect(reads("/api/lakehouse/tables/bronze/stock_ra")).toBe(0)
    expect(reads("/api/lakehouse/tables/bronze/stock_r")).toBe(0)
    expect(reads("/api/lakehouse/tables/bronze/orders_raw")).toBe(1)
  })

  // BLD-1 part 1 S3 review R1-S5: the path in a preview's refusal is read
  // through the body that was sent, and an old refusal goes stale.
  it("leads from a preview's refusal to the item it names, and marks an old refusal stale", async () => {
    previewAnswer = { status: 422, body: { error: "inputs[1]: you may not read this table" } }
    renderEditor(twoSteps())
    selectRail(/2\. by_stock/)
    fireEvent.click(await screen.findByRole("button", { name: "Preview" }))
    expect((await screen.findByRole("alert")).textContent).toBe("Input 2: you may not read this table")
    const call = sent.find((c) => c.path === "/api/pipelines/preview")
    expect((call?.body.inputs as { name: string }[]).map((input) => input.name)).toEqual(["orders_raw", "stock"])
    // The rail marks the input it names.
    expect(screen.getByRole("button", { name: /^stock/ }).textContent).toContain("needs attention")

    fireEvent.click(screen.getByRole("button", { name: "Show stock" }))
    expect(await screen.findByText("Input 2")).toBeTruthy()

    selectRail(/^orders_raw/)
    fireEvent.click(screen.getByRole("button", { name: "Preview" }))
    expect(await screen.findByRole("alert")).toBeTruthy()
    fireEvent.change(screen.getByLabelText("Name in this pipeline"), { target: { value: "orders" } })
    expect(await screen.findByText("Stale: the definition changed since this preview was refused.")).toBeTruthy()
  })

  // BLD-1 part 1 S3 review R1-S11, R1-S7: `steps[i].transforms[j]` marks
  // row j of that step, and the mark does not move to another row when an
  // earlier one is removed.
  it("marks the operation a refusal names, and drops the mark when the operations change", async () => {
    const message = "Step 1: this transform is not in the supported grammar"
    saveAnswer = { status: 400, body: { error: "steps[0].transforms[1]: this transform is not in the supported grammar" } }
    const stored = existing()
    stored.definition = {
      ...stored.definition!,
      steps: [{ name: "transformed", kind: "transform", reads: "orders_raw", transforms: ["dedupe(id)", "select(id)"] }],
    }
    renderEditor(stored)
    fireEvent.click(saveButton(/save changes/i))

    expect(await screen.findByText("Step 1 · Operations")).toBeTruthy()
    const rows = () => within(screen.getByRole("list", { name: "Operations of this step" })).getAllByRole("listitem")
    await waitFor(() => expect(rows()[1].className).toContain("border-destructive"))
    expect(rows()[0].className).not.toContain("border-destructive")
    expect(rows()[1].textContent).toContain(message)

    fireEvent.click(screen.getByRole("button", { name: "Remove dedupe(id)" }))
    await waitFor(() => expect(rows()).toHaveLength(1))
    expect(rows()[0].className).not.toContain("border-destructive")
    // BLD-34: the refusal was for the operations as they were sent; once
    // they change it is stale and cleared instead of lingering.
    await waitFor(() => expect(screen.queryByText(message)).toBeNull())
    expect(screen.queryByRole("alert")).toBeNull()
  })

  // BLD-1 part 1 S3 review R1-S10.
  it("ties a hint to its field, and keeps a rail item described while another pane is open", async () => {
    renderEditor(twoSteps())
    selectRail(/^orders_raw/)
    const name = screen.getByLabelText("Name in this pipeline")
    fireEvent.change(name, { target: { value: "" } })
    const hint = await screen.findByText("Give it a name.", { selector: "p" })
    expect(name.getAttribute("aria-invalid")).toBe("true")
    expect(name.getAttribute("aria-describedby")).toBe(hint.id)

    selectOutput()
    const item = screen.getByRole("button", { name: /Unnamed input/ })
    expect(document.getElementById(item.getAttribute("aria-describedby") ?? "")?.textContent).toBe("Give it a name.")
  })

  // BLD-1 part 1 S3 review R1-S3: a stored pipeline the API accepted can
  // fail a rule only the page has; the page says so next to Save, and the
  // line goes to the step.
  it("says why Save is disabled, and goes to the step a reason is about", async () => {
    const stored = existing()
    stored.definition = {
      ...stored.definition!,
      steps: [{ name: "transformed", kind: "transform", reads: "orders_raw", transforms: [] }],
    }
    renderEditor(stored)
    expect(saveButton(/save changes/i).disabled).toBe(true)
    const reasons = screen.getByRole("status", { name: "Why it cannot be saved yet" })
    fireEvent.click(within(reasons).getByRole("button", { name: "Step transformed: Add an operation, or remove this step." }))
    expect(await screen.findByText("Step 1 · Operations")).toBeTruthy()
  })

  it("says a new pipeline needs a name", async () => {
    renderEditor()
    const reasons = screen.getByRole("status", { name: "Why it cannot be saved yet" })
    expect(within(reasons).getByRole("button", { name: "Give the pipeline a name." })).toBeTruthy()
  })

  // BLD-1 part 1 S3 review R1-S11 (R1-B2): a rename typed through the empty
  // name, on the page, keeps the form step reading the input.
  it("keeps a form step reading its input through a rename typed through the empty name", async () => {
    renderEditor(existing())
    const name = screen.getByLabelText("Name in this pipeline")
    for (const typed of ["orders_ra", "o", "", "s", "sales"]) fireEvent.change(name, { target: { value: typed } })
    const step = screen.getByRole("button", { name: /1\. transformed/ })
    expect(step.textContent).toContain("reads sales")

    const body = await saveAndRead("PUT")
    expect(body.steps).toEqual([{ name: "transformed", kind: "transform", reads: "sales", transforms: ["dedupe(id)"] }])
  })

  // R1-S7: the no-rows sentence is said once.
  it("says once that a preview returned no rows", async () => {
    previewAnswer = { status: 200, body: { columns: [{ name: "id", type: "Int64" }], rows: [], truncated: false } }
    renderEditor(existing())
    fireEvent.click(screen.getByRole("button", { name: "Preview" }))
    expect(await screen.findAllByText("It returned no rows.")).toHaveLength(1)
  })

  it("moves and removes a step, and renames a step's reader with its input", async () => {
    renderEditor(twoSteps())
    selectRail(/2\. by_stock/)
    fireEvent.click(await screen.findByRole("button", { name: "Move by_stock up" }))
    const steps = screen.getByRole("group", { name: /^Steps/ })
    expect(within(steps).getAllByRole("button").map((b) => b.textContent?.match(/^\d\. [a-z_]+/)?.[0]).filter(Boolean)).toEqual([
      "1. by_stock",
      "2. paid",
    ])
    selectRail(/1\. by_stock/)
    fireEvent.click(screen.getByRole("button", { name: "Remove step" }))
    expect(within(steps).queryByRole("button", { name: /by_stock/ })).toBeNull()

    selectRail(/^orders_raw/)
    fireEvent.change(screen.getByLabelText("Name in this pipeline"), { target: { value: "orders" } })
    expect(within(steps).getByRole("button", { name: /1\. paid/ }).textContent).toContain("reads orders")
  })
})

/** The shared decorative star (CSS ::before), not a text glyph. */
function hasMarker(el: HTMLElement | null): boolean {
  return Boolean(el?.querySelector('span[aria-hidden="true"][class*="before:content-"]'))
}

describe("required-field indicators in the pipeline editor (UX-1-R8)", () => {
  it("stars and requires the name on create, but not the fixed name on edit", () => {
    const { unmount } = renderEditor()
    const created = screen.getByLabelText("Pipeline name")
    expect(created.getAttribute("aria-required")).toBe("true")
    expect(created.closest("div")?.querySelector("label")?.getAttribute("data-required")).toBe("")
    expect(hasMarker(created.closest("div")?.querySelector("label") ?? null)).toBe(true)
    // UX-5: the editor no longer explains the star with a "* Required" line.
    expect(screen.queryByText(/Required/)).toBeNull()
    unmount()

    renderEditor(existing())
    const edited = screen.getByLabelText("Pipeline name")
    expect(edited.hasAttribute("aria-required")).toBe(false)
    expect(edited.closest("div")?.querySelector("label")?.hasAttribute("data-required")).toBe(false)
  })

  it("requires an input's zone, table and name, and the output's zone and table", async () => {
    renderEditor()
    await screen.findByPlaceholderText("orders_events")
    expect((await screen.findByRole("combobox", { name: "Zone" })).getAttribute("aria-required")).toBe("true")
    expect((screen.getByPlaceholderText("orders_events") as HTMLInputElement).getAttribute("aria-required")).toBe("true")
    expect((screen.getByLabelText("Name in this pipeline") as HTMLInputElement).getAttribute("aria-required")).toBe("true")

    selectOutput()
    expect((await screen.findByRole("combobox", { name: "Output zone" })).getAttribute("aria-required")).toBe("true")
    expect((screen.getByPlaceholderText("orders_out") as HTMLInputElement).getAttribute("aria-required")).toBe("true")
  })

  it("requires a step's reads and marks the operations group and operation arguments", async () => {
    renderEditor(existing())
    selectRail(/1\. transformed/)
    // BLD-16 / J9: the rail's add buttons also say "Operations" now, so the
    // pane's operations group is found by its own words ("— add at least
    // one" is the group heading's tail), not by the word "Operations" alone.
    const operationsNote = await screen.findByText("— add at least one")
    expect((await screen.findByRole("combobox", { name: "Reads" })).getAttribute("aria-required")).toBe("true")
    expect(hasMarker(operationsNote.closest("p"))).toBe(true)
    // The default dedupe row's Key column is refused blank by `draftIsComplete`.
    const key = screen.getByText("Key column")
    expect(key.getAttribute("data-required")).toBe("")
    // PR568 review: column metadata loads after the step opens. Wait for the
    // picker to replace its free-text fallback before checking its semantics.
    expect((await screen.findByRole("combobox", { name: "Key column" })).getAttribute("aria-required")).toBe("true")
  })
})

// ── BLD-16 (BLD-1 part 2) / J9: the three form panes and the rail ──────

describe("the form kinds in the pipeline editor (BLD-16)", () => {
  /** The five add buttons the rail offers (J9: with four kinds of form the word "Form" names none of them). */
  it("offers SQL, Join, Aggregate, Filter and Operations as the add buttons", async () => {
    renderEditor()
    await screen.findByPlaceholderText("orders_events")
    for (const label of ["SQL", "Join", "Aggregate", "Filter", "Operations"]) {
      expect(screen.getByRole("button", { name: new RegExp(`^${label}$`) })).toBeTruthy()
    }
    // The old "Form step" label is gone: it named none of the four kinds.
    expect(screen.queryByRole("button", { name: /form step/i })).toBeNull()
  })

  /**
   * Two inputs whose columns the lakehouse knows (WEB-8 D8's own mock), so a
   * join over them can fill its output columns (J9) and a form step that
   * reads one of them offers the columns.
   */
  async function twoKnownInputs() {
    fireEvent.change(screen.getByPlaceholderText("orders_curated"), { target: { value: "form_steps" } })
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_raw" } })
    fireEvent.click(screen.getByRole("button", { name: "Add input" }))
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "stock_raw" } })
    // Both inputs' schemas are read in the background; a join's fill needs
    // them both, so wait for the selected input's columns to be listed.
    await screen.findByText("updated_at")
  }

  it("fills a join's output columns when both sides are known, and saves the J2 shape", async () => {
    renderEditor()
    await twoKnownInputs()
    fireEvent.click(screen.getByRole("button", { name: /^Join$/ }))
    expect(await screen.findByText("Step 1 · Join")).toBeTruthy()
    // A new join reads the last item on the left and nothing on the right.
    expect(screen.getByRole("combobox", { name: "Left" }).textContent).toContain("stock_raw")
    chooseOption(screen.getByRole("combobox", { name: "Right" }), "orders_raw")
    // J9's fill: every column of the left, then every column of the right;
    // a right column whose name is taken is named after the right item.
    expect(await screen.findByDisplayValue("orders_raw_id")).toBeTruthy()
    expect(screen.getByDisplayValue("orders_raw_updated_at")).toBeTruthy()
    expect(screen.getByDisplayValue("orders_raw_status")).toBeTruthy()
    // One pair to match on, from each side's own columns.
    fireEvent.click(screen.getByRole("button", { name: /add a pair/i }))
    chooseLastOption(screen.getByRole("combobox", { name: /stock_raw's column/ }), "id")
    chooseLastOption(screen.getByRole("combobox", { name: /orders_raw's column/ }), "id")

    selectOutput()
    fireEvent.change(screen.getByPlaceholderText("orders_out"), { target: { value: "form_steps_out" } })

    const body = await saveAndRead("POST")
    expect(body.steps).toEqual([
      {
        name: "step_1",
        kind: "join",
        left: "stock_raw",
        right: "orders_raw",
        joinType: "inner",
        on: [{ left: "id", right: "id" }],
        columns: [
          { side: "left", column: "id" },
          { side: "left", column: "updated_at" },
          { side: "left", column: "status" },
          { side: "right", column: "id", name: "orders_raw_id" },
          { side: "right", column: "updated_at", name: "orders_raw_updated_at" },
          { side: "right", column: "status", name: "orders_raw_status" },
        ],
      },
    ])
  })

  it("fills a join's output with only the columns the API accepts (BLD-16 review R1)", async () => {
    ordersRawSchema = [
      { name: "id", type: "long" },
      { name: "order date", type: "string" },
      { name: "amount", type: "long" },
    ]
    renderEditor()
    await twoKnownInputs()
    fireEvent.click(screen.getByRole("button", { name: /^Join$/ }))
    await screen.findByText("Step 1 · Join")
    // The fill runs when the right side changes, so this is the moment J9's
    // rule applies: a column the API would refuse is not offered at all.
    chooseOption(screen.getByRole("combobox", { name: "Right" }), "orders_raw")
    expect(await screen.findByDisplayValue("orders_raw_id")).toBeTruthy()
    expect(screen.queryByText("order date")).toBeNull()
    fireEvent.click(screen.getByRole("button", { name: /add a pair/i }))
    chooseLastOption(screen.getByRole("combobox", { name: /stock_raw's column/ }), "id")
    chooseLastOption(screen.getByRole("combobox", { name: /orders_raw's column/ }), "id")

    selectOutput()
    fireEvent.change(screen.getByPlaceholderText("orders_out"), { target: { value: "form_steps_out" } })

    const body = await saveAndRead("POST")
    expect(body.steps).toEqual([
      {
        name: "step_1",
        kind: "join",
        left: "stock_raw",
        right: "orders_raw",
        joinType: "inner",
        on: [{ left: "id", right: "id" }],
        columns: [
          { side: "left", column: "id" },
          { side: "left", column: "updated_at" },
          { side: "left", column: "status" },
          { side: "right", column: "id", name: "orders_raw_id" },
          { side: "right", column: "amount" },
        ],
      },
    ])
  })

  it("says what an outer join does to a row with no match, and says nothing for an inner join", async () => {
    renderEditor()
    await twoKnownInputs()
    fireEvent.click(screen.getByRole("button", { name: /^Join$/ }))
    await screen.findByText("Step 1 · Join")
    const sentence = "A row with no match gets NULL in the other side's columns, not 0 or empty text."
    expect(screen.queryByText(sentence)).toBeNull()
    for (const type of ["left", "right", "full"]) {
      chooseOption(screen.getByRole("combobox", { name: "Join type" }), type)
      expect(await screen.findByText(sentence)).toBeTruthy()
    }
    chooseOption(screen.getByRole("combobox", { name: "Join type" }), "inner")
    await waitFor(() => expect(screen.queryByText(sentence)).toBeNull())
  })

  it("names a new measure after its function and column, made unique", async () => {
    ordersRawSchema = [
      { name: "id", type: "long" },
      { name: "amount", type: "long" },
    ]
    renderEditor()
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_raw" } })
    fireEvent.click(screen.getByRole("button", { name: /^Aggregate$/ }))
    await screen.findByText("Step 1 · Aggregate")
    fireEvent.click(screen.getByRole("button", { name: /add a measure/i }))
    // The table's columns are read once the typed name rests (WEB-13-01), so
    // the picker exists a moment after the name is typed.
    chooseOption(await screen.findByRole("combobox", { name: "Column (count may leave it empty)" }), "amount")
    // J9: the name a person has not typed is `<function>_<column>`.
    expect((screen.getByLabelText("Name") as HTMLInputElement).value).toBe("sum_amount")
  })

  it("leaves out a column the API would refuse, and says so", async () => {
    ordersRawSchema = [
      { name: "id", type: "long" },
      { name: "order date", type: "string" },
    ]
    renderEditor()
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_raw" } })
    fireEvent.click(screen.getByRole("button", { name: /^Aggregate$/ }))
    // The group-by pickers offer only the columns the API accepts.
    await screen.findByText("Group by")
    await screen.findByText("Columns whose names are not letters, digits and underscores are left out; use a SQL step to read them.")
    expect(screen.queryByText("order date")).toBeNull()
  })

  it("sends a filter's any as match, and its conditions as rows", async () => {
    renderEditor()
    fireEvent.change(screen.getByPlaceholderText("orders_curated"), { target: { value: "form_filter" } })
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_raw" } })
    await screen.findByText("updated_at")
    fireEvent.click(screen.getByRole("button", { name: /^Filter$/ }))
    await screen.findByText("Step 1 · Filter")
    chooseOption(screen.getByRole("combobox", { name: "Keep rows where" }), "any holds")
    fireEvent.click(screen.getByRole("button", { name: /add a condition/i }))
    chooseOption(screen.getByRole("combobox", { name: "Column" }), "id")
    fireEvent.change(screen.getByRole("textbox", { name: /Value/ }), { target: { value: "1" } })

    selectOutput()
    fireEvent.change(screen.getByPlaceholderText("orders_out"), { target: { value: "form_filter_out" } })

    const body = await saveAndRead("POST")
    expect(body.steps).toEqual([
      {
        name: "step_1",
        kind: "filter",
        reads: "orders_raw",
        match: "any",
        conditions: [{ column: "id", operator: "=", value: "1" }],
      },
    ])
  })

  it("marks the Join type select when a refusal names it, and not for a name problem (BLD-16 review R4)", async () => {
    renderEditor()
    await twoKnownInputs()
    fireEvent.click(screen.getByRole("button", { name: /^Join$/ }))
    await screen.findByText("Step 1 · Join")
    // A step named after an input is a "name" problem; the Join type select
    // is not what it is about.
    const name = screen.getByLabelText("Name in this pipeline")
    fireEvent.change(name, { target: { value: "orders_raw" } })
    await waitFor(() => expect(name.getAttribute("aria-invalid")).toBe("true"))
    expect(screen.getByRole("combobox", { name: "Join type" }).getAttribute("aria-invalid")).toBeNull()
  })

  it("marks the Join type select for a `steps[0].joinType` refusal (BLD-16 review R4)", async () => {
    const message = "Step 1: joinType is one of inner, left, right or full"
    saveAnswer = { status: 400, body: { error: "steps[0].joinType: joinType is one of inner, left, right or full" } }
    renderEditor()
    await twoKnownInputs()
    fireEvent.click(screen.getByRole("button", { name: /^Join$/ }))
    await screen.findByText("Step 1 · Join")
    chooseOption(screen.getByRole("combobox", { name: "Right" }), "orders_raw")
    await screen.findByDisplayValue("orders_raw_id")
    fireEvent.click(screen.getByRole("button", { name: /add a pair/i }))
    chooseLastOption(screen.getByRole("combobox", { name: /stock_raw's column/ }), "id")
    chooseLastOption(screen.getByRole("combobox", { name: /orders_raw's column/ }), "id")
    selectOutput()
    fireEvent.change(screen.getByPlaceholderText("orders_out"), { target: { value: "form_400_type_out" } })

    await saveAndRead("POST")

    const alerts = await screen.findAllByRole("alert")
    expect(alerts.map((alert) => alert.textContent)).toContain(message)
    const select = screen.getByRole("combobox", { name: "Join type" })
    expect(select.getAttribute("aria-invalid")).toBe("true")
    expect(select.getAttribute("aria-describedby")).toBe("pipeline-editor-item-error")
  })

  it("selects the join a 400 names, and marks the pair it names (D7)", async () => {
    const message =
      "Step 1: a column must be a plain name (letters, digits and underscores, not starting with a digit)"
    saveAnswer = {
      status: 400,
      body: {
        error:
          "steps[0].on[0]: a column must be a plain name (letters, digits and underscores, not starting with a digit)",
      },
    }
    renderEditor()
    await twoKnownInputs()
    fireEvent.click(screen.getByRole("button", { name: /^Join$/ }))
    await screen.findByText("Step 1 · Join")
    chooseOption(screen.getByRole("combobox", { name: "Right" }), "orders_raw")
    await screen.findByDisplayValue("orders_raw_id")
    fireEvent.click(screen.getByRole("button", { name: /add a pair/i }))
    chooseLastOption(screen.getByRole("combobox", { name: /stock_raw's column/ }), "id")
    chooseLastOption(screen.getByRole("combobox", { name: /orders_raw's column/ }), "id")
    selectOutput()
    fireEvent.change(screen.getByPlaceholderText("orders_out"), { target: { value: "form_400_out" } })

    await saveAndRead("POST")

    // The join is selected, and the refusal is shown inside the first pair:
    // one alert is the pane's own sentence, the one that matters here is the
    // one inside the pair's box.
    expect(await screen.findByText("Match on")).toBeTruthy()
    const alerts = await screen.findAllByRole("alert")
    const pairAlert = alerts.find((alert) => (alert.closest("div")?.className ?? "").includes("rounded-md"))
    expect(pairAlert?.textContent).toBe(message)
    const pairRow = pairAlert?.closest("div")
    expect(pairRow?.textContent).toContain("stock_raw's column")
    expect(pairRow?.textContent).toContain("orders_raw's column")
  })
})

// ── BLD-16 (BLD-1 part 2) / J6: a form step as SQL ──────────────────────

describe("a form step as SQL (BLD-16, J6)", () => {
  /** The text of the one CodeMirror on the page (the shown SQL, or the SQL editor). */
  async function cmDoc(): Promise<string> {
    return waitFor(() => {
      const found = document.querySelector(".cm-content")
      if (!found) throw new Error("no editor yet")
      const view = EditorView.findFromDOM(found as HTMLElement)
      if (!view) throw new Error("no editor view")
      return view.state.doc.toString()
    })
  }
  const showButton = () => screen.getByRole("button", { name: /^show as sql/i })
  const switchButton = () => screen.getByRole("button", { name: /switch to sql step/i })

  it("shows the SQL of the selected form step, asking the API for it", async () => {
    renderEditor(existing())
    selectRail(/1\. transformed/)
    fireEvent.click(showButton())

    const call = await waitFor(() => sent.find((c) => c.path === "/api/pipelines/step-sql"))
    expect(call?.method).toBe("POST")
    expect(call?.body).toEqual({
      inputs: [{ name: "orders_raw", zone: "bronze", table: "orders_raw" }],
      steps: [{ name: "transformed", kind: "transform", reads: "orders_raw", transforms: ["dedupe(id)"] }],
      step: "transformed",
    })
    // The text is the API's own — the console renders no SQL of its own —
    // formatted for the eye only.
    const doc = await cmDoc()
    expect(doc).toContain("FROM `orders_raw`")
    expect(doc).toContain("LIMIT 1 BY id")
  })

  it("marks the shown SQL stale after an edit, as the preview is marked", async () => {
    renderEditor(existing())
    selectRail(/1\. transformed/)
    fireEvent.click(showButton())
    await cmDoc()
    expect(screen.queryByText(/Stale: the definition changed/)).toBeNull()

    fireEvent.change(screen.getByLabelText("Name in this pipeline"), { target: { value: "deduped" } })
    expect(await screen.findByText("Stale: the definition changed since this SQL was shown.")).toBeTruthy()
  })

  it("switches a form step to a SQL step after a confirm, keeping its name and place, and saves kind sql", async () => {
    renderEditor(existing())
    selectRail(/1\. transformed/)
    fireEvent.click(switchButton())

    // Asked first: the confirm is open and nothing was asked or changed.
    const dialog = await screen.findByRole("dialog")
    expect(
      screen.getByText("This step becomes a SQL step. It cannot be turned back into a form.")
    ).toBeTruthy()
    expect(sent.filter((c) => c.path === "/api/pipelines/step-sql")).toHaveLength(0)

    fireEvent.click(within(dialog).getByRole("button", { name: /^Switch$/ }))

    // The rail and the pane show the step as SQL, at the same place, under
    // the same name, and the SQL editor holds the ROUTE'S OWN text — the
    // formatted one is only ever for display.
    expect(await screen.findByText("Step 1 · SQL")).toBeTruthy()
    expect(await waitFor(() => cmDoc())).toBe("SELECT * FROM `orders_raw` ORDER BY id LIMIT 1 BY id")

    const body = await saveAndRead("PUT")
    expect(body.steps).toEqual([
      { name: "transformed", kind: "sql", sql: "SELECT * FROM `orders_raw` ORDER BY id LIMIT 1 BY id" },
    ])
  })

  it("changes nothing when the switch is cancelled", async () => {
    renderEditor(existing())
    selectRail(/1\. transformed/)
    fireEvent.click(switchButton())
    const dialog = await screen.findByRole("dialog")
    fireEvent.click(within(dialog).getByRole("button", { name: /cancel/i }))

    expect(await screen.findByText("Step 1 · Operations")).toBeTruthy()
    expect(screen.queryByRole("dialog")).toBeNull()
    expect(sent.filter((c) => c.path === "/api/pipelines/step-sql")).toHaveLength(0)
  })

  it("shows the route's refusal in the pane, and no SQL", async () => {
    stepSqlAnswer = { status: 400, body: { error: "steps[0].transforms[0]: this transform is not in the supported grammar" } }
    renderEditor(existing())
    selectRail(/1\. transformed/)
    fireEvent.click(showButton())

    expect(
      await screen.findByText("Step 1: this transform is not in the supported grammar")
    ).toBeTruthy()
    expect(document.querySelector(".cm-content")).toBeNull()
  })
})

describe("BLD-12 materialization in the pipeline editor", () => {
  it("offers Full rebuild and Incremental, and reveals the strategy and cursor only for incremental", async () => {
    renderEditor()
    await openTab("Schedule and settings")
    const mode = screen.getByRole("combobox", { name: "Mode" })
    expect(mode.textContent).toContain("Full rebuild")
    expect(screen.queryByRole("combobox", { name: "Strategy" })).toBeNull()

    chooseOption(mode, "Incremental")
    await waitFor(() => expect(screen.getByRole("combobox", { name: "Strategy" })).toBeTruthy())
    expect(screen.getByLabelText("Cursor column")).toBeTruthy()
    expect(screen.queryByRole("combobox", { name: "Partition by" })).toBeNull()

    chooseOption(screen.getByRole("combobox", { name: "Strategy" }), "Replace time partitions")
    await waitFor(() => expect(screen.getByRole("combobox", { name: "Partition by" })).toBeTruthy())
    expect(screen.getByRole("spinbutton", { name: "Lookback window (hours)" })).toBeTruthy()
  })

  it("blocks an incremental save without a cursor, then sends every field once one is given", async () => {
    renderEditor()
    await fillNewPipeline()
    await openTab("Schedule and settings")
    chooseOption(screen.getByRole("combobox", { name: "Mode" }), "Incremental")

    const button = saveButton(/create pipeline/i)
    await waitFor(() => expect(button.disabled).toBe(true))
    expect(await screen.findByText(/cursor column is required/i)).toBeTruthy()

    fireEvent.change(screen.getByLabelText("Cursor column"), {
      target: { value: "event_time" },
    })
    chooseOption(screen.getByRole("combobox", { name: "Strategy" }), "Replace time partitions")
    chooseOption(screen.getByRole("combobox", { name: "Partition by" }), "Month")
    fireEvent.change(screen.getByRole("spinbutton", { name: "Lookback window (hours)" }), {
      target: { value: "24" },
    })
    await waitFor(() => expect(button.disabled).toBe(false))

    const body = await saveAndRead("POST")
    expect(body.kind).toBe("incremental")
    expect(body.incrementalColumn).toBe("event_time")
    expect(body.incrementalStrategy).toBe("partition_replace")
    expect(body.partitionGranularity).toBe("month")
    expect(body.lookbackHours).toBe(24)
  })

  it("sends the stored materialization fields on an edit and resets them for a full rebuild", async () => {
    renderEditor(
      existing({
        kind: "incremental",
        definition: {
          ...existing().definition!,
          incrementalColumn: "event_time",
          incrementalStrategy: "partition_replace",
          partitionGranularity: "month",
          lookbackHours: 12,
        },
      })
    )
    await openTab("Schedule and settings")
    expect((screen.getByLabelText("Cursor column") as HTMLInputElement).value).toBe("event_time")
    expect(screen.getByRole("combobox", { name: "Mode" }).textContent).toContain("Incremental")
    let body = await saveAndRead("PUT")
    expect(body.incrementalStrategy).toBe("partition_replace")
    expect(body.lookbackHours).toBe(12)

    chooseOption(screen.getByRole("combobox", { name: "Mode" }), "Full rebuild")
    await waitFor(() => expect(screen.queryByLabelText("Cursor column")).toBeNull())
    await saveAndRead("PUT")
    body = sent.filter((c) => c.method === "PUT").at(-1)?.body ?? {}
    expect(body.kind).toBe("batch")
    expect(body.incrementalColumn).toBeUndefined()
  })
})

// BLD-17 S2-T3 (P1, P2, P7): a step other than the last can be published as
// its own table; the save sends the list the page shows.
describe("publishing a step as a table (BLD-17)", () => {
  /** `existing()` with a second step, so the first is not the output. */
  function twoStepPipeline(published?: { step: string; zone: string; table: string }[]): PipelineDetail {
    const base = existing()
    return {
      ...base,
      definition: {
        ...base.definition!,
        steps: [
          { name: "transformed", kind: "transform", reads: "orders_raw", transforms: ["dedupe(id)"] },
          { name: "final", kind: "sql", sql: "SELECT * FROM transformed" },
        ],
        ...(published ? { published, onColumnChange: "add" } : {}),
      },
    }
  }
  const publishSwitch = () => screen.queryByRole("switch", { name: "Publish this step as a table" })

  it("turning publish on proposes the output's zone and <output>_<step>, and the save carries the entry", async () => {
    renderEditor(twoStepPipeline())
    selectRail(/1\. transformed/)
    const toggle = await waitFor(() => {
      const found = publishSwitch()
      expect(found).not.toBeNull()
      return found!
    })
    fireEvent.click(toggle)
    const table = (await screen.findByLabelText("Published table")) as HTMLInputElement
    expect(table.value).toBe("orders_clean_transformed")
    expect(screen.getByRole("combobox", { name: "Published zone" }).textContent).toContain("Silver")
    const body = await saveAndRead("PUT")
    expect(body.published).toEqual([{ step: "transformed", zone: "silver", table: "orders_clean_transformed" }])
  })

  it("shows no publish section on the last step", async () => {
    renderEditor(twoStepPipeline())
    selectRail(/2\. final/)
    await screen.findByRole("button", { name: "Remove step" })
    expect(publishSwitch()).toBeNull()
  })

  it("turning a stored one off says the table stays, and the save sends an empty list", async () => {
    renderEditor(twoStepPipeline([{ step: "transformed", zone: "silver", table: "orders_paid" }]))
    selectRail(/1\. transformed/)
    const toggle = await waitFor(() => {
      const found = publishSwitch()
      expect(found?.getAttribute("aria-checked")).toBe("true")
      return found!
    })
    fireEvent.click(toggle)
    const note = await screen.findByText(/will no longer be published/)
    expect(note.textContent).toContain("silver.orders_paid")
    expect(note.textContent).toContain("The table stays as it is and stops being refreshed.")
    const body = await saveAndRead("PUT")
    expect(body.published).toEqual([])
  })

  it("removing a published step lists its table on the Output pane", async () => {
    renderEditor(twoStepPipeline([{ step: "transformed", zone: "silver", table: "orders_paid" }]))
    selectRail(/1\. transformed/)
    fireEvent.click(await screen.findByRole("button", { name: "Remove step" }))
    selectOutput()
    const status = await screen.findByText("No longer published after this save:")
    expect(status.parentElement?.textContent).toContain("silver.orders_paid")
  })

  it("an edit that does not touch publishing sends the stored list back by name after a rename", async () => {
    renderEditor(twoStepPipeline([{ step: "transformed", zone: "silver", table: "orders_paid" }]))
    selectRail(/1\. transformed/)
    fireEvent.change(await screen.findByLabelText("Name in this pipeline"), { target: { value: "deduped" } })
    const body = await saveAndRead("PUT")
    expect(body.published).toEqual([{ step: "deduped", zone: "silver", table: "orders_paid" }])
  })
})

// BLD-17 S2-T4 (P9, P10, P11, P13, P16): the Output pane says what a run
// does when the columns change, and which rules it checks before publishing.
describe("the column choice and the rules checked before publishing (BLD-17)", () => {
  const rule = (over: Record<string, unknown>) => ({
    id: "r1",
    name: "has rows",
    asset: "silver.orders_clean",
    dimension: "volume",
    threshold: "rows >= 1",
    severity: "high",
    lastStatus: null,
    lastRunAt: null,
    blocksPublish: true,
    ...over,
  })

  it("a new pipeline starts on Allow new columns and sends the choice made", async () => {
    renderEditor()
    await fillNewPipeline()
    selectOutput()
    const allow = screen.getByRole("radio", { name: "Allow new columns" }) as HTMLInputElement
    expect(allow.checked).toBe(true)
    let body = await saveAndRead("POST")
    expect(body.onColumnChange).toBe("add")
    for (const [label, value] of [
      ["Stop the run", "fail"],
      ["Take the new columns", "replace"],
    ] as const) {
      sent.length = 0
      fireEvent.click(screen.getByRole("radio", { name: label }))
      body = await saveAndRead("POST")
      expect(body.onColumnChange).toBe(value)
    }
  })

  it("an existing pipeline shows its stored choice, and replace when the API reports none (P10)", async () => {
    renderEditor(existing({ definition: { ...existing().definition!, onColumnChange: "fail" } }))
    selectOutput()
    expect((screen.getByRole("radio", { name: "Stop the run" }) as HTMLInputElement).checked).toBe(true)
    cleanup()
    renderEditor(existing())
    selectOutput()
    expect((screen.getByRole("radio", { name: "Take the new columns" }) as HTMLInputElement).checked).toBe(true)
    const body = await saveAndRead("PUT")
    expect(body.onColumnChange).toBe("replace")
  })

  it("lists only the blocking rules of the tables this pipeline writes", async () => {
    qualityRules = [
      rule({ id: "r1", name: "has rows" }),
      rule({ id: "r2", name: "not blocking", blocksPublish: false }),
      rule({ id: "r3", name: "other table", asset: "silver.elsewhere" }),
      rule({ id: "r4", name: "published one", asset: "silver.orders_paid", threshold: "rows >= 10" }),
    ]
    const base = existing()
    renderEditor({
      ...base,
      definition: {
        ...base.definition!,
        steps: [
          { name: "transformed", kind: "transform", reads: "orders_raw", transforms: ["dedupe(id)"] },
          { name: "final", kind: "sql", sql: "SELECT * FROM transformed" },
        ],
        published: [{ step: "transformed", zone: "silver", table: "orders_paid" }],
      },
    })
    selectOutput()
    const list = await screen.findByRole("list", { name: "Rules checked before publishing" })
    const items = within(list).getAllByRole("listitem").map((item) => item.textContent)
    expect(items).toEqual(["has rowssilver.orders_cleanrows >= 1", "published onesilver.orders_paidrows >= 10"])
  })

  it("says no rule stops the pipeline and links to a new rule when none applies", async () => {
    qualityRules = [rule({ blocksPublish: false })]
    renderEditor(existing())
    selectOutput()
    expect(await screen.findByText(/No rule stops this pipeline from publishing\./)).toBeTruthy()
    expect(screen.getByRole("link", { name: "Add a quality rule" }).getAttribute("href")).toBe(
      "/governance/data-quality/rules/new"
    )
  })

  it("says an incremental run checks only the rows it adds or replaces", async () => {
    renderEditor(existing({ kind: "incremental" }))
    selectOutput()
    expect(screen.getByText(/An incremental run checks only the rows it adds or replaces/)).toBeTruthy()
    cleanup()
    renderEditor(existing())
    selectOutput()
    expect(screen.queryByText(/An incremental run checks only the rows it adds or replaces/)).toBeNull()
  })
})

// BLD-1 part 1, the pipeline as text (plan X4, X5; task T2): the Text tab
// shows the page's state as text, and an applied text fills the page.
describe("the Text tab (BLD-1 part 1, the pipeline as text)", () => {
  /** The Text tab's CodeMirror view, once it is mounted. */
  async function textView(): Promise<EditorView> {
    const content = await waitFor(() => {
      const found = screen.getByRole("tabpanel").querySelector(".cm-content")
      if (!found) throw new Error("no text editor yet")
      return found as HTMLElement
    })
    const view = EditorView.findFromDOM(content)
    if (!view) throw new Error("no editor view")
    return view
  }
  /** Replaces the text with `text`, as typing would. */
  async function typeText(text: string) {
    const view = await textView()
    act(() => {
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: text } })
    })
  }
  const shownText = async () => (await textView()).state.doc.toString()

  /** A text the module would read: one input, two steps, a published step. */
  const TEXT = `version: 1
name: from_text
description: Made from a text.
inputs:
  - name: stock
    zone: bronze
    table: stock_raw
steps:
  - name: kept
    kind: filter
    reads: stock
    match: all
    conditions:
      - column: status
        operator: "="
        value: open
  - name: final
    kind: sql
    sql: |
      SELECT * FROM kept
published:
  - step: kept
    zone: silver
    table: from_text_kept
output:
  zone: serving
  table: from_text
  onColumnChange: fail
materialization:
  kind: incremental
  strategy: partition_replace
  cursor: updated_at
  partitionBy: month
  lookbackHours: 24
schedule: "0 2 * * *"
targetLag:
  minutes: 30
`

  it("shows the text of the page's state", async () => {
    renderEditor(existing())
    await openTab("Text")
    const text = await shownText()
    expect(text).toContain("name: orders_clean\n")
    expect(text).toContain("  - name: transformed\n    kind: transform\n    reads: orders_raw\n")
    expect(text).toContain("output:\n  zone: silver\n  table: orders_clean\n  onColumnChange: replace\n")
    expect(text).toContain("published: []\n")
  })

  it("an edit and Apply change the rail and the Build pane", async () => {
    renderEditor(existing())
    await openTab("Text")
    const text = (await shownText()).replace("name: transformed", "name: deduped")
    await typeText(text)
    fireEvent.click(screen.getByRole("button", { name: "Apply" }))
    await openTab("Build")
    const steps = screen.getByRole("group", { name: /^Steps/ })
    expect(within(steps).getByRole("button", { name: /1\. deduped/ })).toBeTruthy()
    selectRail(/1\. deduped/)
    expect(((await screen.findByLabelText("Name in this pipeline")) as HTMLInputElement).value).toBe("deduped")
  })

  it("Discard puts the page's text back", async () => {
    renderEditor(existing())
    await openTab("Text")
    const before = await shownText()
    await typeText("version: 1\n")
    fireEvent.click(screen.getByRole("button", { name: "Discard" }))
    await waitFor(async () => expect(await shownText()).toBe(before))
  })

  it("a text with a problem lists it with its path and line, and replaces nothing", async () => {
    renderEditor(existing())
    await openTab("Text")
    await typeText((await shownText()).replace("kind: transform", "kind: transform\n    color: red"))
    fireEvent.click(screen.getByRole("button", { name: "Apply" }))
    const alert = await screen.findByRole("alert")
    expect(alert.textContent).toContain("steps[0].color: this key is not part of an operations step")
    expect(alert.textContent).toMatch(/line \d+: steps\[0\]\.color/)
    await openTab("Build")
    expect(within(screen.getByRole("group", { name: /^Steps/ })).getByRole("button", { name: /1\. transformed/ })).toBeTruthy()
  })

  it("Save is not offered while an edit is not applied, and the page says why", async () => {
    renderEditor(existing())
    await openTab("Text")
    await typeText((await shownText()).replace("name: transformed", "name: other"))
    const button = saveButton(/save changes/i)
    await waitFor(() => expect(button.disabled).toBe(true))
    const why = screen.getByRole("status", { name: "Why it cannot be saved yet" })
    expect(within(why).getByRole("button", { name: "Text: apply or discard the text." })).toBeTruthy()
    fireEvent.click(screen.getByRole("button", { name: "Discard" }))
    await waitFor(() => expect(button.disabled).toBe(false))
  })

  it("on Edit, a different name is refused, and so is a different target lag", async () => {
    renderEditor(existing())
    await openTab("Text")
    const text = await shownText()
    await typeText(text.replace("name: orders_clean", "name: renamed"))
    fireEvent.click(screen.getByRole("button", { name: "Apply" }))
    expect((await screen.findByRole("alert")).textContent).toContain("line 2: name: a saved pipeline keeps its name")
    await typeText(`${text}targetLag:\n  minutes: 5\n`)
    fireEvent.click(screen.getByRole("button", { name: "Apply" }))
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain("targetLag: change the target lag on the pipeline page")
    )
  })

  it("on Create, the name and target lag are taken, and the body carries targetLag, published and onColumnChange", async () => {
    renderEditor()
    await openTab("Text")
    await typeText(TEXT)
    fireEvent.click(screen.getByRole("button", { name: "Apply" }))
    await waitFor(() => expect((screen.getByLabelText("Pipeline name") as HTMLInputElement).value).toBe("from_text"))
    const body = await saveAndRead("POST")
    expect(body.name).toBe("from_text")
    expect(body.targetLag).toEqual({ kind: "lag", minutes: 30 })
    expect(body.published).toEqual([{ step: "kept", zone: "silver", table: "from_text_kept" }])
    expect(body.onColumnChange).toBe("fail")
    expect(body.inputs).toEqual([{ name: "stock", zone: "bronze", table: "stock_raw" }])
    expect(body.targetZone).toBe("serving")
    expect(body.schedule).toBe("0 2 * * *")
    expect(body.description).toBe("Made from a text.")
  })

  it("Apply of an incremental text sets the settings tab's fields", async () => {
    renderEditor()
    await openTab("Text")
    await typeText(TEXT)
    fireEvent.click(screen.getByRole("button", { name: "Apply" }))
    await openTab("Schedule and settings")
    expect(screen.getByRole("combobox", { name: "Mode" }).textContent).toContain("Incremental")
    expect(screen.getByRole("combobox", { name: "Strategy" }).textContent).toContain("Replace time partitions")
    expect((screen.getByLabelText("Cursor column") as HTMLInputElement).value).toBe("updated_at")
    expect(screen.getByRole("combobox", { name: "Partition by" }).textContent).toContain("Month")
    expect((screen.getByLabelText("Lookback window (hours)") as HTMLInputElement).value).toBe("24")
  })

  it("Copy puts the text on the clipboard", async () => {
    const writeText = mock(async () => {})
    const before = Object.getOwnPropertyDescriptor(navigator, "clipboard")
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true })
    try {
      renderEditor(existing())
      await openTab("Text")
      const text = await shownText()
      fireEvent.click(screen.getByRole("button", { name: "Copy" }))
      await waitFor(() => expect(writeText).toHaveBeenCalledWith(text))
    } finally {
      if (before) Object.defineProperty(navigator, "clipboard", before)
    }
  })

  it("says the pipeline will read as you after applying changed steps to one that reads as someone else (D17a)", async () => {
    renderEditor(existing({ runAs: "u-author", runAsName: "Author" }))
    await waitFor(() => expect(sent.some((c) => c.path === "/api/auth/me")).toBe(true))
    await act(async () => {})
    await openTab("Text")
    expect(screen.queryByText("This pipeline will read as you from now on.")).toBeNull()
    await typeText((await shownText()).replace("dedupe(id)", "dedupe(status)"))
    fireEvent.click(screen.getByRole("button", { name: "Apply" }))
    expect(await screen.findByText("This pipeline will read as you from now on.")).toBeTruthy()
  })

  it("flags a text of two inputs on a pipeline with a connector, as the page flags it", async () => {
    search = `connectorId=${SEED_CONNECTOR}`
    renderEditor()
    await openTab("Text")
    await typeText(
      TEXT.replace(
        "inputs:\n  - name: stock\n    zone: bronze\n    table: stock_raw\n",
        "inputs:\n  - name: stock\n    zone: bronze\n    table: orders\n  - name: more\n    zone: bronze\n    table: customers\n"
      )
    )
    fireEvent.click(screen.getByRole("button", { name: "Apply" }))
    const why = await screen.findByRole("status", { name: "Why it cannot be saved yet" })
    expect(why.textContent).toContain("A pipeline fed by a connector reads one input: remove this one.")
  })
})

describe("BLD-27 pipeline editor UX hygiene (LH-BLD-1-02/03/04/05/08)", () => {
  it("uses neutral placeholders without _hourly on pipeline name and output table (LH-BLD-1-02)", async () => {
    renderEditor()
    const nameInput = screen.getByLabelText(/Pipeline name/) as HTMLInputElement
    expect(nameInput.placeholder).not.toContain("_hourly")

    const outputGroup = screen.getByRole("group", { name: "Output" })
    fireEvent.click(within(outputGroup).getByRole("button"))
    const outputInput = (await screen.findByLabelText(/Output table/)) as HTMLInputElement
    expect(outputInput.placeholder).not.toContain("_hourly")
  })

  it("normalizes Bronze Iceberg column types consistently with ClickHouse types (LH-BLD-1-03)", async () => {
    renderEditor()
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_raw" } })
    const list = await screen.findByRole("list", { name: "Columns of this table" })
    expect(within(list).getAllByRole("listitem").map((item) => item.textContent)).toEqual([
      "id Int64",
      "updated_at DateTime",
      "status String",
    ])
  })

  it("uses 1-based step labels and shows the SQL input alias hint (LH-BLD-1-04, LH-BLD-1-05)", async () => {
    renderEditor()
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_raw" } })
    fireEvent.click(screen.getByRole("button", { name: /^SQL$/ }))
    expect(await screen.findByText("Step 1 · SQL")).toBeTruthy()
    expect(screen.queryByText(/Step 0/)).toBeNull()
    expect(document.body.textContent).toContain("FROM orders_raw")

    fireEvent.click(screen.getByRole("button", { name: /^SQL$/ }))
    expect(await screen.findByText("Step 2 · SQL")).toBeTruthy()
  })

  it("shows an honest refusal notice when a Silver/Gold input table is inaccessible (LH-BLD-1-08)", async () => {
    catalogRefusals["silver.secret_orders"] = "Catalog is not scoped to one tenant."
    renderEditor()
    chooseLastOption(screen.getByRole("combobox", { name: "Zone" }), "Silver")
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "secret_orders" } })
    const alert = await screen.findByRole("alert")
    expect(alert.textContent).toContain("Catalog is not scoped to one tenant")
    expect((screen.getByPlaceholderText("orders_events") as HTMLInputElement).value).toBe("secret_orders")
  })
})

// WEB-27: the Create Pipeline editor at 768 px and 320 px. The real layout
// is checked in the browser; these pin the responsive classes that make the
// narrow layout stack instead of overlapping or overflowing.
describe("WEB-27 narrow layout of the pipeline editor", () => {
  it("stacks the rail above the pane below desktop and wraps the tabs", async () => {
    renderEditor()
    const nav = screen.getByRole("navigation", { name: "Pipeline parts" })
    const shell = nav.parentElement
    expect(shell?.className).toContain("lg:grid-cols-[15rem_minmax(0,1fr)]")
    expect(shell?.className).not.toContain("md:grid-cols")
    expect(shell?.className).toContain("overflow-hidden")
    expect(screen.getByRole("tablist").className).toContain("flex-wrap")
    expect(nav.className).toContain("lg:border-r")
    expect(nav.className).not.toContain("md:border-r")
  })

  it("stacks a Filter condition row until desktop and keeps its controls shrinkable", async () => {
    renderEditor()
    fireEvent.change(screen.getByPlaceholderText("orders_events"), { target: { value: "orders_raw" } })
    await screen.findByText("updated_at")
    fireEvent.click(screen.getByRole("button", { name: /^Filter$/ }))
    await screen.findByText("Step 1 · Filter")
    fireEvent.click(screen.getByRole("button", { name: /add a condition/i }))
    const column = await screen.findByRole("combobox", { name: "Column" })
    const row = column.closest("div.grid") as HTMLElement
    expect(row.className).toContain("lg:grid-cols-[minmax(0,1fr)_6.5rem_minmax(0,1fr)_auto]")
    expect(row.className).not.toContain("sm:grid-cols")
    expect(row.className).toContain("min-w-0")
    // The row's fields and the step header must be able to shrink and wrap.
    expect(row.querySelectorAll(".min-w-0").length).toBeGreaterThan(0)
    const header = screen.getByText("Step 1 · Filter").parentElement?.parentElement
    expect(header?.className).toContain("flex-wrap")
  })

  it("truncates a long input name and keeps it titled in the input pane", async () => {
    const longName = "orders_raw_" + "x".repeat(30)
    renderEditor(existing({ definition: { ...existing().definition!, inputs: [{ name: longName, zone: "bronze", table: "orders_raw" }] } }))
    const pane = await screen.findByRole("region", { name: new RegExp(`^Input ${longName}`) })
    const name = within(pane).getByText(longName)
    expect(name.className).toContain("truncate")
    expect(name.getAttribute("title")).toBe(longName)
    expect(pane.querySelector(".flex-wrap")).not.toBeNull()
  })
})
