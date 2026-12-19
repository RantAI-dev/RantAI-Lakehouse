// BLD-8: a failed run's real state and its reason, on the pipeline page.
//
// The page is rendered whole, with `fetch` stubbed: the state it shows must
// come from the runs route the API answers, and the reason it shows must be
// the classified one (this product's own fixed descriptions) or the fixed
// "see the run log" sentence -- never a driver's or a traceback's text.
//
// The first test is the regression for the state that started the backlog
// item: a run that ended stayed "Running" on the page because the run-list
// poll timer was re-armed on every one-second clock tick, so it never fired
// again. It uses real timers on purpose (one poll interval of waiting), so
// it exercises the same `setTimeout` the page relies on.
/** The query string `useSearchParams` answers with; each test sets it. */
let search = "tab=runs"
mock.module("next/navigation", () => ({
  usePathname: () => "/pipelines/pl-connector-1",
  useParams: () => ({ pipelineId: "pl-connector-1" }),
  // An authored pipeline opens on its Definition tab; the run state and
  // the failure reason under test live on the Runs tab.
  useSearchParams: () => new URLSearchParams(search),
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
import { afterEach, describe, expect, it, jest, mock, spyOn } from "bun:test"
import { AuthProvider } from "@/features/auth/auth-provider"
import type { PipelineDetail, PipelineRun } from "@/services/contracts/pipelines"
import { notifyPipelinesChanged } from "./pipeline-events"
import { PipelineDetailPage } from "./pipeline-detail-page"

const originalFetch = global.fetch

afterEach(() => {
  // `mock.restore()` is deliberately NOT called: it would unregister the
  // `next/navigation` module mock above between tests. The fetch stub IS
  // put back, though: `spyOn(globalThis, "fetch")` stays installed
  // otherwise, and `bun test` runs every file in one process, so the next
  // file's own `spyOn` would see this file's calls (`PR #247 CI`:
  // `column-lineage.test.tsx` counted 26 fetch calls it never made).
  global.fetch = originalFetch
  search = "tab=runs"
  cleanup()
})

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } })
}

/** An authored pipeline with one connector, as `GET /api/pipelines/{id}` sends it. */
const PIPELINE: PipelineDetail = {
  id: "pl-connector-1",
  name: "northwind_orders_clean",
  kind: "batch",
  status: "ready",
  owner: "system",
  source: "bronze.northwind_orders",
  target: "silver.northwind_orders",
  connectorId: "conn-pg-lakehouse",
  schedule: "manual",
  lastRunAt: "2026-10-23T04:00:00.000Z",
  slaOk: null,
  freshnessLagSeconds: { value: null, measured: false },
  engine: "authored",
  description: null,
  graph: null,
  config: [],
  definition: {
    // BLD-1 part 1 / D3: the detail read returns the definition as inputs
    // and steps, and in the form of before.
    inputs: [{ name: "northwind_orders", zone: "bronze", table: "northwind_orders" }],
    steps: [],
    sourceZone: "bronze",
    sourceTable: "northwind_orders",
    incrementalColumn: null,
    transforms: [],
    fbicEnabled: false,
    targetZone: "silver",
    targetTable: "northwind_orders",
    connectorId: "conn-pg-lakehouse",
  },
  orchestratorJob: "authored__pl_connector_1",
  dependsOn: ["ingest_job"],
  targetLag: null,
  runAsName: null,
  upstream: [],
  downstream: [],
  lag: undefined,
} as unknown as PipelineDetail

function run(status: PipelineRun["status"]): PipelineRun {
  return {
    id: "run-0001",
    pipelineId: PIPELINE.id,
    status,
    startedAt: "2026-10-23T04:00:00.000Z",
    endedAt: status === "running" ? undefined : "2026-10-23T04:00:05.000Z",
    processed: null,
    accepted: null,
    rejected: null,
    retried: null,
    costUnits: null,
    durationSeconds: status === "running" ? null : 5,
    queuedAt: "2026-10-23T03:59:58.000Z",
    parentRunId: null,
    rootRunId: null,
    trigger: { kind: "manual", name: null },
  } as PipelineRun
}

type Stub = {
  /** The run status the NEXT runs read answers; the test flips it. */
  status: () => PipelineRun["status"]
  /** The run's error lines, as `GET .../runs/{runId}/logs` answers them. */
  logLines?: { ts: number; level: string; stepKey: string | null; message: string }[]
  /** The pipeline the detail read answers; the test swaps its definition. */
  pipeline?: PipelineDetail
  /** Successive detail reads (the last repeats) — the job-load poll test. */
  details?: PipelineDetail[]
  /** A refused Run now: the 409 error text the trigger POST answers. */
  triggerError?: string
  /** The detail read after a status POST (Mark ready). */
  readyPipeline?: PipelineDetail
  /** Pipeline ids sent to the pause/resume routes (BLD-18). */
  paused?: string[]
  resumed?: string[]
  /** Permissions for `/api/auth/me` (BLD-27, LH-BLD-1-11). Defaults to read+write for operator tests. */
  permissions?: string[]
  /** Override runs list response (BLD-27, LH-BLD-1-01/07/09). */
  runs?: () => PipelineRun[]
  /** Simulate orchestrator unreachable on `/runs` (BLD-22). */
  runsError?: string
}

/** Every `POST .../trigger` body, so a full refresh can be pinned. */
const triggerBodies: unknown[] = []

