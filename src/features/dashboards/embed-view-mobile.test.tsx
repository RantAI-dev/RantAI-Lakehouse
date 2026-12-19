// `BI-81` (QA `LH-BI-26-02`): a signed embed at 390 px uses the console's
// mobile single-column tile grid, and the height message still reflects the
// rendered content.
import { cleanup, render, screen, waitFor } from "@testing-library/react"
import { afterAll, afterEach, describe, expect, it, mock } from "bun:test"
import * as realThemes from "next-themes"
import * as realTileBody from "./tile-body"
import { stubRectWidth, stubResizeObserver } from "@/lib/test-layout"

const themes = { ...realThemes }
const tileBody = { ...realTileBody }
mock.module("next-themes", () => ({ ...themes, useTheme: () => ({ resolvedTheme: "light", setTheme: () => {} }) }))
mock.module("./tile-body", () => ({
  ...tileBody,
  TileBody: () => <div data-testid="tile" />,
}))
afterAll(() => {
  mock.module("next-themes", () => themes)
  mock.module("./tile-body", () => tileBody)
})

const { EmbedView } = await import("./embed-view")

const originalFetch = global.fetch
const originalParent = Object.getOwnPropertyDescriptor(window, "parent")
const undo: (() => void)[] = []
afterEach(() => {
  cleanup()
  global.fetch = originalFetch
  if (originalParent) Object.defineProperty(window, "parent", originalParent)
  else Reflect.deleteProperty(window, "parent")
  for (const u of undo.reverse()) u()
  undo.length = 0
})

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } })

function payload() {
  return {
    board: { id: "b1", name: "Visits" },
    layout: {
      c1: { x: 0, y: 0, w: 6, h: 4 },
      c2: { x: 6, y: 0, w: 6, h: 4 },
    },
    charts: [
      { id: "c1", title: "Alpha", kind: "bar" },
      { id: "c2", title: "Bravo", kind: "bar" },
    ],
    results: {},
    reporting: { timeZone: "UTC", weekStart: "monday" },
  }
}

describe("signed embed at 390 px (BI-81, LH-BI-26-02)", () => {
  it("draws the single-column phone stack and still posts its height to allowed sites", async () => {
    const posted: { message: unknown; origin: string }[] = []
    Object.defineProperty(window, "parent", {
      configurable: true,
      value: { postMessage: (message: unknown, origin: string) => posted.push({ message, origin }) },
    })
    undo.push(stubResizeObserver())
    undo.push(stubRectWidth(() => 390, 480))
    global.fetch = mock(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url === "/api/embed/frame") return json({ origins: ["https://host.example"] })
      if (url.includes("/api/branding")) return json({ workspaceName: null, logo: null, logoDark: null, icon: null })
      return json(payload())
    }) as unknown as typeof fetch

    render(<EmbedView jwt="j" />)

    const stack = await screen.findByTestId("phone-stack")
    expect(stack.textContent).toContain("Alpha")
    expect(stack.textContent).toContain("Bravo")
    await waitFor(() => expect(posted.length).toBeGreaterThan(0), { timeout: 2000 })
    expect(posted.every((p) => (p.message as { type: string }).type === "rantai-embed:size")).toBe(true)
    expect(posted.every((p) => p.origin === "https://host.example")).toBe(true)
    expect((posted.at(-1)?.message as { height: number }).height).toBe(480)
  })
})
