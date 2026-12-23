import { act, cleanup, renderHook, waitFor } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import { EditorView } from "@codemirror/view"
import * as React from "react"
import { LEGACY_QUERY_DRAFT_KEY, queryDraftKey, type QueryTabs } from "@/lib/query-draft"
import { assetService, lakehouseService, queryService } from "@/services"
import { ServiceError } from "@/services/errors"
import type { LakehouseTableDetail } from "@/services/contracts/lakehouse"
import type { QueryHistoryItem } from "@/services/contracts/queries"
import { forgetAllRuns } from "./studio-run-store"
import { RUN_LINK_UNAVAILABLE, useQueryStudio } from "./use-query-studio"

// The explain and fix actions of Query Studio: what Accept, Reject and the
// editor do to each other, and that neither action runs the query. The
// services are stubbed; nothing here reaches the network.
afterEach(() => {
  cleanup()
  mock.restore()
  // The draft the studio keeps is in this browser: a test that leaves one
  // behind would hand it to the next test, which would then open a tab it
  // never asked for.
  window.localStorage.clear()
  // The runs the Studio holds for a trip away are module memory (QS-18 (d)).
  forgetAllRuns()
  visit("/query-studio")
})

const FAILED = "SELECT amont FROM t"
const PROPOSED = "SELECT amount FROM t"
const REASON = "The column is named amount."

/** Points the browser at a Query Studio address, the way an href does. */
function visit(path: string) {
  const url = new URL(path, "http://localhost:3000").href
  ;(window as unknown as { happyDOM: { setURL: (url: string) => void } }).happyDOM.setURL(url)
}

/** One saved query, as the server sends it. */
const SAVED = {
  id: "q1",
  title: "Orders",
  sql: "SELECT 1",
  owner: "Rina Wijaya",
  updatedAt: "2026-11-04T10:00:00.000Z",
  tags: ["finance"],
  folderId: null,
  ownerId: "u1",
  level: "edit",
  parameters: [],
}

/** One row of a result, as the API sends it. */
const RESULT = {
  id: "r1",
  columns: ["n"],
  rows: [{ n: 1 }],
  engine: "clickhouse",
  rowCount: 1,
  truncated: false,
  rowLimit: 2000,
  metrics: {
    durationMs: 1,
    scannedBytes: 0,
    costUnits: 0,
    engine: "hot",
    workloadClass: "interactive",
    cacheHit: null,
    pushdowns: null,
    policyObligations: null,
  },
  plan: null,
}

/** Mounts the hook with `sql` in the editor and no network answers for the lists. */
function mountWith(sql: string) {
  spyOn(assetService, "listAssets").mockResolvedValue([])
  const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))
  act(() => hook.result.current.setSql(sql))
  return hook
}

// QS-11 (LH-QS-1-01), D7: a new tab's document is empty; the hint is a
// placeholder in the editor, never starter text someone could run by mistake.
describe("useQueryStudio starter text", () => {
  it("starts the first tab and every new tab with an empty document", () => {
    window.localStorage.clear()
    spyOn(assetService, "listAssets").mockResolvedValue([])
    visit("/query-studio")

    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))
    expect(hook.result.current.tabs[0]?.sql).toBe("")
    act(() => {
      hook.result.current.addTab()
    })
    expect(hook.result.current.tabs[1]?.sql).toBe("")
  })
})

// QS-16 (LH-UX-9-01): changing the engine must not leave a Bronze table's
// starter query on the other engine's catalog name.
describe("useQueryStudio engine switch SQL rewrite", () => {
  const CH_STARTER = "SELECT * FROM icecat_api.`bronze.qa_gov6_allow` LIMIT 100"
  const TRINO_STARTER = "SELECT * FROM iceberg.bronze.qa_gov6_allow LIMIT 100"

  function stubLists() {
    spyOn(queryService, "estimate").mockRejectedValue(new ServiceError("unavailable", "no estimate"))
    spyOn(assetService, "listAssets").mockResolvedValue([])
  }

  it("auto-rewrites the untouched starter query when the engine changes, both ways", async () => {
    window.localStorage.clear()
    stubLists()
    visit(`/query-studio?sql=${encodeURIComponent(CH_STARTER)}&engine=clickhouse`)
    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))

    await waitFor(() => expect(hook.result.current.sql).toBe(CH_STARTER))
    expect(hook.result.current.engine).toBe("clickhouse")
    expect(hook.result.current.engineRewrite).toBeNull()

    act(() => hook.result.current.setEngine("trino"))
    expect(hook.result.current.engine).toBe("trino")
    expect(hook.result.current.sql).toBe(TRINO_STARTER)
    expect(hook.result.current.engineRewrite).toBeNull()

    act(() => hook.result.current.setEngine("clickhouse"))
    expect(hook.result.current.engine).toBe("clickhouse")
    expect(hook.result.current.sql).toBe(CH_STARTER)
    expect(hook.result.current.engineRewrite).toBeNull()
  })

  it("offers the rewrite for an edited query that still names the old catalog, and applies it on request", async () => {
    window.localStorage.clear()
    stubLists()
    visit(`/query-studio?sql=${encodeURIComponent(CH_STARTER)}&engine=clickhouse`)
    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))
    await waitFor(() => expect(hook.result.current.sql).toBe(CH_STARTER))

    const edited = `${CH_STARTER} WHERE id > 0`
    act(() => hook.result.current.setSql(edited))
    act(() => hook.result.current.setEngine("trino"))

    expect(hook.result.current.sql).toBe(edited)
    expect(hook.result.current.engineRewrite).toMatchObject({
      catalog: "icecat_api",
      sql: `${TRINO_STARTER} WHERE id > 0`,
    })

    act(() => hook.result.current.engineRewrite?.apply())
    expect(hook.result.current.sql).toBe(`${TRINO_STARTER} WHERE id > 0`)
    expect(hook.result.current.engineRewrite).toBeNull()
  })

  it("offers the ClickHouse rewrite for a Trino catalog name on an edited ClickHouse tab", async () => {
    window.localStorage.clear()
    stubLists()
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))
    await waitFor(() => expect(hook.result.current.engine).toBe("trino"))

    act(() => hook.result.current.setSql(TRINO_STARTER))
    act(() => hook.result.current.setEngine("clickhouse"))

    expect(hook.result.current.sql).toBe(TRINO_STARTER)
    expect(hook.result.current.engineRewrite).toMatchObject({
      catalog: "iceberg",
      sql: CH_STARTER,
    })
    act(() => hook.result.current.engineRewrite?.apply())
    expect(hook.result.current.sql).toBe(CH_STARTER)
    expect(hook.result.current.engineRewrite).toBeNull()
  })

  // `DATA-79` (QA `LH-DATA-58-03`): switching the engine under a pinned
  // statement rewrites the pin rather than leaving the old engine's form.
  it("rewrites a Trino pin as the ClickHouse setting when the engine switches", async () => {
    window.localStorage.clear()
    stubLists()
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))
    await waitFor(() => expect(hook.result.current.engine).toBe("trino"))

    act(() =>
      hook.result.current.setSql(
        "SELECT * FROM iceberg.bronze.qa_gov6_allow FOR VERSION AS OF 111"
      )
    )
    act(() => hook.result.current.setEngine("clickhouse"))

    expect(hook.result.current.sql).toBe(
      "SELECT * FROM iceberg.bronze.qa_gov6_allow\nSETTINGS iceberg_snapshot_id = 111"
    )
  })

  it("removes a ClickHouse pin when the engine switches to Trino", async () => {
    window.localStorage.clear()
    stubLists()
    visit("/query-studio?sql=SELECT%201&engine=clickhouse")
    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))
    await waitFor(() => expect(hook.result.current.engine).toBe("clickhouse"))

    act(() =>
      hook.result.current.setSql(
        "SELECT * FROM icecat_api.`bronze.qa_gov6_allow`\nSETTINGS iceberg_snapshot_id = 111"
      )
    )
    act(() => hook.result.current.setEngine("trino"))

    expect(hook.result.current.sql).toBe("SELECT * FROM icecat_api.`bronze.qa_gov6_allow`")
  })
})