function stubApi(stub: Stub) {
  triggerBodies.length = 0
  let detailIndex = 0
  let current = stub.pipeline ?? PIPELINE
  return spyOn(globalThis, "fetch").mockImplementation((async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input)
    const method = init?.method ?? "GET"
    if (path.includes("/api/auth/me")) {
      return json({
        id: "u1",
        name: "Operator",
        email: null,
        roles: [],
        permissions: stub.permissions ?? ["pipeline:read", "pipeline:write"],
        tenants: [],
      })
    }
    if (path.endsWith("/api/pipelines/pl-connector-1/status") && method === "POST") {
      current = stub.readyPipeline ?? { ...current, status: "ready" }
      return json(current)
    }
    if (path.endsWith("/api/pipelines/pl-connector-1/pause") && method === "POST") {
      stub.paused?.push("pl-connector-1")
      current = { ...current, status: "paused" }
      return json(current)
    }
    if (path.endsWith("/api/pipelines/pl-connector-1/resume") && method === "POST") {
      stub.resumed?.push("pl-connector-1")
      current = { ...current, status: "ready" }
      return json(current)
    }
    if (path.endsWith("/api/pipelines/pl-connector-1")) {
      if (stub.details?.length) {
        const next = stub.details[Math.min(detailIndex, stub.details.length - 1)]
        detailIndex += 1
        return json(next)
      }
      return json(current)
    }
    if (path.endsWith("/api/pipelines/pl-connector-1/trigger") && method === "POST") {
      triggerBodies.push(init?.body ? JSON.parse(String(init.body)) : {})
      if (stub.triggerError) return json({ error: stub.triggerError }, 409)
      return json(run("running"))
    }
    if (path.endsWith("/api/pipelines/pl-connector-1/runs")) {
      if (stub.runsError) return json({ error: stub.runsError }, 503)
      const list = stub.runs ? stub.runs() : [run(stub.status())]
      return json({ runs: list, unavailable: null })
    }
    if (path.includes("/runs/run-0001/logs")) {
      return json({ lines: stub.logLines ?? [], cursor: "0", truncated: false })
    }
    // `getRunSteps` unwraps the envelope (`{ steps: [...] }`).
    if (path.includes("/runs/run-0001/steps")) return json({ steps: [] })
    return json({ error: "not stubbed" }, 404)
  }) as unknown as typeof fetch)
}

function renderPage() {
  return render(
    <AuthProvider>
      <PipelineDetailPage />
    </AuthProvider>
  )
}

/** The masthead's own status badge — the legend below also says "Running". */
function banner() {
  return within(screen.getByRole("banner"))
}

const OUR_FAILURE =
  'Failure(description="authored pipeline \'pl-connector-1\' config rejected: this pipeline names a connector but its source zone is not bronze: a pipeline made from a connector reads one of that connector\'s Bronze tables. Edit the pipeline: choose bronze and one of the connector\'s tables, or clear its connector.")'

