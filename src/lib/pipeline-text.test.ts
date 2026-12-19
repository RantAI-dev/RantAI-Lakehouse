// BLD-1 part 1, the pipeline as text (plan X1 to X3, X8; task T1): writing
// then reading gives the same values, reading then writing a text this
// module wrote gives the same text, and every problem names its path.
import { describe, expect, it } from "bun:test"
import {
  editTextProblems,
  parsePipelineText,
  pipelineText,
  problemLine,
  sameTargetLag,
  storedPipelineValues,
  type PipelineTextValues,
} from "./pipeline-text"

/** Plan X2's example, as values. */
const X2: PipelineTextValues = {
  name: "sales_by_country",
  description: "Revenue per country, paid orders only.",
  inputs: [
    { name: "orders", zone: "bronze", table: "orders" },
    { name: "customers", zone: "bronze", table: "customers" },
  ],
  steps: [
    {
      name: "paid",
      kind: "filter",
      reads: "orders",
      match: "all",
      conditions: [{ column: "status", operator: "=", value: "paid" }],
    },
    {
      name: "joined",
      kind: "join",
      left: "paid",
      right: "customers",
      joinType: "left",
      on: [{ left: "customer_id", right: "id" }],
      columns: [
        { side: "left", column: "amount" },
        { side: "right", column: "country" },
      ],
    },
    { name: "by_country", kind: "sql", sql: "SELECT country, sum(amount) AS revenue\nFROM joined\nGROUP BY country\n" },
  ],
  published: [{ step: "paid", zone: "silver", table: "sales_by_country_paid" }],
  output: { zone: "silver", table: "sales_by_country", onColumnChange: "add" },
  materialization: {
    kind: "incremental",
    strategy: "partition_replace",
    cursor: "order_date",
    partitionBy: "day",
    lookbackHours: 48,
  },
  schedule: "0 * * * *",
  targetLag: { kind: "lag", minutes: 60 },
}

/** X2's text, comments left out. */
const X2_TEXT = `version: 1
name: sales_by_country
description: Revenue per country, paid orders only.
inputs:
  - name: orders
    zone: bronze
    table: orders
  - name: customers
    zone: bronze
    table: customers
steps:
  - name: paid
    kind: filter
    reads: orders
    match: all
    conditions:
      - column: status
        operator: "="
        value: paid
  - name: joined
    kind: join
    left: paid
    right: customers
    joinType: left
    "on":
      - left: customer_id
        right: id
    columns:
      - side: left
        column: amount
      - side: right
        column: country
  - name: by_country
    kind: sql
    sql: |
      SELECT country, sum(amount) AS revenue
      FROM joined
      GROUP BY country
published:
  - step: paid
    zone: silver
    table: sales_by_country_paid
output:
  zone: silver
  table: sales_by_country
  onColumnChange: add
materialization:
  kind: incremental
  strategy: partition_replace
  cursor: order_date
  partitionBy: day
  lookbackHours: 48
schedule: "0 * * * *"
targetLag:
  minutes: 60
`

/** A pipeline of one input and one operations step, the smallest with a step. */
const ONE_STEP: PipelineTextValues = {
  name: "orders_clean",
  description: "",
  inputs: [{ name: "orders_raw", zone: "bronze", table: "orders_raw" }],
  steps: [{ name: "transformed", kind: "transform", reads: "orders_raw", transforms: ["dedupe(id)"] }],
  published: [],
  output: { zone: "silver", table: "orders_clean", onColumnChange: "add" },
  materialization: { kind: "batch" },
  schedule: "0 * * * *",
  targetLag: null,
}

function values(text: string): PipelineTextValues {
  const result = parsePipelineText(text)
  if (!("values" in result)) throw new Error(`expected values, got ${result.problems.map(problemLine).join("; ")}`)
  return result.values
}

function problems(text: string) {
  const result = parsePipelineText(text)
  if (!("problems" in result)) throw new Error("expected problems, got values")
  return result.problems
}

/** Write, read, write again: the values and the text are both stable. */
function roundTrip(v: PipelineTextValues) {
  const text = pipelineText(v)
  const back = values(text)
  expect(back).toEqual(v)
  expect(pipelineText(back)).toBe(text)
  return text
}

