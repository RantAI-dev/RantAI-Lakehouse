/**
 * The pipeline as text (BLD-1 part 1, decision 10; plan
 * `2026-11-13-bld-1-part-1-pipeline-as-text.md`, X1 to X3, X8): one YAML
 * file that says what a pipeline computes and when, so it can be copied and
 * used to make a pipeline, as a dbt or Databricks pipeline file can.
 *
 * The format is YAML because a SQL step is then a block of plain lines, not
 * one JSON line of `\n` escapes (X1). `inputs` and `steps` are the API's own
 * shape, field names and all, so the text and the request body cannot drift
 * (X2): the editor writes its definition through `definitionBody` and reads
 * a text back through `editorStateFrom`, the same two doors a save and a
 * load use.
 *
 * Writing then reading gives the same values; reading then writing a text
 * this module wrote gives the same text, byte for byte. Every key of X2 is
 * written, in X2's order, even when it holds the default, except the two
 * optional ones (`description` when empty, `targetLag` when none): the text
 * says what the pipeline does, not what differs from a default.
 *
 * Reading checks the SHAPE only, and refuses rather than ignores: an
 * unknown key is a problem, so a typo is not lost silently; a key that does
 * not apply (`cursor` under `batch`) is a problem, not a silent drop.
 * Anchors, aliases and tags are refused: a text comes from a clipboard and
 * is data, and an alias is the one YAML feature that makes a small text
 * expand (a "billion laughs"). The names a step may read, D2's limits and
 * every other rule stay with `editorProblems` and the API, which run after
 * the text is applied (X3). Each problem is fixed text written here, with
 * its path and, where the parser gives one, its line.
 *
 * Not in the text (X2): the connector, the trigger switches, the extra
 * upstreams, who the pipeline reads as, its status, its owner and its
 * retries. They name things of one installation or are not on the editor.
 */

import { Document, LineCounter, Scalar, isAlias, isNode, isScalar, parseAllDocuments, visit, type Node } from "yaml"
import { initialColumnChange, knownStep, canonicalZone } from "./pipeline-editor"
import type {
  OnColumnChange,
  PipelineDefinitionSnapshot,
  PipelineDetail,
  PartitionGranularity,
  PipelineInput,
  PipelineStep,
  PublishedStep,
  TargetLag,
} from "@/services/contracts/pipelines"

/** X2: the format's one version. A later change of shape is a new number, never a silent reread. */
export const PIPELINE_TEXT_VERSION = 1

/** BLD-12's materialization, holding the keys the settings tab shows for the chosen kind and only those (X2). */
export type PipelineTextMaterialization =
  | { kind: "batch" }
  | { kind: "incremental"; strategy: "append"; cursor: string }
  | {
      kind: "incremental"
      strategy: "partition_replace"
      cursor: string
      partitionBy: PartitionGranularity
      lookbackHours: number
    }

/** What the text holds, typed with the contracts' own types (X3). */
export type PipelineTextValues = {
  name: string
  /** `""` when there is none; then the key is not written. */
  description: string
  inputs: PipelineInput[]
  /** `[]` is a plain copy of the one input (`BLD-10` D2). */
  steps: PipelineStep[]
  /** BLD-17; `[]` when none. */
  published: PublishedStep[]
  output: { zone: string; table: string; onColumnChange: OnColumnChange }
  materialization: PipelineTextMaterialization
  /** `""` is manual only. */
  schedule: string
  /** `null` is none; then the key is not written. */
  targetLag: TargetLag | null
}

/** One thing wrong with a text: where (`steps[1].sql`, `""` for the whole text), on which line when known, and what. */
export type PipelineTextProblem = { path: string; line: number | null; message: string }

export type PipelineTextResult = { values: PipelineTextValues } | { problems: PipelineTextProblem[] }

/** A problem as one line, the way the editor lists it: `line 4: steps[1].sql: a SQL step needs "sql"`. */
export function problemLine(problem: PipelineTextProblem): string {
  const where = problem.path === "" ? "" : `${problem.path}: `
  return `${problem.line === null ? "" : `line ${problem.line}: `}${where}${problem.message}`
}

// ── writing ─────────────────────────────────────────────────────────────

