import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import { afterEach, describe, expect, it, mock } from "bun:test"
import { SessionsPanel } from "./sessions-page"
import { formatDateTime } from "@/lib/format"

const TWO_HOURS = 2 * 60 * 60 * 1000
const TWELVE_AND_A_HALF_HOURS = 12.5 * 60 * 60 * 1000

/**
 * One `GET /api/auth/sessions` row. `current` is the API's additive flag
 * (`QA LH-ADM-19-02`, ADM-22): `false` unless a test says otherwise.
 */
function session(overrides: Record<string, unknown> = {}) {
  return {
    id: "s1",
    userId: "u1",
    userName: "Rina Wijaya",
    createdAt: new Date(Date.now() - TWO_HOURS).toISOString(),
    expiresAt: new Date(Date.now() + TWELVE_AND_A_HALF_HOURS).toISOString(),
    createdIp: null,
    userAgent: null,
    current: false,
    ...overrides,
  }
}

const originalFetch = global.fetch

type FetchCall = {
  url: string
  method: string
}

let fetchCalls: FetchCall[] = []

afterEach(() => {
  // `@testing-library/react` v16 stopped auto-cleaning between tests, so
  // the previous `it`'s `<SessionsPanel />` would otherwise still be in
  // the DOM when the next `it` rendered — `getByRole("button", { name:
  // /revoke/i })` would then find two matching buttons and throw
  // "Found multiple elements". The sso and connector tests don't hit
  // this because their assertions are text-based and never exact-match
  // duplicates; the Revoke button is the first role-and-name query in
  // the suite.
  cleanup()
  global.fetch = originalFetch
  fetchCalls = []
})

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  })
}

/**
 * Stubs `GET /api/auth/sessions` to `sessionsBody` and
 * `DELETE /api/auth/sessions/<id>` to an empty 204 — the two routes
 * `SessionsPanel` actually exercises. Every other path returns an empty
 * 200 so a stray fetch surfaces in the failure message rather than a
 * swallowed `undefined`. Records every call so the test can assert the
 * page refetches the list after a successful revoke (the "no stale row"
 * guarantee from `useService`'s `reload()`).
 */
function mockSessions(sessionsBody: unknown): void {
  fetchCalls = []
  global.fetch = mock(
    async (input: RequestInfo | URL, init?: RequestInit) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url
      const method = init?.method ?? "GET"
      fetchCalls.push({ url, method })
      if (url.includes("/api/auth/sessions") && method === "DELETE") {
        return new Response(null, { status: 204 })
      }
      if (url.includes("/api/auth/sessions") && method === "GET") {
        return jsonResponse(sessionsBody)
      }
      return new Response("{}", { status: 200 })
    },
  ) as unknown as typeof fetch
}

