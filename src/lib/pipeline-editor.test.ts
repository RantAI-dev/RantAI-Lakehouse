// BLD-1 part 1 S3-T2: the editor's state and rules, without React. The
// limits and the name rule mirror `pipeline_compile.rs`; the error paths
// are its `DefinitionError::path` (D7).
import { describe, expect, it } from "bun:test"
import type { AuthoredDefinition } from "@/services/contracts/pipelines"
import {
  MAX_INPUTS,
  MAX_PUBLISHED,
  MAX_SQL_CHARS,
  MAX_STEPS,
  READS_AS_YOU_NOTICE,
  TEXT_PENDING_BLOCKER,
  addInput,
  addStep,
  canAddInput,
  canAddStep,
  blockingRulesFor,
  canPublish,
  columnsRead,
  definitionBody,
  definitionChanged,
  displayErrorMessage,
  droppedPublished,
  editorProblems,
  editorStateFrom,
  effectiveInputs,
  errorItemId,
  errorTarget,
  formColumns,
  formatColumnType,
  hasProblems,
  initialColumnChange,
  isUsableName,
  MAX_NAME_CHARS,
  joinOutputColumns,
  knownStep,
  measureName,
  moveStep,
  nameProblem,
  noStepLine,
  outputSourceLine,
  previewAsRecords,
  previewBody,
  previewKey,
  previewRequest,
  publishStep,
  publishedEntry,
  readableNames,
  readsAsYouAfterSave,
  removeItem,
  saveBlockers,
  renameItem,
  setInputTable,
  sqlStepReads,
  sqlStepHint,
  stepCompletion,
  suggestInputName,
  suggestPublishedName,
  switchToSql,
  unpublishStep,
  updateInput,
  updatePublished,
  updateStep,
  writtenTables,
  type EditorState,
  type OutputSettings,
} from "./pipeline-editor"

/** The pipeline of plan D1: two inputs, a form step and a SQL step. */
const STORED: Pick<AuthoredDefinition, "inputs" | "steps"> = {
  inputs: [
    { name: "orders", zone: "bronze", table: "orders" },
    { name: "customers", zone: "bronze", table: "customers" },
  ],
  steps: [
    { name: "paid", kind: "transform", reads: "orders", transforms: ["filter(status = 'paid')"] },
    {
      name: "by_country",
      kind: "sql",
      sql: "SELECT c.country, sum(p.amount) AS revenue FROM paid AS p LEFT JOIN customers AS c ON p.customer_id = c.id GROUP BY c.country",
    },
  ],
}

const OUTPUT: OutputSettings = { targetZone: "silver", targetTable: "sales_by_country", plainCopy: false, hasConnector: false }

function stored(): EditorState {
  return editorStateFrom(STORED)
}

describe("editorStateFrom", () => {
  it("gives a new pipeline one Bronze input with nothing chosen and no steps", () => {
    expect(editorStateFrom(null)).toEqual({
      inputs: [{ id: "input-1", name: "", zone: "bronze", table: "" }],
      steps: [],
      published: [],
      seq: 1,
    })
  })

  it("reads a stored definition as its inputs and steps, each with its own id", () => {
    const state = stored()
    expect(state.inputs.map((input) => [input.id, input.name])).toEqual([
      ["input-1", "orders"],
      ["input-2", "customers"],
    ])
    expect(state.steps.map((step) => [step.id, step.kind, step.name])).toEqual([
      ["step-3", "transform", "paid"],
      ["step-4", "sql", "by_country"],
    ])
  })

  it("opens a pipeline made before this change as one input and one form step (BLD-1-AC9)", () => {
    // What the API returns for such a pipeline after migration 0140 (D3).
    const state = editorStateFrom({
      inputs: [{ name: "orders_raw", zone: "bronze", table: "orders_raw" }],
      steps: [{ name: "transformed", kind: "transform", reads: "orders_raw", transforms: ["dedupe(id)"] }],
    })
    expect(state.inputs).toHaveLength(1)
    expect(state.steps).toEqual([
      { id: "step-2", kind: "transform", name: "transformed", reads: { id: "input-1" }, transforms: ["dedupe(id)"] },
    ])
  })
})

describe("names (D2, D6a)", () => {
  it("accepts what Ident accepts, up to 48 characters, and not a leading __", () => {
    expect(isUsableName("orders_2026")).toBe(true)
    expect(isUsableName("_private")).toBe(true)
    expect(isUsableName("__hidden")).toBe(false)
    expect(isUsableName("2026_orders")).toBe(false)
    expect(isUsableName("order-lines")).toBe(false)
    expect(isUsableName("a".repeat(48))).toBe(true)
    expect(isUsableName("a".repeat(49))).toBe(false)
  })

  it("says why a name is refused, and refuses a name another item has in any case", () => {
    expect(nameProblem("", [])).toBe("Give it a name.")
    expect(nameProblem("__x", [])).toBe("A name cannot start with two underscores.")
    expect(nameProblem("a b", [])).toMatch(/letters, digits and underscores/)
    expect(nameProblem("a".repeat(49), [])).toMatch(/at most 48/)
    expect(nameProblem("Orders", ["orders"])).toBe("Another input or step already has this name.")
    expect(nameProblem("orders", ["customers"])).toBeNull()
  })

  it("names an input after its table, or input_1 when the table's name is not usable (D3)", () => {
    expect(suggestInputName("orders", [])).toBe("orders")
    expect(suggestInputName("orders", ["ORDERS"])).toBe("orders_2")
    expect(suggestInputName("2026-orders", [])).toBe("input_1")
    expect(suggestInputName("2026-orders", ["input_1"])).toBe("input_2")
  })

  it("lets a step read every input and only the steps before it, by their exact names", () => {
    const state = stored()
    expect(readableNames(state, 0)).toEqual(["orders", "customers"])
    expect(readableNames(state, 1)).toEqual(["orders", "customers", "paid"])
  })
})