// QS-12 (LH-QS-4-07), D15: a `/query-studio?run=<id>` handoff asks for that
// one run and opens its SQL on the engine it ran on; an id outside the
// caller's last 14 days opens no tab and says why.
describe("useQueryStudio run link", () => {
  const RUN = {
    id: "q-1",
    sql: "SELECT * FROM iceberg.bronze.t",
    engine: "trino",
    user: "Rina Wijaya",
    at: "2026-11-20T10:00:00.000Z",
    status: "completed",
    durationMs: 10,
    scannedBytes: 1,
    costUnits: 0.1,
    workloadClass: "interactive",
    cacheAssisted: false,
    tablesRead: [],
  } as unknown as QueryHistoryItem

  function stubLists() {
    spyOn(queryService, "estimate").mockRejectedValue(new ServiceError("unavailable", "no estimate"))
    spyOn(assetService, "listAssets").mockResolvedValue([])
  }

  it("opens the run's SQL on its engine from ?run=", async () => {
    window.localStorage.clear()
    stubLists()
    const list = spyOn(queryService, "listHistoryPage").mockResolvedValue({
      runs: [RUN],
      total: 1,
      page: 1,
      pageSize: 50,
    } as never)
    visit("/query-studio?run=q-1")

    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))

    await waitFor(() => expect(list).toHaveBeenCalledTimes(1))
    expect(list.mock.calls[0]?.[0]).toMatchObject({ id: "q-1", page: 1 })
    await waitFor(() =>
      expect(hook.result.current.tabs.some((tab) => tab.sql === RUN.sql)).toBe(true)
    )
    const opened = hook.result.current.tabs.find((tab) => tab.sql === RUN.sql)
    expect(opened?.engine).toBe("trino")
    expect(hook.result.current.runLinkError).toBeNull()
  })

  it("says the run is unavailable and opens no tab when the answer is empty", async () => {
    window.localStorage.clear()
    stubLists()
    spyOn(queryService, "listHistoryPage").mockResolvedValue({
      runs: [],
      total: 0,
      page: 1,
      pageSize: 50,
    } as never)
    visit("/query-studio?run=q-1")

    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))

    await waitFor(() => expect(hook.result.current.runLinkError).toBe(RUN_LINK_UNAVAILABLE))
    expect(hook.result.current.tabs.length).toBe(1)
    expect(hook.result.current.tabs[0]?.sql).toBe("")
  })
})

describe("useQueryStudio saved-query link", () => {
  it("opens the saved query the link names, with its id and the caller's level", async () => {
    window.localStorage.clear()
    spyOn(queryService, "estimate").mockRejectedValue(new ServiceError("unavailable", "no estimate"))
    spyOn(assetService, "listAssets").mockResolvedValue([])
    const getSaved = spyOn(queryService, "getSaved").mockResolvedValue(SAVED)
    visit("/query-studio?saved=q1")

    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))

    await waitFor(() => expect(getSaved).toHaveBeenCalledTimes(1))
    expect(getSaved.mock.calls[0]?.[0]).toBe("q1")
    await waitFor(() => expect(hook.result.current.tabs[0]?.savedId).toBe("q1"))
    expect(hook.result.current.tabs.length).toBe(1)
    expect(hook.result.current.tabs[0]?.name).toBe("Orders")
    expect(hook.result.current.tabs[0]?.sql).toBe("SELECT 1")
    expect(hook.result.current.tabs[0]?.level).toBe("edit")
  })

  it("says the query is not available and opens no tab when the caller may not see it", async () => {
    window.localStorage.clear()
    spyOn(queryService, "estimate").mockRejectedValue(new ServiceError("unavailable", "no estimate"))
    spyOn(assetService, "listAssets").mockResolvedValue([])
    spyOn(queryService, "getSaved").mockRejectedValue(
      new ServiceError("not_found", "That saved query could not be found.")
    )
    visit("/query-studio?saved=q1")

    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))

    await waitFor(() => expect(hook.result.current.savedLinkError).not.toBeNull())
    expect(hook.result.current.savedLinkError).toBe("This query is not available to you.")
    // No tab was opened for it: the tab bar still holds the empty one.
    expect(hook.result.current.tabs.length).toBe(1)
    expect(hook.result.current.tabs[0]?.savedId).toBeUndefined()
  })

  it("does not ask for a saved query when the link names none", async () => {
    window.localStorage.clear()
    spyOn(queryService, "estimate").mockRejectedValue(new ServiceError("unavailable", "no estimate"))
    spyOn(assetService, "listAssets").mockResolvedValue([])
    const getSaved = spyOn(queryService, "getSaved").mockResolvedValue(SAVED)

    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))

    await waitFor(() => expect(hook.result.current.tabs.length).toBe(1))
    expect(getSaved).not.toHaveBeenCalled()
  })

  it("opens the saved query once when the page runs in StrictMode", async () => {
    window.localStorage.clear()
    spyOn(queryService, "estimate").mockRejectedValue(new ServiceError("unavailable", "no estimate"))
    spyOn(assetService, "listAssets").mockResolvedValue([])
    const getSaved = spyOn(queryService, "getSaved").mockResolvedValue(SAVED)
    visit("/query-studio?saved=q1")

    // StrictMode runs every effect twice: the link is read once, and the
    // query it names opens in one tab, not two.
    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)), {
      wrapper: ({ children }) =>
        React.createElement(React.StrictMode, null, children),
    })

    await waitFor(() => expect(hook.result.current.tabs[0]?.savedId).toBe("q1"))
    expect(getSaved).toHaveBeenCalledTimes(1)
    expect(hook.result.current.tabs.length).toBe(1)
  })
})

describe("useQueryStudio fix", () => {
  it("holds the proposal the assistant made, without touching the editor", async () => {
    const { result } = mountWith(FAILED)
    spyOn(queryService, "proposeFix").mockResolvedValue({ sql: PROPOSED, reason: REASON })

    await act(async () => {
      await result.current.fix.run("unknown column")
    })

    await waitFor(() => expect(result.current.fix.result).not.toBeNull())
    expect(result.current.fix.result).toEqual({ sql: PROPOSED, reason: REASON })
    expect(result.current.sql).toBe(FAILED)
  })

  it("puts the proposal in the editor on accept, clears it, and runs nothing", async () => {
    const { result } = mountWith(FAILED)
    spyOn(queryService, "proposeFix").mockResolvedValue({ sql: PROPOSED, reason: REASON })
    const runSpy = spyOn(queryService, "run").mockResolvedValue({} as never)
    await act(async () => {
      await result.current.fix.run("unknown column")
    })

    act(() => result.current.fix.accept())

    expect(result.current.sql).toBe(PROPOSED)
    expect(result.current.fix.result).toBeNull()
    expect(runSpy).not.toHaveBeenCalled()
  })

  it("clears the proposal on reject and leaves the editor as it was", async () => {
    const { result } = mountWith(FAILED)
    spyOn(queryService, "proposeFix").mockResolvedValue({ sql: PROPOSED, reason: REASON })
    const runSpy = spyOn(queryService, "run").mockResolvedValue({} as never)
    await act(async () => {
      await result.current.fix.run("unknown column")
    })

    act(() => result.current.fix.reject())

    expect(result.current.sql).toBe(FAILED)
    expect(result.current.fix.result).toBeNull()
    expect(runSpy).not.toHaveBeenCalled()
  })

  it("clears the proposal when the person edits the SQL, since its diff no longer matches the editor", async () => {
    const { result } = mountWith(FAILED)
    spyOn(queryService, "proposeFix").mockResolvedValue({ sql: PROPOSED, reason: REASON })
    await act(async () => {
      await result.current.fix.run("unknown column")
    })
    expect(result.current.fix.result).not.toBeNull()

    act(() => result.current.setSql(`${FAILED} LIMIT 1`))

    expect(result.current.fix.result).toBeNull()
  })

  it("clears the proposal when the person runs the query again", async () => {
    const { result } = mountWith(FAILED)
    spyOn(queryService, "proposeFix").mockResolvedValue({ sql: PROPOSED, reason: REASON })
    spyOn(queryService, "run").mockRejectedValue(new Error("unknown column"))
    await act(async () => {
      await result.current.fix.run("unknown column")
    })
    expect(result.current.fix.result).not.toBeNull()

    await act(async () => {
      await result.current.runQuery()
    })

    expect(result.current.fix.result).toBeNull()
  })

  it("holds the assistant's text and no proposal when it proposed nothing", async () => {
    const { result } = mountWith(FAILED)
    spyOn(queryService, "proposeFix").mockResolvedValue({ answer: "I need the table's columns." })
    await act(async () => {
      await result.current.fix.run("unknown column")
    })
    expect(result.current.fix.result).toStrictEqual({ answer: "I need the table's columns." })
  })
})