describe("the pipeline page's run state (BLD-8)", () => {
  it("shows a run that ended as failed without waiting for a manual reload", async () => {
    let status: PipelineRun["status"] = "running"
    stubApi({ status: () => status })
    renderPage()

    await waitFor(() => expect(banner().queryByText("Running")).not.toBeNull())

    // The orchestrator records the failure; the page must pick it up on its
    // own poll. Before the fix the poll timer was re-armed on every clock
    // tick and never fired while a run was live, so this stayed "Running".
    status = "failed"
    await waitFor(() => expect(banner().queryByText("Failed")).not.toBeNull(), { timeout: 10_000 })
    expect(banner().queryByText("Running")).toBeNull()
  }, 20_000)

  it("shows this product's own fixed reason for the failed run", async () => {
    stubApi({
      status: () => "failed",
      logLines: [{ ts: 1, level: "ERROR", stepKey: "authored_pl_connector_1", message: OUR_FAILURE }],
    })
    renderPage()

    // A longer wait than the 1 s default: this machine runs several
    // builds at once, and the log read is a second round trip. The
    // callout renders while that read is still in flight ("Reading the
    // log for the error…"), so the reason itself is awaited rather than
    // read from the first paint.
    const callout = await screen.findByRole("note", undefined, { timeout: 8000 })
    await waitFor(
      () =>
        expect(callout.textContent).toContain(
          "config rejected: this pipeline names a connector but its source zone is not bronze"
        ),
      { timeout: 8000 }
    )
    // The wrapper's own text (the `Failure(description=…)` shape) is not
    // what the reader gets.
    expect(callout.textContent).not.toContain("Failure(description=")
  }, 20_000)

  it("withholds upstream error text and points at the run log instead", async () => {
    stubApi({
      status: () => "failed",
      logLines: [
        { ts: 1, level: "ERROR", stepKey: "authored_pl_connector_1", message: "clickhouse: Code: 60. Table bronze.northwind_orders does not exist" },
        { ts: 2, level: "ERROR", stepKey: "authored_pl_connector_1", message: 'Execution of step "authored_pl_connector_1" failed.' },
      ],
    })
    renderPage()

    // A longer wait than the 1 s default: this machine runs several
    // builds at once, and the log read is a second round trip. The
    // callout renders before the log answers, so the fixed sentence is
    // awaited rather than read from the first paint.
    const callout = await screen.findByRole("note", undefined, { timeout: 8000 })
    await waitFor(
      () => expect(callout.textContent).toContain("The run failed; see the run log."),
      { timeout: 8000 }
    )
    // The log panel still shows the engine's words (that is what a log is);
    // the reason above it does not repeat them.
    expect(callout.textContent).not.toContain("Code: 60")
    expect(screen.getByRole("button", { name: /show errors in the log/i })).toBeTruthy()
  }, 20_000)

  // BLD-35 (LH-BLD-15-03 retest): the BLD-17 publish refusal is our own
  // fixed sentence and was already in the log; the banner now classifies it
  // instead of falling back to "see the run log".
  it("shows the classified not-published sentence in the failed-run banner", async () => {
    const reason =
      "silver.northwind_orders was not published: quality rule \"rows_filled\" failed (3; expected 100). It keeps its last version."
    stubApi({
      status: () => "failed",
      logLines: [
        {
          ts: 1,
          level: "ERROR",
          stepKey: "authored_pl_connector_1",
          message: `authored pipeline 'pl-connector-1' not published: ${reason}`,
        },
      ],
    })
    renderPage()

    const callout = await screen.findByRole("note", undefined, { timeout: 8000 })
    await waitFor(() => expect(callout.textContent).toContain(reason), { timeout: 8000 })
    expect(callout.textContent).not.toContain("The run failed; see the run log.")
    expect(callout.textContent).not.toContain("authored pipeline '")
    expect(screen.getByRole("button", { name: /show errors in the log/i })).toBeTruthy()
  }, 20_000)

  // BLD-35: BLD-26 logs the sanitized, bounded engine message in
  // `_format_op_error`; the banner must show it (without the pipeline id)
  // rather than the generic fallback.
  it("shows the sanitized failed-during reason in the failed-run banner", async () => {
    stubApi({
      status: () => "failed",
      logLines: [
        {
          ts: 1,
          level: "ERROR",
          stepKey: "authored_pl_connector_1",
          message:
            "authored pipeline 'pl-connector-1' failed during prepare (HTTPError): ClickHouse HTTP 500: Code: 395. DB::Exception: QA forced failure",
        },
      ],
    })
    renderPage()

    const callout = await screen.findByRole("note", undefined, { timeout: 8000 })
    await waitFor(
      () =>
        expect(callout.textContent).toContain(
          "The pipeline failed during prepare: ClickHouse HTTP 500: Code: 395. DB::Exception: QA forced failure"
        ),
      { timeout: 8000 }
    )
    expect(callout.textContent).not.toContain("The run failed; see the run log.")
    expect(callout.textContent).not.toContain("pl-connector-1")
    expect(callout.textContent).not.toContain("authored pipeline")
    expect(screen.getByRole("button", { name: /show errors in the log/i })).toBeTruthy()
  }, 20_000)
})

