import * as React from "react"
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import { afterAll, afterEach, beforeEach, describe, expect, it, mock, spyOn } from "bun:test"

// Two sets: the composer's reserve (owner QA 2026-11-14) runs against a stubbed chat state, and the
// open and close (owner QA 2026-11-15) against the real `CopilotProvider`. `fakeCopilot` picks one;
// the address is stubbed for both, and the real modules go back afterwards (`mock.module` outlives
// a file in `bun test src`).
import * as realCopilot from "./use-copilot"
import * as realNavigation from "next/navigation"

const realCopilotModule = { ...realCopilot }
const realNavigationModule = { ...realNavigation }
let fakeCopilot = true
let dockPosition: "bottom" | "right" = "bottom"
let pathname = "/dashboards/b1/charts/new"
// Replaces `send` so a dock test can assert what the pill and the open box
// hand to the chat without starting a request.
let sendSpy: ReturnType<typeof mock> | null = null
mock.module("./use-copilot", () => ({
  ...realCopilotModule,
  useCopilot: () => {
    const real = realCopilotModule.useCopilot()
    if (!fakeCopilot) return sendSpy ? { ...real, send: sendSpy as typeof real.send } : real
    return {
      dockPosition, expanded: false, mode: "ask", setMode: () => {}, send: () => {}, setExpanded: () => {}, stop: () => {},
      busy: false, enabledCaps: [], toggleCap: () => {}, messages: [], pageContext: null,
    }
  },
}))
mock.module("next/navigation", () => ({
  ...realNavigationModule,
  usePathname: () => pathname,
  useSearchParams: () => new URLSearchParams(),
  useRouter: () => ({ push: () => {}, replace: () => {}, refresh: () => {}, back: () => {}, forward: () => {}, prefetch: () => {} }),
}))
afterAll(() => {
  mock.module("./use-copilot", () => realCopilotModule)
  mock.module("next/navigation", () => realNavigationModule)
})

import { SidePanelProvider } from "@/components/app-shell/side-panel"
import { CopilotDock, dockReserve } from "./copilot-dock"
import { CopilotProvider } from "./use-copilot"

const reserve = () => document.documentElement.style.getPropertyValue("--dock-reserve")
let fetchSpy: ReturnType<typeof spyOn> | null = null

const MART = { id: "mart", name: "Mart Wisman", type: "table", layer: "gold", tableKey: "serving.mart_wisman" }

beforeEach(() => {
  dockPosition = "bottom"
  pathname = "/dashboards/b1/charts/new"
})
afterEach(() => {
  cleanup()
  document.documentElement.style.removeProperty("--dock-reserve")
})

describe("the composer's reserve (owner QA 2026-11-14)", () => {
  it("is the composer's height plus its 16 px offset and a 14 px gap", () => {
    expect(dockReserve(46)).toBe(76)
    expect(dockReserve(60.4)).toBe(90)
  })

  it("is set while the composer shows, from its measured height, and removed when it hides", () => {
    // On `Element.prototype`, where the method lives: a spy on `HTMLElement.prototype` left an own copy
    // there after `mockRestore()`, which hid later files' width stubs (CI full run 2026-11-15).
    const rect = spyOn(Element.prototype, "getBoundingClientRect").mockReturnValue({ height: 46, width: 460, top: 0, left: 0, right: 460, bottom: 46, x: 0, y: 0, toJSON: () => ({}) } as DOMRect)
    try {
      const { unmount } = render(<CopilotDock />)
      expect(reserve()).toBe("76px")
      unmount()
      expect(reserve()).toBe("")
    } finally {
      rect.mockRestore()
    }
  })

  it("is 0 (not set) when the dock hides itself for the Copilot side panel or on a page without it", () => {
    dockPosition = "right"
    render(<CopilotDock />)
    expect(reserve()).toBe("")
    cleanup()
    dockPosition = "bottom"
    pathname = "/copilot"
    render(<CopilotDock />)
    expect(reserve()).toBe("")
  })
})

// Owner QA 2026-11-15: the floating dock's open and close. The motion itself is checked by eye;
// these pin what the motion must not break: where focus goes, Escape, and the draft surviving the
// swap between the pill and the open box.
function mount(expanded = false, withCatalog = false) {
  window.localStorage.setItem("copilot-dock-pos", "bottom")
  window.localStorage.setItem("copilot-dock-exp", expanded ? "1" : "0")
  fetchSpy = spyOn(globalThis, "fetch").mockImplementation((async (input: RequestInfo | URL) => {
    if (withCatalog && String(input).startsWith("/api/catalog")) {
      return new Response(JSON.stringify({ assets: [MART], namespaces: [] }), { status: 200, headers: { "Content-Type": "application/json" } })
    }
    return new Response(JSON.stringify({ sessions: [] }), { status: 200 })
  }) as unknown as typeof fetch)
  render(
    <CopilotProvider>
      <SidePanelProvider>
        <CopilotDock />
      </SidePanelProvider>
    </CopilotProvider>,
  )
}

