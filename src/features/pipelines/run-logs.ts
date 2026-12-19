/**
 * Reading a run's event log: level ranking, filtering, the offset from the
 * run's start, and the lines that explain a failure.
 *
 * The run record (`PipelineRun`) carries no error text: `run_to_json`
 * sends no `error` for a Dagster run. The reason a run failed therefore
 * lives only in its log, as `ERROR` events. `failureLines` picks those out
 * for the log viewer, which shows the engine's own words.
 *
 * `classifiedFailureReason` is the narrower one the page may present AS
 * THE REASON (BLD-8 / decision 6): only the descriptions this product
 * raises itself, never whatever a driver or a Python traceback said. See
 * its own doc comment.
 */
import type { PipelineRunLogsPage } from "@/services/contracts/pipelines"

export type LogLine = PipelineRunLogsPage["lines"][number]

export type LogLevelFilter = "all" | "info" | "warning" | "error"

const RANK: Record<string, number> = {
  DEBUG: 0,
  INFO: 1,
  WARNING: 2,
  WARN: 2,
  ERROR: 3,
  CRITICAL: 4,
}

export function levelRank(level: string): number {
  return RANK[level.toUpperCase()] ?? 1
}

const THRESHOLD: Record<LogLevelFilter, number> = {
  all: 0,
  info: 1,
  warning: 2,
  error: 3,
}

export type LogFilter = {
  level: LogLevelFilter
  /** Only this step's lines; null for every line, run-level ones included. */
  stepKey: string | null
  query: string
}

/**
 * The lines to show. Lines with an empty message are dropped: the
 * orchestrator emits bare lifecycle markers with no text, which only add
 * blank rows. The caller reports how many were hidden.
 */
export function filterLogLines(lines: readonly LogLine[], filter: LogFilter): LogLine[] {
  const min = THRESHOLD[filter.level]
  const q = filter.query.trim().toLowerCase()
  return lines.filter(
    (line) =>
      line.message.trim() !== "" &&
      levelRank(line.level) >= min &&
      (filter.stepKey === null || line.stepKey === filter.stepKey) &&
      (q === "" || line.message.toLowerCase().includes(q))
  )
}

/** Generic lifecycle errors the engine adds after the real one. */
const GENERIC_FAILURE = /^Execution of (step|run) .* failed\b/

/**
 * The `ERROR` lines that say why a run failed, most specific first: an
 * op's own error message comes before the engine's generic "Execution of
 * step … failed." A run whose log has only generic lines still gets those
 * rather than nothing.
 */
export function failureLines(lines: readonly LogLine[], max = 3): LogLine[] {
  const errors = lines.filter((l) => levelRank(l.level) >= 3 && l.message.trim() !== "")
  const specific = errors.filter((l) => !GENERIC_FAILURE.test(l.message))
  return (specific.length > 0 ? specific : errors).slice(0, max)
}

/**
 * BLD-8 / decision 6: the fixed failure reason the pipeline page may show.
 *
 * A failed authored run's log carries two kinds of error text. Ours: the
 * descriptions this product's own code raised -- `authored_factory`'s
 * `authored pipeline ... config rejected: <reason>`, the enforcement
 * refusal `... refused: <reason>`, and the publish refusal `... not
 * published: <D6 sentence>` (BLD-17 / BLD-35). Their `<reason>` is fixed
 * text written in this repository (`BRONZE_TARGET_REFUSED_REASON`,
 * `CONNECTOR_SOURCE_NOT_BRONZE_REASON`, the policy engine's fixed message,
 * `pipeline_publish.rs`'s D6 sentences), so it is safe to show and is the
 * one thing that tells the author what to fix. Everything else in the log
 * -- including BLD-26's sanitized `failed during` detail -- is upstream
 * text (ClickHouse, `requests`, a Python traceback), which the API never
 * puts in a response (`AGENTS.md` principle 4) and the page must not
 * present as the reason either.
 *
 * Returns the classified sentence (from the marker to the end of that
 * line, so the pipeline id in front of it is dropped) or `null` when the
 * log holds none -- the caller then says "The run failed; see the run log".
 */
// PR review (BLD-7, SHOULD-FIX 2): anchored to the factory's own prefix,
// `authored pipeline '<id>' config rejected:` / `... refused:` / `... not
// published:`. A bare `refused:` also matched upstream text such as a
// driver's "Connection refused: ..." and showed it as the reason. BLD-35:
// BLD-17's publish refusal (`not published: <fixed D6 sentence>`) and
// BLD-26's sanitized `failed during <phase> (<ExcType>): <detail>` line
// are our own sentences and must reach the banner too.
const OUR_REASON = /authored pipeline '[^']*' (config rejected:|refused:|not published:)\s*([\s\S]*)$/
const OUR_FAILED_DURING = /authored pipeline '[^']*' failed during ([a-z][a-z-]*) \(([A-Za-z_][A-Za-z0-9_.]*)\):\s*([\s\S]*)$/

/** Strips the `Failure(description="…")` wrapper Dagster adds when it logs a Failure. */
function unwrapFailureDescription(message: string, text: string): string {
  const unwrapped = message.trimStart().startsWith("Failure(description=\"")
  const trimmed = text.trim()
  const stripped = unwrapped && trimmed.endsWith("\")") ? trimmed.slice(0, -2) : trimmed
  return stripped.replace(/\\"/g, '"')
}

export function classifiedFailureReason(lines: readonly LogLine[]): string | null {
  const errors = lines.filter((l) => levelRank(l.level) >= 3 && l.message.trim() !== "")
  const specific = errors.filter((l) => !GENERIC_FAILURE.test(l.message))
  const candidates = specific.length > 0 ? specific : errors
  for (const line of candidates) {
    const match = OUR_REASON.exec(line.message)
    if (match) {
      const text = unwrapFailureDescription(line.message, match[2] ?? "").trim()
      if (!match[1] || text === "") continue
      // A `not published:` line already carries the API's own fixed sentence
      // ("silver.orders was not published: …"); keep it as written. The other
      // two are reasons inside the engine's fixed prefix, so keep their label.
      return match[1] === "not published:" ? text : `${match[1]} ${text}`
    }
    const failed = OUR_FAILED_DURING.exec(line.message)
    if (failed) {
      const [, phase, , rawDetail] = failed
      const detail = unwrapFailureDescription(line.message, rawDetail ?? "").trim()
      if (!phase || detail === "") continue
      // BLD-35: keep the pipeline id out and present the already-sanitized
      // engine detail under one readable prefix.
      return `The pipeline failed during ${phase}: ${detail}`
    }
  }
  return null
}

/** "+00:03.214" from the run's start, "+1:02:03.000" past an hour. */
export function formatLogOffset(ts: number, originMs: number): string {
  const total = Math.max(0, Math.round(ts - originMs))
  const millis = total % 1000
  const secs = Math.floor(total / 1000) % 60
  const mins = Math.floor(total / 60_000) % 60
  const hours = Math.floor(total / 3_600_000)
  const base = `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}.${String(millis).padStart(3, "0")}`
  return hours > 0 ? `+${hours}:${base}` : `+${base}`
}

/** Plain-text export of a log, for copying or downloading. */
export function logsToText(lines: readonly LogLine[]): string {
  return lines
    .filter((l) => l.message.trim() !== "")
    .map(
      (l) =>
        `${new Date(l.ts).toISOString()} ${l.level.padEnd(7)} ${l.stepKey ?? "-"} ${l.message}`
    )
    .join("\n")
}
