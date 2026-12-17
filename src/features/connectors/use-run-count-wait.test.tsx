import { act, cleanup, renderHook } from "@testing-library/react"
import { afterEach, describe, expect, it, mock } from "bun:test"
import type { ConnectorDetail, ConnectorRun } from "@/services/contracts/connectors"
import { useRunCountWait } from "./use-run-count-wait"

// SRC-46 (QA LH-SRC-6-43), review round 3, BLOCKER 3: real timers with tiny values and no fetch (`reload` is a mock,
// the detail changes by `rerender`); fake timers with stubbed fetch hung on CI.
afterEach(cleanup)

const POLL = 20
const MAX = 200
const sleep = (ms: number) => act(async () => void (await new Promise((r) => setTimeout(r, ms))))

const detail = (extra: Partial<ConnectorDetail> = {}) =>
  ({ lastRunSuccessAt: null, lastRunFailureAt: null, ...extra }) as ConnectorDetail
const run = (status: string) => ({ runId: "run-live-00001", status }) as ConnectorRun

function setup(options: { slowAfterMs?: number; slowPollMs?: number; maxMs?: number } = {}) {
  const reload = mock(() => {})
  const hook = renderHook(
    ({ d }: { d: ConnectorDetail }) => useRunCountWait(d, reload, { pollMs: POLL, maxMs: MAX, ...options }),
    { initialProps: { d: detail() } }
  )
  return { reload, ...hook }
}

describe("useRunCountWait", () => {
  it("reads at once, then every poll, until the failure is counted, then stops", async () => {
    const { reload, result, rerender } = setup()
    act(() => result.current.onRunEnded(run("failed")))
    expect(reload).toHaveBeenCalledTimes(1)
    // Not counted yet: the detail still has no failure time.
    await sleep(POLL * 3 + 10)
    expect(reload.mock.calls.length).toBeGreaterThan(2)

    rerender({ d: detail({ lastRunFailureAt: "2026-11-19T08:28:40.000Z" }) })
    await sleep(10)
    const atCount = reload.mock.calls.length
    await sleep(POLL * 4)
    expect(reload.mock.calls.length).toBe(atCount)
  })

  it("counts a succeeded run by lastRunSuccessAt", async () => {
    const { reload, result, rerender } = setup()
    act(() => result.current.onRunEnded(run("succeeded")))
    // A failure time changing is not this run's outcome.
    rerender({ d: detail({ lastRunFailureAt: "2026-11-19T08:28:40.000Z" }) })
    await sleep(POLL * 3 + 10)
    expect(reload.mock.calls.length).toBeGreaterThan(2)
    rerender({ d: detail({ lastRunSuccessAt: "2026-11-19T08:34:13.000Z" }) })
    await sleep(10)
    const atCount = reload.mock.calls.length
    await sleep(POLL * 4)
    expect(reload.mock.calls.length).toBe(atCount)
  })

  it("stops asking at the cap when the run is never counted", async () => {
    const { reload, result } = setup()
    act(() => result.current.onRunEnded(run("failed")))
    await sleep(MAX + POLL * 3)
    const atCap = reload.mock.calls.length
    expect(atCap).toBeGreaterThan(3)
    await sleep(POLL * 5)
    expect(reload.mock.calls.length).toBe(atCap)
  })

  it("reads once, and does not poll, for a paused run", async () => {
    const { reload, result } = setup()
    act(() => result.current.onRunEnded(run("paused")))
    await sleep(POLL * 6)
    expect(reload).toHaveBeenCalledTimes(1)
  })

  it("reads nothing after unmount", async () => {
    const { reload, result, unmount } = setup()
    act(() => result.current.onRunEnded(run("failed")))
    await sleep(POLL * 2 + 10)
    unmount()
    const atLeave = reload.mock.calls.length
    await sleep(POLL * 5)
    expect(reload.mock.calls.length).toBe(atLeave)
  })

  // SRC-49 (4) (QA LH-SRC-6-53): fast at first, slower after the 3-minute mark, a note from there, and a longer
  // bound. The three minutes and the 10 are scaled down to tiny values; the poll is 20 ms, then 80 ms.
  describe("past the first minutes (SRC-49)", () => {
    const SLOW_AFTER = 120
    const SLOW_POLL = 80
    const LONG_MAX = 500

    it("keeps reading past the first phase, at the slower rate", async () => {
      const { reload, result } = setup({ slowAfterMs: SLOW_AFTER, slowPollMs: SLOW_POLL, maxMs: LONG_MAX })
      act(() => result.current.onRunEnded(run("failed")))
      await sleep(SLOW_AFTER + 40)
      const atSlow = reload.mock.calls.length
      // The fast phase read about every 20 ms: several reads by now.
      expect(atSlow).toBeGreaterThan(3)
      await sleep(SLOW_POLL * 3)
      const later = reload.mock.calls.length - atSlow
      // Still reading, but at 80 ms: about three reads here, where 20 ms would give twelve.
      expect(later).toBeGreaterThanOrEqual(1)
      expect(later).toBeLessThan(7)
    })

    it("stops at the longer bound", async () => {
      const { reload, result } = setup({ slowAfterMs: SLOW_AFTER, slowPollMs: SLOW_POLL, maxMs: LONG_MAX })
      act(() => result.current.onRunEnded(run("failed")))
      await sleep(LONG_MAX + SLOW_POLL * 2)
      const atBound = reload.mock.calls.length
      await sleep(SLOW_POLL * 4)
      expect(reload.mock.calls.length).toBe(atBound)
    })

    it("shows the late note from the slow mark and not before", async () => {
      const { result } = setup({ slowAfterMs: SLOW_AFTER, slowPollMs: SLOW_POLL, maxMs: LONG_MAX })
      expect(result.current.lateNote).toBe(false)
      act(() => result.current.onRunEnded(run("failed")))
      await sleep(SLOW_AFTER / 2)
      expect(result.current.lateNote).toBe(false)
      await sleep(SLOW_AFTER)
      expect(result.current.lateNote).toBe(true)
    })

    it("stops reading and drops the note as soon as the timestamp changes, even late", async () => {
      const { reload, result, rerender } = setup({
        slowAfterMs: SLOW_AFTER,
        slowPollMs: SLOW_POLL,
        maxMs: LONG_MAX,
      })
      act(() => result.current.onRunEnded(run("succeeded")))
      await sleep(SLOW_AFTER + 40)
      expect(result.current.lateNote).toBe(true)

      rerender({ d: detail({ lastRunSuccessAt: "2026-12-16T08:34:13.000Z" }) })
      await sleep(10)
      expect(result.current.lateNote).toBe(false)
      const atCount = reload.mock.calls.length
      await sleep(SLOW_POLL * 3)
      expect(reload.mock.calls.length).toBe(atCount)
    })

    it("has no note for a run that never waits", async () => {
      const { result } = setup({ slowAfterMs: SLOW_AFTER, slowPollMs: SLOW_POLL, maxMs: LONG_MAX })
      act(() => result.current.onRunEnded(run("paused")))
      await sleep(SLOW_AFTER + 40)
      expect(result.current.lateNote).toBe(false)
    })
  })
})