describe("useQueryStudio explain", () => {
  it("holds the explanation for the editor's statement and runs nothing", async () => {
    const { result } = mountWith(FAILED)
    const explainSpy = spyOn(queryService, "explainSql").mockResolvedValue("It selects one column.")
    const runSpy = spyOn(queryService, "run").mockResolvedValue({} as never)

    await act(async () => {
      await result.current.explain.run()
    })

    expect(explainSpy).toHaveBeenCalledWith(FAILED, "clickhouse")
    expect(result.current.explain.result).toBe("It selects one column.")
    expect(runSpy).not.toHaveBeenCalled()
  })
})

describe("useQueryStudio columns", () => {
  it("takes the columns of a table once, however often the statement names it", async () => {
    spyOn(assetService, "listAssets").mockResolvedValue([
      { id: "silver.orders", name: "Orders", namespace: "silver" },
    ] as never)
    const getAsset = spyOn(assetService, "getAsset").mockResolvedValue({
      schema: [{ name: "amount", dataType: "Int64" }],
    } as never)

    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))
    await waitFor(() => expect(hook.result.current.tables.length).toBe(1))
    act(() =>
      hook.result.current.setSql("SELECT * FROM silver.orders a JOIN silver.orders b")
    )

    await waitFor(() => expect(getAsset).toHaveBeenCalledTimes(1))
    expect(getAsset).toHaveBeenCalledWith("silver.orders")
    await waitFor(() =>
      expect(hook.result.current.columns["silver.orders"]).toEqual({
        status: "ready",
        columns: [{ name: "amount", dataType: "Int64" }],
      })
    )
  })
})

describe("useQueryStudio Bronze tables", () => {
  /** A Bronze table's detail as the API sends it: ClickHouse `queryTarget`, plus the registry `tableName`. */
  const BRONZE_DETAIL = {
    schema: [{ name: "oid", dataType: "String" }],
    layer: "raw",
    type: "iceberg-table",
    tableName: "orders",
    namespace: "bronze",
    name: "Demo Orders",
    queryTarget: { engine: "clickhouse", table: "icecat_api.`bronze.orders`" },
  }

  /** The Iceberg table the studio reads to prove a Bronze table is there. */
  const ICEBERG_TABLE = {
    schema: [],
    partitionSpec: [],
    properties: {},
    snapshots: [],
    stats: {
      fileCount: 1,
      smallFileCount: null,
      smallFileThresholdBytes: null,
      recordCount: 1,
      totalBytes: 1,
      snapshotCount: 0,
      metadataLogCount: 0,
    },
    compactionAvailable: false,
  } as unknown as LakehouseTableDetail

  function mountWithBronze(
    options: { tableMissing?: boolean; tableError?: ServiceError } = {}
  ) {
    spyOn(queryService, "estimate").mockRejectedValue(new ServiceError("unavailable", "no estimate"))
    spyOn(assetService, "listAssets").mockResolvedValue([
      { id: "demo_orders", name: "Demo Orders", namespace: "bronze", layer: "raw" },
    ] as never)
    spyOn(assetService, "getAsset").mockResolvedValue(BRONZE_DETAIL as never)
    // The studio asks the Iceberg table whether it is there, before it offers
    // a Bronze table's Trino name (QS-4 D3).
    const tableAnswer = options.tableMissing
      ? () => Promise.reject(new ServiceError("not_found", "table not found", 404))
      : options.tableError
        ? () => Promise.reject(options.tableError)
        : () => Promise.resolve(ICEBERG_TABLE)
    spyOn(lakehouseService, "getTableDetail").mockImplementation(tableAnswer)
    return renderHook(() => useQueryStudio(queryDraftKey("u1", null)))
  }

  it("names the table by its Trino name on a Trino tab, and answers to it by any spelling", async () => {
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const hook = mountWithBronze()
    await waitFor(() => expect(hook.result.current.tables.length).toBe(1))
    expect(hook.result.current.engine).toBe("trino")

    act(() => hook.result.current.loadColumns("demo_orders"))

    await waitFor(() =>
      expect(hook.result.current.tables[0]).toMatchObject({
        reference: "iceberg.bronze.orders",
        trinoOnly: true,
      })
    )
    expect(hook.result.current.tables[0]?.names).toContain("iceberg.bronze.orders")
    expect(hook.result.current.tables[0]?.names).toContain("bronze.orders")
  })

  it("gives a Bronze table no Trino name when its Iceberg table is not there", async () => {
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const hook = mountWithBronze({ tableMissing: true })
    await waitFor(() => expect(hook.result.current.tables.length).toBe(1))

    act(() => hook.result.current.loadColumns("demo_orders"))

    await waitFor(() =>
      expect(hook.result.current.proofs["demo_orders"]?.status).toBe("missing")
    )
    expect(hook.result.current.tables[0]).toMatchObject({ reference: "", trinoOnly: true })
  })

  it("holds a proof read that failed as failed, not missing", async () => {
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const hook = mountWithBronze({
      tableError: new ServiceError("unavailable", "warehouse down", 503),
    })
    await waitFor(() => expect(hook.result.current.tables.length).toBe(1))

    act(() => hook.result.current.loadColumns("demo_orders"))

    // A 5xx says nothing about the table: the proof is held as failed so
    // the entry can offer a retry, never as "missing" (#448 review
    // SHOULD-FIX).
    await waitFor(() =>
      expect(hook.result.current.proofs["demo_orders"]?.status).toBe("failed")
    )
    expect(hook.result.current.tables[0]).toMatchObject({ reference: "", trinoOnly: true })
  })

  it("gives the table no name on a ClickHouse tab, whatever the ClickHouse name the detail carries", async () => {
    const hook = mountWithBronze()
    await waitFor(() => expect(hook.result.current.tables.length).toBe(1))
    expect(hook.result.current.engine).toBe("clickhouse")

    act(() => hook.result.current.loadColumns("demo_orders"))
    await waitFor(() => expect(hook.result.current.columns["demo_orders"]?.status).toBe("ready"))

    expect(hook.result.current.tables[0]).toMatchObject({ reference: "", trinoOnly: true })
  })
})

// LH-QS-4-08: the server's estimate is ClickHouse's `EXPLAIN
// ESTIMATE` and a Trino statement is not valid there, so a Trino tab never asks.
describe("useQueryStudio estimate by engine", () => {
  const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))
  const ESTIMATE = { estimatedBytes: null } as never

  it("never asks for an estimate on a Trino tab, and says it has none", async () => {
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const estimate = spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    const { result } = mountWith("SELECT 1")

    await sleep(700)
    act(() => result.current.setSql("SELECT 2"))
    await sleep(700)

    expect(result.current.engine).toBe("trino")
    expect(estimate).toHaveBeenCalledTimes(0)
    expect(result.current.estimateSupported).toBe(false)
  })

  it("does not ask for an estimate from the Estimate button on a Trino tab", async () => {
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const estimate = spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    const { result } = mountWith("SELECT 1")

    act(() => result.current.reEstimate())
    await sleep(50)

    expect(estimate).toHaveBeenCalledTimes(0)
  })

  it("still estimates on a ClickHouse tab", async () => {
    const estimate = spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    const { result } = mountWith("SELECT 1")

    await waitFor(() => expect(estimate).toHaveBeenCalledTimes(1))
    expect(result.current.estimateSupported).toBe(true)
  })

  it("leaves no stale estimate behind when the tab goes ClickHouse, Trino, ClickHouse", async () => {
    const estimate = spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    const { result } = mountWith("SELECT 1")
    await waitFor(() => expect(result.current.estimateAct.status).toBe("success"))

    act(() => result.current.setEngine("trino"))
    // The estimate a ClickHouse statement got is gone the moment the engine
    // changes, not after the debounce.
    expect(result.current.estimateSupported).toBe(false)
    expect(result.current.estimateAct.status).toBe("idle")
    expect(result.current.estimateAct.data).toBeNull()
    await sleep(700)
    expect(estimate).toHaveBeenCalledTimes(1)

    act(() => result.current.setEngine("clickhouse"))
    expect(result.current.estimateSupported).toBe(true)
    await waitFor(() => expect(estimate).toHaveBeenCalledTimes(2))
  })

  it("drops an estimate still being asked for when the tab goes to Trino", async () => {
    // The ClickHouse ask is pending when the engine changes: its answer
    // must not reach the Trino tab.
    let answer: (value: never) => void = () => {}
    const estimate = spyOn(queryService, "estimate").mockImplementation(
      () => new Promise((resolve) => (answer = resolve as (value: never) => void))
    )
    const { result } = mountWith("SELECT 1")
    await waitFor(() => expect(estimate).toHaveBeenCalledTimes(1))

    act(() => result.current.setEngine("trino"))
    await act(async () => {
      answer(ESTIMATE)
    })

    expect(result.current.estimateAct.status).toBe("idle")
    expect(result.current.estimateAct.data).toBeNull()
  })
})

