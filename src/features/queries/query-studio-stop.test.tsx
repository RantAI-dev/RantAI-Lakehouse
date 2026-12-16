// BI-5 (plan D5, feature decision 4): Stop in Query Studio. This renders the real page. Its two providers (`AuthProvider`, `CopilotProvider`) and
// its child panels reach the network only through `fetch` and the service
// objects, which are spied here, so nothing leaves the test.
// `next/navigation` is stubbed before any import resolves (`mock.module` is
// hoisted), and `TableProviders` supplies the URL state the results table
// needs, as the root layout does.
mock.module("next/navigation", () => ({
  usePathname: () => "/query-studio",
  useSearchParams: () => new URLSearchParams(),
  useRouter: () => ({
    push: () => {},
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import { TableProviders } from "@/components/app-shell/table-providers"
import { AuthProvider } from "@/features/auth/auth-provider"
import { CopilotProvider } from "@/features/copilot/use-copilot"
import { assetService, lakehouseService, queryService } from "@/services"
import { ServiceError } from "@/services/errors"
import { queryDraftKey } from "@/lib/query-draft"
import { QueryStudioPage } from "./query-studio-page"
import { forgetAllRuns } from "./studio-run-store"

afterEach(() => {
  cleanup()
  // QS-18 (d): runs are held in module memory across a trip away.
  forgetAllRuns()
  mock.restore()
  window.localStorage.clear()
})

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } })

/** Answers the session and the Copilot sessions list; everything else is an empty success. */
function stubNetwork() {
  spyOn(globalThis, "fetch").mockImplementation((async (input: RequestInfo | URL) => {
    const path = String(input)
    if (path.includes("/api/auth/me")) {
      return json({ id: "u1", name: "Analyst", email: null, roles: ["Analyst"], permissions: [], tenants: [] })
    }
    if (path.includes("/api/ai/sessions")) return json({ sessions: [] })
    return json({})
  }) as unknown as typeof fetch)
  spyOn(queryService, "estimate").mockRejectedValue(new ServiceError("unavailable", "no estimate"))
  spyOn(assetService, "listAssets").mockResolvedValue([])
  spyOn(lakehouseService, "listNamespaces").mockResolvedValue([])
}

/** Seeds the editor with a statement and opens the SQL tab, the way a saved draft would. */
function seedDraft(sql: string) {
  window.localStorage.setItem(queryDraftKey("u1", null), JSON.stringify({ sql, question: "", tab: "sql" }))
}

function renderPage() {
  return render(
    <AuthProvider>
      <TableProviders>
        <CopilotProvider>
          <QueryStudioPage />
        </CopilotProvider>
      </TableProviders>
    </AuthProvider>,
  )
}


describe("QueryStudioPage Stop (BI-5)", () => {
  it("sends the run an id, and Stop asks the server to cancel that run, then aborts the request", async () => {
    stubNetwork()
    let seen: { runId?: string; signal?: AbortSignal } = {}
    spyOn(queryService, "run").mockImplementation(((_sql: string, options: { runId?: string }, signal?: AbortSignal) => {
      seen = { runId: options.runId, signal }
      return new Promise(() => {})
    }) as never)
    // BI-63: the abort waits for the cancel's answer, so the test holds it.
    let answer: () => void = () => {}
    const cancel = spyOn(queryService, "cancel").mockImplementation(
      () => new Promise((resolve) => { answer = () => resolve({ stopped: 1 }) }),
    )
    seedDraft("SELECT sleep(100)")
    renderPage()

    const runButton = await screen.findByRole("button", { name: "Run" })
    await waitFor(() => expect((runButton as HTMLButtonElement).disabled).toBe(false))
    fireEvent.click(runButton)
    const stop = await screen.findByRole("button", { name: "Stop" })
    expect(seen.runId).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
    expect(seen.signal?.aborted).toBe(false)

    fireEvent.click(stop)
    expect(cancel).toHaveBeenCalledTimes(1)
    expect(cancel.mock.calls[0][0]).toBe(seen.runId as string)
    // "Stopped" shows at once, but the request is not aborted before the
    // server has answered the cancel: an aborted request is what used to
    // keep the run out of the history (BI-5-AC2).
    await waitFor(() => expect(screen.queryByRole("button", { name: "Stop" })).toBeNull())
    expect(seen.signal?.aborted).toBe(false)
    answer()
    await waitFor(() => expect(seen.signal?.aborted).toBe(true))
  })

  it("still aborts when the server has no cancel route yet", async () => {
    stubNetwork()
    let signal: AbortSignal | undefined
    spyOn(queryService, "run").mockImplementation(((_s: string, _o: unknown, sig?: AbortSignal) => {
      signal = sig
      return new Promise(() => {})
    }) as never)
    spyOn(queryService, "cancel").mockRejectedValue(new ServiceError("not_found", "Not found"))
    seedDraft("SELECT 1")
    renderPage()
    const runButton = await screen.findByRole("button", { name: "Run" })
    await waitFor(() => expect((runButton as HTMLButtonElement).disabled).toBe(false))
    fireEvent.click(runButton)
    fireEvent.click(await screen.findByRole("button", { name: "Stop" }))
    await waitFor(() => expect(signal?.aborted).toBe(true))
  })

  it("sends each Run all statement its own id, and Stop cancels the one in flight and leaves the rest not run", async () => {
    stubNetwork()
    const seen: Array<{ runId?: string; signal?: AbortSignal }> = []
    spyOn(queryService, "run").mockImplementation(((_s: string, options: { runId?: string }, signal?: AbortSignal) => {
      seen.push({ runId: options.runId, signal })
      return new Promise(() => {})
    }) as never)
    const cancel = spyOn(queryService, "cancel").mockResolvedValue({ stopped: 1 })
    seedDraft("SELECT 1;\nSELECT 2;")
    renderPage()

    const runButton = await screen.findByRole("button", { name: "Run all" })
    await waitFor(() => expect((runButton as HTMLButtonElement).disabled).toBe(false))
    fireEvent.click(runButton)
    fireEvent.click(await screen.findByRole("button", { name: "Stop" }))

    // The first statement was the one in flight; the second never started.
    expect(seen.length).toBe(1)
    expect(cancel).toHaveBeenCalledTimes(1)
    expect(cancel.mock.calls[0][0]).toBe(seen[0].runId as string)
    await waitFor(() => expect(seen[0].signal?.aborted).toBe(true))
    await waitFor(() => expect(screen.queryByRole("button", { name: "Stop" })).toBeNull())
  })
})