describe("SessionsPanel (list + revoke)", () => {
  it("asks before revoking, naming the person and the browser", async () => {
    mockSessions([session({ id: "s1", userAgent: "QA-Browser/1.0" })])
    render(<SessionsPanel />)
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    fireEvent.click(screen.getByRole("button", { name: /revoke/i }))
    // QA LH-ADM-19-02 (ADM-22): one click must not end a session — there is
    // no undo. The confirmation names the person and the device before
    // anything is sent.
    expect(fetchCalls.some((c) => c.method === "DELETE")).toBe(false)
    const dialog = await screen.findByRole("dialog")
    expect(within(dialog).getByText(/Rina Wijaya/)).toBeDefined()
    expect(within(dialog).getByText(/QA-Browser\/1\.0/)).toBeDefined()
    fireEvent.click(within(dialog).getByRole("button", { name: "Revoke session" }))
    await waitFor(() => {
      const deleteCall = fetchCalls.find(
        (c) => c.method === "DELETE" && c.url.endsWith("/api/auth/sessions/s1"),
      )
      expect(deleteCall).toBeDefined()
    })
  })

  it("lists sessions and revokes the one the confirmation names", async () => {
    mockSessions([
      {
        id: "s1",
        userId: "u1",
        userName: "Rina Wijaya",
        createdAt: "2026-01-01T00:00:00.000Z",
        expiresAt: "2026-01-02T00:00:00.000Z",
        createdIp: null,
        userAgent: null,
        current: false,
      },
    ])
    render(<SessionsPanel />)
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    fireEvent.click(screen.getByRole("button", { name: /revoke/i }))
    const dialog = await screen.findByRole("dialog")
    fireEvent.click(within(dialog).getByRole("button", { name: "Revoke session" }))
    await waitFor(() => {
      const deleteCall = fetchCalls.find(
        (c) => c.method === "DELETE" && c.url.endsWith("/api/auth/sessions/s1"),
      )
      expect(deleteCall).toBeDefined()
    })
  })

  it("marks the session in use as This session, and only that row", async () => {
    mockSessions([
      session({ id: "s1", userName: "Rina Wijaya", current: true }),
      session({ id: "s2", userName: "Bayu Pratama", current: false }),
    ])
    render(<SessionsPanel />)
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    const rows = screen.getAllByRole("row")
    const mine = rows.find((r) => r.textContent?.includes("Rina Wijaya"))
    const other = rows.find((r) => r.textContent?.includes("Bayu Pratama"))
    expect(within(mine!).getByText("This session")).toBeDefined()
    expect(within(other!).queryByText("This session")).toBeNull()
    expect(screen.getAllByText("This session")).toHaveLength(1)
  })

  it("refreshes the list after a successful revoke so a stale row does not linger", async () => {
    mockSessions([
      {
        id: "s1",
        userId: "u1",
        userName: "Rina Wijaya",
        createdAt: "2026-01-01T00:00:00.000Z",
        expiresAt: "2026-01-02T00:00:00.000Z",
        createdIp: null,
        userAgent: null,
        current: false,
      },
    ])
    render(<SessionsPanel />)
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    const callsBeforeRevoke = fetchCalls.filter(
      (c) => c.url.includes("/api/auth/sessions") && c.method === "GET",
    ).length
    fireEvent.click(screen.getByRole("button", { name: /revoke/i }))
    const dialog = await screen.findByRole("dialog")
    fireEvent.click(within(dialog).getByRole("button", { name: "Revoke session" }))
    await waitFor(() => {
      const callsAfterRevoke = fetchCalls.filter(
        (c) => c.url.includes("/api/auth/sessions") && c.method === "GET",
      ).length
      expect(callsAfterRevoke).toBeGreaterThan(callsBeforeRevoke)
    })
  })

  it("shows an ErrorState when the list call fails", async () => {
    global.fetch = mock(async () => {
      throw new Error("boom")
    }) as unknown as typeof fetch
    render(<SessionsPanel />)
    // `<ErrorState>` renders a `role="status"` shell (see
    // `components/patterns/page-states.tsx`), not `role="alert"`; this is
    // what the test asserts on so it stays in sync with the shared
    // pattern rather than a one-off variant.
    await waitFor(() => expect(screen.getByRole("status")).toBeDefined())
  })
})

/**
 * `ADM-14` (QA `LH-SEC-5-01`): the two things the row could not say — when a
 * session expires, and the browser it was created from.
 */
describe("SessionsPanel (expiry and browser)", () => {
  it("shows when a session expires as a time and as the time left", async () => {
    const row = session({})
    mockSessions([row])
    render(<SessionsPanel />)
    await waitFor(() => expect(screen.getByText("Rina Wijaya")).toBeDefined())
    // `ADM-14` D12: the first line is the moment, the second is how long is
    // left. Before this, the cell was a relative age and read "just now" for
    // every session, because its expiry is in the future.
    expect(screen.getByText(formatDateTime(row.expiresAt))).toBeDefined()
    expect(screen.getByText("in 12h")).toBeDefined()
    expect(screen.queryByText("just now")).toBeNull()
  })

  it("shows the browser a session was created from and says when nothing was recorded", async () => {
    mockSessions([
      session({ id: "s1", userAgent: "QA-Browser/1.0" }),
      session({ id: "s2", userName: "Bayu Pratama" }),
    ])
    render(<SessionsPanel />)
    await waitFor(() => expect(screen.getByText("QA-Browser/1.0")).toBeDefined())
    // Both addresses are null and the older session's browser is not
    // recorded either: two addresses and one browser.
    expect(screen.getAllByText("Not recorded")).toHaveLength(3)
  })

  // QA LH-SEC-5-01 / LH-ADM-19-02 (ADM-29): the IP column shows the
  // recorded address (IPv4 or IPv6) and keeps "Not recorded" only for null.
  it("shows the recorded client IP address", async () => {
    mockSessions([
      session({ id: "s1", createdIp: "203.0.113.7", userAgent: "QA-Browser/1.0" }),
      session({ id: "s2", userName: "Bayu Pratama", createdIp: "2001:db8::1", userAgent: "QA-Browser/2.0" }),
      session({ id: "s3", userName: "Sari", createdIp: null, userAgent: "QA-Browser/3.0" }),
    ])
    render(<SessionsPanel />)
    await waitFor(() => expect(screen.getByText("203.0.113.7")).toBeDefined())
    expect(screen.getByText("2001:db8::1")).toBeDefined()
    expect(screen.getAllByText("Not recorded")).toHaveLength(1)
  })
})