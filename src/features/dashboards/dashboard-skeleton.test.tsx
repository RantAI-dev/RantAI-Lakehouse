// WEB-22 review SHOULD-FIX 1: these tests of `DashboardTilesSkeleton` lived in the
// deleted `app-shell-skeleton.test.tsx`; the skeleton it exercised for dashboards is
// still the product's loading placeholder (`DashboardPageSkeleton`), so they move here
// unchanged.
import { afterEach, describe, expect, it } from "bun:test"
import { cleanup, render } from "@testing-library/react"
import { DashboardTilesSkeleton } from "./dashboard-skeleton"
import { SOFT_TILE_FRAME } from "./tile-card"

afterEach(cleanup)

describe("the dashboard's loading placeholders", () => {
  // WEB-22 review SHOULD-FIX 1: restored from app-shell-skeleton.test.tsx.
  it("draws each placeholder tile in the real soft tile's box: no border, no pill", () => {
    render(<DashboardTilesSkeleton />)
    const tile = document.querySelector("[data-slot='tile-placeholder']") as HTMLElement
    // Every class of the real tile's box but its height, which the placeholder sets (a default tile's).
    for (const cls of SOFT_TILE_FRAME.split(" ").filter((c) => c !== "h-full")) expect(tile.className).toContain(cls)
    expect(tile.className).not.toMatch(/(^|\s)border(\s|$)/)
    expect(tile.querySelector(".rounded-full")).toBeNull()
  })
})
