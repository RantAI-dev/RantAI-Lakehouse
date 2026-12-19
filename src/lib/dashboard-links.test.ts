import { describe, expect, it } from "bun:test"

import { boardHref, legacyBoardRedirect } from "./dashboard-links"

describe("board addresses (BI-78)", () => {
  it("puts a board on its own path, encoding the id as one segment", () => {
    expect(boardHref("b1")).toBe("/dashboards/b1")
    expect(boardHref("a/b")).toBe("/dashboards/a%2Fb")
  })

  it("redirects the old query-shape address to that board, never the last one", () => {
    expect(legacyBoardRedirect({ board: "b1" })).toBe("/dashboards/b1")
    expect(legacyBoardRedirect({ board: "a b" })).toBe("/dashboards/a%20b")
    expect(legacyBoardRedirect({ board: ["b1", "b2"] })).toBe("/dashboards/b1")
  })

  it("leaves the list alone when no board is named", () => {
    expect(legacyBoardRedirect({})).toBeNull()
    expect(legacyBoardRedirect({ board: "" })).toBeNull()
    expect(legacyBoardRedirect({ board: "   " })).toBeNull()
  })
})