describe("adding, removing, renaming and reordering", () => {
  it("adds inputs up to five, and does not offer a sixth", () => {
    let state = editorStateFrom(null)
    for (let n = 1; n < MAX_INPUTS; n += 1) state = addInput(state).state
    expect(state.inputs).toHaveLength(MAX_INPUTS)
    expect(canAddInput(state, false)).toBe(false)
    const sixth = addInput(state)
    expect(sixth.id).toBeNull()
    expect(sixth.state).toBe(state)
  })

  it("offers one input only when a connector feeds the pipeline (D12)", () => {
    const state = editorStateFrom(null)
    expect(canAddInput(state, true)).toBe(false)
    expect(addInput(state, true).id).toBeNull()
  })

  it("adds steps up to twenty, and does not offer a twenty-first", () => {
    let state = stored()
    while (canAddStep(state)) state = addStep(state, "sql").state
    expect(state.steps).toHaveLength(MAX_STEPS)
    expect(addStep(state, "transform").id).toBeNull()
  })

  it("starts a new step from what was last before it", () => {
    const sql = addStep(stored(), "sql")
    expect(sql.state.steps[2]).toEqual({ id: String(sql.id), kind: "sql", name: "step_3", sql: "SELECT *\nFROM by_country" })
    const form = addStep(editorStateFrom({ inputs: STORED.inputs, steps: [] }), "transform")
    expect(form.state.steps[0]).toEqual({ id: String(form.id), kind: "transform", name: "step_1", reads: { id: "input-2" }, transforms: [] })
  })

  it("never gives a new item the id of one that was removed", () => {
    const state = stored()
    const removed = removeItem(state, "step-4")
    const added = addStep(removed, "sql")
    expect(added.id).not.toBe("step-4")
    expect(added.id).toBe("step-5")
  })

  it("renames an item, and a form step that read the old name reads the new one", () => {
    const state = renameItem(stored(), "input-1", "all_orders")
    expect(state.inputs[0].name).toBe("all_orders")
    expect(definitionBody(state.inputs, state.steps).steps[0]).toMatchObject({ reads: "all_orders" })
    // The SQL step's text is the user's: it is not rewritten.
    expect(state.steps[1]).toMatchObject({ sql: STORED.steps[1].kind === "sql" ? STORED.steps[1].sql : "" })
  })

  // BLD-1 part 1 S3 review R1-B2: a rename typed one character at a time
  // passes through the empty name; the reader followed the text before and
  // was left reading "" from then on.
  it("keeps a form step reading its input through a rename typed through the empty name", () => {
    let state = stored()
    for (const typed of ["order", "ord", "o", "", "s", "sa", "sales"]) state = renameItem(state, "input-1", typed)
    expect(state.steps[0]).toMatchObject({ reads: { id: "input-1" } })
    expect(definitionBody(state.inputs, state.steps).steps[0]).toMatchObject({ reads: "sales" })
    expect(editorProblems(state, OUTPUT).items["step-3"]).toBeUndefined()
  })

  it("says so when a reorder puts a form step before the step it reads", () => {
    const base = addStep(stored(), "transform")
    const readsByCountry = base.state
    expect(readsByCountry.steps[2]).toMatchObject({ reads: { id: "step-4" } })
    const moved = moveStep(readsByCountry, String(base.id), -1)
    expect(editorProblems(moved, OUTPUT).items[String(base.id)]?.message).toBe(
      "This step reads a step that comes after it; reorder the steps."
    )
  })

  it("writes a stored reads that names no item back as it was, and flags it", () => {
    const state = editorStateFrom({
      inputs: [{ name: "orders", zone: "bronze", table: "orders" }],
      steps: [{ name: "s", kind: "transform", reads: "gone", transforms: ["dedupe(id)"] }],
    })
    expect(state.steps[0]).toMatchObject({ reads: { name: "gone" } })
    expect(definitionBody(state.inputs, state.steps).steps[0]).toMatchObject({ reads: "gone" })
    expect(editorProblems(state, OUTPUT).items["step-2"]?.message).toBe("Choose an input or an earlier step for this step to read.")
  })

  it("moves a step up and down, and does nothing past either end", () => {
    const state = stored()
    expect(moveStep(state, "step-4", -1).steps.map((step) => step.name)).toEqual(["by_country", "paid"])
    expect(moveStep(state, "step-3", 1).steps.map((step) => step.name)).toEqual(["by_country", "paid"])
    expect(moveStep(state, "step-3", -1)).toBe(state)
    expect(moveStep(state, "step-4", 1)).toBe(state)
  })

  it("names an input after its table while the name is still the suggested one, and keeps a typed name", () => {
    let state = editorStateFrom(null)
    state = setInputTable(state, "input-1", "o")
    state = setInputTable(state, "input-1", "orders")
    expect(state.inputs[0]).toMatchObject({ name: "orders", table: "orders" })
    state = renameItem(state, "input-1", "src")
    state = setInputTable(state, "input-1", "orders_v2")
    expect(state.inputs[0]).toMatchObject({ name: "src", table: "orders_v2" })
  })
})

describe("the connector's input (BLD-7 decision 5)", () => {
  it("fixes the first input to Bronze and to one of the connector's tables", () => {
    const inputs = [{ id: "input-1", name: "orders", zone: "silver", table: "orders" }]
    expect(effectiveInputs(inputs, ["orders", "customers"])[0]).toMatchObject({ zone: "bronze", table: "orders" })
    expect(effectiveInputs(inputs, ["customers"])[0]).toMatchObject({ zone: "bronze", table: "" })
    expect(effectiveInputs(inputs, null)[0]).toMatchObject({ zone: "silver", table: "orders" })
  })
})

describe("editorProblems", () => {
  it("finds nothing wrong with the plan's own pipeline", () => {
    const problems = editorProblems(stored(), OUTPUT)
    expect(problems).toEqual({ items: {}, output: null })
    expect(hasProblems(problems)).toBe(false)
  })

  it("puts each problem on the item it is about", () => {
    let state = stored()
    state = renameItem(state, "input-2", "Orders")
    state = updateStep(state, "step-3", { reads: { id: "step-4" } })
    state = updateStep(state, "step-4", { sql: "   " })
    const problems = editorProblems(state, OUTPUT)
    expect(problems.items["input-2"]?.message).toBe("Another input or step already has this name.")
    // A step after it is not readable: reads names an input or an EARLIER step.
    expect(problems.items["step-3"]?.message).toBe("This step reads a step that comes after it; reorder the steps.")
    expect(problems.items["step-4"]?.message).toBe("Write the step's SELECT.")
  })

  it("refuses a SQL step over 20,000 characters (decision 16)", () => {
    const state = updateStep(stored(), "step-4", { sql: `SELECT 1 ${"-".repeat(MAX_SQL_CHARS)}` })
    expect(editorProblems(state, OUTPUT).items["step-4"]?.message).toBe("A SQL step is at most 20,000 characters.")
  })

  it("refuses a form step with no operation, so a copy is never made by accident (BLD-10 D2)", () => {
    const state = updateStep(stored(), "step-3", { transforms: [] })
    expect(editorProblems(state, OUTPUT).items["step-3"]?.message).toBe("Add an operation, or remove this step.")
  })

  it("asks for a step, or the plain copy chosen on purpose, when there is no step", () => {
    const one = editorStateFrom({ inputs: [STORED.inputs[0]], steps: [] })
    expect(editorProblems(one, OUTPUT).output?.message).toBe("Add a step, or choose to copy the input as it is.")
    expect(editorProblems(one, { ...OUTPUT, plainCopy: true }).output).toBeNull()
    const two = editorStateFrom({ inputs: STORED.inputs, steps: [] })
    expect(editorProblems(two, { ...OUTPUT, plainCopy: true }).output?.message).toBe("With more than one input, add a step that reads them.")
  })

  it("refuses an output that is one of the inputs, and a second input beside a connector", () => {
    expect(editorProblems(stored(), { ...OUTPUT, targetZone: "bronze", targetTable: "orders" }).output?.message).toBe(
      "The output cannot be one of the inputs."
    )
    expect(editorProblems(stored(), { ...OUTPUT, hasConnector: true }).items["input-2"]?.message).toMatch(/connector reads one input/)
  })
})

