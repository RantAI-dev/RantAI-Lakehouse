import { afterEach, describe, expect, it, mock } from "bun:test"
import { ServiceError } from "../errors"
import type { CreatePipelineInput } from "../contracts/pipelines"
import { dagsterPipelineService } from "./pipelines"

const originalFetch = global.fetch

afterEach(() => {
  global.fetch = originalFetch
})

type Call = { url: string; init: RequestInit }

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  })
}

function stubFetch(answer: (call: Call) => Response): Call[] {
  const calls: Call[] = []
  global.fetch = mock(async (input: RequestInfo | URL, init?: RequestInit) => {
    const call: Call = { url: String(input), init: init ?? {} }
    calls.push(call)
    return answer(call)
  }) as unknown as typeof fetch
  return calls
}

async function rejection(run: Promise<unknown>): Promise<ServiceError> {
  try {
    await run
  } catch (err) {
    if (err instanceof ServiceError) return err
    throw new Error(`expected ServiceError, got: ${String(err)}`)
  }
  throw new Error("expected rejection, call resolved")
}

describe("dagsterPipelineService.setTargetLag", () => {
  it("sends PUT /api/pipelines/{id}/target-lag with { targetLag } and returns updated pipeline", async () => {
    const calls = stubFetch(() =>
      json({
        id: "pl-1",
        name: "pl-1",
        targetLag: { kind: "lag", minutes: 15 },
        orchestratorReloaded: true,
      })
    )

    const res = await dagsterPipelineService.setTargetLag("pl-1", { kind: "lag", minutes: 15 })

    expect(calls).toHaveLength(1)
    expect(calls[0].url).toBe("/api/pipelines/pl-1/target-lag")
    expect(calls[0].init.method).toBe("PUT")
    expect(JSON.parse(calls[0].init.body as string)).toEqual({
      targetLag: { kind: "lag", minutes: 15 },
    })
    expect(res.targetLag).toEqual({ kind: "lag", minutes: 15 })
  })

  it("sends PUT with null targetLag to clear target lag", async () => {
    const calls = stubFetch(() =>
      json({
        id: "pl-1",
        name: "pl-1",
        targetLag: null,
        orchestratorReloaded: true,
      })
    )

    const res = await dagsterPipelineService.setTargetLag("pl-1", null)

    expect(calls).toHaveLength(1)
    expect(calls[0].url).toBe("/api/pipelines/pl-1/target-lag")
    expect(calls[0].init.method).toBe("PUT")
    expect(JSON.parse(calls[0].init.body as string)).toEqual({
      targetLag: null,
    })
    expect(res.targetLag).toBeNull()
  })

  it("throws invalid_request on 400 (e.g. cycle detected or invalid minutes)", async () => {
    stubFetch(() =>
      json({ error: "target lag would create a cycle: pl-1 -> pl-2 -> pl-1" }, 400)
    )

    const err = await rejection(
      dagsterPipelineService.setTargetLag("pl-1", { kind: "lag", minutes: 15 })
    )
    expect(err.code).toBe("invalid_request")
    expect(err.message).toBe("target lag would create a cycle: pl-1 -> pl-2 -> pl-1")
  })

  it("throws not_found on 404 (e.g. non-authored or nonexistent pipeline)", async () => {
    stubFetch(() => json({ error: "Pipeline not found or not authored" }, 404))

    const err = await rejection(
      dagsterPipelineService.setTargetLag("unknown-pl", { kind: "downstream" })
    )
    expect(err.code).toBe("not_found")
  })
})

