import { describe, expect, it } from "bun:test"
import { changedAPipeline, takeNewPipelineChanges } from "./pipeline-change"

describe("pipeline-change (BLD-27, LH-BLD-2-07)", () => {
  it("recognizes confirmed pipeline mutations and ignores reads and failures", () => {
    expect(changedAPipeline({ tool: "set_pipeline_target_lag", ok: true, result: { updated: true } })).toBe(true)
    expect(changedAPipeline({ tool: "pause_pipeline", ok: true, result: { paused: true } })).toBe(true)
    expect(changedAPipeline({ tool: "mark_pipeline_ready", ok: true, result: { status: "ready" } })).toBe(true)
    expect(changedAPipeline({ tool: "trigger_pipeline", ok: true, result: { runId: "r1" } })).toBe(true)

    expect(changedAPipeline({ tool: "get_pipeline", ok: true, result: { id: "pl-1" } })).toBe(false)
    expect(changedAPipeline({ tool: "list_pipelines", ok: true, result: [] })).toBe(false)
    // BLD-27 review fix (SHOULD-FIX 1): non-existent tool names are not registered.
    expect(changedAPipeline({ tool: "update_pipeline", ok: true, result: { updated: true } })).toBe(false)
    expect(changedAPipeline({ tool: "delete_pipeline", ok: true, result: { deleted: true } })).toBe(false)
    expect(changedAPipeline({ tool: "set_pipeline_target_lag", ok: false })).toBe(false)
    expect(changedAPipeline({ tool: "set_pipeline_target_lag", ok: true, result: { error: "forbidden" } })).toBe(false)
    expect(changedAPipeline({ tool: "set_pipeline_target_lag", ok: true, result: { needsApproval: true } })).toBe(false)
    expect(changedAPipeline({ tool: "set_pipeline_target_lag", ok: true, result: { pending: true } })).toBe(false)
  })

  it("triggers once per confirmed pipeline step and never collides with board keys", () => {
    const seen = new Set<string>(["msg-1:0"])
    const steps = [{ tool: "set_pipeline_target_lag", ok: true, result: { ok: true } }]
    expect(takeNewPipelineChanges("msg-1", steps, seen)).toBe(true)
    expect(takeNewPipelineChanges("msg-1", steps, seen)).toBe(false)
  })
})
