// The Gold client is the only place the console learns who read a
// published table (DATA-5 D7/D9). These tests pin the URL the count
// comes from and the two honest shapes the API answers, so a contract
// change cannot reach the page unannounced.

import { afterEach, describe, expect, it, mock } from "bun:test"
import { ServiceError } from "../errors"
import { goldService } from "./gold"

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

function stubFetch(answer: (input: RequestInfo | URL) => Response): Call[] {
  const calls: Call[] = []
  global.fetch = mock(async (input: RequestInfo | URL, init?: RequestInit) => {
    calls.push({ url: String(input), init: init ?? {} })
    return answer(input)
  }) as unknown as typeof fetch
  return calls
}

describe("goldService.getConsumers", () => {
  it("asks the mart's consumers route and returns the counted tools", async () => {
    const calls = stubFetch(() =>
      json({
        mart: "sales",
        supported: true,
        windowDays: 7,
        consumers: [
          {
            identityId: "11111111-1111-1111-1111-111111111111",
            name: "Finance DuckDB",
            reads: 4,
            lastReadAt: "2026-10-31T08:00:00Z",
          },
        ],
      }),
    )

    const result = await goldService.getConsumers("sales")

    expect(calls).toHaveLength(1)
    expect(calls[0].url).toBe("/api/gold/export/sales/consumers")
    expect(result.supported).toBe(true)
    expect(result.windowDays).toBe(7)
    expect(result.consumers?.map((c) => c.name)).toEqual(["Finance DuckDB"])
    expect(result.consumers?.[0].reads).toBe(4)
  })

  it("keeps the refusal shape, with its reason, when outside reading is not set up", async () => {
    stubFetch(() =>
      json({
        mart: "sales",
        supported: false,
        consumers: null,
        reason: "Outside reading is not set up: OUTSIDE_S3_ENDPOINT is not set.",
      }),
    )

    const result = await goldService.getConsumers("sales")

    expect(result.supported).toBe(false)
    expect(result.consumers).toBeNull()
    expect(result.reason).toBe(
      "Outside reading is not set up: OUTSIDE_S3_ENDPOINT is not set.",
    )
  })

  it("turns a non-OK answer into a ServiceError instead of a fake count", async () => {
    stubFetch(() => json({ error: "database error" }, 500))

    const err = await goldService.getConsumers("sales").catch((e) => e)

    expect(err).toBeInstanceOf(ServiceError)
    expect(err.code).toBe("unavailable")
  })
})

describe("goldService zone-aware URLs (DATA-65)", () => {
  it("a Silver read and trigger append ?zone=silver; Gold keeps the old URL", async () => {
    const calls = stubFetch((input) => {
      if (String(input).includes("/api/gold/exports")) {
        return json({ mart: "orders_clean", runs: [] })
      }
      return json({
        zone: "silver",
        namespace: "silver",
        table: "orders_clean",
        published: true,
        formatVersion: 2,
        rowsInIceberg: 42,
        snapshotId: "1",
        exportedAt: "2026-10-02T04:00:00Z",
      })
    })
    await goldService.getLastExport("orders_clean", undefined, "silver")
    await goldService.triggerExport("orders_clean", undefined, "silver")
    await goldService.getConsumers("orders_clean", undefined, "silver")
    await goldService.getPublication("orders_clean", undefined, "silver")
    await goldService.listExportRuns("orders_clean", undefined, "silver")
    expect(calls[0].url).toBe("/api/gold/export/orders_clean?zone=silver")
    expect(calls[1].url).toBe("/api/gold/export/orders_clean?zone=silver")
    expect(calls[2].url).toBe("/api/gold/export/orders_clean/consumers?zone=silver")
    expect(calls[3].url).toBe("/api/gold/export/orders_clean/publication?zone=silver")
    expect(calls[4].url).toBe("/api/gold/exports?mart=orders_clean&zone=silver")
  })

  it("the default Gold zone sends no query string at all", async () => {
    const calls = stubFetch(() => json({ mart: "sales", runs: [] }))
    await goldService.listExportRuns("sales")
    expect(calls[0].url).toBe("/api/gold/exports?mart=sales")
  })
})