describe("what is sent", () => {
  it("sends inputs and steps in D1's shape, names trimmed and SQL as written", () => {
    let state = renameItem(stored(), "input-2", " customers ")
    state = updateStep(state, "step-4", { sql: "SELECT 1 -- note\n" })
    expect(definitionBody(state.inputs, state.steps)).toEqual({
      inputs: [
        { name: "orders", zone: "bronze", table: "orders" },
        { name: "customers", zone: "bronze", table: "customers" },
      ],
      steps: [
        { name: "paid", kind: "transform", reads: "orders", transforms: ["filter(status = 'paid')"] },
        { name: "by_country", kind: "sql", sql: "SELECT 1 -- note\n" },
      ],
    })
  })

  it("tells a change to the inputs or steps from no change", () => {
    const state = stored()
    expect(definitionChanged(state.inputs, state.steps, STORED)).toBe(false)
    const edited = updateStep(state, "step-4", { sql: "SELECT * FROM paid" })
    expect(definitionChanged(edited.inputs, edited.steps, STORED)).toBe(true)
    const moved = moveStep(state, "step-4", -1)
    expect(definitionChanged(moved.inputs, moved.steps, STORED)).toBe(true)
  })

  it("says the pipeline will read as you only when the definition changed and it reads as someone else (D17a)", () => {
    expect(readsAsYouAfterSave("u-author", "u-me", true)).toBe(true)
    expect(readsAsYouAfterSave("u-author", "u-me", false)).toBe(false)
    expect(readsAsYouAfterSave("u-me", "u-me", true)).toBe(false)
    // No author yet: saving as a user makes it read as them (D10).
    expect(readsAsYouAfterSave(undefined, "u-me", true)).toBe(true)
    expect(READS_AS_YOU_NOTICE).toBe("This pipeline will read as you from now on.")
  })
})

describe("the preview (D16)", () => {
  it("previews an input alone, and a step with every input and the steps up to it", () => {
    const state = stored()
    expect(previewBody(state.inputs, state.steps, { kind: "input", id: "input-2" })).toEqual({
      inputs: [{ name: "customers", zone: "bronze", table: "customers" }],
      steps: [],
      upTo: "customers",
    })
    const paid = previewBody(state.inputs, state.steps, { kind: "step", id: "step-3" })
    expect(paid?.upTo).toBe("paid")
    expect(paid?.inputs).toHaveLength(2)
    expect(paid?.steps.map((step) => step.name)).toEqual(["paid"])
  })

  it("previews the output as the last step, or the one input when there is no step", () => {
    const state = stored()
    expect(previewBody(state.inputs, state.steps, { kind: "output" })?.upTo).toBe("by_country")
    const copy = editorStateFrom({ inputs: [STORED.inputs[0]], steps: [] })
    expect(previewBody(copy.inputs, copy.steps, { kind: "output" })?.upTo).toBe("orders")
  })

  it("has nothing to preview for an item with no name", () => {
    const state = editorStateFrom(null)
    expect(previewBody(state.inputs, state.steps, { kind: "input", id: "input-1" })).toBeNull()
  })

  it("keys a preview by what it was made from, so an edit makes it stale", () => {
    const state = stored()
    const before = previewBody(state.inputs, state.steps, { kind: "step", id: "step-4" })
    const edited = updateStep(state, "step-4", { sql: "SELECT country FROM paid" })
    const after = previewBody(edited.inputs, edited.steps, { kind: "step", id: "step-4" })
    expect(before && after && previewKey(before) !== previewKey(after)).toBe(true)
    // A later step's edit does not touch an earlier step's preview.
    const earlier = previewBody(edited.inputs, edited.steps, { kind: "step", id: "step-3" })
    const earlierBefore = previewBody(state.inputs, state.steps, { kind: "step", id: "step-3" })
    expect(earlier && earlierBefore && previewKey(earlier) === previewKey(earlierBefore)).toBe(true)
  })

  it("turns the API's rows of arrays into records keyed by column and normalizes column types (BLD-27, LH-BLD-1-03)", () => {
    const records = previewAsRecords({
      columns: [
        { name: "id", type: "Int64" },
        { name: "name", type: "Nullable(String)" },
        { name: "amount", type: "long" },
      ],
      rows: [[1, "a", 10], [2, null, 20]],
      truncated: false,
    })
    expect(records.columns).toEqual([
      { name: "id", type: "Int64" },
      { name: "name", type: "String" },
      { name: "amount", type: "Int64" },
    ])
    expect(records.rows).toEqual([
      { id: 1, name: "a", amount: 10 },
      { id: 2, name: null, amount: 20 },
    ])
  })

  it("formats Iceberg and ClickHouse column types consistently via formatColumnType (BLD-27, LH-BLD-1-03)", () => {
    expect(formatColumnType("long")).toBe("Int64")
    expect(formatColumnType("int")).toBe("Int32")
    expect(formatColumnType("string")).toBe("String")
    expect(formatColumnType("double")).toBe("Float64")
    expect(formatColumnType("float")).toBe("Float32")
    expect(formatColumnType("boolean")).toBe("Bool")
    expect(formatColumnType("timestamp")).toBe("DateTime")
    expect(formatColumnType("DateTime64(6, 'UTC')")).toBe("DateTime")
    expect(formatColumnType("Nullable(DateTime64(6, 'UTC'))")).toBe("DateTime")
    expect(formatColumnType("DateTime('Asia/Jakarta')")).toBe("DateTime")
    expect(formatColumnType("decimal(10, 2)")).toBe("Decimal(10, 2)")
    expect(formatColumnType("Nullable(Int64)")).toBe("Int64")
    expect(formatColumnType("LowCardinality(Nullable(String))")).toBe("String")
    expect(formatColumnType("UInt64")).toBe("UInt64")
  })
})