/** Scalars a YAML 1.1 reader would read as something else, quoted so the text means one thing everywhere. */
const QUOTED_KEYS = new Set(["on"])
/** Values written double-quoted: an operator (`=` is a YAML 1.1 value token) and the schedule (a cron starts with a digit or `*`). */
const QUOTED_VALUES = new Set(["operator", "schedule"])

function stepText(step: PipelineStep): Record<string, unknown> {
  // Each known kind's fields in the order its contract lists them (X2);
  // an optional field that is absent stays absent.
  const fields = step as Record<string, unknown>
  // A step whose fields are not its kind's shape (`knownStep`, BLD-16) is
  // written as stored, as a kind this console does not know is.
  if (knownStep(step) === null) return { ...fields }
  const pick = (keys: readonly string[]) =>
    Object.fromEntries(keys.filter((key) => fields[key] !== undefined).map((key) => [key, fields[key]]))
  switch (step.kind) {
    case "transform":
      return pick(["name", "kind", "reads", "transforms"])
    case "sql":
      return pick(["name", "kind", "sql"])
    case "join":
      return {
        ...pick(["name", "kind", "left", "right", "joinType"]),
        on: (fields.on as Record<string, unknown>[]).map((pair) => ({ left: pair.left, right: pair.right })),
        columns: (fields.columns as Record<string, unknown>[]).map((column) =>
          column.name === undefined
            ? { side: column.side, column: column.column }
            : { side: column.side, column: column.column, name: column.name }
        ),
      }
    case "aggregate":
      return {
        ...pick(["name", "kind", "reads", "groupBy"]),
        measures: (fields.measures as Record<string, unknown>[]).map((measure) =>
          measure.column === undefined
            ? { function: measure.function, name: measure.name }
            : { function: measure.function, column: measure.column, name: measure.name }
        ),
        // The editor holds an absent `havingMatch` as `""`; the text keeps it absent.
        ...(typeof fields.havingMatch === "string" && fields.havingMatch !== "" ? { havingMatch: fields.havingMatch } : {}),
        ...(fields.having !== undefined ? { having: conditionsText(fields.having) } : {}),
      }
    case "filter":
      return {
        ...pick(["name", "kind", "reads"]),
        ...(typeof fields.match === "string" && fields.match !== "" ? { match: fields.match } : {}),
        conditions: conditionsText(fields.conditions),
      }
    default:
      // A kind this console does not know: written as stored, read back the
      // same (S3 review R1-S2).
      return { ...fields }
  }
}

function conditionsText(conditions: unknown): Record<string, unknown>[] {
  return (conditions as Record<string, unknown>[]).map((c) => ({ column: c.column, operator: c.operator, value: c.value }))
}

function materializationText(m: PipelineTextMaterialization): Record<string, unknown> {
  if (m.kind === "batch") return { kind: "batch" }
  if (m.strategy === "append") return { kind: "incremental", strategy: "append", cursor: m.cursor }
  return {
    kind: "incremental",
    strategy: "partition_replace",
    cursor: m.cursor,
    partitionBy: m.partitionBy,
    lookbackHours: m.lookbackHours,
  }
}

/**
 * The target lag as written: `{ minutes }` or `{ downstream: true }`. A kind
 * this console does not know has no form in the text and is not written;
 * the editor does not set the target lag on Edit anyway (X4).
 */
function targetLagText(lag: TargetLag | null): Record<string, unknown> | null {
  if (lag === null) return null
  if (lag.kind === "lag" && typeof lag.minutes === "number") return { minutes: lag.minutes }
  if (lag.kind === "downstream") return { downstream: true }
  return null
}

/** The text of `values` (X2, X3). */
export function pipelineText(values: PipelineTextValues): string {
  const lag = targetLagText(values.targetLag)
  const body: Record<string, unknown> = {
    version: PIPELINE_TEXT_VERSION,
    name: values.name,
    ...(values.description !== "" ? { description: values.description } : {}),
    inputs: values.inputs.map((input) => ({ name: input.name, zone: input.zone, table: input.table })),
    steps: values.steps.map(stepText),
    published: values.published.map((entry) => ({ step: entry.step, zone: entry.zone, table: entry.table })),
    output: { zone: values.output.zone, table: values.output.table, onColumnChange: values.output.onColumnChange },
    materialization: materializationText(values.materialization),
    schedule: values.schedule,
    ...(lag !== null ? { targetLag: lag } : {}),
  }
  const doc = new Document(body)
  visit(doc, {
    Pair(_, pair) {
      if (!isScalar(pair.key)) return
      const key = String(pair.key.value)
      if (QUOTED_KEYS.has(key)) pair.key.type = Scalar.QUOTE_DOUBLE
      if (!isScalar(pair.value) || typeof pair.value.value !== "string") return
      // A SQL step and a description of several lines are blocks of plain
      // lines (X1); the library falls back to a quoted form for a string a
      // block cannot hold, so the text still reads back exactly.
      if (key === "sql" || (key === "description" && pair.value.value.includes("\n")))
        pair.value.type = Scalar.BLOCK_LITERAL
      else if (QUOTED_VALUES.has(key)) pair.value.type = Scalar.QUOTE_DOUBLE
    },
  })
  // `lineWidth: 0`: no folding, so a long line stays one line.
  return doc.toString({ lineWidth: 0 })
}