// LH-QS-4-08: the Bronze rows of the list are proven
// when it loads on a Trino tab, a bounded number at a time.
describe("useQueryStudio Bronze proof on list load", () => {
  const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

  const ICEBERG_TABLE = { schema: [] } as unknown as LakehouseTableDetail

  /** A Bronze asset as the list sends it: a registry slug id, no SQL name. */
  const bronze = (n: number) => ({
    id: `demo_t${n}`,
    name: `Demo ${n}`,
    namespace: "bronze",
    layer: "raw",
  })

  /** The detail of the Bronze table `demo_t<n>`. */
  const detailOf = (id: string) => ({
    schema: [{ name: "oid", dataType: "String" }],
    layer: "raw",
    type: "iceberg-table",
    tableName: id.replace("demo_", ""),
    namespace: "bronze",
    name: id,
    queryTarget: { engine: "clickhouse", table: `icecat_api.\`bronze.${id}\`` },
  })

  function mountList(assets: unknown[], options: { tableError?: ServiceError } = {}) {
    spyOn(queryService, "estimate").mockRejectedValue(new ServiceError("unavailable", "no estimate"))
    spyOn(assetService, "listAssets").mockResolvedValue(assets as never)
    const getAsset = spyOn(assetService, "getAsset").mockImplementation(
      (async (id: string) => detailOf(id)) as never
    )
    const getTableDetail = spyOn(lakehouseService, "getTableDetail").mockImplementation(() =>
      options.tableError ? Promise.reject(options.tableError) : Promise.resolve(ICEBERG_TABLE)
    )
    // The draft key is required on this branch (`QS-8`): without an owner the
    // hook reads no draft, and so no `?engine=` either.
    return {
      hook: renderHook(() => useQueryStudio(queryDraftKey("u1", null))),
      getAsset,
      getTableDetail,
    }
  }

  it("proves each Bronze row once when the list loads, so it has a reference without being expanded", async () => {
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const { hook, getAsset, getTableDetail } = mountList([
      { id: "silver.orders", name: "Orders", namespace: "silver", layer: "silver" },
      bronze(1),
      bronze(2),
    ])

    await waitFor(() => {
      const refs = hook.result.current.tables.map((table) => table.reference)
      expect(refs).toEqual(["silver.orders", "iceberg.bronze.t1", "iceberg.bronze.t2"])
    })
    expect(getAsset.mock.calls.map((call) => call[0]).sort()).toEqual(["demo_t1", "demo_t2"])
    expect(getTableDetail).toHaveBeenCalledTimes(2)

    // Whatever happens next to the buffer, the cache answers: no second read.
    act(() => hook.result.current.setSql("SELECT 2"))
    act(() => hook.result.current.loadColumns("demo_t1"))
    await sleep(100)
    expect(getAsset).toHaveBeenCalledTimes(2)
    expect(getTableDetail).toHaveBeenCalledTimes(2)
  })

  it("completes the columns after an alias on a Bronze table written by its Trino name, once the row is proven (QS-4-AC8)", async () => {
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const { hook } = mountList([bronze(1)])
    const sql = "SELECT b. FROM iceberg.bronze.t1 b"
    act(() => hook.result.current.setSql(sql))
    await waitFor(() => expect(hook.result.current.tables[0]?.reference).toBe("iceberg.bronze.t1"))
    await waitFor(() => expect(hook.result.current.columns["demo_t1"]?.status).toBe("ready"))

    const context = {
      state: { doc: { toString: () => sql } },
      pos: sql.indexOf("b.") + 2,
    } as unknown as Parameters<typeof hook.result.current.completionSource>[0]
    const answer = hook.result.current.completionSource(context) as unknown as {
      options: { label: string }[]
    }
    expect(answer.options.map((option) => option.label)).toEqual(["oid"])
  })

  it("reads no Bronze table for the list on a ClickHouse tab, and reads them when the tab goes to Trino", async () => {
    const { hook, getAsset, getTableDetail } = mountList([bronze(1)])
    await waitFor(() => expect(hook.result.current.tables.length).toBe(1))
    await sleep(100)
    expect(getAsset).toHaveBeenCalledTimes(0)
    expect(getTableDetail).toHaveBeenCalledTimes(0)

    act(() => hook.result.current.setEngine("trino"))

    await waitFor(() => expect(hook.result.current.tables[0]?.reference).toBe("iceberg.bronze.t1"))
    expect(getTableDetail).toHaveBeenCalledTimes(1)
  })

  it("does not read a Bronze table again on a keystroke after its proof failed", async () => {
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const { hook, getTableDetail } = mountList([bronze(1)], {
      tableError: new ServiceError("unavailable", "warehouse down", 503),
    })

    await waitFor(() => expect(hook.result.current.proofs["demo_t1"]?.status).toBe("failed"))
    act(() => hook.result.current.setSql("SELECT 2"))
    act(() => hook.result.current.setSql("SELECT 3"))
    await sleep(100)

    expect(getTableDetail).toHaveBeenCalledTimes(1)
  })

  it("keeps the number of reads in flight small for a long list, and proves every row in the end", async () => {
    visit("/query-studio?sql=SELECT%201&engine=trino")
    const rows = Array.from({ length: 12 }, (_, i) => bronze(i + 1))
    const { hook, getAsset } = mountList(rows)
    // Each detail read waits until the test lets it through.
    const gates: (() => void)[] = []
    let inFlight = 0
    let peak = 0
    getAsset.mockImplementation((async (id: string) => {
      inFlight += 1
      peak = Math.max(peak, inFlight)
      await new Promise<void>((resolve) => gates.push(resolve))
      inFlight -= 1
      return detailOf(id)
    }) as never)

    await waitFor(() => expect(gates.length).toBeGreaterThan(0))
    await sleep(50)
    // Nothing is let through yet, so the reads started are all that were allowed to start.
    expect(gates.length).toBeLessThan(rows.length)
    expect(gates.length).toBeLessThanOrEqual(4)

    for (let round = 0; round < 40 && getAsset.mock.calls.length < rows.length; round += 1) {
      while (gates.length) gates.shift()?.()
      await sleep(10)
    }
    while (gates.length) gates.shift()?.()

    await waitFor(() =>
      expect(hook.result.current.tables.every((table) => table.reference !== "")).toBe(true)
    )
    expect(peak).toBeLessThanOrEqual(4)
    expect(getAsset).toHaveBeenCalledTimes(rows.length)
  })
})