describe("errors that name an item (D7)", () => {
  it("reads inputs[i], steps[i] and steps[i].transforms[j]", () => {
    expect(errorTarget("inputs[0]: you may not read this table")).toEqual({ kind: "input", index: 0 })
    expect(errorTarget("steps[1]: this step reads a table that is not an input; add it under Inputs")).toEqual({
      kind: "step",
      index: 1,
      transform: null,
      field: null,
      row: null,
    })
    expect(errorTarget("steps[0].transforms[2]: this transform is not in the supported grammar")).toEqual({
      kind: "step",
      index: 0,
      transform: 2,
      field: "transforms",
      row: 2,
    })
    expect(errorTarget("database error")).toBeNull()
  })

  it("finds the item a refusal names through what was sent, and nothing for an index that is not there", () => {
    const sent = { inputIds: ["input-1", "input-2"], stepIds: ["step-3", "step-4"] }
    expect(errorItemId(sent, errorTarget("steps[1]: refused"))).toBe("step-4")
    expect(errorItemId(sent, errorTarget("inputs[1]: refused"))).toBe("input-2")
    expect(errorItemId(sent, errorTarget("steps[9]: refused"))).toBeNull()
    expect(errorItemId(sent, null)).toBeNull()
  })

  // BLD-1 part 1 S3 review R1-S5: a preview sends a part of the definition,
  // so its `inputs[0]` is the editor's item at that place in the body.
  it("puts a preview's refusal on the item of the body it names", () => {
    const state = stored()
    const request = previewRequest(state.inputs, state.steps, { kind: "input", id: "input-2" })
    if (!("body" in request)) throw new Error("expected a body")
    expect(errorItemId(request, errorTarget("inputs[0]: refused"))).toBe("input-2")
  })

  it("renders 1-based human labels without double-prefixing (BLD-34)", () => {
    expect(displayErrorMessage("inputs[0]: a zone and a table must be plain names")).toBe(
      "Input 1: a zone and a table must be plain names"
    )
    expect(displayErrorMessage("inputs[1]: you may not read this table")).toBe(
      "Input 2: you may not read this table"
    )
    expect(displayErrorMessage("steps[0]: this step reads a table that is not an input")).toBe(
      "Step 1: this step reads a table that is not an input"
    )
    expect(displayErrorMessage("steps[1].joinType: a join is inner, left, right or full")).toBe(
      "Step 2: a join is inner, left, right or full"
    )
    expect(displayErrorMessage("steps[0].transforms[1]: this transform is not in the supported grammar")).toBe(
      "Step 1: this transform is not in the supported grammar"
    )
    expect(displayErrorMessage("this transform is not in the supported grammar")).toBe(
      "this transform is not in the supported grammar"
    )
    expect(displayErrorMessage("Step 1: already a label")).toBe("Step 1: already a label")
  })
})

describe("previewRequest (R1-S5, R1-S7)", () => {
  it("leaves an input with no table out of a step's preview, and maps the rest", () => {
    const state = updateInput(stored(), "input-1", { table: "" })
    const request = previewRequest(state.inputs, state.steps, { kind: "step", id: "step-4" })
    if (!("body" in request)) throw new Error("expected a body")
    expect(request.body.inputs.map((input) => input.name)).toEqual(["customers"])
    expect(request.inputIds).toEqual(["input-2"])
    expect(request.stepIds).toEqual(["step-3", "step-4"])
    // The form step still names what it reads.
    expect(request.body.steps[0]).toMatchObject({ reads: "orders" })
  })

  it("says why there is no preview, for the item it is about", () => {
    const fresh = editorStateFrom(null)
    expect(previewRequest(fresh.inputs, fresh.steps, { kind: "input", id: "input-1" })).toEqual({
      reason: "Give this input a name first; the preview runs it by its name.",
    })
    const named = renameItem(fresh, "input-1", "orders")
    expect(previewRequest(named.inputs, named.steps, { kind: "input", id: "input-1" })).toEqual({
      reason: "Choose this input's table first.",
    })
    const two = editorStateFrom({ inputs: STORED.inputs, steps: [] })
    expect(previewRequest(two.inputs, two.steps, { kind: "output" })).toEqual({
      reason: "Add a step first: with several inputs, the output is what a step returns.",
    })
  })
})

describe("columns and completion", () => {
  const columns = { "input-1": [{ name: "id", type: "Int64" }, { name: "status", type: "String" }], "input-2": null }

  it("offers a form step the columns of the input it reads, or of the step it reads once previewed", () => {
    const state = stored()
    const paid = state.steps[0]
    if (paid.kind !== "transform") throw new Error("fixture")
    expect(columnsRead(paid, columns, {})).toEqual(["id", "status"])
    expect(columnsRead({ ...paid, reads: { id: "input-2" } }, columns, {})).toBeNull()
    expect(columnsRead({ ...paid, reads: { id: "step-9" } }, columns, { "step-9": [{ name: "n", type: "UInt8" }] })).toEqual(["n"])
    expect(columnsRead({ ...paid, reads: { name: "gone" } }, columns, {})).toBeNull()
  })

  it("completes a SQL step with the inputs and the earlier steps, and the inputs' columns", () => {
    const { tables, columns: cache } = stepCompletion(stored(), 1, columns)
    expect(tables.map((table) => table.reference)).toEqual(["orders", "customers", "paid"])
    expect(cache.orders).toEqual({
      status: "ready",
      columns: [
        { name: "id", dataType: "Int64" },
        { name: "status", dataType: "String" },
      ],
    })
    // No entry for columns not known: no "loading" note that never ends.
    expect(cache.customers).toBeUndefined()
    // The first step reads no step.
    expect(stepCompletion(stored(), 0, columns).tables.map((table) => table.reference)).toEqual(["orders", "customers"])
  })
})