/**
 * Whether two target lags are the same as the text writes them, so a lag
 * whose kind the text cannot hold compares equal to none (X4's Edit rule).
 */
export function sameTargetLag(a: TargetLag | null | undefined, b: TargetLag | null | undefined): boolean {
  return JSON.stringify(targetLagText(a ?? null)) === JSON.stringify(targetLagText(b ?? null))
}

/**
 * Plan X4, on Edit: what Apply refuses beyond the shape. The name is fixed
 * once saved (the id and the job derive from it), and the target lag is set
 * on the pipeline page, not in the editor. Each problem is on its key's line.
 */
export function editTextProblems(
  text: string,
  values: PipelineTextValues,
  stored: { name: string; targetLag: TargetLag | null | undefined }
): PipelineTextProblem[] {
  const out: PipelineTextProblem[] = []
  if (values.name !== stored.name)
    out.push({ path: "name", line: topLevelLine(text, "name"), message: "a saved pipeline keeps its name" })
  if (!sameTargetLag(values.targetLag, stored.targetLag))
    out.push({ path: "targetLag", line: topLevelLine(text, "targetLag"), message: "change the target lag on the pipeline page" })
  return out
}

/** The line of a top-level key in `text`, or `null` when it is not there. */
function topLevelLine(text: string, key: string): number | null {
  const lines = new LineCounter()
  const docs = parseAllDocuments(text, { lineCounter: lines, prettyErrors: false })
  if (!Array.isArray(docs) || docs.length !== 1) return null
  const contents = docs[0].contents as { items?: { key?: unknown }[] } | null
  const pair = contents?.items?.find((item) => isScalar(item.key) && item.key.value === key)
  return pair && isScalar(pair.key) && pair.key.range ? lines.linePos(pair.key.range[0]).line : null
}

/**
 * Plan X6: the values of a stored pipeline, for the read view's text. The
 * materialization keys are the ones the editor opens a stored pipeline with
 * (`pipeline-editor.tsx`), and the column choice is the one the API reports,
 * `replace` when it reports none (X8, P10), so the read view and the
 * editor's Text tab write the same text for an unchanged pipeline.
 */
export function storedPipelineValues(
  pipeline: Pick<PipelineDetail, "name" | "description" | "kind" | "schedule" | "targetLag">,
  def: NonNullable<PipelineDetail["definition"]>
): PipelineTextValues {
  const materialization: PipelineTextMaterialization =
    pipeline.kind !== "incremental"
      ? { kind: "batch" }
      : def.incrementalStrategy === "partition_replace"
        ? {
            kind: "incremental",
            strategy: "partition_replace",
            cursor: def.incrementalColumn ?? "",
            partitionBy: def.partitionGranularity === "month" ? "month" : "day",
            lookbackHours: def.lookbackHours ?? 0,
          }
        : { kind: "incremental", strategy: "append", cursor: def.incrementalColumn ?? "" }
  return {
    name: pipeline.name,
    description: pipeline.description ?? "",
    inputs: def.inputs.map((input) => ({ ...input, zone: canonicalZone(input.zone) })),
    steps: def.steps,
    published: (def.published ?? []).map((entry) => ({ ...entry, zone: canonicalZone(entry.zone) })),
    output: {
      zone: canonicalZone(def.targetZone),
      table: def.targetTable,
      onColumnChange: initialColumnChange(def.onColumnChange, false),
    },
    materialization,
    schedule: pipeline.schedule,
    targetLag: pipeline.targetLag ?? null,
  }
}