describe("useQueryStudio statements", () => {
  it("runs every statement of the tab, one request each, in the order written", async () => {
    const run = spyOn(queryService, "run").mockResolvedValue(RESULT as never)
    const { result } = mountWith("SELECT 1; SELECT 2; SELECT 3")

    await act(async () => {
      await result.current.runQuery()
    })

    expect(run).toHaveBeenCalledTimes(3)
    expect(run.mock.calls.map((call) => call[0])).toEqual([
      "SELECT 1",
      "SELECT 2",
      "SELECT 3",
    ])
    const runs = result.current.runs[result.current.activeTabId] ?? []
    expect(runs.map((entry) => entry.status)).toEqual(["done", "done", "done"])
  })

  it("stops at the first failure and marks the statements after it as not run", async () => {
    const run = spyOn(queryService, "run")
      .mockResolvedValueOnce(RESULT as never)
      .mockRejectedValueOnce(new ServiceError("invalid_request", "unknown column"))
    const { result } = mountWith("SELECT 1; SELECT 2; SELECT 3")

    await act(async () => {
      await result.current.runQuery()
    })

    expect(run).toHaveBeenCalledTimes(2)
    const runs = result.current.runs[result.current.activeTabId] ?? []
    expect(runs.map((entry) => entry.status)).toEqual(["done", "error", "not-run"])
    // QA LH-QS-4-10: a failure says "failure", so the page keeps its sentence about the failure.
    expect(runs[2]).toMatchObject({ status: "not-run", reason: "failure" })
  })

  it("a permission refusal refuses every statement of the batch", async () => {
    const run = spyOn(queryService, "run").mockRejectedValueOnce(
      new ServiceError("permission_denied", "not allowed to run queries")
    )
    const { result } = mountWith("SELECT 1; SELECT 2; SELECT 3")

    await act(async () => {
      await result.current.runQuery()
    })

    expect(run).toHaveBeenCalledTimes(1)
    const runs = result.current.runs[result.current.activeTabId] ?? []
    expect(runs.map((entry) => entry.status)).toEqual(["error", "error", "error"])
    expect(runs[1]?.status === "error" && runs[1].error.code).toBe("permission_denied")
    expect(runs[2]?.status === "error" && runs[2].error.code).toBe("permission_denied")
  })

  // QS-11 (LH-QS-1-12), D9: the refusal is state the page renders beside Run,
  // cleared when the SQL changes — not a toast. This replaces the toast-pinning
  // test because the rule changed, not because the behaviour is now untested.
  it("refuses a batch of more than twenty statements and clears the notice when the SQL changes", async () => {
    const run = spyOn(queryService, "run").mockResolvedValue(RESULT as never)
    const many = Array.from({ length: 21 }, (_, index) => `SELECT ${index}`).join("; ")
    const { result } = mountWith(many)

    await act(async () => {
      await result.current.runQuery()
    })

    expect(run).not.toHaveBeenCalled()
    expect(result.current.batchRefusal).toBe(
      "At most 20 statements are run at once. Split the buffer into smaller queries and run them one after another."
    )
    act(() => result.current.setSql("SELECT 1"))
    expect(result.current.batchRefusal).toBeNull()
  })

  it("marks the statement in flight and the ones after it as not run when the batch is stopped", async () => {
    const run = spyOn(queryService, "run").mockImplementation(
      () => new Promise(() => {})
    )
    const { result } = mountWith("SELECT 1; SELECT 2; SELECT 3")

    await act(async () => {
      void result.current.runQuery()
    })
    await waitFor(() => expect(run).toHaveBeenCalledTimes(1))

    await act(async () => {
      result.current.stopRun()
    })

    const runs = result.current.runs[result.current.activeTabId] ?? []
    expect(runs.map((entry) => entry.status)).toEqual(["not-run", "not-run", "not-run"])
    // QA LH-QS-4-10: Stop says "stopped", not a failure.
    expect(runs.map((entry) => (entry.status === "not-run" ? entry.reason : null))).toEqual(["stopped", "stopped", "stopped"])
    expect(result.current.running).toBe(false)
  })

  it("asks the server to cancel a Trino run too, and aborts the request only after the answer (BI-63)", async () => {
    visit("/query-studio?sql=SELECT%201&engine=trino")
    let signal: AbortSignal | undefined
    const run = spyOn(queryService, "run").mockImplementation(((
      _sql: string,
      _options: unknown,
      sig?: AbortSignal
    ) => {
      signal = sig
      return new Promise(() => {})
    }) as never)
    let answer: () => void = () => {}
    const cancel = spyOn(queryService, "cancel").mockImplementation(
      () => new Promise((resolve) => { answer = () => resolve({ stopped: 0 }) })
    )
    const { result } = mountWith("SELECT 1")
    expect(result.current.engine).toBe("trino")

    await act(async () => {
      void result.current.runQuery()
    })
    await waitFor(() => expect(run).toHaveBeenCalledTimes(1))
    const runId = (run.mock.calls[0]?.[1] as { runId: string }).runId

    await act(async () => {
      result.current.stopRun()
    })

    // Cancel went first and the request is still open; "Stopped" is already on screen.
    expect(cancel).toHaveBeenCalledTimes(1)
    expect(cancel.mock.calls[0]?.[0]).toBe(runId)
    expect(signal?.aborted).toBe(false)
    expect(result.current.running).toBe(false)

    await act(async () => {
      answer()
    })
    await waitFor(() => expect(signal?.aborted).toBe(true))
  })

  // PR #649 review 1: Stop aborts only after the cancel's answer (up to 2 s),
  // so a stopped batch's cleanup can resume after the person pressed Run
  // again and a newer batch owns the tab. The old batch must leave the new
  // one's rows, its "running" state (the Stop button) and its reload alone.
  it("a stopped batch's late cleanup leaves alone the newer batch that replaced it", async () => {
    // The real fetch rejects when its request is aborted, so the stopped
    // batch's loop resumes in its catch; the promise settles otherwise only
    // when the test says so, which ends the newer batch.
    const inFlight: { signal?: AbortSignal; resolve: (value: unknown) => void }[] = []
    const run = spyOn(queryService, "run").mockImplementation(((
      _sql: string,
      _options: unknown,
      sig?: AbortSignal
    ) => {
      return new Promise((resolve, reject) => {
        inFlight.push({ signal: sig, resolve })
        sig?.addEventListener("abort", () => reject(new Error("aborted")))
      })
    }) as never)
    let answer: () => void = () => {}
    const cancel = spyOn(queryService, "cancel").mockImplementation(
      () => new Promise((resolve) => { answer = () => resolve({ stopped: 0 }) })
    )
    const { result } = mountWith("SELECT 1")

    // The first batch is in flight when Stop is pressed.
    await act(async () => {
      void result.current.runSelectionOrAll()
    })
    await waitFor(() => expect(run).toHaveBeenCalledTimes(1))
    await act(async () => {
      result.current.stopRun()
    })
    expect(result.current.running).toBe(false)

    // Run pressed again before the cancel answered: a newer batch owns the
    // tab, and its statement is in flight.
    await act(async () => {
      void result.current.runSelectionOrAll()
    })
    await waitFor(() => expect(run).toHaveBeenCalledTimes(2))
    expect(result.current.running).toBe(true)

    // The cancel answers; the old request aborts and the stopped batch's
    // cleanup resumes — after the newer batch has replaced it.
    await act(async () => {
      answer()
    })
    await waitFor(() => expect(inFlight[0]?.signal?.aborted).toBe(true))

    // The newer batch still owns the page: its row was not overwritten with
    // "not run", and running is still true, so the Stop button is still
    // there to stop it.
    expect(result.current.running).toBe(true)
    const rows = result.current.runs[result.current.activeTabId] ?? []
    expect(rows.map((entry) => entry.status)).toEqual(["running"])

    // And it ends on its own terms, not on the old batch's cleanup.
    await act(async () => {
      inFlight[1]?.resolve(RESULT)
    })
    await waitFor(() => expect(result.current.running).toBe(false))
    const done = result.current.runs[result.current.activeTabId] ?? []
    expect(done.map((entry) => entry.status)).toEqual(["done"])
    expect(cancel).toHaveBeenCalledTimes(1)
  })

  it("runs only the selection when there is one", async () => {
    const run = spyOn(queryService, "run").mockResolvedValue(RESULT as never)
    const sql = "SELECT 1; SELECT 2; SELECT 3"
    const { result } = mountWith(sql)
    // The editor's view is the only place that knows what is selected, so
    // the test holds a real one and picks the second statement in it.
    const view = new EditorView({ doc: sql, parent: document.body })
    act(() => result.current.setEditorView(view))
    const from = sql.indexOf("SELECT 2")
    view.dispatch({ selection: { anchor: from, head: from + "SELECT 2".length } })

    await act(async () => {
      await result.current.runSelectionOrAll()
    })

    expect(run).toHaveBeenCalledTimes(1)
    expect(run.mock.calls[0]?.[0]).toBe("SELECT 2")
    view.destroy()
  })
})

