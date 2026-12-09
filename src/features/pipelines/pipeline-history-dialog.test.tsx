// BLD-30 (QA `LH-BLD-15-04` finding 1): the history dialog the pipeline page
// opens. It lists the version rows the API sends (version, event, who, when,
// and the version a restore came from), shows the selected definition beside
// the current one as the editor's own text, and restores through the existing
// version route after a confirmation.

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import { pipelineService } from "@/services"
import type {
  PipelineDefinitionSnapshot,
  PipelineDetail,
  PipelineVersion,
} from "@/services/contracts/pipelines"
import { PipelineHistoryDialog } from "./pipeline-history-dialog"

afterEach(() => {
  cleanup()
  mock.restore()
})

/** An authored pipeline whose current definition is a copy of `orders`. */
const PIPELINE = {
  id: "pl-orders",
  name: "orders",
  kind: "batch",
  status: "ready",
  owner: "ops",
  source: "bronze.orders",
  target: "silver.orders",
  schedule: "manual",
  definition: {
    inputs: [{ name: "orders", zone: "bronze", table: "orders" }],
    steps: [],
    sourceZone: "bronze",
    sourceTable: "orders",
    incrementalColumn: null,
    transforms: [],
    fbicEnabled: false,
    targetZone: "silver",
    targetTable: "orders",
    connectorId: null,
  },
  description: "current description",
} as unknown as PipelineDetail

/** Newest first, as the API orders them. */
const VERSIONS: PipelineVersion[] = [
  {
    version: 3,
    event: "restored",
    changedBy: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
    changedAt: "2026-12-04T04:30:00.000Z",
    restoredFromVersion: 1,
  },
  {
    version: 2,
    event: "updated",
    changedBy: "bbbbbbbb-cccc-dddd-eeee-ffffffffffff",
    changedAt: "2026-12-04T04:25:00.000Z",
    restoredFromVersion: null,
  },
  {
    version: 1,
    event: "created",
    changedBy: null,
    changedAt: "2026-12-04T04:21:00.000Z",
    restoredFromVersion: null,
  },
]

function snapshot(overrides: Partial<PipelineDefinitionSnapshot> = {}): PipelineDefinitionSnapshot {
  return {
    kind: "batch",
    inputs: [{ name: "orders", zone: "bronze", table: "orders" }],
    steps: [],
    published: [],
    onColumnChange: "replace",
    sourceZone: "bronze",
    sourceTable: "orders",
    incrementalColumn: null,
    incrementalStrategy: "append",
    partitionGranularity: "day",
    lookbackHours: 0,
    transforms: ["select(id)"],
    fbicEnabled: false,
    targetZone: "silver",
    targetTable: "orders",
    schedule: "manual",
    owner: "ops",
    description: "version description",
    maxRetries: 2,
    dependsOn: [],
    name: "orders",
    status: "ready",
    ...overrides,
  }
}

function renderDialog(onRestored = () => {}) {
  return render(
    <PipelineHistoryDialog pipeline={PIPELINE} onClose={() => {}} onRestored={onRestored} />
  )
}

describe("the history of a pipeline", () => {
  it("lists versions newest first with event, who, when and the restored source", async () => {
    spyOn(pipelineService, "listPipelineVersions").mockResolvedValue(VERSIONS)
    spyOn(pipelineService, "getPipelineVersion").mockResolvedValue(snapshot())
    renderDialog()

    await screen.findByText("Restored from v1")
    expect(screen.getAllByText(/^v\d+$/).map((node) => node.textContent)).toEqual([
      "v3",
      "v2",
      "v1",
    ])
    expect(screen.getByText("Restored")).toBeDefined()
    expect(screen.getByText("Updated")).toBeDefined()
    expect(screen.getByText("Created")).toBeDefined()
    expect(screen.getByText("by aaaaaaaa")).toBeDefined()
    expect(screen.getByText("no recorded author")).toBeDefined()
    // Only the newest row is the live definition; it offers no restore.
    expect(screen.getByText("Current")).toBeDefined()
    expect(screen.queryByRole("button", { name: "Restore this version" })).toBeNull()
  })

  it("shows the selected version's definition beside the current one", async () => {
    spyOn(pipelineService, "listPipelineVersions").mockResolvedValue(VERSIONS)
    const getVersion = spyOn(pipelineService, "getPipelineVersion").mockResolvedValue(snapshot())
    renderDialog()

    await screen.findByText("Restored from v1")
    fireEvent.click(screen.getByRole("button", { name: /v2/ }))

    await waitFor(() => expect(getVersion).toHaveBeenCalledWith("pl-orders", 2, expect.anything()))
    expect(await screen.findByText(/version description/)).toBeDefined()
    expect(screen.getByText(/current description/)).toBeDefined()
    expect(screen.getAllByText("Version 2").length).toBeGreaterThan(0)
  })

  it("restores a chosen version through the API after a confirmation", async () => {
    let reads = 0
    spyOn(pipelineService, "listPipelineVersions").mockImplementation(async () => {
      reads += 1
      return reads === 1 ? VERSIONS : VERSIONS
    })
    spyOn(pipelineService, "getPipelineVersion").mockResolvedValue(snapshot())
    const restore = spyOn(pipelineService, "restorePipelineVersion").mockResolvedValue({
      id: "pl-orders",
    } as never)
    const onRestored = mock(() => {})
    renderDialog(onRestored)

    await screen.findByText("Restored from v1")
    fireEvent.click(screen.getByRole("button", { name: /v2/ }))
    fireEvent.click(await screen.findByRole("button", { name: "Restore this version" }))

    // The confirmation names the version, then the route is called with it.
    const confirm = await screen.findByRole("button", { name: "Restore version 2" })
    fireEvent.click(confirm)

    await waitFor(() => expect(restore).toHaveBeenCalledWith("pl-orders", 2, expect.anything()))
    await waitFor(() => expect(onRestored).toHaveBeenCalled())
  })
})
