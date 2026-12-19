import assert from "node:assert/strict"
import test from "node:test"

import { readKpi, signedAmount, signedPercent, sparklinePoints } from "./kpi-compare"

const prev = { kind: "previous", dateColumn: "day", period: "month" } as const
const rows = [{ day: "2026-01-01", v: "100" }, { day: "2026-02-01", v: "80" }, { day: "2026-03-01", v: "120" }]

test("the latest period is the value and the one before it the comparison", () => {
  const r = readKpi(rows, prev)
  assert.equal(r.value, 120)
  assert.equal(r.reference, 80)
  assert.equal(r.delta, 40)
  assert.equal(r.percent, 50)
  assert.deepEqual(r.series, [100, 80, 120])
  assert.equal(r.valueBucket, "2026-03-01")
  assert.equal(r.referenceBucket, "2026-02-01")
})

test("up is good by default and down can be good instead", () => {
  assert.equal(readKpi(rows, prev).tone, "good")
  assert.equal(readKpi(rows, prev, "down").tone, "bad")
  const falling = [{ day: "a", v: 10 }, { day: "b", v: 8 }]
  assert.equal(readKpi(falling, prev).tone, "bad")
  assert.equal(readKpi(falling, prev, "down").tone, "good")
  assert.equal(readKpi([{ day: "a", v: 5 }, { day: "b", v: 5 }], prev).tone, "flat")
})

test("a previous value of zero shows the amount and no percent", () => {
  const r = readKpi([{ day: "a", v: 0 }, { day: "b", v: 7 }], prev)
  assert.equal(r.delta, 7)
  assert.equal(r.percent, null)
  assert.equal(signedPercent(r.percent), "")
})

test("a single period has a value and nothing to compare with", () => {
  const r = readKpi([{ day: "a", v: 3 }], prev)
  assert.equal(r.value, 3)
  assert.equal(r.reference, null)
  assert.equal(r.delta, null)
  assert.equal(readKpi([], prev).value, null)
})

test("against a goal the distance and the percent of the goal, below or above", () => {
  const goal = { kind: "goal", value: 200 } as const
  const below = readKpi([{ v: "150" }], goal)
  assert.equal(below.delta, -50)
  assert.equal(below.percent, 75)
  assert.equal(below.tone, "bad")
  const above = readKpi([{ v: 250 }], goal)
  assert.equal(above.tone, "good")
  assert.equal(readKpi([{ v: 250 }], goal, "down").tone, "bad")
  assert.equal(readKpi([{ v: 200 }], goal).tone, "good")
  assert.equal(readKpi([{ v: 5 }], { kind: "goal", value: 0 }).percent, null)
})

test("without a comparison the number is the first row's v", () => {
  const r = readKpi([{ v: "42" }], undefined)
  assert.equal(r.value, 42)
  assert.equal(r.mode, "none")
})

test("amounts and percents carry their sign, and a flat line has no height", () => {
  assert.equal(signedPercent(12.34), "+12.3%")
  assert.equal(signedPercent(-3), "-3%")
  assert.equal(signedAmount(1234), "+1,234")
  assert.equal(signedAmount(-5), "-5")
  assert.equal(sparklinePoints([], 100, 20), "")
  assert.equal(sparklinePoints([4, 4], 100, 20), "2.0,10.0 98.0,10.0")
  assert.equal(sparklinePoints([0, 10], 100, 20), "2.0,18.0 98.0,2.0")
})

test("fractional data keeps the charts' decimals on the change", () => {
  assert.equal(signedAmount(2.5, 2), "+2.5")
  assert.equal(signedAmount(-20459.4), "-20,459")
})

test("same period last year finds the bucket a year earlier and also reads the change against the previous period (BI-2)", async () => {
  const { readKpi, yearAgoKey } = await import("./kpi-compare")
  const rows = [
    { d: "2025-10-01", v: 100 }, { d: "2025-11-01", v: 200 }, { d: "2026-09-01", v: 300 }, { d: "2026-10-01", v: 150 }, { d: "2026-11-01", v: 250 },
  ]
  const r = readKpi(rows, { kind: "last_year", dateColumn: "d", period: "month" }, "up", "month")
  assert.equal(r.mode, "last_year")
  assert.equal(r.value, 250)
  assert.equal(r.reference, 200)
  assert.equal(r.delta, 50)
  assert.equal(r.percent, 25)
  assert.equal(r.previous?.reference, 150)
  assert.equal(r.previous?.delta, 100)
  // No date column named (a metric's default): the bucket is the column that is not `v`.
  assert.equal(readKpi(rows, { kind: "last_year" }, "up", "month").reference, 200)
  // A year with no data a year earlier compares with nothing.
  assert.equal(readKpi(rows.slice(2), { kind: "last_year" }, "up", "month").delta, null)
  // A week is shifted by 52 weeks, not by a year.
  assert.equal(yearAgoKey("2026-11-02", "week"), "2025-11-03")
  assert.equal(yearAgoKey("2026-11-02", "day"), "2025-11-02")
})


// BI-84 (QA LH-BI-2-03): the 1-19 November fixture shape. The latest month is
// incomplete; the server returns each period's full value in `v` and its
// first-19-days value in `__span_v`, and marks the current period partial.
// Comparing Nov 1-19 with full October (-23.9%) is replaced by like-for-like
// Oct 1-19 (+20.1%); an earlier period shorter than the span cannot compare.
test("a partial current month compares like-for-like day spans and says it is partial (BI-84)", () => {
  const fixture = [
    { d: "2025-11-01", v: "1400", __span_v: "850", __partial: 0, __span_short: 0, __span_days: 19 },
    { d: "2026-09-01", v: "900", __span_v: "700", __partial: 0, __span_short: 0, __span_days: 19 },
    { d: "2026-10-01", v: "1314", __span_v: "832.5", __partial: 0, __span_short: 0, __span_days: 19 },
    { d: "2026-11-01", v: "1000", __span_v: "1000", __partial: 1, __span_short: 0, __span_days: 19 },
  ]
  const r = readKpi(fixture, { kind: "previous", dateColumn: "d", period: "month" }, "up", "month")
  assert.equal(r.partial, true)
  assert.equal(r.value, 1000)
  assert.equal(r.reference, 832.5)
  assert.equal(signedPercent(r.percent), "+20.1%")
  assert.deepEqual(r.series, [850, 700, 832.5, 1000])
  const year = readKpi(fixture, { kind: "last_year", dateColumn: "d", period: "month" }, "up", "month")
  assert.equal(year.partial, true)
  assert.equal(year.reference, 850)
  assert.equal(year.percent, ((1000 - 850) / 850) * 100)
  assert.equal(year.previous?.reference, 832.5)
})

test("a comparison period shorter than the partial span is partial with no misleading percentage (BI-84)", () => {
  const rows = [
    { d: "2026-02-01", v: "500", __span_v: "500", __partial: 0, __span_short: 1, __span_days: 30 },
    { d: "2026-03-01", v: "800", __span_v: "800", __partial: 1, __span_short: 0, __span_days: 30 },
  ]
  const r = readKpi(rows, { kind: "previous", dateColumn: "d", period: "month" }, "up", "month")
  assert.equal(r.partial, true)
  assert.equal(r.value, 800)
  assert.equal(r.reference, null)
  assert.equal(r.delta, null)
  assert.equal(r.percent, null)
})
