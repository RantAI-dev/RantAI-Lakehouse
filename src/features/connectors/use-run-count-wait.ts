"use client"

import { useCallback, useEffect, useRef, useState } from "react"
import type { ConnectorDetail, ConnectorRun } from "@/services/contracts/connectors"

/**
 * `SRC-46`: how often the detail is read again after a run ended, and for how long, while the run is not yet counted.
 * `SRC-49` (4) (`QA LH-SRC-6-53`): every 10 s for the first 3 minutes, then every 30 s, up to 10 minutes after the
 * run ended. The 10 minutes is a proposed bound, not a measured one: the delay of the success report has not been
 * measured, and the retest of `LH-SRC-6-53` checks it.
 */
const COUNT_POLL_MS = 10_000
const COUNT_SLOW_AFTER_MS = 180_000
const COUNT_SLOW_POLL_MS = 30_000
const COUNT_WAIT_MAX_MS = 600_000

/** Said from the 3-minute mark, while the run is still not counted (`SRC-49` (4)). */
export const RUN_COUNT_LATE_NOTE = "Health updates when the orchestrator reports the run."

type CountWait = { field: "lastRunSuccessAt" | "lastRunFailureAt"; from: string | null }

/**
 * The wait of `SRC-46` D2 (`QA LH-SRC-6-43`): the connector's health follows a run only when the orchestrator's
 * sensor reports it to the API, about a minute after the run ends, and nothing else re-reads the detail. So when
 * the Ingest panel says a run ended, `reload` runs now, then every `pollMs` until the run is counted (the outcome's
 * timestamp differs from what it was when the run ended), for at most `maxMs`. After `slowAfterMs` it reads every
 * `slowPollMs` instead, and `lateNote` is true: the run area then says why the badge is late. A tab that is not
 * visible skips its reads, the next tick after it is shown again reads, and its time still counts toward `maxMs`. A run that is never counted (paused,
 * or a missed sensor tick) just stops being asked about; a page load reads the truth. Returns the handler for the
 * panel's `onRunEnded`, and whether to show the late note. A newer run ending replaces the older wait; unmounting clears it.
 *
 * `SRC-46 review round 3, BLOCKER 3`: a hook of its own so its tests can run with real timers and tiny values
 * (fake timers with stubbed fetch hung on CI).
 */
export function useRunCountWait(
  detail: ConnectorDetail | null,
  reload: () => void,
  {
    pollMs = COUNT_POLL_MS,
    maxMs = COUNT_WAIT_MAX_MS,
    slowAfterMs = COUNT_SLOW_AFTER_MS,
    slowPollMs = COUNT_SLOW_POLL_MS,
  }: { pollMs?: number; maxMs?: number; slowAfterMs?: number; slowPollMs?: number } = {}
): { onRunEnded: (run: ConnectorRun) => void; lateNote: boolean } {
  const [countWait, setCountWait] = useState<CountWait | null>(null)
  // The wait the late note was reached for: derived below, so a new wait starts without the note.
  const [lateFor, setLateFor] = useState<CountWait | null>(null)
  const detailRef = useRef<ConnectorDetail | null>(null)
  // `SRC-46 review round 1, BLOCKER 1`: synced in an effect, not during render (`react-hooks/refs`). The handler
  // runs from a later poll, after the commit, so it reads the detail as of the last render.
  useEffect(() => {
    detailRef.current = detail
  }, [detail])
  const onRunEnded = useCallback(
    (run: ConnectorRun) => {
      reload()
      const field = run.status === "failed" ? "lastRunFailureAt" : run.status === "succeeded" ? "lastRunSuccessAt" : null
      // Any other status (paused, a run with no end reported) reads once and does not wait for a count.
      // A new run ending replaces the older wait: the effect below restarts on the new object.
      setCountWait(field === null ? null : { field, from: detailRef.current?.[field] ?? null })
    },
    [reload]
  )
  // Counted when the outcome's timestamp differs from its value at the run's end. Derived, not set from an effect
  // (`react-hooks/set-state-in-effect`, `SRC-46 review round 1, BLOCKER 1`): a counted wait stays in state, inactive,
  // until a newer run replaces it.
  const countedAt = countWait && detail ? (detail[countWait.field] ?? null) : null
  const waiting = countWait !== null && countedAt === countWait.from ? countWait : null
  useEffect(() => {
    if (!waiting) return
    const startedAt = Date.now()
    let timer: number | undefined
    const tick = () => {
      // A hidden tab reads nothing; the wait is not extended for it.
      if (document.visibilityState !== "hidden") reload()
      timer = window.setTimeout(tick, Date.now() - startedAt >= slowAfterMs ? slowPollMs : pollMs)
    }
    timer = window.setTimeout(tick, pollMs)
    const late = window.setTimeout(() => setLateFor(waiting), slowAfterMs)
    const giveUp = window.setTimeout(() => setCountWait(null), maxMs)
    return () => {
      window.clearTimeout(timer)
      window.clearTimeout(late)
      window.clearTimeout(giveUp)
    }
  }, [waiting, reload, pollMs, maxMs, slowAfterMs, slowPollMs])
  return { onRunEnded, lateNote: waiting !== null && lateFor === waiting }
}