/**
 * BLD-30: the same text for a stored version's snapshot, so the History
 * dialog can show a version beside the current definition and a restore's
 * result is readable. `targetLag` is not part of a version snapshot (the
 * page sets it, not the editor), so neither side writes it: the comparison
 * shows what a restore replays, not a lag it never stored.
 */
export function snapshotPipelineValues(snapshot: PipelineDefinitionSnapshot): PipelineTextValues {
  const materialization: PipelineTextMaterialization =
    snapshot.kind !== "incremental"
      ? { kind: "batch" }
      : snapshot.incrementalStrategy === "partition_replace"
        ? {
            kind: "incremental",
            strategy: "partition_replace",
            cursor: snapshot.incrementalColumn ?? "",
            partitionBy: snapshot.partitionGranularity === "month" ? "month" : "day",
            lookbackHours: snapshot.lookbackHours ?? 0,
          }
        : { kind: "incremental", strategy: "append", cursor: snapshot.incrementalColumn ?? "" }
  return {
    name: snapshot.name,
    description: snapshot.description ?? "",
    inputs: snapshot.inputs.map((input) => ({ ...input, zone: canonicalZone(input.zone) })),
    steps: snapshot.steps,
    published: (snapshot.published ?? []).map((entry) => ({ ...entry, zone: canonicalZone(entry.zone) })),
    output: {
      zone: canonicalZone(snapshot.targetZone),
      table: snapshot.targetTable,
      onColumnChange: initialColumnChange(snapshot.onColumnChange, false),
    },
    materialization,
    schedule: snapshot.schedule,
    targetLag: null,
  }
}

// ── reading ─────────────────────────────────────────────────────────────

type Path = (string | number)[]

function pathText(path: Path): string {
  return path.reduce<string>(
    (out, part) => (typeof part === "number" ? `${out}[${part}]` : out === "" ? part : `${out}.${part}`),
    ""
  )
}

const JOIN_TYPES = ["inner", "left", "right", "full"] as const
const MATCHES = ["all", "any"] as const
const COLUMN_CHANGES = ["fail", "add", "replace"] as const
const KINDS = ["batch", "incremental"] as const
const STRATEGIES = ["append", "partition_replace"] as const
const GRANULARITIES = ["day", "month"] as const
const SIDES = ["left", "right"] as const

/** The step kinds whose fields this module knows; any other is kept as stored. */
const KNOWN_STEP_KINDS = ["transform", "sql", "join", "aggregate", "filter"] as const

const STEP_WORDS: Record<string, string> = {
  transform: "an operations step",
  sql: "a SQL step",
  join: "a join step",
  aggregate: "an aggregate step",
  filter: "a filter step",
}

/**
 * Reads the shape of a plain value tree, collecting every problem with its
 * path; the caller turns each path into a line.
 */
class Reader {
  readonly problems: { path: Path; message: string }[] = []

  problem(path: Path, message: string): null {
    this.problems.push({ path, message })
    return null
  }

  /** A mapping whose keys are all in `allowed`, or `null` (with its problem). `what` names it for the sentences. */
  map(value: unknown, path: Path, what: string, allowed: readonly string[]): Record<string, unknown> | null {
    if (typeof value !== "object" || value === null || Array.isArray(value)) return this.problem(path, `must be ${what}, a mapping of keys`)
    const fields = value as Record<string, unknown>
    for (const key of Object.keys(fields)) {
      if (!allowed.includes(key)) this.problem([...path, key], `this key is not part of ${what}`)
    }
    return fields
  }

  /** `fields[key]`, or `undefined` with a "needs" problem when it is missing. */
  need(fields: Record<string, unknown>, key: string, path: Path, what: string): unknown {
    if (!(key in fields) || fields[key] === null) {
      this.problem([...path, key], `${what} needs "${key}"`)
      return undefined
    }
    return fields[key]
  }

  text(value: unknown, path: Path): string | null {
    if (value === undefined) return null
    if (typeof value === "string") return value
    if (typeof value === "number" || typeof value === "boolean")
      return this.problem(path, `must be text; put it in quotes ("${String(value)}")`)
    return this.problem(path, "must be text")
  }

  oneOf<T extends string>(value: unknown, path: Path, list: readonly T[]): T | null {
    const text = this.text(value, path)
    if (text === null) return null
    if (!(list as readonly string[]).includes(text)) return this.problem(path, `must be one of: ${list.join(", ")}`)
    return text as T
  }