describe("sqlStepReads (the pipeline page's edges)", () => {
  const names = ["orders", "customers", "paid"]

  it("reads the names after FROM and JOIN, as written, once each", () => {
    expect(
      sqlStepReads("SELECT * FROM paid AS p LEFT JOIN customers c ON p.customer_id = c.id JOIN paid q ON 1=1", names)
    ).toEqual(["paid", "customers"])
    expect(sqlStepReads("SELECT * FROM `orders`", names)).toEqual(["orders"])
  })

  it("does not take a name in a string, a comment, another case, or a qualified name", () => {
    expect(sqlStepReads("SELECT 'FROM orders' AS t -- FROM customers\nFROM paid", names)).toEqual(["paid"])
    expect(sqlStepReads("SELECT * FROM ORDERS", names)).toEqual([])
    expect(sqlStepReads("SELECT * FROM bronze.orders", names)).toEqual([])
  })
})

describe("the lines said for a pipeline with no step (R1-B3, R1-S7)", () => {
  it("says the output is a copy only for one input with the copy chosen", () => {
    expect(noStepLine(1, true)).toBe("No steps: the output is a copy of the input.")
    expect(noStepLine(1, false)).toBe("No steps yet.")
    expect(noStepLine(2, true)).toBe("No steps yet: with several inputs, add one that reads them.")
  })

  it("says what the output is written from", () => {
    expect(outputSourceLine(stored(), false)).toBe("Written from the last step, by_country.")
    const one = editorStateFrom({ inputs: [STORED.inputs[0]], steps: [] })
    expect(outputSourceLine(one, true)).toBe("A copy of orders, unchanged.")
    expect(outputSourceLine(one, false)).toBe("No step yet: add one, or choose to copy the input as it is.")
    const two = editorStateFrom({ inputs: STORED.inputs, steps: [] })
    expect(outputSourceLine(two, true)).toBe("No step yet: with several inputs, the output is what a step returns.")
  })
})

// BLD-1 part 1 S3 review R1-S2: part 2 adds step kinds; a kind this console
// does not know is kept exactly as stored.
describe("a step of a kind this console does not know", () => {
  const join = { name: "joined", kind: "join", left: "orders", right: "customers", on: [["id", "id"]] }

  it("is told apart by its fields, not its kind alone", () => {
    expect(knownStep(join)).toBeNull()
    expect(knownStep({ name: "x", kind: "sql" })).toBeNull()
    expect(knownStep({ name: "x", kind: "sql", sql: "SELECT 1" })).toEqual({ name: "x", kind: "sql", sql: "SELECT 1" })
  })

  it("is sent back exactly as stored, cannot be renamed, and is readable by later steps", () => {
    const state = editorStateFrom({ inputs: STORED.inputs, steps: [join, STORED.steps[1]] })
    expect(state.steps[0]).toEqual({ id: "step-3", kind: "unknown", name: "joined", stored: join })
    expect(renameItem(state, "step-3", "other").steps[0]).toBe(state.steps[0])
    expect(definitionBody(state.inputs, state.steps).steps[0]).toBe(join)
    expect(readableNames(state, 1)).toContain("joined")
    expect(editorProblems(state, OUTPUT).items["step-3"]).toBeUndefined()
  })
})

// BLD-1 part 1 S3 review R1-S1 and R1-S8.
describe("what a SQL step names in a table position", () => {
  it("does not take a FROM inside a function call", () => {
    expect(sqlStepReads("SELECT EXTRACT(YEAR FROM paid) FROM orders", ["orders", "paid"])).toEqual(["orders"])
    expect(sqlStepReads("SELECT * FROM (SELECT * FROM paid) AS p", ["paid"])).toEqual(["paid"])
  })

  it("hints at a name that is not an input, an earlier step or a WITH name of its own", () => {
    const readable = ["orders", "paid"]
    expect(sqlStepHint("SELECT * FROM paid JOIN orders ON 1=1", readable)).toBeNull()
    expect(sqlStepHint("WITH t AS (SELECT * FROM paid) SELECT * FROM t", readable)).toBeNull()
    expect(sqlStepHint("SELECT TRIM(BOTH ' ' FROM name) FROM orders", readable)).toBeNull()
    expect(sqlStepHint("SELECT * FROM orders_v2", readable)).toBe(
      "This step reads orders_v2, which is not an input or an earlier step."
    )
    expect(sqlStepHint("SELECT * FROM silver.orders", readable)).toMatch(/^This step reads silver\.orders; a step reads an input by its name/)
  })

  it("keeps an input's name when its table changes and a SQL step names it", () => {
    let state = editorStateFrom({
      inputs: [{ name: "orders", zone: "bronze", table: "orders" }],
      steps: [{ name: "s", kind: "sql", sql: "SELECT * FROM orders" }],
    })
    state = setInputTable(state, "input-1", "orders_v2")
    expect(state.inputs[0]).toMatchObject({ name: "orders", table: "orders_v2" })
    // With no step naming it, the name still follows the table.
    let free = editorStateFrom({ inputs: [{ name: "orders", zone: "bronze", table: "orders" }], steps: [] })
    free = setInputTable(free, "input-1", "orders_v2")
    expect(free.inputs[0]).toMatchObject({ name: "orders_v2" })
  })
})

// BLD-1 part 1 S3 review R1-S3.
describe("saveBlockers", () => {
  it("says each reason Save is disabled, in the page's order, with where to go", () => {
    let state = updateStep(stored(), "step-3", { transforms: [] })
    state = renameItem(state, "input-2", "")
    const problems = editorProblems(state, { ...OUTPUT, targetTable: "" })
    expect(saveBlockers(state, problems, { name: "", scheduleOk: false })).toEqual([
      { text: "Give the pipeline a name.", target: { kind: "name" } },
      { text: "Input 2: Give it a name.", target: { kind: "input", id: "input-2" } },
      { text: "Step paid: Add an operation, or remove this step.", target: { kind: "step", id: "step-3" } },
      { text: "Output: Choose the output's table.", target: { kind: "output" } },
      { text: "Schedule: choose one the orchestrator can run, or On demand only.", target: { kind: "schedule" } },
    ])
  })

  it("is empty when the page can save", () => {
    expect(saveBlockers(stored(), editorProblems(stored(), OUTPUT), { name: "x", scheduleOk: true })).toEqual([])
  })
})

// ── BLD-16 (BLD-1 part 2) / J9: the form kinds in the editor ────────────