// BLD-11 F2/D3: the target lag is the trigger when one is set, whatever the
// stored `schedule` says. BLD-18 adds the other half: a lag-driven pipeline
// is pausable (and visibly paused), because the API now stops its freshness
// sensor instead of only pausing a cron that never fires.
describe("the pipeline page's trigger (BLD-11 / BLD-18)", () => {
  it("a pipeline with a target lag and no schedule never says 'Manual only'", async () => {
    const pipeline: PipelineDetail = {
      ...PIPELINE,
      schedule: "manual",
      targetLag: { kind: "lag", minutes: 10 },
    }
    stubApi({ status: () => "completed", pipeline })
    renderPage()

    expect(await screen.findByText("Within 10 min of its inputs")).toBeTruthy()
    expect(screen.queryByText("Manual only")).toBeNull()
    expect(screen.getByText("Runs when an input changes")).toBeTruthy()
  })

  it("a ready target-lag pipeline offers Pause and clicking it calls the pause route", async () => {
    const paused: string[] = []
    const pipeline: PipelineDetail = {
      ...PIPELINE,
      schedule: "cron: 0 * * * * (RUNNING)",
      targetLag: { kind: "lag", minutes: 120 },
    }
    stubApi({ status: () => "completed", pipeline, paused })
    renderPage()

    expect(await screen.findByText("Within 2 h of its inputs")).toBeTruthy()
    fireEvent.click(screen.getByRole("button", { name: "Pause" }))
    const dialog = await screen.findByRole("dialog")
    fireEvent.click(within(dialog).getByRole("button", { name: "Pause" }))

    await waitFor(() => expect(paused).toEqual(["pl-connector-1"]))
    // The page reflects the pause with the same `· paused` cue as a cron.
    expect(await screen.findByRole("button", { name: "Resume" })).toBeTruthy()
    expect(screen.getAllByText(/· paused/).length).toBeGreaterThan(0)
  })

  it("a paused target-lag pipeline shows a paused chip and offers Resume", async () => {
    const resumed: string[] = []
    const pipeline: PipelineDetail = {
      ...PIPELINE,
      schedule: "cron: 0 * * * * (PAUSED)",
      status: "paused",
      targetLag: { kind: "lag", minutes: 10 },
    }
    stubApi({ status: () => "completed", pipeline, resumed })
    renderPage()

    expect(await screen.findByText("Within 10 min of its inputs")).toBeTruthy()
    expect(screen.getAllByText(/· paused/).length).toBeGreaterThan(0)
    const button = await screen.findByRole("button", { name: "Resume" })
    fireEvent.click(button)
    await waitFor(() => expect(resumed).toEqual(["pl-connector-1"]))
  })

  it("a refused Run now shows the API's reason under the masthead", async () => {
    stubApi({
      status: () => "completed",
      triggerError: "the orchestrator has not loaded this pipeline's job yet; try again in a minute.",
    })
    renderPage()

    fireEvent.click(await screen.findByRole("button", { name: /run now/i }))
    const alert = await screen.findByRole("alert", undefined, { timeout: 8000 })
    expect(alert.textContent).toContain("try again in a minute")
  })

  it("a ready pipeline whose job is loading reloads its detail until the job is there", async () => {
    // The poll is on a 4 s timer: drive it with fake timers so the second
    // detail read is deterministic, then let React flush inside act().
    jest.useFakeTimers()
    try {
      const loading: PipelineDetail = { ...PIPELINE, orchestratorJob: null }
      const loaded: PipelineDetail = { ...PIPELINE, orchestratorJob: "authored__pl_connector_1" }
      // The harness double-mounts (StrictMode), so the first two reads are
      // still loading; only the bounded poll's read sees the job loaded.
      stubApi({ status: () => "completed", details: [loading, loading, loaded] })
      renderPage()

      await act(async () => {})
      expect(screen.getByText("The orchestrator is loading this pipeline's job.")).toBeTruthy()
      // Two separate act() flushes: one poll look per 4 s tick.
      await act(async () => {
        jest.advanceTimersByTime(4500)
      })
      await act(async () => {
        jest.advanceTimersByTime(4500)
      })
      // The detail poll saw the job load; no manual reload was needed.
      expect(screen.queryByText("The orchestrator is loading this pipeline's job.")).toBeNull()
    } finally {
      jest.useRealTimers()
    }
  }, 20_000)

  it("after Mark ready the page shows the pipeline as ready without a reload", async () => {
    const draft: PipelineDetail = { ...PIPELINE, status: "draft", orchestratorJob: null }
    const ready: PipelineDetail = { ...draft, status: "ready" }
    stubApi({ status: () => "completed", pipeline: draft, readyPipeline: ready })
    renderPage()

    fireEvent.click(await screen.findByRole("button", { name: /mark ready/i }))
    // The button's label flips to "Marking ready…" while pending, so wait for
    // the post-reload banner rather than for the label to disappear.
    expect(
      await screen.findByText("The orchestrator is loading this pipeline's job.", undefined, {
        timeout: 8000,
      })
    ).toBeTruthy()
    expect(screen.queryByRole("button", { name: /mark ready/i })).toBeNull()
  })

  // BLD-22 review fix (SHOULD-FIX S2): when `/runs` fails and `orchestratorJob`
  // is null, report only what was observed rather than claiming proof that the
  // catalog read failed.
  it("when orchestratorJob is null and runs fail to load, the banner reports the observed error honestly", async () => {
    const missingJob: PipelineDetail = { ...PIPELINE, orchestratorJob: null }
    stubApi({ status: () => "completed", pipeline: missingJob, runsError: "orchestrator unavailable" })
    renderPage()

    expect(
      await screen.findByText(
        /Runs could not be loaded and the orchestrator has no job for this pipeline; the orchestrator may be unreachable or unable to read the catalog/i,
        undefined,
        {
          timeout: 8000,
        }
      )
    ).toBeTruthy()
    expect(screen.queryByText(/The orchestrator could not read the pipeline catalog/i)).toBeNull()
    expect(screen.queryByText("The orchestrator is loading this pipeline's job.")).toBeNull()
    expect(document.body.textContent).not.toContain("PIPELINE_RUN_TOKEN")
  })
})

// BLD-10 D3: the definition page says the same as the form -- FBIC is not
// available, and a pipeline with no transform copies its source as is.
describe("the pipeline page's Definition tab (BLD-10)", () => {
  /** The stored pipeline with FBIC on or off, as the detail read answers it. */
  function withFbic(fbicEnabled: boolean): PipelineDetail {
    return { ...PIPELINE, definition: { ...PIPELINE.definition!, fbicEnabled } }
  }

  it("says FBIC is not available, and that a pipeline with no transform is a plain copy", async () => {
    search = "tab=definition"
    stubApi({ status: () => "completed", pipeline: withFbic(false) })
    renderPage()

    // The form's own name for it, not a third one.
    expect(await screen.findByText("FBIC enrichment")).toBeTruthy()
    expect(screen.getByText("Not available")).toBeTruthy()
    // The fixture has no transforms, so the target is a plain copy and the
    // chart says so.
    expect(screen.getByText("plain copy of the source")).toBeTruthy()
  })

  it("says a stored-on FBIC is not available either, and what is stored", async () => {
    search = "tab=definition"
    stubApi({ status: () => "completed", pipeline: withFbic(true) })
    renderPage()

    expect(await screen.findByText("Not available (stored as on; nothing runs it)")).toBeTruthy()
  })
})