const pill = () => document.querySelector<HTMLInputElement>("[data-dock-pill] input")
const box = () => document.querySelector<HTMLTextAreaElement>("textarea")
// Compared as a name: a failed `toBe` on two DOM nodes makes the runner print both trees.
const describeFocus = () => (document.activeElement === pill() ? "pill" : document.activeElement?.outerHTML.slice(0, 120))

describe("the floating AI Copilot dock (owner QA 2026-11-15)", () => {
  beforeEach(() => { fakeCopilot = false; pathname = "/dashboards/b_1" })
  afterEach(() => {
    fakeCopilot = true
    fetchSpy?.mockRestore()
    fetchSpy = null
    sendSpy = null
    window.localStorage.clear()
  })

  it("opens from the pill with the focus in the message box", async () => {
    mount()
    const input = await waitFor(() => { const el = pill(); if (!el) throw new Error("no pill"); return el })
    fireEvent.focus(input)
    await waitFor(() => expect(box() !== null).toBe(true))
    expect(document.activeElement === box()).toBe(true)
    expect(screen.getByRole("button", { name: "Collapse panel" })).toBeTruthy()
  })

  it("folds back into the pill on Escape, gives the pill the focus, and does not open again from that focus", async () => {
    mount()
    fireEvent.focus(await waitFor(() => { const el = pill(); if (!el) throw new Error("no pill"); return el }))
    const textarea = await waitFor(() => { const el = box(); if (!el) throw new Error("no box"); return el })
    fireEvent.keyDown(textarea, { key: "Escape" })
    // The open stack stays for its exit, then leaves.
    await waitFor(() => expect(box() === null).toBe(true))
    expect(describeFocus()).toBe("pill")
    expect(screen.queryByRole("button", { name: "Collapse panel" })).toBeNull()
  })

  it("keeps a draft typed in the open box through a close and the next open", async () => {
    mount()
    fireEvent.focus(await waitFor(() => { const el = pill(); if (!el) throw new Error("no pill"); return el }))
    const textarea = await waitFor(() => { const el = box(); if (!el) throw new Error("no box"); return el })
    fireEvent.change(textarea, { target: { value: "rows per day" } })
    fireEvent.click(screen.getByRole("button", { name: "Collapse panel" }))
    await waitFor(() => expect(box() === null).toBe(true))
    expect(pill()?.value).toBe("rows per day")
    fireEvent.click(pill() as HTMLInputElement)
    await waitFor(() => expect(box()?.value).toBe("rows per day"))
  })

  it("keeps the page's reserve while the open box takes over from the pill, and drops it only when the dock goes", async () => {
    mount()
    fireEvent.focus(await waitFor(() => { const el = pill(); if (!el) throw new Error("no pill"); return el }))
    await waitFor(() => expect(box() !== null).toBe(true))
    // The pill leaves after its exit; the box's composer still holds the reserve.
    await waitFor(() => expect(pill() === null).toBe(true))
    expect(reserve() !== "").toBe(true)
    cleanup()
    expect(reserve()).toBe("")
  })

  it("comes back open from the last visit without taking the focus", async () => {
    mount(true)
    await waitFor(() => expect(box() !== null).toBe(true))
    expect(document.activeElement === box()).toBe(false)
  })

  it("leaves an Escape pressed in a menu opened from the dock to that menu", async () => {
    mount()
    fireEvent.focus(await waitFor(() => { const el = pill(); if (!el) throw new Error("no pill"); return el }))
    await waitFor(() => expect(box() !== null).toBe(true))
    fireEvent.click(screen.getByRole("button", { name: "Chat history" }))
    const menu = await screen.findByRole("menu")
    fireEvent.keyDown(menu, { key: "Escape" })
    await new Promise((r) => setTimeout(r, 50))
    expect(box() !== null).toBe(true)
  })

  it("leaves an Escape a popover inside already handled to that popover", async () => {
    mount()
    fireEvent.focus(await waitFor(() => { const el = pill(); if (!el) throw new Error("no pill"); return el }))
    const textarea = await waitFor(() => { const el = box(); if (!el) throw new Error("no box"); return el })
    const handled = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true })
    handled.preventDefault()
    textarea.dispatchEvent(handled)
    await new Promise((r) => setTimeout(r, 50))
    expect(box() !== null).toBe(true)
  })

  it("grows the open stack from its own centre when a wide table is present (AI-165)", async () => {
    mount(true)
    const stack = await waitFor(() => {
      const el = document.querySelector<HTMLElement>('[data-slot="dock-stack"]')
      if (!el) throw new Error("no open stack")
      return el
    })
    expect(stack.className).toContain("justify-self-center")
    expect(stack.className).toContain("has-[table]:max-w-5xl")
  })

  // The two composer mounts must hand the picked mention to the same
  // `send`, just as they hand the draft text to it: a collapse/re-open must
  // not drop a picked mention.
  it("sends a picked mention after a collapse and re-open, not an empty list (AI-165)", async () => {
    sendSpy = mock(() => {})
    mount(false, true)
    fireEvent.focus(await waitFor(() => { const el = pill(); if (!el) throw new Error("no pill"); return el }))
    const textarea = await waitFor(() => { const el = box(); if (!el) throw new Error("no box"); return el })
    fireEvent.change(textarea, { target: { value: "@mar" } })
    const list = await screen.findByRole("listbox", { name: "Tables to mention" })
    fireEvent.click(within(list).getByRole("option", { name: "Mention Mart Wisman" }))
    expect(box()?.value).toBe("@Mart Wisman ")

    fireEvent.click(screen.getByRole("button", { name: "Collapse panel" }))
    // The open stack stays mounted for its exit; wait until the composer has
    // really unmounted, or the old instance would still hold the mentions.
    await waitFor(() => { if (box() !== null || pill() === null) throw new Error("stack still mounted after collapse") })
    expect(pill()?.value).toBe("@Mart Wisman ")
    fireEvent.click(pill() as HTMLInputElement)
    await waitFor(() => { if (box() === null) throw new Error("no box after re-open") })
    expect(box()?.value).toBe("@Mart Wisman ")

    // The pill is still leaving, so there are two Send buttons briefly.
    const openStack = document.querySelector<HTMLElement>('[data-slot="dock-stack"]')
    if (!openStack) throw new Error("no open stack after re-open")
    fireEvent.click(within(openStack).getByRole("button", { name: "Send" }))
    expect(sendSpy).toHaveBeenCalledWith("@Mart Wisman", undefined, {
      mentions: [{ kind: "table", key: MART.tableKey, name: MART.name }],
    })
  })

  // Reviewer finding F1 (AI-165 follow-up): the collapsed pill used to write the
  // draft without pruning mentions, so a token deleted in the pill still sent.
  it("sends no mention when the token is deleted in the pill before re-opening (F1)", async () => {
    sendSpy = mock(() => {})
    mount(false, true)
    fireEvent.focus(await waitFor(() => { const el = pill(); if (!el) throw new Error("no pill"); return el }))
    const textarea = await waitFor(() => { const el = box(); if (!el) throw new Error("no box"); return el })
    fireEvent.change(textarea, { target: { value: "Show @mar" } })
    const list = await screen.findByRole("listbox", { name: "Tables to mention" })
    fireEvent.click(within(list).getByRole("option", { name: "Mention Mart Wisman" }))
    expect(box()?.value).toBe("Show @Mart Wisman ")

    fireEvent.click(screen.getByRole("button", { name: "Collapse panel" }))
    // The open stack stays mounted for its exit; wait until it has really left.
    await waitFor(() => { if (box() !== null || pill() === null) throw new Error("stack still mounted after collapse") })
    expect(pill()?.value).toBe("Show @Mart Wisman ")

    // Backspace inside the token in the pill: the text no longer holds the
    // token, but the non-empty text still opens the dock via `open()`.
    fireEvent.change(pill() as HTMLInputElement, { target: { value: "Show " } })
    await waitFor(() => { if (box() === null) throw new Error("no box after pill edit") })
    expect(box()?.value).toBe("Show ")

    // Enter in the open box without a further edit sends what is visible.
    const openBox = box()!
    openBox.setSelectionRange(openBox.value.length, openBox.value.length)
    fireEvent.keyDown(openBox, { key: "Enter" })
    expect(sendSpy).toHaveBeenCalledWith("Show", undefined, { mentions: [] })
  })
})

describe("the dock stays centred over the content area (AI-165)", () => {
  it("centres the row over --content-left, growing symmetrically with no right-only offset", () => {
    const { container } = render(<CopilotDock />)
    const row = container.querySelector('[data-slot="dock-row"]') as HTMLElement
    expect(row).toBeTruthy()
    expect(row.className).toContain("left-(--content-left,0px)")
    expect(row.className).toContain("right-0")
    expect(row.className).toContain("justify-center")
    expect(row.className).not.toMatch(/(?:^|\s)(?:ml|mr|ms|me)-auto/)
    expect(row.className).not.toContain("translate-x-")

    const cell = row.querySelector('[data-slot="dock-cell"]') as HTMLElement
    expect(cell).toBeTruthy()
    expect(cell.className).toContain("justify-items-center")
    expect(cell.className).toContain("max-w-5xl")
  })
})