/** The plan's J2 example: all three new kinds, one after the other. */
const FORM_STORED: Pick<AuthoredDefinition, "inputs" | "steps"> = {
  inputs: [
    { name: "orders", zone: "silver", table: "orders" },
    { name: "customers", zone: "silver", table: "customers" },
  ],
  steps: [
    {
      name: "joined",
      kind: "join",
      left: "orders",
      right: "customers",
      joinType: "left",
      on: [{ left: "customer_id", right: "id" }],
      columns: [
        { side: "left", column: "order_id" },
        { side: "left", column: "amount" },
        { side: "right", column: "country" },
        { side: "right", column: "id", name: "customer_ref" },
      ],
    },
    {
      name: "by_country",
      kind: "aggregate",
      reads: "joined",
      groupBy: ["country"],
      measures: [
        { function: "sum", column: "amount", name: "revenue" },
        { function: "count", name: "order_count" },
      ],
      havingMatch: "all",
      having: [{ column: "revenue", operator: ">", value: "1000" }],
    },
    {
      name: "big_or_local",
      kind: "filter",
      reads: "by_country",
      match: "any",
      conditions: [
        { column: "revenue", operator: ">=", value: "5000" },
        { column: "country", operator: "=", value: "ID" },
      ],
    },
  ],
}

describe("the form kinds (BLD-16, J1, J2)", () => {
  it("opens a stored join, aggregate and filter as those kinds and sends them back equal", () => {
    const state = editorStateFrom(FORM_STORED)
    expect(state.steps[0]).toMatchObject({ kind: "join", left: { id: "input-1" }, right: { id: "input-2" }, joinType: "left" })
    expect(state.steps[1]).toMatchObject({ kind: "aggregate", reads: { id: "step-3" } })
    expect(state.steps[2]).toMatchObject({ kind: "filter", reads: { id: "step-4" } })
    // The API's JSON, byte for byte: an unnamed output column and a count
    // measure's absent column carry no key, exactly as stored (J2).
    expect(definitionBody(state.inputs, state.steps).steps).toEqual(FORM_STORED.steps)
  })

  it("keeps a stored join whose `on` is not a list as unknown, and sends it back as stored", () => {
    const broken = {
      inputs: FORM_STORED.inputs,
      steps: [
        {
          name: "joined",
          kind: "join",
          left: "orders",
          right: "customers",
          joinType: "left",
          on: "customer_id",
          columns: [{ side: "left", column: "order_id" }],
        },
      ],
    }
    const state = editorStateFrom(broken)
    expect(state.steps[0]).toMatchObject({ kind: "unknown", name: "joined" })
    expect(definitionBody(state.inputs, state.steps).steps).toEqual(broken.steps)
  })

  it("keeps a join reading its input through a rename, and follows the item by id", () => {
    let state = editorStateFrom(FORM_STORED)
    for (const typed of ["customer", "custom", "c", "", "clients"]) state = renameItem(state, "input-2", typed)
    expect(state.steps[0]).toMatchObject({ kind: "join", right: { id: "input-2" } })
    expect(definitionBody(state.inputs, state.steps).steps[0]).toMatchObject({ right: "clients" })
  })

  it("says to choose an input when a join's side reads an item that was removed", () => {
    const state = removeItem(editorStateFrom(FORM_STORED), "input-1")
    const problems = editorProblems(state, OUTPUT)
    expect(problems.items["step-3"]).toMatchObject({
      message: "Choose an input or an earlier step for the left side to read.",
      field: "left",
    })
  })

  it("puts each form kind's own problem on its item", () => {
    // The three steps, emptied: a join with no pair, an aggregate with
    // neither group-by nor measure, a filter with no condition.
    const base = editorStateFrom(FORM_STORED)
    const emptied = {
      ...base,
      steps: base.steps.map((step) =>
        step.kind === "join"
          ? { ...step, on: [], columns: [] }
          : step.kind === "aggregate"
            ? { ...step, groupBy: [], measures: [] }
            : step.kind === "filter"
              ? { ...step, conditions: [] }
              : step
      ),
    }
    const problems = editorProblems(emptied, OUTPUT)
    expect(problems.items["step-3"]).toMatchObject({ field: "on", message: "Add at least one pair of columns to match on." })
    expect(problems.items["step-4"]).toMatchObject({ field: "groupBy", message: "Add a column to group by or a measure." })
    expect(problems.items["step-5"]).toMatchObject({ field: "conditions", message: "Add at least one condition." })
  })

  it("marks an empty column in a form kind's row", () => {
    const base = editorStateFrom(FORM_STORED)
    const holed = {
      ...base,
      steps: base.steps.map((step) =>
        step.kind === "join"
          ? { ...step, on: [{ left: "", right: "id" }] }
          : step.kind === "aggregate"
            ? { ...step, groupBy: [""] }
            : step.kind === "filter"
              ? { ...step, conditions: [{ column: "", operator: "", value: "1" }] }
              : step
      ),
    }
    const problems = editorProblems(holed, OUTPUT)
    expect(problems.items["step-3"]).toMatchObject({ field: "on", message: "Choose a column on both sides of every pair." })
    expect(problems.items["step-4"]).toMatchObject({ field: "groupBy", message: "Choose a column for every group-by entry." })
    expect(problems.items["step-5"]).toMatchObject({ field: "conditions", message: "Choose a column for every condition." })
  })

  it("switching a form step to SQL keeps the id, the name and the place", () => {
    const state = editorStateFrom(FORM_STORED)
    const sql = "SELECT `__left`.`order_id` AS `order_id` FROM `orders` AS `__left`"
    const switched = switchToSql(state, "step-3", sql)
    expect(switched.steps[0]).toEqual({ id: "step-3", kind: "sql", name: "joined", sql })
    expect(switched.steps[1]).toEqual(state.steps[1])
    expect(switched.steps[2]).toEqual(state.steps[2])
    expect(switched.inputs).toEqual(state.inputs)
    expect(definitionBody(switched.inputs, switched.steps).steps[0]).toEqual({
      name: "joined",
      kind: "sql",
      sql,
    })
  })
})