// BLD-1 part 1 D17: the read view draws inputs, steps and the output, and a
// SQL step shows its SQL.
describe("the pipeline page's flow of inputs and steps (BLD-1 part 1)", () => {
  const SQL = "SELECT c.country, count() AS orders FROM paid AS p JOIN customers AS c ON p.customer_id = c.id GROUP BY c.country"
  const withSteps: PipelineDetail = {
    ...PIPELINE,
    definition: {
      ...PIPELINE.definition!,
      inputs: [
        { name: "orders", zone: "bronze", table: "northwind_orders" },
        { name: "customers", zone: "bronze", table: "northwind_customers" },
      ],
      steps: [
        { name: "paid", kind: "transform", reads: "orders", transforms: ["filter(status = 'paid')"] },
        { name: "by_country", kind: "sql", sql: SQL },
      ],
    },
  }

  it("draws each input and step, and shows a SQL step's SQL when it is selected", async () => {
    search = "tab=definition"
    stubApi({ status: () => "completed", pipeline: withSteps })
    renderPage()

    const chart = await screen.findByRole("group", { name: "Pipeline flowchart" })
    expect(within(chart).getByText("bronze.northwind_orders")).toBeTruthy()
    expect(within(chart).getByText("bronze.northwind_customers")).toBeTruthy()
    expect(within(chart).getByText("paid")).toBeTruthy()
    expect(within(chart).getByText("silver.northwind_orders")).toBeTruthy()

    within(chart).getByText("by_country").closest("button")?.click()
    expect(await screen.findByText("Step 2 of 2 · SQL")).toBeTruthy()
    // `CodeView` shows the step's text as stored.
    expect(document.body.textContent).toContain("GROUP BY c.country")
  })

  // BLD-1 part 1 S3 review R1-S2: a kind the console does not know does not
  // crash the page; it is shown as stored.
  it("shows a step of a kind this console does not know with its kind and stored record", async () => {
    search = "tab=definition"
    const unknown: PipelineDetail = {
      ...withSteps,
      definition: { ...withSteps.definition!, steps: [{ name: "joined", kind: "join", left: "orders" }] },
    }
    stubApi({ status: () => "completed", pipeline: unknown })
    renderPage()

    const chart = await screen.findByRole("group", { name: "Pipeline flowchart" })
    within(chart).getByText("joined").closest("button")?.click()
    expect(await screen.findByText("Step 1 of 1 · join")).toBeTruthy()
    expect(document.body.textContent).toContain('"left": "orders"')
  })

  it("lists a form step's operations and what it reads", async () => {
    search = "tab=definition"
    stubApi({ status: () => "completed", pipeline: withSteps })
    renderPage()

    const chart = await screen.findByRole("group", { name: "Pipeline flowchart" })
    within(chart).getByText("paid").closest("button")?.click()
    // BLD-16 / J9: the read view says the editor's word for the kind.
    expect(await screen.findByText("Step 1 of 2 · Operations")).toBeTruthy()
    expect(screen.getByText("filter(status = 'paid')")).toBeTruthy()
  })
})

// BLD-17 S2-T6: the read view shows the published tables and the column
// choice with the output, and draws each published table.
describe("the pipeline page's published steps (BLD-17)", () => {
  const withPublished: PipelineDetail = {
    ...PIPELINE,
    definition: {
      ...PIPELINE.definition!,
      inputs: [{ name: "orders", zone: "bronze", table: "northwind_orders" }],
      steps: [
        { name: "paid", kind: "transform", reads: "orders", transforms: ["filter(status = 'paid')"] },
        { name: "by_country", kind: "sql", sql: "SELECT country, count() AS n FROM paid GROUP BY country" },
      ],
      published: [{ step: "paid", zone: "silver", table: "orders_paid" }],
      onColumnChange: "fail",
    },
  }

  it("draws the published table and shows both tables and the choice on the output's panel", async () => {
    search = "tab=definition"
    stubApi({ status: () => "completed", pipeline: withPublished })
    renderPage()

    const chart = await screen.findByRole("group", { name: "Pipeline flowchart" })
    expect(within(chart).getByText("silver.orders_paid")).toBeTruthy()
    within(chart).getByText("silver.northwind_orders").closest("button")?.click()
    expect(await screen.findByText("Output table")).toBeTruthy()
    const list = screen.getByRole("list", { name: "Published steps" })
    expect(list.textContent).toBe("paid → silver.orders_paid")
    expect(screen.getByText("Stop the run")).toBeTruthy()

    within(chart).getByText("silver.orders_paid").closest("button")?.click()
    expect(await screen.findByText("Published table")).toBeTruthy()
  })

  it("says a pipeline stored before BLD-17 publishes nothing and takes the new columns", async () => {
    search = "tab=definition"
    stubApi({ status: () => "completed", pipeline: PIPELINE })
    renderPage()
    const chart = await screen.findByRole("group", { name: "Pipeline flowchart" })
    within(chart).getAllByRole("button").at(-1)?.click()
    expect(await screen.findByText("None: only the output table is written.")).toBeTruthy()
    expect(screen.getByText("Take the new columns")).toBeTruthy()
  })
})

