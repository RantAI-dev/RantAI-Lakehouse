// LH-QS-1-06 (QS-11): the toolbar's Run button runs what its label names. It
// calls the same action as Ctrl+Enter and the command menu, so a selection
// is sent alone and no selection runs every statement.
import { cleanup, fireEvent, render, screen } from "@testing-library/react"
import { afterEach, describe, expect, it, mock } from "bun:test"
import { RunButton } from "./studio-toolbar"
import type { useQueryStudio } from "./use-query-studio"

afterEach(cleanup)

type Studio = ReturnType<typeof useQueryStudio>

function studio(over: Record<string, unknown> = {}): Studio {
  return {
    running: false,
    download: { busy: null },
    engine: "clickhouse",
    runnable: true,
    elapsedMs: null,
    statements: [
      { text: "SELECT 1", from: 0, to: 8 },
      { text: "SELECT 2", from: 10, to: 18 },
      { text: "SELECT 3", from: 20, to: 28 },
    ],
    selectionHoldsStatement: false,
    runQuery: mock(() => Promise.resolve()),
    runSelectionOrAll: mock(() => Promise.resolve()),
    stopRun: () => {},
    ...over,
  } as unknown as Studio
}

describe("the Run button runs what its label names (LH-QS-1-06)", () => {
  it("reads Run selection and runs the selection through runSelectionOrAll when the selection holds a statement", () => {
    const s = studio({ selectionHoldsStatement: true })
    render(<RunButton studio={s} />)
    const button = screen.getByRole("button", { name: /Run selection/ })
    fireEvent.click(button)
    expect(s.runSelectionOrAll).toHaveBeenCalledTimes(1)
    expect(s.runQuery).not.toHaveBeenCalled()
  })

  it("reads Run all with no selection, and still goes through runSelectionOrAll", () => {
    const s = studio()
    render(<RunButton studio={s} />)
    fireEvent.click(screen.getByRole("button", { name: /Run all/ }))
    expect(s.runSelectionOrAll).toHaveBeenCalledTimes(1)
    expect(s.runQuery).not.toHaveBeenCalled()
  })
})