// BLD-1 part 1 / D16: the preview of one input or step of an unsaved
// definition. The body and the answer are plan section 3's contract.
describe("dagsterPipelineService.previewPipelineStep", () => {
  const body = {
    inputs: [{ name: "orders", zone: "bronze", table: "orders" }],
    steps: [{ name: "paid", kind: "sql" as const, sql: "SELECT * FROM orders" }],
    upTo: "paid",
  }

  it("posts the definition and upTo to /api/pipelines/preview and returns columns, rows and truncated", async () => {
    const calls = stubFetch(() =>
      json({ columns: [{ name: "id", type: "Int64" }], rows: [[1], [2]], truncated: false })
    )

    const res = await dagsterPipelineService.previewPipelineStep(body)

    expect(calls).toHaveLength(1)
    expect(calls[0].url).toBe("/api/pipelines/preview")
    expect(calls[0].init.method).toBe("POST")
    expect(JSON.parse(calls[0].init.body as string)).toEqual(body)
    expect(res).toEqual({ columns: [{ name: "id", type: "Int64" }], rows: [[1], [2]], truncated: false })
  })

  it("keeps the API's sentence on a 400, so the editor can read the step it names (D7)", async () => {
    stubFetch(() => json({ error: "steps[0]: this step reads a table that is not an input; add it under Inputs" }, 400))

    const err = await rejection(dagsterPipelineService.previewPipelineStep(body))

    expect(err.code).toBe("invalid_request")
    expect(err.message).toBe("steps[0]: this step reads a table that is not an input; add it under Inputs")
  })

  it("throws invalid_request on a 422 refusal by the access check, with its message", async () => {
    stubFetch(() => json({ error: "inputs[0]: you may not read this table" }, 422))

    const err = await rejection(dagsterPipelineService.previewPipelineStep(body))

    expect(err.code).toBe("invalid_request")
    expect(err.message).toBe("inputs[0]: you may not read this table")
  })

  // BLD-1-AC11 and WEB-11: a caller without `pipeline:write` is refused with
  // the shared sentence (`deniedFor`), not the API's code.
  it("throws permission_denied with the shared sentence on a 403", async () => {
    stubFetch(() => json({ error: "permission_denied: pipeline:write" }, 403))

    const err = await rejection(dagsterPipelineService.previewPipelineStep(body))

    expect(err.code).toBe("permission_denied")
    expect(err.status).toBe(403)
    expect(err.message).toBe("You don't have access. This needs the pipeline:write permission.")
  })
})

// QA TC-1734 F3, LH-DATA-19-03, LH-BLD-2-03 F1 (WEB-11): a refusal is not an
// outage and not the API's code.
describe("dagsterPipelineService.listPipelines", () => {
  it("listPipelines throws permission_denied on a 403 and does not answer an empty list", async () => {
    stubFetch(() => json({ error: "permission_denied: pipeline:read" }, 403))

    const err = await rejection(dagsterPipelineService.listPipelines())
    expect(err.code).toBe("permission_denied")
    expect(err.status).toBe(403)
    expect(err.message).toBe("You don't have access. This needs the pipeline:read permission.")
  })

  it("listPipelines still answers the 503 body, so the page can say the orchestrator was not reached", async () => {
    stubFetch(() => json({ pipelines: [], error: "The orchestrator did not answer." }, 503))

    const res = await dagsterPipelineService.listPipelines()
    expect(res.error).toBe("The orchestrator did not answer.")
    expect(res.pipelines).toEqual([])
  })
})

describe("dagsterPipelineService.getPipeline", () => {
  it("getPipeline throws permission_denied on a 403, not unavailable", async () => {
    stubFetch(() => json({ error: "permission_denied: pipeline:read" }, 403))

    const err = await rejection(dagsterPipelineService.getPipeline("pl-1"))
    expect(err.code).toBe("permission_denied")
    expect(err.status).toBe(403)
    expect(err.message).toBe("You don't have access. This needs the pipeline:read permission.")
  })
})

describe("dagsterPipelineService refusals on a write", () => {
  it("setTargetLag throws permission_denied with the sentence on a 403", async () => {
    stubFetch(() => json({ error: "permission_denied: pipeline:write" }, 403))

    const err = await rejection(dagsterPipelineService.setTargetLag("pl-1", { kind: "lag", minutes: 7 }))
    expect(err.code).toBe("permission_denied")
    expect(err.status).toBe(403)
    expect(err.message).toBe("You don't have access. This needs the pipeline:write permission.")
  })

  it("createPipeline throws the sentence, not the API's code, on a 403", async () => {
    stubFetch(() => json({ error: "permission_denied: pipeline:write" }, 403))

    const err = await rejection(dagsterPipelineService.createPipeline({} as CreatePipelineInput))
    expect(err.code).toBe("permission_denied")
    expect(err.message).toBe("You don't have access. This needs the pipeline:write permission.")
    expect(err.message).not.toContain("permission_denied")
  })
})