describe("useQueryStudio parameters", () => {
  it("gives a name the SQL gains a text definition, and a range name a dateRange one", () => {
    const hook = mountWith("SELECT {{region}} WHERE d > {{day.start}} AND d < {{day.end}}")
    expect(hook.result.current.parameters).toEqual([
      { name: "region", type: "text" },
      { name: "day", type: "dateRange" },
    ])
    expect(hook.result.current.tabs[0]?.parameters).toEqual([
      { name: "region", type: "text" },
      { name: "day", type: "dateRange" },
    ])
  })

  it("makes no field of a placeholder in a comment or a string", () => {
    const hook = mountWith("SELECT '{{a}}' -- {{b}}\n/* {{c}} */")
    expect(hook.result.current.parameters).toEqual([])
  })

  it("keeps the value a field was given, and takes it away when the field is emptied", () => {
    const hook = mountWith("SELECT {{region}}")
    act(() => hook.result.current.setParameterValue("region", "EU"))
    expect(hook.result.current.parameterValues).toEqual({ region: "EU" })
    act(() => hook.result.current.setParameterValue("region", undefined))
    expect(hook.result.current.parameterValues).toEqual({})
    expect(Object.hasOwn(hook.result.current.tabs[0]?.values ?? {}, "region")).toBe(false)
  })

  it("hides the field of a name that left the SQL and brings it back with its definition and value", () => {
    const hook = mountWith("SELECT {{region}}")
    act(() =>
      hook.result.current.setParameterDefinition({
        name: "region",
        type: "dropdown",
        options: [{ value: "eu", label: "Europe" }],
      })
    )
    act(() => hook.result.current.setParameterValue("region", "eu"))

    act(() => hook.result.current.setSql("SELECT 1"))
    expect(hook.result.current.parameters).toEqual([])
    expect(hook.result.current.tabs[0]?.parameters.map((def) => def.name)).toEqual(["region"])
    expect(hook.result.current.parameterValues).toEqual({ region: "eu" })

    act(() => hook.result.current.setSql("SELECT {{region}}"))
    expect(hook.result.current.parameters).toEqual([
      { name: "region", type: "dropdown", options: [{ value: "eu", label: "Europe" }] },
    ])
    expect(hook.result.current.parameterValues).toEqual({ region: "eu" })
  })

  it("clears a value that no longer fits when the type changes", () => {
    const hook = mountWith("SELECT {{region}}")
    act(() => hook.result.current.setParameterValue("region", "EU"))
    act(() => hook.result.current.setParameterDefinition({ name: "region", type: "number" }))
    expect(hook.result.current.parameters).toEqual([{ name: "region", type: "number" }])
    expect(hook.result.current.parameterValues).toEqual({})
  })

  it("writes the definitions and values to the draft", async () => {
    const hook = mountWith("SELECT {{region}}")
    act(() => hook.result.current.setParameterValue("region", "EU"))
    await waitFor(() => {
      const stored = JSON.parse(
        window.localStorage.getItem(queryDraftKey("u1", null)) ?? "{}"
      )
      expect(stored.tabs?.[0]?.values).toEqual({ region: "EU" })
      expect(stored.tabs?.[0]?.parameters).toEqual([{ name: "region", type: "text" }])
    })
  })

  it("completes the tab's defined names after {{, including one the SQL does not use yet", () => {
    const hook = mountWith("SELECT {{region}}")
    act(() => hook.result.current.setParameterDefinition({ name: "spare", type: "number" }))
    const sql = "SELECT {{region}}, {{"
    act(() => hook.result.current.setSql(sql))
    const context = {
      state: { doc: { toString: () => sql } },
      pos: sql.length,
    } as unknown as Parameters<typeof hook.result.current.completionSource>[0]
    const answer = hook.result.current.completionSource(context) as unknown as {
      options: { label: string }[]
    }
    expect(answer.options.map((option) => option.label)).toEqual(["region", "spare"])
  })
})

