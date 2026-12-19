import { cleanup, render, screen } from "@testing-library/react"
import { afterEach, describe, expect, it } from "bun:test"
import { KpiCard } from "./kpi-card"
import { ReportingProvider } from "./reporting-context"
import type { Rows } from "./tile-dialogs"

afterEach(cleanup)

const draw = (cell: Rows) => render(
  <ReportingProvider reporting={{ timeZone: "Asia/Jakarta", weekStart: "monday", numberLocale: "en-US" }}>
    <KpiCard def={{ compare: { kind: "previous", dateColumn: "d", period: "month" }, format: { style: "number", decimals: 0 } }} cell={cell} />
  </ReportingProvider>,
)

// `BI-84` (QA `LH-BI-2-03`): the incomplete current month says it is partial,
// compares like-for-like day spans, and never shows a misleading percentage
// when the comparison range cannot be formed.
describe("a KPI comparing a partial period (BI-84)", () => {
  it("labels the period partial and compares the same day span", () => {
    const cell: Rows = {
      columns: ["d", "v", "__span_v", "__partial", "__span_short", "__span_days"],
      grain: "month",
      rows: [
        { d: "2026-10-01", v: "1314", __span_v: "832.5", __partial: 0, __span_short: 0, __span_days: 19 },
        { d: "2026-11-01", v: "1000", __span_v: "1000", __partial: 1, __span_short: 0, __span_days: 19 },
      ],
    }
    draw(cell)
    expect(screen.getByText("Nov 2026 · partial")).toBeTruthy()
    expect(screen.getByText(/\+20\.1%/)).toBeTruthy()
    expect(screen.queryByText(/-23\.9%/)).toBeNull()
  })

  it("shows no percentage when the comparison period is shorter than the partial span", () => {
    const cell: Rows = {
      columns: ["d", "v", "__span_v", "__partial", "__span_short", "__span_days"],
      grain: "month",
      rows: [
        { d: "2026-02-01", v: "500", __span_v: "500", __partial: 0, __span_short: 1, __span_days: 30 },
        { d: "2026-03-01", v: "800", __span_v: "800", __partial: 1, __span_short: 0, __span_days: 30 },
      ],
    }
    draw(cell)
    expect(screen.getByText("Mar 2026 · partial")).toBeTruthy()
    expect(screen.getByText("No like-for-like comparison for this partial period.")).toBeTruthy()
    expect(screen.queryByText(/%/)).toBeNull()
  })
})