// BLD-1 part 1, the pipeline as text (plan X6; task T3): the "Stored
// definition" panel shows the text form, with Copy, in place of the JSON.
describe("the pipeline page's stored definition as text (BLD-1 part 1)", () => {
  const twoInputs: PipelineDetail = {
    ...PIPELINE,
    definition: {
      ...PIPELINE.definition!,
      inputs: [
        { name: "orders", zone: "bronze", table: "northwind_orders" },
        { name: "customers", zone: "bronze", table: "northwind_customers" },
      ],
      steps: [
        { name: "paid", kind: "transform", reads: "orders", transforms: ["filter(status = 'paid')"] },
        {
          name: "by_country",
          kind: "sql",
          sql: "SELECT c.country, count() AS n\nFROM paid AS p\nJOIN customers AS c ON p.customer_id = c.id\nGROUP BY c.country",
        },
      ],
      published: [{ step: "paid", zone: "silver", table: "orders_paid" }],
      onColumnChange: "add",
    },
  }

  /** The text the panel's CodeView holds. */
  async function panelText(): Promise<string> {
    const title = await screen.findByText("Stored definition")
    const panel = title.closest("section") as HTMLElement
    const content = await waitFor(() => {
      const found = panel.querySelector(".cm-content")
      if (!found) throw new Error("no code view yet")
      return found as HTMLElement
    })
    return [...content.querySelectorAll(".cm-line")].map((line) => line.textContent ?? "").join("\n")
  }

  it("shows the text form of a two-input pipeline with a SQL step and a published step, and copies it", async () => {
    search = "tab=definition"
    stubApi({ status: () => "completed", pipeline: twoInputs })
    const writeText = mock(async () => {})
    const before = Object.getOwnPropertyDescriptor(navigator, "clipboard")
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true })
    try {
      renderPage()
      const text = await panelText()
      expect(text.startsWith("version: 1\n")).toBe(true)
      expect(text).toContain("  - name: customers\n    zone: bronze\n    table: northwind_customers")
      expect(text).toContain("    sql: |-\n      SELECT c.country, count() AS n\n      FROM paid AS p\n")
      expect(text).toContain("published:\n  - step: paid\n    zone: silver\n    table: orders_paid")
      expect(text).toContain("  onColumnChange: add")
      expect(text).not.toContain("sourceZone")
      const panel = screen.getByText("Stored definition").closest("section") as HTMLElement
      fireEvent.click(within(panel).getByRole("button", { name: "Copy" }))
      await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1))
      const copied = (writeText.mock.calls[0] as unknown[])[0] as string
      expect(copied.endsWith("\n")).toBe(true)
      expect(copied.trimEnd()).toBe(text.trimEnd())
    } finally {
      if (before) Object.defineProperty(navigator, "clipboard", before)
    }
  })
})

// WEB-3 S3-D9: a pipeline that names its target table opens that table's
// Lineage tab; one that names none keeps the Lineage page.
describe("the pipeline page's lineage link (WEB-3 S3-D9)", () => {
  it("opens the target table's Lineage tab when the pipeline names one", async () => {
    search = "tab=settings"
    stubApi({ status: () => "completed", pipeline: { ...PIPELINE, targetAssetId: "silver.northwind_orders" } })
    renderPage()
    const link = await screen.findByRole("link", { name: "open its target table's Lineage tab" })
    expect(link.getAttribute("href")).toBe("/data/assets/silver.northwind_orders?tab=lineage")
  })

  it("keeps the Lineage page for a pipeline with no target table", async () => {
    search = "tab=settings"
    stubApi({ status: () => "completed" })
    renderPage()
    const link = await screen.findByRole("link", { name: "open in Lineage" })
    expect(link.getAttribute("href")).toBe("/lineage?focus=silver.northwind_orders")
  })
})

// ── BLD-16 (BLD-1 part 2) / J9: the new kinds in words ───────────────────

describe("the pipeline page's form steps in words (BLD-16)", () => {
  const SQL_BASE = {
    sourceZone: "bronze",
    sourceTable: "orders_raw",
    incrementalColumn: null,
    transforms: [],
    fbicEnabled: false,
    targetZone: "silver",
    targetTable: "sales_by_country",
    connectorId: null,
  }

  /** The plan's J2 example: the three new kinds, one after the other. */
  const formSteps: PipelineDetail = {
    ...PIPELINE,
    definition: {
      ...SQL_BASE,
      inputs: [
        { name: "orders", zone: "bronze", table: "orders_raw" },
        { name: "customers", zone: "bronze", table: "customers" },
      ],
      steps: [
        {
          name: "joined",
          kind: "join",
          left: "orders",
          right: "customers",
          joinType: "left",
          on: [{ left: "customer_id", right: "id" }],
          columns: [
            { side: "left", column: "order_id" },
            { side: "left", column: "amount" },
            { side: "right", column: "country" },
            { side: "right", column: "id", name: "customer_ref" },
          ],
        },
        {
          name: "by_country",
          kind: "aggregate",
          reads: "joined",
          groupBy: ["country"],
          measures: [
            { function: "sum", column: "amount", name: "revenue" },
            { function: "count", name: "order_count" },
          ],
          havingMatch: "all",
          having: [{ column: "revenue", operator: ">", value: "1000" }],
        },
        {
          name: "big_or_local",
          kind: "filter",
          reads: "by_country",
          match: "any",
          conditions: [
            { column: "revenue", operator: ">=", value: "5000" },
            { column: "country", operator: "=", value: "ID" },
          ],
        },
      ],
    },
  }

  it("shows each of the three kinds in words, with what it computes", async () => {
    search = "tab=definition"
    stubApi({ status: () => "completed", pipeline: formSteps })
    renderPage()

    const chart = await screen.findByRole("group", { name: "Pipeline flowchart" })
    within(chart).getByText("joined").closest("button")?.click()
    expect(await screen.findByText("Step 1 of 3 · Join")).toBeTruthy()
    // J9's own words: "left join of orders and customers on customer_id = id".
    // (The paragraph marks the names in spans, so the sentence is read from
    // the page's text, not from one element.)
    await waitFor(() => expect(document.body.textContent).toContain("left join of orders and customers on"))
    expect(document.body.textContent).toContain("customer_id = id")
    expect(document.body.textContent).toContain("id as customer_ref")

    within(chart).getByText("by_country").closest("button")?.click()
    expect(await screen.findByText("Step 2 of 3 · Aggregate")).toBeTruthy()
    await waitFor(() => expect(document.body.textContent).toContain("Group by country"))
    expect(document.body.textContent).toContain("revenue = sum of amount")
    expect(document.body.textContent).toContain("order_count = count")
    // BLD-16 review R2: a having drops groups, so the words say it does.
    expect(document.body.textContent).toContain("Keep groups where revenue > 1000")

    within(chart).getByText("big_or_local").closest("button")?.click()
    expect(await screen.findByText("Step 3 of 3 · Filter")).toBeTruthy()
    await waitFor(() => expect(document.body.textContent).toContain("any of 2 conditions"))
    expect(document.body.textContent).toContain("revenue >= 5000")
    expect(document.body.textContent).toContain("country = ID")
  })

  it("still shows a stored record for a kind it cannot show — a join whose fields do not parse", async () => {
    search = "tab=definition"
    const broken: PipelineDetail = {
      ...PIPELINE,
      definition: {
        ...SQL_BASE,
        inputs: [{ name: "orders", zone: "bronze", table: "orders_raw" }],
        steps: [{ name: "joined", kind: "join", left: "orders" }],
      },
    }
    stubApi({ status: () => "completed", pipeline: broken })
    renderPage()

    const chart = await screen.findByRole("group", { name: "Pipeline flowchart" })
    within(chart).getByText("joined").closest("button")?.click()
    expect(await screen.findByText("Step 1 of 1 · join")).toBeTruthy()
    expect(document.body.textContent).toContain('"left": "orders"')
  })
})