describe("pipelineText", () => {
  it("writes a pipeline of one input and one operations step", () => {
    expect(pipelineText(ONE_STEP)).toBe(`version: 1
name: orders_clean
inputs:
  - name: orders_raw
    zone: bronze
    table: orders_raw
steps:
  - name: transformed
    kind: transform
    reads: orders_raw
    transforms:
      - dedupe(id)
published: []
output:
  zone: silver
  table: orders_clean
  onColumnChange: add
materialization:
  kind: batch
schedule: "0 * * * *"
`)
  })

  it("writes plan X2's example as X2 shows it", () => {
    expect(pipelineText(X2)).toBe(X2_TEXT)
    expect(values(X2_TEXT)).toEqual(X2)
  })

  it("reads back each step kind equal", () => {
    const kinds: PipelineTextValues["steps"] = [
      { name: "t", kind: "transform", reads: "orders", transforms: ["filter(status = 'paid')", "select(id,amount)"] },
      { name: "s", kind: "sql", sql: "SELECT * FROM t" },
      {
        name: "j",
        kind: "join",
        left: "s",
        right: "orders",
        joinType: "full",
        on: [{ left: "id", right: "id" }],
        columns: [
          { side: "left", column: "id" },
          { side: "right", column: "id", name: "orders_id" },
        ],
      },
      {
        name: "a",
        kind: "aggregate",
        reads: "j",
        groupBy: ["id"],
        measures: [
          { function: "count", name: "n" },
          { function: "sum", column: "amount", name: "total" },
        ],
        havingMatch: "any",
        having: [{ column: "total", operator: ">", value: "1000" }],
      },
      { name: "f", kind: "filter", reads: "a", match: "any", conditions: [{ column: "n", operator: ">=", value: "2" }] },
    ]
    for (const step of kinds) roundTrip({ ...ONE_STEP, steps: [step] })
    roundTrip({ ...ONE_STEP, steps: kinds })
  })

  it("reads a SQL step back character for character: lines, quotes, a colon, a hash, a trailing space, no final line break", () => {
    const sql = `SELECT id, 'a: b' AS "label", note -- # not a comment in YAML\n  FROM orders \nWHERE status = '#paid'`
    const text = roundTrip({ ...ONE_STEP, steps: [{ name: "s", kind: "sql", sql }] })
    expect(text).toContain("sql: |-\n")
    expect((values(text).steps[0] as { sql: string }).sql).toBe(sql)
  })

  it("writes a description of several lines as a block and reads it back", () => {
    const text = roundTrip({ ...ONE_STEP, description: "Line one.\nLine two: with a colon.\n" })
    expect(text).toContain("description: |\n  Line one.\n  Line two: with a colon.\n")
  })

  it("writes a pipeline with no step (a plain copy) as steps: []", () => {
    const text = roundTrip({ ...ONE_STEP, steps: [] })
    expect(text).toContain("steps: []\n")
  })

  it("keeps a step of a kind this console does not know as stored", () => {
    const unknown = { name: "x", kind: "pivot", reads: "orders", columns: ["a", "b"], options: { wide: true } }
    roundTrip({ ...ONE_STEP, steps: [unknown] })
  })

  it("writes a step whose fields are not its kind's shape as stored, without failing", () => {
    const malformed = { name: "joined", kind: "join", left: "orders" }
    expect(pipelineText({ ...ONE_STEP, steps: [malformed] })).toContain("  - name: joined\n    kind: join\n    left: orders\n")
  })

  it("round-trips published steps and the column choice", () => {
    for (const onColumnChange of ["fail", "add", "replace"]) {
      roundTrip({
        ...X2,
        published: [
          { step: "paid", zone: "silver", table: "orders_paid" },
          { step: "joined", zone: "serving", table: "orders_joined" },
        ],
        output: { ...X2.output, onColumnChange },
      })
    }
  })

  it("writes a pipeline stored before BLD-17 with published: [] and the choice the API reports (X8)", () => {
    const text = pipelineText({ ...ONE_STEP, output: { ...ONE_STEP.output, onColumnChange: "replace" } })
    expect(text).toContain("published: []\n")
    expect(text).toContain("  onColumnChange: replace\n")
  })

  it("round-trips a batch and each incremental strategy with only their keys", () => {
    expect(roundTrip({ ...ONE_STEP, materialization: { kind: "batch" } })).toContain("materialization:\n  kind: batch\nschedule")
    expect(
      roundTrip({ ...ONE_STEP, materialization: { kind: "incremental", strategy: "append", cursor: "updated_at" } })
    ).toContain("materialization:\n  kind: incremental\n  strategy: append\n  cursor: updated_at\nschedule")
    roundTrip({
      ...ONE_STEP,
      materialization: { kind: "incremental", strategy: "partition_replace", cursor: "day", partitionBy: "month", lookbackHours: 0 },
    })
  })

  it("round-trips a target lag in minutes, downstream, and none", () => {
    expect(roundTrip({ ...ONE_STEP, targetLag: { kind: "lag", minutes: 15 } })).toContain("targetLag:\n  minutes: 15\n")
    expect(roundTrip({ ...ONE_STEP, targetLag: { kind: "downstream" } })).toContain("targetLag:\n  downstream: true\n")
    expect(roundTrip({ ...ONE_STEP, targetLag: null })).not.toContain("targetLag")
  })

  it("is stable both ways: write then read, and read then write", () => {
    roundTrip(X2)
    expect(pipelineText(values(X2_TEXT))).toBe(X2_TEXT)
    // A manual-only schedule is written, quoted, rather than left out.
    expect(roundTrip({ ...ONE_STEP, schedule: "" })).toContain('schedule: ""\n')
  })

  it("quotes a value that would read as a number, so it reads back as text", () => {
    const step = { name: "f", kind: "filter", reads: "orders_raw", conditions: [{ column: "n", operator: "=", value: "100" }] }
    roundTrip({ ...ONE_STEP, steps: [step] })
  })
})