  wholeNumber(value: unknown, path: Path): number | null {
    if (value === undefined) return null
    if (typeof value !== "number" || !Number.isInteger(value) || value < 0) return this.problem(path, "must be a whole number")
    return value
  }

  list(value: unknown, path: Path): unknown[] | null {
    if (value === undefined) return null
    if (!Array.isArray(value)) return this.problem(path, "must be a list")
    return value
  }

  texts(value: unknown, path: Path): string[] | null {
    const items = this.list(value, path)
    if (items === null) return null
    const out = items.map((item, i) => this.text(item, [...path, i]))
    return out.every((item): item is string => item !== null) ? out : null
  }

  /** Only reads `key` when it is present: an optional field. */
  optional<T>(fields: Record<string, unknown>, key: string, read: (value: unknown) => T | null): T | undefined | null {
    if (!(key in fields)) return undefined
    return read(fields[key])
  }
}

function readInput(r: Reader, value: unknown, path: Path): PipelineInput | null {
  const fields = r.map(value, path, "an input", ["name", "zone", "table"])
  if (fields === null) return null
  const name = r.text(r.need(fields, "name", path, "an input"), [...path, "name"])
  const zone = r.text(r.need(fields, "zone", path, "an input"), [...path, "zone"])
  const table = r.text(r.need(fields, "table", path, "an input"), [...path, "table"])
  return name !== null && zone !== null && table !== null ? { name, zone, table } : null
}

function readConditions(r: Reader, value: unknown, path: Path) {
  const items = r.list(value, path)
  if (items === null) return null
  const out = items.map((item, i) => {
    const at = [...path, i]
    const fields = r.map(item, at, "a condition", ["column", "operator", "value"])
    if (fields === null) return null
    const column = r.text(r.need(fields, "column", at, "a condition"), [...at, "column"])
    const operator = r.text(r.need(fields, "operator", at, "a condition"), [...at, "operator"])
    const v = r.text(r.need(fields, "value", at, "a condition"), [...at, "value"])
    return column !== null && operator !== null && v !== null ? { column, operator, value: v } : null
  })
  return out.every((c) => c !== null) ? (out as { column: string; operator: string; value: string }[]) : null
}