describe("dagsterPipelineService re-upload chain read", () => {
  it("reads the newest chain step from the pipeline's own route", async () => {
    const step = {
      rootRunId: "root-1",
      sourceTable: "bronze.orders",
      outcome: "started",
      reason: null,
      runId: "run-42",
      causePipelineId: null,
      causePipelineName: null,
      recordedAt: "2026-11-20T10:02:11Z",
    }
    const calls = stubFetch(() => json({ last: step }))

    const signal = new AbortController().signal
    const body = await dagsterPipelineService.getReuploadChain("pl gold", signal)

    expect(body).toEqual({ last: step })
    expect(calls[0].url).toContain("/api/pipelines/pl%20gold/reupload-chain")
    expect(calls[0].init?.signal).toBe(signal)
  })

  it("reads a null last step before any re-upload", async () => {
    stubFetch(() => json({ last: null }))
    expect(await dagsterPipelineService.getReuploadChain("pl-1")).toEqual({ last: null })
  })
})

// BLD-16 / J6: the SQL of one form step of an unsaved definition. The body
// and the answer are the plan's contract; a 400 keeps the API's sentence so
// the editor can select the step and the row it names (D7).
describe("dagsterPipelineService.stepSql", () => {
  const body = {
    inputs: [
      { name: "orders", zone: "silver", table: "orders" },
      { name: "customers", zone: "silver", table: "customers" },
    ],
    steps: [
      {
        name: "joined",
        kind: "join" as const,
        left: "orders",
        right: "customers",
        joinType: "left",
        on: [{ left: "customer_id", right: "id" }],
        columns: [{ side: "left", column: "order_id" }],
      },
    ],
    step: "joined",
  }
  const sql =
    "SELECT `__left`.`order_id` AS `order_id` FROM `orders` AS `__left` " +
    "LEFT JOIN `customers` AS `__right` ON `__left`.`customer_id` = `__right`.`id`"

  it("posts the definition and step to /api/pipelines/step-sql and returns the sql", async () => {
    const calls = stubFetch(() => json({ sql }))

    const res = await dagsterPipelineService.stepSql(body)

    expect(calls).toHaveLength(1)
    expect(calls[0].url).toBe("/api/pipelines/step-sql")
    expect(calls[0].init.method).toBe("POST")
    expect(JSON.parse(calls[0].init.body as string)).toEqual(body)
    expect(res).toEqual({ sql })
  })

  it("keeps the API's sentence on a 400, as the preview does (D7)", async () => {
    stubFetch(() =>
      json(
        {
          error:
            "steps[0].on[0]: a column must be a plain name (letters, digits and underscores, not starting with a digit)",
        },
        400
      )
    )

    const err = await rejection(dagsterPipelineService.stepSql(body))

    expect(err.code).toBe("invalid_request")
    expect(err.message).toBe(
      "steps[0].on[0]: a column must be a plain name (letters, digits and underscores, not starting with a digit)"
    )
  })
})

describe("dagsterPipelineService.triggerPipeline (BLD-12)", () => {
  it("sends { fullRefresh: true } in the trigger body, and an empty body for a normal run", async () => {
    const calls = stubFetch(() => json({ id: "run-1", status: "started" }))
    await dagsterPipelineService.triggerPipeline("pl-1", { fullRefresh: true })
    expect(calls[0]?.url).toBe("/api/pipelines/pl-1/trigger")
    expect(JSON.parse(String(calls[0]?.init.body))).toEqual({ fullRefresh: true })

    await dagsterPipelineService.triggerPipeline("pl-1")
    expect(calls[1]?.init.body).toBeUndefined()
  })
})