describe("parsePipelineText problems", () => {
  const at = (text: string) => problems(text).map((p) => [p.path, p.message])

  it("refuses text that is not YAML, with the line", () => {
    const [problem] = problems("version: 1\nname: x\ninputs: [\n  - a\n")
    expect(problem.message).toBe("this is not YAML the format can read")
    expect(problem.line).not.toBeNull()
  })

  it("refuses an empty text", () => {
    expect(at("  \n")).toEqual([["", "the text is empty"]])
  })

  it("refuses two documents", () => {
    const [problem] = problems(`${X2_TEXT}---\n${X2_TEXT}`)
    expect(problem.message).toBe("the text holds more than one document (---); keep one")
    expect(problem.line).toBe(X2_TEXT.split("\n").length)
  })

  it("refuses an alias and its anchor, before anything is expanded", () => {
    const text = X2_TEXT.replace("  - name: orders\n", "  - name: &n orders\n").replace("    table: customers\n", "    table: *n\n")
    expect(at(text)).toEqual([
      ["", "an anchor (&) is not allowed; write the value out"],
      ["", "an alias (*) is not allowed; write the value out"],
    ])
  })

  it("refuses a tag", () => {
    expect(at(X2_TEXT.replace("name: sales_by_country", "name: !!str sales_by_country"))).toEqual([["", "a tag (!) is not allowed"]])
  })

  it("refuses version 2", () => {
    expect(at(X2_TEXT.replace("version: 1", "version: 2"))).toEqual([["version", "must be 1; this console reads version 1 only"]])
  })

  it("refuses a text with no inputs, naming the key and its line", () => {
    const text = pipelineText(ONE_STEP).replace("inputs:\n  - name: orders_raw\n    zone: bronze\n    table: orders_raw\n", "")
    const [problem] = problems(text)
    expect([problem.path, problem.message]).toEqual(["inputs", 'the text needs "inputs"'])
  })

  it("refuses steps that are not a list", () => {
    const text = pipelineText({ ...ONE_STEP, steps: [] }).replace("steps: []", "steps: one")
    expect(at(text)).toEqual([["steps", "must be a list"]])
  })

  it("refuses a step with no name", () => {
    const text = pipelineText(ONE_STEP).replace("  - name: transformed\n    kind", "  - kind")
    expect(at(text)).toEqual([["steps[0].name", 'a step needs "name"']])
  })

  it("refuses a SQL step with no sql, on the step's line", () => {
    const written = pipelineText({ ...ONE_STEP, steps: [{ name: "s", kind: "sql", sql: "SELECT 1" }] })
    expect(written).toContain("    sql: |-\n      SELECT 1\n")
    const text = written.replace("    sql: |-\n      SELECT 1\n", "")
    const [problem] = problems(text)
    expect(problemLine(problem)).toBe('line 8: steps[0].sql: a SQL step needs "sql"')
  })

  it("refuses joinType: cross", () => {
    expect(at(X2_TEXT.replace("joinType: left", "joinType: cross"))).toEqual([
      ["steps[1].joinType", "must be one of: inner, left, right, full"],
    ])
  })

  it("refuses onColumnChange: maybe", () => {
    expect(at(X2_TEXT.replace("onColumnChange: add", "onColumnChange: maybe"))).toEqual([
      ["output.onColumnChange", "must be one of: fail, add, replace"],
    ])
  })

  it("refuses a cursor under batch rather than dropping it", () => {
    const text = pipelineText(ONE_STEP).replace("  kind: batch\n", "  kind: batch\n  cursor: updated_at\n")
    expect(at(text)).toEqual([["materialization.cursor", "a full rebuild (kind: batch) does not take this key"]])
  })

  it("refuses an unknown top-level key, on its line", () => {
    const [problem] = problems(`${pipelineText(ONE_STEP)}owner: someone\n`)
    expect([problem.path, problem.message]).toEqual(["owner", "this key is not part of a pipeline text"])
    expect(problem.line).toBe(pipelineText(ONE_STEP).split("\n").length)
  })

  it("refuses an unknown key inside an input", () => {
    const text = X2_TEXT.replace("    table: orders\n", "    table: orders\n    connector: pg\n")
    expect(at(text)).toEqual([["inputs[0].connector", "this key is not part of an input"]])
  })

  it("says to quote a number where text is needed", () => {
    const step = { name: "f", kind: "filter", reads: "orders_raw", conditions: [{ column: "n", operator: "=", value: "100" }] }
    const text = pipelineText({ ...ONE_STEP, steps: [step] }).replace('value: "100"', "value: 100")
    expect(at(text)).toEqual([["steps[0].conditions[0].value", 'must be text; put it in quotes ("100")']])
  })
})