function readStep(r: Reader, value: unknown, path: Path): PipelineStep | null {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return r.problem(path, "must be a step, a mapping of keys")
  const raw = value as Record<string, unknown>
  const name = r.text(r.need(raw, "name", path, "a step"), [...path, "name"])
  const kind = r.text(r.need(raw, "kind", path, "a step"), [...path, "kind"])
  if (name === null || kind === null) return null
  if (!(KNOWN_STEP_KINDS as readonly string[]).includes(kind)) {
    // A kind this console does not know is kept exactly as written (R1-S2);
    // the API checks it.
    return { ...raw, name, kind }
  }
  const what = STEP_WORDS[kind]
  if (kind === "transform") {
    const fields = r.map(raw, path, what, ["name", "kind", "reads", "transforms"])
    if (fields === null) return null
    const reads = r.text(r.need(fields, "reads", path, what), [...path, "reads"])
    const transforms = r.texts(r.need(fields, "transforms", path, what), [...path, "transforms"])
    return reads !== null && transforms !== null ? { name, kind, reads, transforms } : null
  }
  if (kind === "sql") {
    const fields = r.map(raw, path, what, ["name", "kind", "sql"])
    if (fields === null) return null
    const sql = r.text(r.need(fields, "sql", path, what), [...path, "sql"])
    return sql !== null ? { name, kind, sql } : null
  }
  if (kind === "join") {
    const fields = r.map(raw, path, what, ["name", "kind", "left", "right", "joinType", "on", "columns"])
    if (fields === null) return null
    const left = r.text(r.need(fields, "left", path, what), [...path, "left"])
    const right = r.text(r.need(fields, "right", path, what), [...path, "right"])
    const joinType = r.oneOf(r.need(fields, "joinType", path, what), [...path, "joinType"], JOIN_TYPES)
    const onItems = r.list(r.need(fields, "on", path, what), [...path, "on"])
    const on = onItems?.map((item, i) => {
      const at = [...path, "on", i]
      const pair = r.map(item, at, "a pair to match on", ["left", "right"])
      if (pair === null) return null
      const l = r.text(r.need(pair, "left", at, "a pair to match on"), [...at, "left"])
      const rt = r.text(r.need(pair, "right", at, "a pair to match on"), [...at, "right"])
      return l !== null && rt !== null ? { left: l, right: rt } : null
    })
    const columnItems = r.list(r.need(fields, "columns", path, what), [...path, "columns"])
    const columns = columnItems?.map((item, i) => {
      const at = [...path, "columns", i]
      const column = r.map(item, at, "an output column", ["side", "column", "name"])
      if (column === null) return null
      const side = r.oneOf(r.need(column, "side", at, "an output column"), [...at, "side"], SIDES)
      const col = r.text(r.need(column, "column", at, "an output column"), [...at, "column"])
      const outName = r.optional(column, "name", (v) => r.text(v, [...at, "name"]))
      if (side === null || col === null || outName === null) return null
      return outName === undefined ? { side, column: col } : { side, column: col, name: outName }
    })
    if (left === null || right === null || joinType === null || !on || !columns) return null
    if (on.some((pair) => pair === null) || columns.some((column) => column === null)) return null
    return {
      name,
      kind,
      left,
      right,
      joinType,
      on: on as { left: string; right: string }[],
      columns: columns as { side: string; column: string; name?: string }[],
    }
  }
  if (kind === "aggregate") {
    const fields = r.map(raw, path, what, ["name", "kind", "reads", "groupBy", "measures", "havingMatch", "having"])
    if (fields === null) return null
    const reads = r.text(r.need(fields, "reads", path, what), [...path, "reads"])
    const groupBy = r.texts(r.need(fields, "groupBy", path, what), [...path, "groupBy"])
    const measureItems = r.list(r.need(fields, "measures", path, what), [...path, "measures"])
    const measures = measureItems?.map((item, i) => {
      const at = [...path, "measures", i]
      const measure = r.map(item, at, "a measure", ["function", "column", "name"])
      if (measure === null) return null
      const fn = r.text(r.need(measure, "function", at, "a measure"), [...at, "function"])
      const column = r.optional(measure, "column", (v) => r.text(v, [...at, "column"]))
      const mName = r.text(r.need(measure, "name", at, "a measure"), [...at, "name"])
      if (fn === null || column === null || mName === null) return null
      return column === undefined ? { function: fn, name: mName } : { function: fn, column, name: mName }
    })
    const havingMatch = r.optional(fields, "havingMatch", (v) => r.oneOf(v, [...path, "havingMatch"], MATCHES))
    const having = r.optional(fields, "having", (v) => readConditions(r, v, [...path, "having"]))
    if (reads === null || groupBy === null || !measures || measures.some((m) => m === null)) return null
    if (havingMatch === null || having === null) return null
    return {
      name,
      kind,
      reads,
      groupBy,
      measures: measures as { function: string; column?: string; name: string }[],
      ...(havingMatch !== undefined ? { havingMatch } : {}),
      ...(having !== undefined ? { having } : {}),
    }
  }
  const fields = r.map(raw, path, what, ["name", "kind", "reads", "match", "conditions"])
  if (fields === null) return null
  const reads = r.text(r.need(fields, "reads", path, what), [...path, "reads"])
  const match = r.optional(fields, "match", (v) => r.oneOf(v, [...path, "match"], MATCHES))
  const conditions = readConditions(r, r.need(fields, "conditions", path, what), [...path, "conditions"])
  if (reads === null || match === null || conditions === null) return null
  return { name, kind: "filter", reads, ...(match !== undefined ? { match } : {}), conditions }
}