describe("useQueryStudio parameter requests", () => {
  const ESTIMATE = { estimatedBytes: null } as never
  const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

  /** Mounts the hook over a statement with the estimate and the lists answered. */
  function mountParams(sql: string) {
    spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    return mountWith(sql)
  }

  /** The options the first `run` call got, and the ones of call `at`. */
  function optionsOf(run: { mock: { calls: unknown[][] } }, at = 0) {
    return run.mock.calls[at]?.[1] as Record<string, unknown>
  }

  it("sends the run the options it sent before parameters when the SQL has no placeholder", async () => {
    const run = spyOn(queryService, "run").mockResolvedValue(RESULT as never)
    const { result } = mountParams("SELECT 1")
    act(() => result.current.setParameterValue("region", "EU"))

    await act(async () => {
      await result.current.runQuery()
    })

    // A value the tab holds for a name the SQL does not use is not sent.
    expect(Object.keys(optionsOf(run)).sort()).toEqual(["engine", "runId"])
  })

  it("posts a body byte for byte the one it posted before parameters when the SQL has no placeholder", async () => {
    const calls: { url: string; body: unknown }[] = []
    spyOn(globalThis, "fetch").mockImplementation((async (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push({ url: String(input), body: init?.body })
      return new Response(JSON.stringify(RESULT), { status: 200, headers: { "Content-Type": "application/json" } })
    }) as unknown as typeof fetch)
    const { result } = mountParams("SELECT 1")

    await act(async () => {
      await result.current.runQuery()
    })

    const posted = calls.find((call) => call.url.endsWith("/api/query/run"))
    expect(posted?.body).toBe('{"sql":"SELECT 1","engine":"clickhouse"}')
  })

  it("posts the values and the definitions when the SQL has a placeholder", async () => {
    const calls: { url: string; body: unknown }[] = []
    spyOn(globalThis, "fetch").mockImplementation((async (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push({ url: String(input), body: init?.body })
      return new Response(JSON.stringify(RESULT), { status: 200, headers: { "Content-Type": "application/json" } })
    }) as unknown as typeof fetch)
    const { result } = mountParams("SELECT {{region}}")
    act(() => result.current.setParameterValue("region", "EU"))

    await act(async () => {
      await result.current.runQuery()
    })

    const posted = calls.find((call) => call.url.endsWith("/api/query/run"))
    expect(JSON.parse(String(posted?.body))).toStrictEqual({
      sql: "SELECT {{region}}",
      engine: "clickhouse",
      parameters: { region: "EU" },
      definitions: [{ name: "region", type: "text" }],
    })
  })

  it("sends the definitions with their defaults and the values only for names that have one", async () => {
    const run = spyOn(queryService, "run").mockResolvedValue(RESULT as never)
    const { result } = mountParams("SELECT {{region}}, {{n}}")
    act(() => result.current.setParameterDefinition({ name: "region", type: "text", default: "EU" }))
    act(() => result.current.setParameterValue("n", 3))

    await act(async () => {
      await result.current.runQuery()
    })

    const options = optionsOf(run)
    // The default lives in the definition; it is not copied into the values.
    expect(options.parameters).toStrictEqual({ n: 3 })
    expect(options.definitions).toStrictEqual([
      { name: "region", type: "text", default: "EU" },
      { name: "n", type: "text" },
    ])
  })

  it("sends the definitions of the names the SQL uses, and not the one of a name that left it", async () => {
    const run = spyOn(queryService, "run").mockResolvedValue(RESULT as never)
    const { result } = mountParams("SELECT {{kept}}, {{left}}")
    act(() =>
      result.current.setParameterDefinition({ name: "left", type: "number", default: 1 })
    )
    act(() => result.current.setParameterValue("left", 2))
    act(() => result.current.setParameterValue("kept", "x"))
    act(() => result.current.setSql("SELECT {{kept}}"))
    // The tab still holds the definition and the value of the name that left.
    expect(result.current.tabs[0]?.parameters.map((def) => def.name)).toEqual(["kept", "left"])
    expect(result.current.tabs[0]?.values).toEqual({ kept: "x", left: 2 })

    await act(async () => {
      await result.current.runQuery()
    })

    const options = optionsOf(run)
    expect(options.parameters).toStrictEqual({ kept: "x" })
    expect(options.definitions).toStrictEqual([{ name: "kept", type: "text" }])
  })

  it("sends the same values and definitions with each statement of a run all", async () => {
    const run = spyOn(queryService, "run").mockResolvedValue(RESULT as never)
    const { result } = mountParams("SELECT {{a}}; SELECT {{a}} + 1; SELECT 3")
    act(() => result.current.setParameterValue("a", "x"))

    await act(async () => {
      await result.current.runQuery()
    })

    expect(run).toHaveBeenCalledTimes(3)
    for (const at of [0, 1, 2]) {
      expect(optionsOf(run, at).parameters).toStrictEqual({ a: "x" })
      expect(optionsOf(run, at).definitions).toStrictEqual([{ name: "a", type: "text" }])
    }
  })

  it("shows the server's sentence and marks the field it names, and only that one", async () => {
    spyOn(queryService, "run").mockRejectedValue(
      new ServiceError("invalid_request", "Fill in {{region}} to run this query.")
    )
    const { result } = mountParams("SELECT {{region}}, {{ab}}")

    await act(async () => {
      await result.current.runQuery()
    })

    const open = result.current.activeRun
    expect(open?.status === "error" && open.error.message).toBe("Fill in {{region}} to run this query.")
    expect([...result.current.invalidParameters]).toEqual(["region"])
  })

  it("marks no field for a refusal that names none", async () => {
    spyOn(queryService, "run").mockRejectedValue(
      new ServiceError("invalid_request", "This query has a {{ that is not a parameter.")
    )
    const { result } = mountParams("SELECT {{region}}")

    await act(async () => {
      await result.current.runQuery()
    })

    expect(result.current.invalidParameters.size).toBe(0)
  })

  it("marks no field for a failure that is not a refusal of the request", async () => {
    spyOn(queryService, "run").mockRejectedValue(
      new ServiceError("unavailable", "Fill in {{region}} to run this query.")
    )
    const { result } = mountParams("SELECT {{region}}")

    await act(async () => {
      await result.current.runQuery()
    })

    expect(result.current.invalidParameters.size).toBe(0)
  })

  it("takes the mark off a field when its value or its definition changes, and off all when the next run starts", async () => {
    const run = spyOn(queryService, "run").mockRejectedValue(
      new ServiceError("invalid_request", "{{a}} and {{b}} are both wrong")
    )
    const { result } = mountParams("SELECT {{a}}, {{b}}")
    await act(async () => {
      await result.current.runQuery()
    })
    expect([...result.current.invalidParameters].sort()).toEqual(["a", "b"])

    act(() => result.current.setParameterValue("a", "x"))
    expect([...result.current.invalidParameters]).toEqual(["b"])

    act(() => result.current.setParameterDefinition({ name: "b", type: "number" }))
    expect(result.current.invalidParameters.size).toBe(0)

    // The next run starts clean, then marks again what the new refusal names.
    run.mockRejectedValue(new ServiceError("invalid_request", "Fill in {{a}} to run this query."))
    await act(async () => {
      await result.current.runQuery()
    })
    expect([...result.current.invalidParameters]).toEqual(["a"])
    run.mockImplementation(() => new Promise(() => {}))
    await act(async () => {
      void result.current.runQuery()
    })
    expect(result.current.invalidParameters.size).toBe(0)
  })

  it("marks the field in no other tab", async () => {
    spyOn(queryService, "run").mockRejectedValue(
      new ServiceError("invalid_request", "Fill in {{region}} to run this query.")
    )
    const { result } = mountParams("SELECT {{region}}")
    await act(async () => {
      await result.current.runQuery()
    })
    expect(result.current.invalidParameters.size).toBe(1)

    act(() => {
      result.current.addTab({ sql: "SELECT {{region}}" })
    })

    expect(result.current.invalidParameters.size).toBe(0)
  })

  it("skips the estimate while a name has no value and no default, and asks once it has one", async () => {
    const estimate = spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    const { result } = mountWith("SELECT {{region}}")

    await sleep(700)
    expect(estimate).not.toHaveBeenCalled()
    // The panel says what it says for an empty editor, and shows no error.
    expect(result.current.estimatable).toBe(false)
    expect(result.current.estimateAct.status).toBe("idle")

    act(() => result.current.setParameterValue("region", "EU"))
    await waitFor(() => expect(estimate).toHaveBeenCalledTimes(1))
    expect(estimate.mock.calls[0]?.[0]).toBe("SELECT {{region}}")
    expect(estimate.mock.calls[0]?.[1]).toStrictEqual({
      parameters: { region: "EU" },
      definitions: [{ name: "region", type: "text" }],
    })
    expect(result.current.estimatable).toBe(true)
  })

  it("names the first parameter the estimate waits for (QS-5-AC14)", async () => {
    spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    const { result } = mountWith("SELECT {{region}}, {{since}}")
    expect(result.current.estimateWaitsFor).toBe("region")

    act(() => result.current.setParameterValue("region", "EU"))
    expect(result.current.estimateWaitsFor).toBe("since")

    act(() => result.current.setParameterValue("since", "2026-11-01"))
    expect(result.current.estimateWaitsFor).toBeNull()
  })

  it("does not skip the estimate for a name that has a default", async () => {
    const estimate = spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    const { result } = mountWith("SELECT {{region}}")
    act(() => result.current.setParameterDefinition({ name: "region", type: "text", default: "EU" }))

    await waitFor(() => expect(estimate).toHaveBeenCalledTimes(1))
    expect(estimate.mock.calls[0]?.[1]).toStrictEqual({
      parameters: {},
      definitions: [{ name: "region", type: "text", default: "EU" }],
    })
  })

  it("asks again when a value changes", async () => {
    const estimate = spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    const { result } = mountWith("SELECT {{region}}")
    act(() => result.current.setParameterValue("region", "EU"))
    await waitFor(() => expect(estimate).toHaveBeenCalledTimes(1))

    act(() => result.current.setParameterValue("region", "US"))

    await waitFor(() => expect(estimate).toHaveBeenCalledTimes(2))
    expect(estimate.mock.calls[1]?.[1]).toStrictEqual({
      parameters: { region: "US" },
      definitions: [{ name: "region", type: "text" }],
    })
  })

  it("estimates SQL without a placeholder as it did before parameters", async () => {
    const estimate = spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    mountWith("SELECT 1")

    await waitFor(() => expect(estimate).toHaveBeenCalledTimes(1))
    expect(estimate.mock.calls[0]?.[0]).toBe("SELECT 1")
    expect(estimate.mock.calls[0]?.[1]).toBeUndefined()
  })

  it("marks the field an estimate's refusal names", async () => {
    spyOn(queryService, "estimate").mockRejectedValue(
      new ServiceError("invalid_request", "{{region}} is inside quotes: write it without them, for example = {{region}}.")
    )
    const { result } = mountWith("SELECT {{region}}")
    act(() => result.current.setParameterValue("region", "EU"))

    await waitFor(() => expect([...result.current.invalidParameters]).toEqual(["region"]))
  })

  it("hands the save sheet no definitions while the tab holds several statements and none is picked", () => {
    const { result } = mountParams("SELECT {{a}}; SELECT {{b}}")
    act(() => result.current.setParameterDefinition({ name: "a", type: "text", default: "EU" }))
    act(() => result.current.setParameterDefinition({ name: "b", type: "number" }))
    act(() => result.current.setParameterValue("a", "US"))
    act(() => result.current.setParameterValue("b", 7))
    expect(result.current.targetStatement).toBeNull()

    expect(result.current.saveParameters).toEqual([])
  })

  it("saves the definitions of the one statement the tab holds, with the default and not the value", () => {
    const { result } = mountParams("SELECT {{a}}")
    act(() => result.current.setParameterDefinition({ name: "a", type: "text", default: "EU" }))
    act(() => result.current.setParameterValue("a", "US"))

    expect(result.current.saveParameters).toStrictEqual([{ name: "a", type: "text", default: "EU" }])
  })

  // QS-18 (c), LH-QS-1-08: a value the person typed is not lost by a save.
  it("saves a name's current value as its default when it has none, and keeps a default it has", () => {
    const { result } = mountParams("SELECT {{a}}, {{b}}, {{c}}")
    act(() => result.current.setParameterDefinition({ name: "a", type: "text", default: "EU" }))
    act(() => result.current.setParameterDefinition({ name: "b", type: "number" }))
    act(() => result.current.setParameterDefinition({ name: "c", type: "text" }))
    act(() => result.current.setParameterValue("a", "US"))
    act(() => result.current.setParameterValue("b", 7))

    expect(result.current.saveParameters).toStrictEqual([
      { name: "a", type: "text", default: "EU" },
      { name: "b", type: "number", default: 7 },
      { name: "c", type: "text" },
    ])
    // The tab's own definitions are not rewritten by a save's handoff.
    expect(result.current.tabs[0]?.parameters.find((def) => def.name === "b")?.default).toBeUndefined()
  })

  it("saves nothing for a statement without a placeholder, whatever the tab still holds", () => {
    const { result } = mountParams("SELECT {{a}}")
    act(() => result.current.setParameterDefinition({ name: "a", type: "text", default: "EU" }))
    act(() => result.current.setSql("SELECT 1"))

    expect(result.current.saveParameters).toEqual([])
  })

  it("opens a saved query with its definitions and each default as the field's value (QS-18 (c))", async () => {
    window.localStorage.clear()
    spyOn(queryService, "estimate").mockResolvedValue(ESTIMATE)
    spyOn(assetService, "listAssets").mockResolvedValue([])
    const definitions = [
      { name: "region", type: "text" as const, default: "EU" },
      {
        name: "tier",
        type: "dropdown" as const,
        default: "gold",
        options: [{ value: "gold", label: "Gold" }],
      },
    ]
    spyOn(queryService, "getSaved").mockResolvedValue({
      ...SAVED,
      sql: "SELECT {{region}}, {{tier}}",
      parameters: definitions,
    })
    visit("/query-studio?saved=q1")
    const hook = renderHook(() => useQueryStudio(queryDraftKey("u1", null)))
    await waitFor(() => expect(hook.result.current.tabs[0]?.savedId).toBe("q1"))

    expect(hook.result.current.tabs[0]?.parameters).toEqual(definitions)
    expect(hook.result.current.tabs[0]?.values).toEqual({ region: "EU", tier: "gold" })
    expect(hook.result.current.parameters).toEqual(definitions)

    // A run from that tab gives each default as the value and sends the definitions.
    const run = spyOn(queryService, "run").mockResolvedValue(RESULT as never)
    await act(async () => {
      await hook.result.current.runQuery()
    })
    expect(optionsOf(run).parameters).toStrictEqual({ region: "EU", tier: "gold" })
    expect(optionsOf(run).definitions).toStrictEqual(definitions)
  })

  it("puts a saved query's definitions in the open tab when its SQL is loaded from the list", () => {
    const { result } = mountParams("SELECT {{old}}")
    act(() => result.current.setParameterValue("old", "x"))
    const definitions = [{ name: "region", type: "text" as const, default: "EU" }]

    act(() => result.current.loadSql("SELECT {{region}}", definitions))

    expect(result.current.tabs[0]?.parameters).toEqual(definitions)
    expect(result.current.tabs[0]?.values).toEqual({})
  })

  it("keeps the tab's definitions when a statement without any is loaded", () => {
    const { result } = mountParams("SELECT {{old}}")
    act(() => result.current.setParameterValue("old", "x"))

    act(() => result.current.loadSql("SELECT {{old}} + 1"))

    expect(result.current.tabs[0]?.values).toEqual({ old: "x" })
  })
})