// Plan X4, on Edit: the name is fixed once saved, and the target lag is the
// pipeline page's.
describe("editTextProblems", () => {
  const text = pipelineText(ONE_STEP)

  it("finds nothing when the name and target lag are the stored ones", () => {
    expect(editTextProblems(text, ONE_STEP, { name: "orders_clean", targetLag: null })).toEqual([])
    expect(editTextProblems(text, ONE_STEP, { name: "orders_clean", targetLag: undefined })).toEqual([])
  })

  it("refuses another name, on the name's line", () => {
    expect(editTextProblems(text, ONE_STEP, { name: "other", targetLag: null })).toEqual([
      { path: "name", line: 2, message: "a saved pipeline keeps its name" },
    ])
  })

  it("refuses another target lag, and reads a lag the text cannot hold as none", () => {
    expect(editTextProblems(text, ONE_STEP, { name: "orders_clean", targetLag: { kind: "lag", minutes: 5 } })).toEqual([
      { path: "targetLag", line: null, message: "change the target lag on the pipeline page" },
    ])
    expect(sameTargetLag({ kind: "future-kind" }, null)).toBe(true)
    expect(sameTargetLag({ kind: "lag", minutes: 5 }, { kind: "lag", minutes: 5 })).toBe(true)
    expect(sameTargetLag({ kind: "downstream" }, { kind: "lag", minutes: 5 })).toBe(false)
  })
})

// Plan X6: the read view's text of a stored pipeline.
describe("storedPipelineValues", () => {
  const def = {
    inputs: ONE_STEP.inputs,
    steps: ONE_STEP.steps,
    sourceZone: "bronze",
    sourceTable: "orders_raw",
    incrementalColumn: "updated_at",
    transforms: [],
    fbicEnabled: false,
    targetZone: "silver",
    targetTable: "orders_clean",
    connectorId: null,
  }
  const pipeline = { name: "orders_clean", description: null, kind: "batch", schedule: "0 * * * *", targetLag: null }

  it("reads a pipeline stored before BLD-17 as no published step and replace (X8)", () => {
    expect(storedPipelineValues(pipeline, def)).toEqual({
      ...ONE_STEP,
      output: { ...ONE_STEP.output, onColumnChange: "replace" },
    })
  })

  it("reads a legacy target and input gold zone as serving (BLD-33)", () => {
    const legacy = storedPipelineValues(pipeline, {
      ...def,
      inputs: [{ name: "orders", zone: "gold", table: "orders_clean" }],
      targetZone: "gold",
    })
    expect(legacy.inputs).toEqual([{ name: "orders", zone: "serving", table: "orders_clean" }])
    expect(legacy.output.zone).toBe("serving")
  })

  it("reads an incremental pipeline's stored strategy and the keys it takes", () => {
    expect(storedPipelineValues({ ...pipeline, kind: "incremental" }, def).materialization).toEqual({
      kind: "incremental",
      strategy: "append",
      cursor: "updated_at",
    })
    expect(
      storedPipelineValues(
        { ...pipeline, kind: "incremental" },
        { ...def, incrementalStrategy: "partition_replace", partitionGranularity: "month", lookbackHours: 6 }
      ).materialization
    ).toEqual({ kind: "incremental", strategy: "partition_replace", cursor: "updated_at", partitionBy: "month", lookbackHours: 6 })
  })
})