function readMaterialization(r: Reader, value: unknown, path: Path): PipelineTextMaterialization | null {
  const fields = r.map(value, path, "the materialization", ["kind", "strategy", "cursor", "partitionBy", "lookbackHours"])
  if (fields === null) return null
  const kind = r.oneOf(r.need(fields, "kind", path, "the materialization"), [...path, "kind"], KINDS)
  if (kind === null) return null
  // X2: a key the chosen kind does not show is a problem, not a silent drop.
  const notFor = (keys: readonly string[], why: string) => {
    for (const key of keys) if (key in fields) r.problem([...path, key], why)
  }
  if (kind === "batch") {
    notFor(["strategy", "cursor", "partitionBy", "lookbackHours"], "a full rebuild (kind: batch) does not take this key")
    return r.problems.length > 0 ? null : { kind: "batch" }
  }
  const strategy = r.oneOf(r.need(fields, "strategy", path, "an incremental materialization"), [...path, "strategy"], STRATEGIES)
  const cursor = r.text(r.need(fields, "cursor", path, "an incremental materialization"), [...path, "cursor"])
  if (strategy === null || cursor === null) return null
  if (strategy === "append") {
    notFor(["partitionBy", "lookbackHours"], "strategy append does not take this key")
    return { kind: "incremental", strategy, cursor }
  }
  const partitionBy = r.oneOf(
    r.need(fields, "partitionBy", path, "a partition_replace materialization"),
    [...path, "partitionBy"],
    GRANULARITIES
  )
  const lookbackHours = r.wholeNumber(
    r.need(fields, "lookbackHours", path, "a partition_replace materialization"),
    [...path, "lookbackHours"]
  )
  if (partitionBy === null || lookbackHours === null) return null
  return { kind: "incremental", strategy, cursor, partitionBy, lookbackHours }
}

function readTargetLag(r: Reader, value: unknown, path: Path): TargetLag | null | undefined {
  const fields = r.map(value, path, "a target lag", ["minutes", "downstream"])
  if (fields === null) return undefined
  const hasMinutes = "minutes" in fields
  const hasDownstream = "downstream" in fields
  if (hasMinutes === hasDownstream) {
    r.problem(path, 'a target lag is either "minutes" or "downstream: true"')
    return undefined
  }
  if (hasDownstream) {
    if (fields.downstream !== true) {
      r.problem([...path, "downstream"], "must be true")
      return undefined
    }
    return { kind: "downstream" }
  }
  const minutes = r.wholeNumber(fields.minutes, [...path, "minutes"])
  return minutes === null ? undefined : { kind: "lag", minutes }
}

const TOP_KEYS = [
  "version",
  "name",
  "description",
  "inputs",
  "steps",
  "published",
  "output",
  "materialization",
  "schedule",
  "targetLag",
] as const

/** The values `text` holds, or every problem with it (X3). */
export function parsePipelineText(text: string): PipelineTextResult {
  if (text.trim() === "") return { problems: [{ path: "", line: null, message: "the text is empty" }] }
  const lines = new LineCounter()
  const docs = parseAllDocuments(text, { lineCounter: lines, prettyErrors: false, uniqueKeys: true })
  // `parseAllDocuments` answers an empty stream with an empty-list shape of
  // its own; a text that is only comments is that.
  if (!Array.isArray(docs) || docs.length === 0) return { problems: [{ path: "", line: null, message: "the text is empty" }] }
  if (docs.length > 1) {
    const second = docs[1].range?.[0]
    return {
      problems: [
        {
          path: "",
          line: second === undefined ? null : lines.linePos(second).line,
          message: "the text holds more than one document (---); keep one",
        },
      ],
    }
  }
  const doc = docs[0]
  if (doc.errors.length > 0) {
    const first = doc.errors[0]
    return { problems: [{ path: "", line: lines.linePos(first.pos[0]).line, message: "this is not YAML the format can read" }] }
  }
  // Anchors, aliases and tags are refused before anything is turned into
  // values, so an alias is never expanded.
  const early: PipelineTextProblem[] = []
  const lineOf = (node: { range?: [number, number, number] | null } | null | undefined) =>
    node?.range ? lines.linePos(node.range[0]).line : null
  visit(doc, (_, node) => {
    if (isAlias(node)) {
      early.push({ path: "", line: lineOf(node), message: "an alias (*) is not allowed; write the value out" })
      return
    }
    if (!isNode(node)) return
    if ((node as Node).anchor) early.push({ path: "", line: lineOf(node), message: "an anchor (&) is not allowed; write the value out" })
    if ((node as Node).tag) early.push({ path: "", line: lineOf(node), message: "a tag (!) is not allowed" })
  })
  if (early.length > 0) return { problems: early }

  const tree: unknown = doc.toJS({ maxAliasCount: 0 })
  const r = new Reader()
  const top = r.map(tree, [], "a pipeline text", TOP_KEYS)
  const values = top === null ? null : readTop(r, top)
  if (values !== null && r.problems.length === 0) return { values }
  return {
    problems: r.problems.map(({ path, message }) => ({
      path: pathText(path),
      line: lineAt(doc, lines, path),
      message,
    })),
  }
}