describe("BLD-12 materialization on the pipeline page", () => {
  const incremental: PipelineDetail = {
    ...PIPELINE,
    kind: "incremental",
    incrementalColumn: "event_time",
    incrementalStrategy: "partition_replace",
    partitionGranularity: "month",
    lookbackHours: 24,
  }

  it("shows the materialization settings in the Settings tab", async () => {
    search = "tab=settings"
    stubApi({ status: () => "completed", pipeline: incremental })
    renderPage()

    const settings = await screen.findByRole("tabpanel", { name: "Settings" })
    expect(within(settings).getByText("Incremental")).toBeTruthy()
    expect(within(settings).getByText("Replace time partitions")).toBeTruthy()
    expect(within(settings).getByText("event_time")).toBeTruthy()
    expect(within(settings).getByText("Month")).toBeTruthy()
    expect(within(settings).getByText("24")).toBeTruthy()
  })

  it("offers Full refresh only for an authored incremental pipeline and sends fullRefresh: true", async () => {
    stubApi({ status: () => "completed", pipeline: incremental })
    renderPage()
    expect(await screen.findByRole("button", { name: /full refresh/i })).toBeTruthy()
    expect(triggerBodies).toEqual([])

    fireEvent.click(screen.getByRole("button", { name: /full refresh/i }))
    await waitFor(() => expect(triggerBodies.length).toBe(1))
    expect(triggerBodies[0]).toEqual({ fullRefresh: true })
  })

  it("does not offer Full refresh for a full-rebuild pipeline", async () => {
    stubApi({ status: () => "completed" })
    renderPage()
    await screen.findByRole("button", { name: /run now/i })
    expect(screen.queryByRole("button", { name: /full refresh/i })).toBeNull()
  })

  // BLD-33: a batch pipeline keeps an old stored incremental cursor in some
  // rows; the Flow and Settings summaries must follow `kind` and never call
  // it "Incremental on updated_at".
  it("shows Full rebuild and no incremental cursor for a batch pipeline with a stored cursor", async () => {
    const batchWithStaleCursor: PipelineDetail = {
      ...PIPELINE,
      kind: "batch",
      incrementalColumn: "updated_at",
      definition: {
        ...PIPELINE.definition!,
        incrementalColumn: "updated_at",
        incrementalStrategy: "append",
      },
    }
    search = "tab=definition"
    stubApi({ status: () => "completed", pipeline: batchWithStaleCursor })
    renderPage()

    expect(await screen.findByText("Full rebuild every run (no incremental cursor)")).toBeTruthy()
    expect(screen.queryByText("Incremental on updated_at")).toBeNull()
    expect(screen.queryByText(/Incremental on/)).toBeNull()
  })

  it("shows Full rebuild and hides a cursor column in Settings for a batch pipeline", async () => {
    const batchWithStaleCursor: PipelineDetail = {
      ...PIPELINE,
      kind: "batch",
      incrementalColumn: "updated_at",
      definition: {
        ...PIPELINE.definition!,
        incrementalColumn: "updated_at",
      },
    }
    search = "tab=settings"
    stubApi({ status: () => "completed", pipeline: batchWithStaleCursor })
    renderPage()

    const settings = await screen.findByRole("tabpanel", { name: "Settings" })
    expect(within(settings).getByText("Full rebuild")).toBeTruthy()
    expect(within(settings).queryByText("Incremental")).toBeNull()
    expect(within(settings).queryByText("Cursor column")).toBeNull()
    expect(within(settings).queryByText("updated_at")).toBeNull()
  })
})

