import { describe, expect, it } from "bun:test"
import {
  BUILD_SUGGESTION_PERMISSIONS,
  canPerformSuggestion,
  derivePageContext,
  suggestionsFor,
} from "./page-context"

describe("build suggestions follow the role's permissions (AI-49)", () => {
  it("offers no build suggestion to a read-only role", () => {
    const pipelines = derivePageContext("/pipelines")
    expect(suggestionsFor(pipelines, "build", false, () => true)).toEqual([])
    // Ask suggestions stay: the read-only role can still ask them.
    expect(suggestionsFor(pipelines, "ask", false, () => true)).toEqual(pipelines.suggest.ask)
  })

  it("drops the pipeline suggestions when the role may build dashboards but not pipelines", () => {
    const pipelines = derivePageContext("/pipelines")
    const can = (permission: string) => permission === "dashboard:write"
    const shown = suggestionsFor(pipelines, "build", true, can)
    expect(shown).not.toContain("Rebuild the Gold marts")
    expect(shown).not.toContain("Rebuild the lakehouse (Bronze→Silver→Gold)")
  })

  it("keeps the pipeline suggestions for a role that holds pipeline:write", () => {
    const pipelines = derivePageContext("/pipelines")
    const can = (permission: string) => permission === "pipeline:write"
    const shown = suggestionsFor(pipelines, "build", true, can)
    expect(shown).toContain("Rebuild the Gold marts")
    expect(shown).toContain("Rebuild the lakehouse (Bronze→Silver→Gold)")
  })

  it("checks the single-suggestion helper against the permission it needs", () => {
    expect(canPerformSuggestion("Rebuild the Gold marts", (p) => p === "pipeline:write")).toBe(true)
    expect(canPerformSuggestion("Rebuild the Gold marts", (p) => p === "dashboard:write")).toBe(false)
    // An unmapped build suggestion is refused rather than assumed allowed.
    expect(canPerformSuggestion("Something new", () => true)).toBe(false)
  })

  it("maps every build suggestion the console can show, and no leftovers", () => {
    const paths = [
      "/",
      "/dashboards",
      "/catalog",
      "/health",
      "/pipelines",
      "/query",
      "/governance/approvals",
      "/governance",
      "/lineage",
      "/audit",
      "/somewhere-else",
    ]
    const used = new Set<string>()
    for (const path of paths) {
      for (const suggestion of derivePageContext(path).suggest.build) {
        used.add(suggestion)
        expect(Object.hasOwn(BUILD_SUGGESTION_PERMISSIONS, suggestion)).toBe(true)
      }
    }
    expect([...Object.keys(BUILD_SUGGESTION_PERMISSIONS)].sort()).toEqual([...used].sort())
  })
})
