import assert from "node:assert/strict"
import { test } from "bun:test"
import { martRowsText, selectedMart, type Mart } from "./mart-marks"

const MARTS: Mart[] = [
  { name: "orders", rows: 10, certification: "deprecated", certificationNote: "Superseded" },
  { name: "stock", rows: 3 },
  { name: "withheld", rows: null, countsWithheld: "row_filter" },
]

test("martRowsText hides a withheld count and formats a measured one", () => {
  const fmt = (n: number) => `${n} rows`
  assert.equal(martRowsText(MARTS[1], fmt), "3 rows")
  assert.equal(martRowsText(MARTS[2], fmt), "row count hidden")
  assert.equal(martRowsText(MARTS[2], (n) => `${n} rows`), "row count hidden")
})

test("selectedMart finds the mart a mart choice names", () => {
  assert.equal(selectedMart(MARTS, { kind: "mart", name: "orders" })?.certification, "deprecated")
  assert.equal(selectedMart(MARTS, { kind: "mart", name: "stock" })?.certification, undefined)
})

test("selectedMart is undefined for a SQL source, no choice, or a mart not in the list", () => {
  assert.equal(selectedMart(MARTS, { kind: "sql", id: "s1" }), undefined)
  assert.equal(selectedMart(MARTS, null), undefined)
  assert.equal(selectedMart(MARTS, { kind: "mart", name: "gone" }), undefined)
})