// BLD-17 S2-T1 (D2, D3): the published steps and the column choice travel on
// the definition and in both save bodies, and a body without them stays
// without them (an update without either keeps what is stored).
describe("dagsterPipelineService published steps and column choice (BLD-17)", () => {
  const published = [{ step: "paid", zone: "silver", table: "orders_paid" }]

  it("reads published, onColumnChange and publishedTables from the detail", async () => {
    stubFetch(() =>
      json({
        id: "pl-1",
        name: "orders",
        publishedTables: ["silver.orders_paid"],
        definition: { inputs: [], steps: [], published, onColumnChange: "add" },
      })
    )
    const detail = await dagsterPipelineService.getPipeline("pl-1")
    expect(detail.publishedTables).toEqual(["silver.orders_paid"])
    expect(detail.definition?.published).toEqual(published)
    expect(detail.definition?.onColumnChange).toBe("add")
  })

  it("sends published and onColumnChange in the create body", async () => {
    const calls = stubFetch(() => json({ id: "pl-1" }))
    await dagsterPipelineService.createPipeline({
      name: "orders",
      kind: "batch",
      inputs: [{ name: "orders", zone: "bronze", table: "orders" }],
      steps: [],
      targetZone: "silver",
      targetTable: "orders",
      schedule: "",
      published,
      onColumnChange: "fail",
    })
    const body = JSON.parse(String(calls[0]?.init.body))
    expect(body.published).toEqual(published)
    expect(body.onColumnChange).toBe("fail")
  })

  it("sends both in the update body when given and neither when absent", async () => {
    const calls = stubFetch(() => json({ id: "pl-1" }))
    const base = {
      kind: "batch",
      inputs: [{ name: "orders", zone: "bronze", table: "orders" }],
      steps: [],
      targetZone: "silver",
      targetTable: "orders",
      schedule: "",
    }
    await dagsterPipelineService.updatePipeline("pl-1", { ...base, published, onColumnChange: "replace" })
    await dagsterPipelineService.updatePipeline("pl-1", base)
    const first = JSON.parse(String(calls[0]?.init.body))
    expect(first.published).toEqual(published)
    expect(first.onColumnChange).toBe("replace")
    const second = JSON.parse(String(calls[1]?.init.body))
    expect("published" in second).toBe(false)
    expect("onColumnChange" in second).toBe(false)
  })
})

// BLD-30 (QA LH-BLD-15-04 finding 1): the version routes existed on the API
// but had no console client, so the page could not list history or restore.
describe("dagsterPipelineService version history (BLD-30)", () => {
  it("reads GET /api/pipelines/{id}/versions as the metadata list", async () => {
    const calls = stubFetch(() =>
      json([
        {
          version: 3,
          event: "restored",
          changedBy: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
          changedAt: "2026-12-04T04:30:00.000Z",
          restoredFromVersion: 1,
          tenantId: "11111111-1111-4111-8111-000000000001",
        },
        {
          version: 2,
          event: "updated",
          changedBy: null,
          changedAt: "2026-12-04T04:25:00.000Z",
          restoredFromVersion: null,
        },
      ])
    )

    const versions = await dagsterPipelineService.listPipelineVersions("pl-1")

    expect(calls[0]?.url).toBe("/api/pipelines/pl-1/versions")
    expect(versions.map((v) => v.version)).toEqual([3, 2])
    expect(versions[0]?.restoredFromVersion).toBe(1)
    expect(versions[1]?.restoredFromVersion).toBeNull()
  })

  it("reads one version's snapshot from GET /api/pipelines/{id}/versions/{n}", async () => {
    const calls = stubFetch(() =>
      json({
        kind: "incremental",
        name: "orders",
        status: "ready",
        inputs: [{ name: "orders", zone: "bronze", table: "orders" }],
        steps: [],
        published: [],
        onColumnChange: "replace",
        sourceZone: "bronze",
        sourceTable: "orders",
        incrementalColumn: "updated_at",
        incrementalStrategy: "append",
        partitionGranularity: "day",
        lookbackHours: 0,
        transforms: [],
        fbicEnabled: false,
        targetZone: "silver",
        targetTable: "orders",
        schedule: "",
        owner: "ops",
        description: null,
        maxRetries: 2,
        dependsOn: [],
      })
    )

    const snapshot = await dagsterPipelineService.getPipelineVersion("pl-1", 2)

    expect(calls[0]?.url).toBe("/api/pipelines/pl-1/versions/2")
    expect(snapshot.incrementalColumn).toBe("updated_at")
    expect(snapshot.name).toBe("orders")
  })

  it("restores a version through POST /api/pipelines/{id}/versions/{n}/restore", async () => {
    const calls = stubFetch(() => json({ id: "pl-1", name: "orders" }))

    const restored = await dagsterPipelineService.restorePipelineVersion("pl-1", 1)

    expect(calls[0]?.url).toBe("/api/pipelines/pl-1/versions/1/restore")
    expect(calls[0]?.init.method).toBe("POST")
    expect(restored.id).toBe("pl-1")
  })

  it("keeps the API's own sentence for a restore the save-time checks refuse", async () => {
    stubFetch(() => json({ error: "incrementalColumn updated_at does not exist in the source table bronze.orders" }, 400))

    const err = await rejection(dagsterPipelineService.restorePipelineVersion("pl-1", 1))

    expect(err.code).toBe("invalid_request")
    expect(err.message).toContain("does not exist in the source table")
  })
})