describe("goldService refusals (WEB-12)", () => {
  it("a refused read rejects as permission_denied, not unavailable", async () => {
    stubFetch(() => json({ error: "permission_denied: gold:export" }, 403))
    await expect(goldService.getLastExport("sales")).rejects.toMatchObject({
      code: "permission_denied",
      status: 403,
      message: "You don't have access. This needs the gold:export permission.",
    })
  })

  it("a refused export rejects as permission_denied, not invalid_request", async () => {
    stubFetch(() => json({ error: "permission_denied: gold:export" }, 403))
    await expect(goldService.triggerExport("sales")).rejects.toMatchObject({
      code: "permission_denied",
      status: 403,
      message: "You don't have access. This needs the gold:export permission.",
    })
  })

  it("a refused publication change rejects with permission_denied, the status and the sentence", async () => {
    stubFetch(() => json({ error: "permission_denied: gold:export" }, 403))
    await expect(goldService.setPublication("sales", true)).rejects.toMatchObject({
      code: "permission_denied",
      status: 403,
      message: "You don't have access. This needs the gold:export permission.",
    })
  })
})

describe("goldService snapshotId precision (QA LH-DATA-4-01, LH-DATA-66-01/-03)", () => {
  it("keeps a 64-bit snapshot id as the exact decimal string the API sent", async () => {
    stubFetch(() =>
      json({
        namespace: "gold",
        table: "sales",
        published: true,
        formatVersion: 2,
        rowsInIceberg: 42,
        snapshotId: "8219238021878905502",
        exportedAt: "2026-10-02T04:00:00Z",
      }),
    )

    const result = await goldService.getLastExport("sales")

    expect(result.snapshotId).toBe("8219238021878905502")
    expect(typeof result.snapshotId).toBe("string")
  })

  it("keeps exact snapshot ids on the export response and run history", async () => {
    stubFetch(() =>
      json({
        namespace: "gold",
        table: "sales",
        formatVersion: 2,
        rowsExported: 42,
        snapshotId: "8454501483161507703",
        exportedAt: "2026-10-02T04:00:00Z",
        copyExportedAt: null,
        latestCopy: null,
      }),
    )
    const exported = await goldService.triggerExport("sales")
    expect(exported.snapshotId).toBe("8454501483161507703")

    stubFetch(() =>
      json({
        mart: "sales",
        runs: [
          {
            id: "run-1",
            status: "success",
            rowsExported: 42,
            formatVersion: 2,
            snapshotId: "3845107843128187258",
            error: null,
            triggeredBy: "user:test",
            startedAt: "2026-10-02T04:00:00Z",
            finishedAt: "2026-10-02T04:00:02Z",
          },
          {
            id: "run-2",
            status: "failed",
            rowsExported: null,
            formatVersion: null,
            snapshotId: null,
            error: "failed",
            triggeredBy: "user:test",
            startedAt: "2026-10-02T03:00:00Z",
            finishedAt: "2026-10-02T03:00:02Z",
          },
        ],
      }),
    )
    const runs = await goldService.listExportRuns("sales")
    expect(runs.map((run) => run.snapshotId)).toEqual([
      "3845107843128187258",
      null,
    ])
  })

  it("tolerates a legacy numeric snapshot id by stringifying it", async () => {
    stubFetch(() =>
      json({
        namespace: "gold",
        table: "sales",
        published: true,
        formatVersion: 2,
        rowsInIceberg: 42,
        snapshotId: 12345,
        exportedAt: "2026-10-02T04:00:00Z",
      }),
    )

    const result = await goldService.getLastExport("sales")

    expect(result.snapshotId).toBe("12345")
  })
})
