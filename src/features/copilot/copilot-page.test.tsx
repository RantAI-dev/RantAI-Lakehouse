/**
 * `AI-24` D2: the title bar of `/copilot` shows the open conversation's own
 * title, not a lookup in the newest 20 conversations the history menus list —
 * a conversation reopened from History is usually older than those.
 *
 * `next/navigation` is stubbed at the module boundary: the page reads the
 * address (`useSearchParams`) to open the conversation a link names, and
 * rewrites it (`useRouter`), and neither hook has a Router context here.
 */
mock.module("next/navigation", () => ({
  usePathname: () => "/copilot",
  useSearchParams: () => new URLSearchParams("id=old"),
  useRouter: () => ({
    push: () => {},
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { act, cleanup, render, screen, waitFor } from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, it, mock } from "bun:test"
import * as React from "react"
import { CopilotPage } from "./copilot-page"
import { CopilotProvider, useCopilot } from "./use-copilot"

const originalFetch = globalThis.fetch

beforeEach(() => {
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === "string" ? input : String(input)
    if (init?.method === "PATCH") {
      const sent = JSON.parse(String(init.body)) as { id?: string; title?: string }
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, id: sent.id, title: sent.title }),
      } as unknown as Response
    }
    if (url.startsWith("/api/ai/sessions?") && url.includes("id=old")) {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          session: {
            id: "old",
            title: "Quarterly revenue",
            mode: "ask",
            messages: [{ id: "u1", role: "user", content: "How was revenue?" }],
          },
        }),
      } as unknown as Response
    }
    if (url.startsWith("/api/ai/sessions")) {
      return {
        ok: true,
        status: 200,
        json: async () => ({ sessions: [], hasMore: false, nextOffset: null, counts: {} }),
      } as unknown as Response
    }
    return { ok: true, status: 200, json: async () => ({}) } as unknown as Response
  }) as typeof fetch
})

afterEach(() => {
  cleanup()
  globalThis.fetch = originalFetch
})

type Copilot = ReturnType<typeof useCopilot>
let copilot: Copilot | null = null

function Harness() {
  const api = useCopilot()
  React.useEffect(() => {
    copilot = api
  }, [api])
  return null
}

function renderPage() {
  render(
    <CopilotProvider>
      <Harness />
      <CopilotPage />
    </CopilotProvider>,
  )
}

describe("the /copilot title bar (AI-24)", () => {
  // Owner QA 2026-11-15: no visible thread title; the heading stays for screen readers.
  it("keeps the thread title as the page's heading, visually hidden", async () => {
    renderPage()
    await waitFor(() => expect(copilot?.sessionId).toBe("old"))
    const h1 = await screen.findByRole("heading", { level: 1, name: "Quarterly revenue" })
    expect(h1.className).toContain("sr-only")
    expect(h1.parentElement?.className).not.toContain("h-9")
  })

  it("shows the opened conversation's title, though it is not among the newest 20", async () => {
    renderPage()
    await waitFor(() => expect(copilot?.sessionId).toBe("old"))
    await waitFor(() => expect(screen.getByRole("heading", { level: 1 }).textContent).toBe("Quarterly revenue"))
  })

  it("shows the new title as soon as the open conversation is renamed", async () => {
    renderPage()
    await waitFor(() => expect(copilot?.sessionId).toBe("old"))

    await act(async () => {
      await copilot!.renameSession("old", "Board plan")
    })

    await waitFor(() => expect(screen.getByRole("heading", { level: 1 }).textContent).toBe("Board plan"))
  })
})

describe("the /copilot scroll layout (AI-165)", () => {
  it("scrolls in the main area, not in the centred column, and keeps the composer out of the scroller", async () => {
    renderPage()
    await waitFor(() => expect(copilot?.sessionId).toBe("old"))

    const scroller = document.querySelector('[data-slot="copilot-scroll"]') as HTMLElement
    expect(scroller).toBeTruthy()
    expect(scroller.className).toContain("overflow-y-auto")
    expect(scroller.className).toContain("overflow-x-hidden")

    const column = scroller.querySelector('[data-slot="copilot-column"]') as HTMLElement
    expect(column).toBeTruthy()
    expect(column.className).toContain("mx-auto")
    expect(column.className).toContain("max-w-5xl")
    expect(column.className).not.toContain("overflow-y-auto")

    const composer = document.querySelector('[data-slot="chat-composer"]') as HTMLElement
    expect(composer).toBeTruthy()
    expect(scroller.contains(composer)).toBe(false)
  })
})