/** The line of the node at `path`, or of its nearest parent that exists (a missing key's mapping). */
function lineAt(doc: ReturnType<typeof parseAllDocuments>[number], lines: LineCounter, path: Path): number | null {
  for (let n = path.length; n >= 0; n -= 1) {
    const prefix = path.slice(0, n)
    const node = prefix.length === 0 ? doc.contents : doc.getIn(prefix, true)
    if (isNode(node) && node.range) {
      // A key's own line reads better than its value's for a block value.
      if (n > 0 && typeof prefix[n - 1] === "string") {
        const parent = n === 1 ? doc.contents : doc.getIn(prefix.slice(0, -1), true)
        const pair = (parent as { items?: { key?: unknown }[] } | null)?.items?.find(
          (item) => isScalar(item.key) && item.key.value === prefix[n - 1]
        )
        if (pair && isScalar(pair.key) && pair.key.range) return lines.linePos(pair.key.range[0]).line
      }
      return lines.linePos(node.range[0]).line
    }
  }
  return null
}

function readTop(r: Reader, top: Record<string, unknown>): PipelineTextValues | null {
  const versionValue = r.need(top, "version", [], "the text")
  if (versionValue !== undefined && versionValue !== PIPELINE_TEXT_VERSION)
    r.problem(["version"], `must be ${PIPELINE_TEXT_VERSION}; this console reads version ${PIPELINE_TEXT_VERSION} only`)
  const name = r.text(r.need(top, "name", [], "the text"), ["name"])
  const description = r.optional(top, "description", (v) => r.text(v, ["description"]))
  const inputItems = r.list(r.need(top, "inputs", [], "the text"), ["inputs"])
  const inputs = inputItems?.map((item, i) => readInput(r, item, ["inputs", i]))
  const stepItems = r.list(r.need(top, "steps", [], "the text"), ["steps"])
  const steps = stepItems?.map((item, i) => readStep(r, item, ["steps", i]))
  const publishedItems = r.list(r.need(top, "published", [], "the text"), ["published"])
  const published = publishedItems?.map((item, i) => {
    const at = ["published", i]
    const fields = r.map(item, at, "a published step", ["step", "zone", "table"])
    if (fields === null) return null
    const step = r.text(r.need(fields, "step", at, "a published step"), [...at, "step"])
    const zone = r.text(r.need(fields, "zone", at, "a published step"), [...at, "zone"])
    const table = r.text(r.need(fields, "table", at, "a published step"), [...at, "table"])
    return step !== null && zone !== null && table !== null ? { step, zone, table } : null
  })
  const outputValue = r.need(top, "output", [], "the text")
  const outputFields = outputValue === undefined ? null : r.map(outputValue, ["output"], "the output", ["zone", "table", "onColumnChange"])
  const output =
    outputFields === null
      ? null
      : {
          zone: r.text(r.need(outputFields, "zone", ["output"], "the output"), ["output", "zone"]),
          table: r.text(r.need(outputFields, "table", ["output"], "the output"), ["output", "table"]),
          onColumnChange: r.oneOf(
            r.need(outputFields, "onColumnChange", ["output"], "the output"),
            ["output", "onColumnChange"],
            COLUMN_CHANGES
          ),
        }
  const materializationValue = r.need(top, "materialization", [], "the text")
  const materialization =
    materializationValue === undefined ? null : readMaterialization(r, materializationValue, ["materialization"])
  const schedule = r.text(r.need(top, "schedule", [], "the text"), ["schedule"])
  const targetLag = "targetLag" in top ? readTargetLag(r, top.targetLag, ["targetLag"]) : null

  if (r.problems.length > 0) return null
  if (name === null || description === null || schedule === null || materialization === null || targetLag === undefined)
    return null
  if (!inputs || !steps || !published || output === null) return null
  if (output.zone === null || output.table === null || output.onColumnChange === null) return null
  if (inputs.some((i) => i === null) || steps.some((s) => s === null) || published.some((p) => p === null)) return null
  return {
    name,
    description: description ?? "",
    inputs: inputs as PipelineInput[],
    steps: steps as PipelineStep[],
    published: published as PublishedStep[],
    output: { zone: output.zone, table: output.table, onColumnChange: output.onColumnChange },
    materialization,
    schedule,
    targetLag,
  }
}
