import { cleanup, render, screen } from "@testing-library/react"
import { afterEach, describe, expect, it } from "bun:test"

import { DataTableInfiniteFooter, type DataTableInfiniteState } from "./data-table-infinite-footer"

// UX-12 (LH-UX-8-01): while a new sort or search loads, the rows on screen are
// the old list's, so the footer must not call them the end of the list.

afterEach(cleanup)

function state(overrides: Partial<DataTableInfiniteState> = {}): DataTableInfiniteState {
  return {
    onLoadMore: () => {},
    hasNextPage: false,
    isFetchingNextPage: false,
    totalItems: 50,
    loadedCount: 50,
    ...overrides,
  }
}

describe("DataTableInfiniteFooter end of list (UX-12)", () => {
  it("says End of list when there is no next page and the list is not being replaced", () => {
    render(<DataTableInfiniteFooter infinite={state()} />)
    expect(screen.getByText(/End of list/)).toBeTruthy()
  })

  it("leaves out End of list while the list is being replaced, and keeps the count", () => {
    render(<DataTableInfiniteFooter infinite={state({ isReplacing: true })} />)
    expect(screen.queryByText(/End of list/) === null).toBe(true)
    expect(screen.getByText(/Showing 50 of 50/)).toBeTruthy()
  })
})