describe("the form kinds' fill and naming rules (J9)", () => {
  const col = (name: string) => ({ name, type: "String" })

  it("joinOutputColumns fills every left column, then every right one, renaming collisions", () => {
    // A right column whose name a left column has becomes `<right item>_<column>`.
    const one = joinOutputColumns("orders", [col("id"), col("amount")], "customers", [col("id"), col("country")])
    expect(one).toEqual([
      { side: "left", column: "id" },
      { side: "left", column: "amount" },
      { side: "right", column: "id", name: "customers_id" },
      { side: "right", column: "country" },
    ])
    // …and `_2`, `_3` while the renamed candidate is still taken.
    const two = joinOutputColumns("orders", [col("id"), col("customers_id")], "customers", [col("id")])
    expect(two).toEqual([
      { side: "left", column: "id" },
      { side: "left", column: "customers_id" },
      { side: "right", column: "id", name: "customers_id_2" },
    ])
  })

  it("joinOutputColumns keeps a right column whose name no left column has", () => {
    const out = joinOutputColumns("orders", [col("id")], "customers", [col("country")])
    expect(out).toEqual([{ side: "left", column: "id" }, { side: "right", column: "country" }])
  })

  it("measureName gives function_column, count for a bare count, and makes them unique", () => {
    expect(measureName("sum", "amount", [])).toBe("sum_amount")
    expect(measureName("count", "", [])).toBe("count")
    expect(measureName("count", "", ["count"])).toBe("count_2")
    expect(measureName("sum", "amount", ["sum_amount"])).toBe("sum_amount_2")
  })

  // BLD-16 review R5: a name is at most 48 characters (D2), and
  // `countDistinct_` plus a 40-character column is 54.
  it("caps an automatic measure name at the 48 characters a name may have", () => {
    const column = "c".repeat(40)
    const fresh = measureName("countDistinct", column, [])
    expect(fresh.length).toBe(MAX_NAME_CHARS)
    expect(fresh.startsWith("countDistinct_")).toBe(true)
    expect(isUsableName(fresh)).toBe(true)
    // The uniqueness suffix is part of the 48, not added past it.
    const numbered = measureName("countDistinct", column, [fresh])
    expect(numbered.length).toBeLessThanOrEqual(MAX_NAME_CHARS)
    expect(numbered.endsWith("_2")).toBe(true)
    expect(isUsableName(numbered)).toBe(true)
  })

  it("formColumns drops the names the API would refuse, and says it dropped one", () => {
    expect(formColumns([col("order date"), col("amount"), col("2nd"), col("")])).toEqual({
      columns: [col("amount")],
      dropped: true,
    })
    expect(formColumns([col("amount")])).toEqual({ columns: [col("amount")], dropped: false })
  })
})

describe("errors that name a form kind's field (BLD-16, D7)", () => {
  it("reads steps[i].<field>[j] as the field and the row it names", () => {
    expect(errorTarget("steps[2].measures[1]: a measure is count, countDistinct, sum, avg, min or max")).toEqual({
      kind: "step",
      index: 2,
      transform: null,
      field: "measures",
      row: 1,
    })
    expect(errorTarget("steps[0].on[0]: a column must be a plain name (letters, digits and underscores, not starting with a digit)")).toEqual({
      kind: "step",
      index: 0,
      transform: null,
      field: "on",
      row: 0,
    })
    expect(errorTarget("steps[0].joinType: a join is inner, left, right or full")).toEqual({
      kind: "step",
      index: 0,
      transform: null,
      field: "joinType",
      row: null,
    })
  })
})

// BLD-17 S2-T2 (P1, P2, P3, P7): a published step is kept by the step's id,
// so it follows a rename and goes with a removed step, and the page says
// what the API would refuse before a round trip.
describe("published steps (BLD-17)", () => {
  const WITH_PUBLISHED = { ...STORED, published: [{ step: "paid", zone: "silver", table: "orders_paid" }] }
  const sqlStep = (name: string) => ({ name, kind: "sql", sql: "SELECT * FROM paid" })

  it("reads a stored entry as its step's id and writes it back by name", () => {
    const state = editorStateFrom(WITH_PUBLISHED)
    expect(state.published).toEqual([{ stepId: "step-3", zone: "silver", table: "orders_paid" }])
    expect(definitionBody(state.inputs, state.steps, state.published).published).toEqual(WITH_PUBLISHED.published)
  })

  it("a pipeline stored before BLD-17 opens with no published step", () => {
    expect(stored().published).toEqual([])
  })

  it("a rename keeps the entry and the body names the new name", () => {
    const state = renameItem(editorStateFrom(WITH_PUBLISHED), "step-3", "paid_orders")
    expect(definitionBody(state.inputs, state.steps, state.published).published).toEqual([
      { step: "paid_orders", zone: "silver", table: "orders_paid" },
    ])
  })

  it("removing the step drops its entry", () => {
    expect(removeItem(editorStateFrom(WITH_PUBLISHED), "step-3").published).toEqual([])
  })

  it("moving a published step last keeps the entry and is a problem on that step", () => {
    const moved = moveStep(editorStateFrom(WITH_PUBLISHED), "step-3", 1)
    expect(moved.published).toHaveLength(1)
    expect(editorProblems(moved, OUTPUT).items["step-3"]).toEqual({
      message: "The last step is the output table already.",
      field: "publish",
    })
  })

  it("the body carries published only when it is given, so a preview's body keeps its shape", () => {
    const state = editorStateFrom(WITH_PUBLISHED)
    expect("published" in definitionBody(state.inputs, state.steps)).toBe(false)
    expect(definitionBody(state.inputs, state.steps, []).published).toEqual([])
  })

  it("the suggested name is the output's then the step's, cut to 48 characters", () => {
    expect(suggestPublishedName("sales_by_country", "paid")).toBe("sales_by_country_paid")
    expect(suggestPublishedName("", "paid")).toBe("paid")
    const long = suggestPublishedName("a".repeat(40), "b".repeat(20))
    expect(long).toHaveLength(MAX_NAME_CHARS)
    expect(long).toBe(`${"a".repeat(40)}_${"b".repeat(7)}`)
  })

  it("turning publishing on proposes the output's zone and the suggested name; off removes it", () => {
    const on = publishStep(stored(), "step-3", { targetZone: "serving", targetTable: "sales" })
    expect(publishedEntry(on, "step-3")).toEqual({ stepId: "step-3", zone: "serving", table: "sales_paid" })
    expect(publishStep(on, "step-3", { targetZone: "silver", targetTable: "x" })).toBe(on)
    expect(unpublishStep(on, "step-3").published).toEqual([])
    const edited = updatePublished(on, "step-3", { zone: "silver", table: "paid_rows" })
    expect(publishedEntry(edited, "step-3")).toEqual({ stepId: "step-3", zone: "silver", table: "paid_rows" })
  })

  it("the last step cannot be published, and no more than five steps can", () => {
    expect(canPublish(stored(), "step-4")).toBe(false)
    expect(publishStep(stored(), "step-4", OUTPUT)).toEqual(stored())
    const steps = Array.from({ length: MAX_PUBLISHED + 2 }, (_, i) => sqlStep(`s${i}`))
    let state = editorStateFrom({ inputs: STORED.inputs, steps })
    for (const step of state.steps.slice(0, MAX_PUBLISHED)) state = publishStep(state, step.id, OUTPUT)
    expect(state.published).toHaveLength(MAX_PUBLISHED)
    const sixth = state.steps[MAX_PUBLISHED].id
    expect(canPublish(state, sixth)).toBe(false)
    expect(publishStep(state, sixth, OUTPUT)).toBe(state)
    // A step already on stays editable at the limit.
    expect(canPublish(state, state.steps[0].id)).toBe(true)
  })

  it("a table that is the output or an input is refused with the API's sentence", () => {
    const asOutput = updatePublished(publishStep(stored(), "step-3", OUTPUT), "step-3", { table: "sales_by_country" })
    expect(editorProblems(asOutput, OUTPUT).items["step-3"]).toEqual({
      message: "This table is already the output or an input of this pipeline.",
      field: "publish-table",
    })
    const asInput = updatePublished(asOutput, "step-3", { zone: "bronze", table: "orders" })
    expect(editorProblems(asInput, OUTPUT).items["step-3"]?.field).toBe("publish-zone")
    // Gold's legacy spelling is the same table as `serving`.
    const gold = { ...OUTPUT, targetZone: "gold" }
    const asGold = updatePublished(asOutput, "step-3", { zone: "serving", table: "sales_by_country" })
    expect(editorProblems(asGold, gold).items["step-3"]?.message).toBe(
      "This table is already the output or an input of this pipeline."
    )
  })

  it("two steps published as one table are refused at the second", () => {
    const steps = [sqlStep("a"), sqlStep("b"), sqlStep("c")]
    let state = editorStateFrom({ inputs: STORED.inputs, steps })
    state = publishStep(state, "step-3", OUTPUT)
    state = publishStep(state, "step-4", OUTPUT)
    state = updatePublished(state, "step-3", { table: "same" })
    state = updatePublished(state, "step-4", { table: "same" })
    const problems = editorProblems(state, OUTPUT)
    expect(problems.items["step-3"]).toBeUndefined()
    expect(problems.items["step-4"]).toEqual({ message: "This table is already published by another step.", field: "publish-table" })
  })

  it("an empty or unusable table name is a problem on the step, and blocks the save", () => {
    const on = publishStep(stored(), "step-3", OUTPUT)
    const empty = updatePublished(on, "step-3", { table: " " })
    expect(editorProblems(empty, OUTPUT).items["step-3"]?.message).toBe("Choose the table this step is published as.")
    const unusable = updatePublished(on, "step-3", { table: "__paid" })
    const problems = editorProblems(unusable, OUTPUT)
    expect(problems.items["step-3"]?.field).toBe("publish-table")
    expect(hasProblems(problems)).toBe(true)
    expect(saveBlockers(unusable, problems, { name: "p", scheduleOk: true })[0]?.target).toEqual({
      kind: "step",
      id: "step-3",
    })
  })

  it("the step's own problem is said before its published entry's", () => {
    const on = updatePublished(publishStep(stored(), "step-3", OUTPUT), "step-3", { table: "" })
    const renamed = renameItem(on, "step-3", "")
    expect(editorProblems(renamed, OUTPUT).items["step-3"]?.field).toBe("name")
  })

  it("lists the stored tables a save stops refreshing (P7)", () => {
    expect(droppedPublished(WITH_PUBLISHED.published, [])).toEqual(["silver.orders_paid"])
    expect(droppedPublished(WITH_PUBLISHED.published, [{ step: "renamed", zone: "silver", table: "orders_paid" }])).toEqual([])
    expect(droppedPublished(undefined, [])).toEqual([])
  })

  it("a change to the published steps alone does not move the reader (D10 compares inputs and steps)", () => {
    const state = publishStep(stored(), "step-3", OUTPUT)
    expect(definitionChanged(state.inputs, state.steps, STORED)).toBe(false)
  })
})