// `QS-8` (`LH-QS-1-04` F1): the draft belongs to one person in one tenant.
// The key is the person and their active tenant (`queryDraftKey`), never one
// entry for the browser, and one hook instance has one owner for its life.
describe("useQueryStudio draft owner", () => {
  /** The key of the person these tests write as, and of somebody else. */
  const MINE = queryDraftKey("u1", null)
  const THEIRS = queryDraftKey("u2", null)

  /** Stubs the lists the hook asks for, so nothing reaches the network. */
  function stubLists() {
    spyOn(queryService, "estimate").mockRejectedValue(new ServiceError("unavailable", "no estimate"))
    spyOn(assetService, "listAssets").mockResolvedValue([])
  }

  /** One stored tab, the way the browser keeps it. */
  function storedTabs(sql: string): QueryTabs {
    return {
      tabs: [
        {
          id: "tab-1",
          name: "Query 1",
          sql,
          engine: "clickhouse",
          parameters: [],
          values: {},
        },
      ],
      activeId: "tab-1",
      question: "",
      tab: "sql",
    }
  }

  it("starts on SQL and ignores a stored Ask tab when the assistant is switched off (ADM-5 review fix S8)", async () => {
    stubLists()
    window.localStorage.setItem(MINE, JSON.stringify({ ...storedTabs("SELECT 1"), tab: "nl" }))
    const hook = renderHook(() => useQueryStudio(MINE, false))
    expect(hook.result.current.tab).toBe("sql")
    await waitFor(() => expect(hook.result.current.tabs[0]?.sql).toBe("SELECT 1"))
    expect(hook.result.current.tab).toBe("sql")
    act(() => hook.result.current.setTab("nl"))
    expect(hook.result.current.tab).toBe("sql")
  })

  it("does not show a draft stored under another person's key", async () => {
    stubLists()
    window.localStorage.setItem(THEIRS, JSON.stringify(storedTabs("SELECT 'theirs'")))
    const hook = renderHook(() => useQueryStudio(MINE))

    await waitFor(() => expect(hook.result.current.sql).not.toBe("SELECT 'theirs'"))
    expect(hook.result.current.tabs.length).toBe(1)
    expect(hook.result.current.tabs[0]?.sql).not.toBe("SELECT 'theirs'")
  })

  it("writes the draft under its owner's key and nothing under the old shared key", async () => {
    stubLists()
    const hook = renderHook(() => useQueryStudio(MINE))

    act(() => hook.result.current.setSql("SELECT 'mine'"))

    await waitFor(
      () => {
        const raw = window.localStorage.getItem(MINE)
        expect(JSON.parse(raw ?? "{}").tabs?.[0]?.sql).toBe("SELECT 'mine'")
      },
      { timeout: 2000 }
    )
    expect(window.localStorage.getItem(LEGACY_QUERY_DRAFT_KEY)).toBeNull()
  })

  it("reads and writes nothing while the owner is not known", async () => {
    stubLists()
    // Review round 1, R5: an empty storage proves nothing about a read. The
    // old shared entry is there, and an unknown owner must neither open it
    // nor remove it.
    window.localStorage.setItem(
      LEGACY_QUERY_DRAFT_KEY,
      JSON.stringify(storedTabs("SELECT 'shared'"))
    )
    const hook = renderHook(() => useQueryStudio(null))

    expect(hook.result.current.sql).not.toBe("SELECT 'shared'")

    act(() => hook.result.current.setSql("SELECT 1"))

    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 600))
    })
    expect(hook.result.current.sql).not.toBe("SELECT 'shared'")
    expect(window.localStorage.getItem(LEGACY_QUERY_DRAFT_KEY)).not.toBeNull()
    expect(window.localStorage.length).toBe(1)
  })

  it("keeps writing under its first owner when the key it is given changes", async () => {
    stubLists()
    const hook = renderHook(({ key }: { key: string }) => useQueryStudio(key), {
      initialProps: { key: MINE },
    })

    act(() => hook.result.current.setSql("SELECT 'mine'"))
    await waitFor(() => expect(window.localStorage.getItem(MINE)).not.toBeNull(), {
      timeout: 2000,
    })

    hook.rerender({ key: THEIRS })
    act(() => hook.result.current.setSql("SELECT 'mine', 2"))

    await waitFor(
      () => {
        const raw = window.localStorage.getItem(MINE)
        expect(JSON.parse(raw ?? "{}").tabs?.[0]?.sql).toBe("SELECT 'mine', 2")
      },
      { timeout: 2000 }
    )
    expect(window.localStorage.getItem(THEIRS)).toBeNull()
  })
})

// QS-18 (d), LH-UX-9-02: Saved, History and Save are other routes, so the hook
// unmounts; the runs of each tab must still be there when the Studio returns.
describe("useQueryStudio runs across a trip away", () => {
  const KEY = queryDraftKey("u1", null)

  async function runOnce(sql: string) {
    spyOn(queryService, "run").mockResolvedValue(RESULT as never)
    const hook = mountWith(sql)
    await act(async () => {
      await hook.result.current.runQuery()
    })
    return hook
  }

  it("finds the runs of the tab again after the hook unmounts and mounts", async () => {
    const first = await runOnce("SELECT 1")
    const tabId = first.result.current.activeTabId
    expect(first.result.current.activeRuns[0]?.status).toBe("done")
    first.unmount()

    const back = renderHook(() => useQueryStudio(KEY))
    expect(back.result.current.activeTabId).toBe(tabId)
    await waitFor(() => expect(back.result.current.activeRuns[0]?.status).toBe("done"))
  })

  it("forgets a tab's runs when the tab closes", async () => {
    const first = await runOnce("SELECT 1")
    const tabId = first.result.current.activeTabId
    act(() => {
      first.result.current.addTab()
    })
    act(() => first.result.current.closeTab(tabId))
    first.unmount()

    const back = renderHook(() => useQueryStudio(KEY))
    expect(back.result.current.runs[tabId]).toBeUndefined()
  })

  it("gives another person's Studio none of them, and none after sign-out", async () => {
    const first = await runOnce("SELECT 1")
    const tabId = first.result.current.activeTabId
    first.unmount()

    const other = renderHook(() => useQueryStudio(queryDraftKey("u2", null)))
    expect(other.result.current.runs[tabId]).toBeUndefined()
    other.unmount()

    forgetAllRuns()
    const again = renderHook(() => useQueryStudio(KEY))
    expect(again.result.current.runs[tabId]).toBeUndefined()
  })

  it("keeps the results out of browser storage", async () => {
    const first = await runOnce("SELECT 1")
    first.unmount()
    const stored = JSON.stringify([
      ...Object.entries(window.localStorage),
      ...Object.entries(window.sessionStorage),
    ])
    expect(stored.includes('"rows"')).toBe(false)
  })
})