describe("BLD-27 auto-refresh, freshness sync, lineage focus, and permissions", () => {
  it("picks up a run a sensor started without a reload while the page stays open (BLD-32, LH-BLD-2-01)", async () => {
    jest.useFakeTimers()
    try {
      let sensorRun = false
      const started: PipelineRun = {
        ...run("completed"),
        id: "run-sensor-0001",
        trigger: { kind: "sensor", name: "authored_lag_sensor" },
      }
      stubApi({
        status: () => "completed",
        runs: () => (sensorRun ? [started] : []),
      })
      renderPage()
      await act(async () => {})
      expect(screen.queryByText("run-sens")).toBeNull()
      // A lag/chain sensor launches a run while the page is open: the slow
      // 30 s poll refreshes the detail and the run list on its own.
      sensorRun = true
      await act(async () => {
        jest.advanceTimersByTime(30_100)
      })
      await act(async () => {})
      expect(screen.getByText("run-sens")).toBeTruthy()
    } finally {
      jest.useRealTimers()
    }
  }, 20_000)

  it("polls across multiple ticks while a run is non-terminal and stops once terminal (LH-BLD-1-01, LH-BLD-1-07)", async () => {
    // BLD-27 review fix (BLOCKER B1): never call Testing Library's waitFor()
    // while fake timers are active under Bun (it looks up global `jest` and
    // leaks timer/act state across subsequent tests). Flush with act() and
    // assert directly, matching the loading-job poll test above.
    jest.useFakeTimers()
    try {
      let polls = 0
      const sequence: PipelineRun["status"][] = ["running", "running", "completed"]
      stubApi({
        status: () => {
          const next = sequence[Math.min(polls, sequence.length - 1)]
          polls += 1
          return next
        },
      })
      renderPage()

      await act(async () => {})
      expect(banner().queryByText("Running")).not.toBeNull()
      expect(polls).toBe(1)

      // First poll tick: still running — polling MUST continue (previously stopped after tick 1).
      await act(async () => {
        jest.advanceTimersByTime(4_100)
      })
      await act(async () => {})
      expect(polls).toBe(2)
      expect(banner().queryByText("Running")).not.toBeNull()

      // Second poll tick: run transitions to completed.
      await act(async () => {
        jest.advanceTimersByTime(4_100)
      })
      await act(async () => {})
      expect(banner().queryByText("Completed")).not.toBeNull()
      const settledPolls = polls

      // Subsequent ticks after reaching terminal state must NOT poll again.
      await act(async () => {
        jest.advanceTimersByTime(12_000)
      })
      await act(async () => {})
      expect(polls).toBe(settledPolls)
    } finally {
      jest.useRealTimers()
    }
  })

  it("refreshes the Freshness card immediately when Copilot mutates the pipeline (LH-BLD-2-07)", async () => {
    const before: PipelineDetail = { ...PIPELINE, targetLag: null, lag: null }
    const after: PipelineDetail = {
      ...PIPELINE,
      targetLag: { kind: "lag", minutes: 15 },
      lag: { status: "not_measured", lagSeconds: null, lastCheckAt: null, reason: "Waiting for first check" },
    }
    stubApi({ status: () => "completed", details: [before, after] })
    renderPage()

    const freshness = await screen.findByRole("region", { name: "Freshness" })
    expect(within(freshness).getByText("Not configured")).toBeTruthy()

    act(() => {
      notifyPipelinesChanged()
    })

    await waitFor(() => expect(within(freshness).getByText("15 minutes")).toBeTruthy())
  })

  it("links the Lineage button to the output dataset key instead of the pipeline id (LH-BLD-15-08)", async () => {
    search = "tab=runs"
    stubApi({ status: () => "completed" })
    renderPage()

    const lineageBtn = await screen.findByText("Lineage")
    expect(lineageBtn.closest("a")?.getAttribute("href")).toBe("/lineage?focus=silver.northwind_orders")
  })

  it("renders legacy Dagster pipeline Last run fallback and honest dashes (LH-BLD-1-09)", async () => {
    const legacy: PipelineDetail = {
      ...PIPELINE,
      id: "legacy_job",
      engine: "dagster",
      definition: null,
      target: null,
      lastRunAt: "2026-10-23T04:00:00.000Z",
    }
    stubApi({ status: () => "completed", pipeline: legacy, runs: () => [] })
    renderPage()

    expect(await screen.findByText("No finished run yet")).toBeTruthy()
    expect(screen.queryByText("No run in the orchestrator's history")).toBeNull()
  })

  it("hides write actions when caller lacks pipeline:write while keeping read-only view intact (LH-BLD-1-11)", async () => {
    search = "tab=runs"
    stubApi({ status: () => "failed", permissions: ["pipeline:read"] })
    renderPage()

    expect(await screen.findByRole("heading", { name: PIPELINE.name })).toBeTruthy()
    expect((await screen.findByText("Lineage")).closest("a")).toBeTruthy()
    expect(screen.queryByRole("button", { name: /run now/i })).toBeNull()
    expect(screen.queryByRole("button", { name: /more actions/i })).toBeNull()
    expect(screen.queryByRole("button", { name: /re-run/i })).toBeNull()
    expect(screen.queryByRole("button", { name: /configure target lag/i })).toBeNull()
  })
})