// BLD-17 S2-T4 (P10, P11, P13): the choice a page opens on and the rules a
// run checks before it publishes.
describe("the column choice and the blocking rules (BLD-17)", () => {
  const rule = (id: string, asset: string, blocksPublish?: boolean) => ({
    id,
    name: id,
    asset,
    dimension: "volume",
    threshold: "rows >= 1",
    severity: "high" as const,
    lastStatus: null,
    lastRunAt: null,
    blocksPublish,
  })

  it("a new pipeline opens on add, a stored one on its choice, and on replace when the API sent none", () => {
    expect(initialColumnChange(undefined, true)).toBe("add")
    expect(initialColumnChange("fail", false)).toBe("fail")
    expect(initialColumnChange(undefined, false)).toBe("replace")
  })

  it("lists the output first, then each published table, leaving out an unfinished one", () => {
    expect(
      writtenTables({ targetZone: "silver", targetTable: "orders" }, [
        { zone: "serving", table: "orders_paid" },
        { zone: "silver", table: " " },
      ])
    ).toEqual(["silver.orders", "serving.orders_paid"])
  })

  it("keeps only blocking rules of the written tables, matched as the API matches them, output first", () => {
    const rules = [
      rule("published", "serving.orders_paid", true),
      rule("not-blocking", "silver.orders", false),
      rule("no-field", "silver.orders"),
      rule("elsewhere", "silver.other", true),
      rule("output", " Silver.Orders ", true),
      rule("legacy-gold", "gold.orders_paid", true),
    ]
    expect(blockingRulesFor(rules, ["silver.orders", "serving.orders_paid"]).map((r) => r.id)).toEqual([
      "output",
      "published",
      "legacy-gold",
    ])
  })
})

// BLD-1 part 1 text T2 (plan X4): ids of an applied text count on from the
// state's own, and an unapplied text blocks the save.
describe("the Text tab's rules in the editor state", () => {
  it("counts ids on from startSeq, so an applied text takes no old id", () => {
    const state = editorStateFrom({ ...STORED, published: [{ step: "paid", zone: "silver", table: "p" }] }, 10)
    expect(state.inputs.map((input) => input.id)).toEqual(["input-11", "input-12"])
    expect(state.steps.map((step) => step.id)).toEqual(["step-13", "step-14"])
    expect(state.published).toEqual([{ stepId: "step-13", zone: "silver", table: "p" }])
    expect(state.seq).toBe(14)
    expect(state.steps[0]).toMatchObject({ reads: { id: "input-11" } })
  })

  it("an edit of the text that is not applied blocks the save and leads to the tab", () => {
    const state = stored()
    const problems = editorProblems(state, OUTPUT)
    expect(saveBlockers(state, problems, { name: "p", scheduleOk: true, textPending: true })).toEqual([
      { text: TEXT_PENDING_BLOCKER, target: { kind: "text" } },
    ])
    expect(saveBlockers(state, problems, { name: "p", scheduleOk: true })).toEqual([])
  })
})
