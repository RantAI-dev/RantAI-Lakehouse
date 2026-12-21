import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { chooseOption } from "@/components/patterns/select-field.testing"
import { afterEach, beforeEach, describe, expect, it, mock } from "bun:test"
import { ShareDialog } from "./share-dialog"

const originalFetch = global.fetch
const originalExec = document.execCommand
const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard")

beforeEach(() => {
  localStorage.clear()
})

afterEach(() => {
  global.fetch = originalFetch
  document.execCommand = originalExec
  if (originalClipboard) Object.defineProperty(navigator, "clipboard", originalClipboard)
  else Reflect.deleteProperty(navigator, "clipboard")
  localStorage.clear()
  cleanup()
})

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } })
}

type Call = { url: string; method: string; body: unknown }

const INFO = {
  enabled: true,
  supported: true,
  sampleToken: "sample.token.value",
  maxLifetimeSeconds: 7200,
  revokedBefore: null as number | null,
  allowedOrigins: [] as string[],
}

/**
 * Serves the dialog's reads from `info` and answers each write with
 * `onWrite`, recording every call.
 */
function stub(
  info: Record<string, unknown> | "fail",
  onWrite: (call: Call) => Response = () => json({ ok: true }),
): Call[] {
  const calls: Call[] = []
  global.fetch = mock(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    const method = init?.method ?? "GET"
    const body = init?.body ? JSON.parse(String(init.body)) : undefined
    const call = { url, method, body }
    calls.push(call)
    if (url.startsWith("/api/dashboard/embed-info")) {
      return info === "fail" ? json({ error: "x" }, 500) : json(info)
    }
    if (url === "/api/dashboard/boards" && method === "GET") return json({ boards: [{ id: "b_1", publicToken: "" }] })
    // BI-19 part B1: the People panel reads who has access when the dialog opens.
    if (url.startsWith("/api/dashboard/access") && method === "GET") {
      return json({ kind: "board", id: "b_1", yourLevel: "manage", restricted: false, rules: [], inherited: [], restrictedAbove: [] })
    }
    return onWrite(call)
  }) as unknown as typeof fetch
  return calls
}

function open() {
  render(<ShareDialog board="b_1" dashName="Sales" open onOpenChange={() => {}} />)
}

const writes = (calls: Call[]) => calls.filter((c) => c.method !== "GET")

describe("ShareDialog: switched-off embed module (ADM-5 review fix S3)", () => {
  it("hides public-link and signed-embedding controls and does not read embed-info", async () => {
    const calls = stub(INFO)
    render(<ShareDialog board="b_1" dashName="Sales" open onOpenChange={() => {}} embedDisabled />)
    await screen.findByText("People")
    expect(screen.queryByText("Public link")).toBeNull()
    expect(screen.queryByLabelText("Signed embedding")).toBeNull()
    expect(calls.some((call) => call.url.includes("/api/dashboard/embed-info"))).toBe(false)
  })
})

describe("ShareDialog: signed embedding (SEC-12)", () => {
  it("says signed embedding is not configured when the server has no secret, and offers no token or withdrawal", async () => {
    stub({ enabled: true, supported: false, reason: "embedding is not configured", maxLifetimeSeconds: 86400, revokedBefore: null, allowedOrigins: [] })
    open()
    await screen.findByText(/Signed embedding is not configured on this server/)
    expect(screen.queryByText("Sign a token (server-side)")).toBeNull()
    expect(screen.queryByText("Withdraw all embed tokens")).toBeNull()
    expect(screen.queryByText(/Preview signed embed/)).toBeNull()
  })

  it("a state that cannot be loaded is an error, not 'not configured'", async () => {
    stub("fail")
    open()
    await screen.findByText(/could not be loaded/)
    expect(screen.queryByText(/is not configured on this server/)).toBeNull()
  })

  it("states the token rules with the limit the server reported", async () => {
    stub(INFO)
    open()
    await screen.findByText(/may live at most 2 hours/)
    expect(screen.getByText(/at most 7200 \(2 hours\)/)).toBeDefined()
  })

  it("asks for confirmation before withdrawing all tokens, and cancelling sends nothing", async () => {
    const calls = stub(INFO)
    open()
    fireEvent.click(await screen.findByText("Withdraw all embed tokens"))
    await screen.findByText(/stops working, within a minute/)
    fireEvent.click(screen.getByText("Cancel"))
    expect(screen.queryByText(/stops working, within a minute/)).toBeNull()
    expect(writes(calls)).toHaveLength(0)
  })

  it("withdraws all tokens once confirmed and says the result", async () => {
    const calls = stub(INFO, () => json({ ok: true, embedRevokedBefore: 1_700_000_000 }))
    open()
    fireEvent.click(await screen.findByText("Withdraw all embed tokens"))
    fireEvent.click(await screen.findByText("Withdraw all"))
    await screen.findByText(/All embed tokens issued so far are withdrawn/)
    expect(writes(calls)).toEqual([{ url: "/api/dashboard/boards", method: "PUT", body: { id: "b_1", embedRevokeAll: true } }])
    expect(screen.getByText(/Tokens issued before .* are withdrawn\./)).toBeDefined()
  })

  it("shows the refusal as the sentence that names the permission when withdrawing is not allowed", async () => {
    stub(INFO, () => json({ error: "permission_denied: dashboard:write" }, 403))
    open()
    fireEvent.click(await screen.findByText("Withdraw all embed tokens"))
    fireEvent.click(await screen.findByText("Withdraw all"))
    await screen.findByText("You don't have access. This needs the dashboard:write permission.")
    expect(document.body.textContent).not.toMatch(/permission_denied/)
  })

  it("withdraws one pasted token and reports its id", async () => {
    const calls = stub(INFO, () => json({ ok: true, withdrawn: "j-1" }))
    open()
    fireEvent.change(await screen.findByLabelText("Token to withdraw"), { target: { value: "  a.b.c  " } })
    fireEvent.click(screen.getByText("Withdraw this token"))
    await screen.findByText(/Token withdrawn \(id j-1\)/)
    expect(writes(calls)).toEqual([
      { url: "/api/dashboard/embed-revoke", method: "POST", body: { board: "b_1", token: "a.b.c" } },
    ])
  })

  it("tells the user a token without an id cannot be withdrawn on its own", async () => {
    stub(INFO, () => json({ error: "that token has no id (jti), so it cannot be withdrawn on its own; withdraw all the dashboard's embed tokens instead." }, 400))
    open()
    fireEvent.change(await screen.findByLabelText("Token to withdraw"), { target: { value: "a.b.c" } })
    fireEvent.click(screen.getByText("Withdraw this token"))
    await screen.findByText(/no id \(jti\)/)
  })
})

describe("ShareDialog: sites allowed to show embeds (SEC-12)", () => {
  it("says no site can show the embed while the list is empty", async () => {
    stub(INFO)
    open()
    await screen.findByText("No site is allowed yet, so the embed cannot be shown anywhere.")
  })

  it("lists the stored sites", async () => {
    stub({ ...INFO, allowedOrigins: ["https://app.example.com"] })
    open()
    await screen.findByText("https://app.example.com")
    expect(screen.queryByText(/No site is allowed yet/)).toBeNull()
  })

  it("adds a site, saves the list and shows what the server stored", async () => {
    const calls = stub(INFO, () => json({ ok: true, embedOrigins: ["https://app.example.com"] }))
    open()
    fireEvent.change(await screen.findByLabelText("Site to allow"), { target: { value: "https://App.example.com" } })
    fireEvent.click(screen.getByText("Add"))
    fireEvent.click(screen.getByText("Save sites"))
    await screen.findByText("Saved")
    expect(writes(calls)).toEqual([
      { url: "/api/dashboard/boards", method: "PUT", body: { id: "b_1", embedOrigins: ["https://app.example.com"] } },
    ])
    await screen.findByText("https://app.example.com")
  })

  it("an invalid site never becomes a chip and nothing is sent", async () => {
    const calls = stub(INFO)
    open()
    fireEvent.change(await screen.findByLabelText("Site to allow"), { target: { value: "*" } })
    fireEvent.click(screen.getByText("Add"))
    await screen.findByText(/Wildcards are not accepted/)
    expect(screen.queryByLabelText("Remove *")).toBeNull()
    expect(screen.queryByText("Save sites")).toBeNull()
    expect(writes(calls)).toHaveLength(0)
  })

  it("shows the server's message when it refuses a site the page accepted", async () => {
    stub(INFO, () => json({ error: "the server does not like that site" }, 400))
    open()
    fireEvent.change(await screen.findByLabelText("Site to allow"), { target: { value: "https://ok.example" } })
    fireEvent.click(screen.getByText("Add"))
    fireEvent.click(screen.getByText("Save sites"))
    await screen.findByText(/the server does not like that site/)
    expect(screen.getByLabelText("Remove https://ok.example")).toBeDefined()
  })

  it("shows Save sites only once the list differs from the saved one", async () => {
    stub({ ...INFO, allowedOrigins: ["https://a.example"] })
    open()
    await screen.findByText("https://a.example")
    expect(screen.queryByText("Save sites")).toBeNull()
    fireEvent.click(screen.getByLabelText("Remove https://a.example"))
    expect(screen.getByText("Save sites")).toBeDefined()
  })

  it("removing a site and saving sends the shorter list", async () => {
    const calls = stub({ ...INFO, allowedOrigins: ["https://a.example", "https://b.example"] }, () => json({ ok: true, embedOrigins: ["https://b.example"] }))
    open()
    fireEvent.click(await screen.findByLabelText("Remove https://a.example"))
    fireEvent.click(screen.getByText("Save sites"))
    await waitFor(() => expect(writes(calls)).toHaveLength(1))
    expect(writes(calls)[0].body).toEqual({ id: "b_1", embedOrigins: ["https://b.example"] })
  })
})

describe("ShareDialog: layout and copying", () => {
  it("shows the sample token in a read-only field with Copy token and Preview", async () => {
    stub(INFO)
    open()
    const field = (await screen.findByLabelText("Sample token")) as HTMLInputElement
    expect(field.value).toBe("sample.token.value")
    expect(field.readOnly).toBe(true)
    expect(screen.getByText("Copy token")).toBeDefined()
    expect(screen.getByText(/Preview/).getAttribute("href")).toContain("/embed/signed/sample.token.value")
  })

  it("keeps the signing code and the withdraw tools collapsed until opened", async () => {
    stub(INFO)
    open()
    await screen.findByLabelText("Sample token")
    for (const title of ["How to sign a token", "Withdraw tokens"]) {
      const details = screen.getByText(title).closest("details") as HTMLDetailsElement
      expect(details.open).toBe(false)
    }
  })

  it("says when the last withdrawal was, beside the closed Withdraw tokens title", async () => {
    stub({ ...INFO, revokedBefore: Math.floor(Date.now() / 1000) - 3 * 3600 })
    open()
    await screen.findByText("last withdrawn 3 hours ago")
  })

  it("with no secret the toggle is disabled and the section is one line", async () => {
    stub({ enabled: false, supported: false, reason: "embedding is not configured", maxLifetimeSeconds: 86400, revokedBefore: null, allowedOrigins: [] })
    open()
    await screen.findByText(/is not configured on this server/)
    expect((screen.getByLabelText("Signed embedding") as HTMLElement).getAttribute("aria-disabled") === "true" ||
      (screen.getByLabelText("Signed embedding") as HTMLButtonElement).disabled).toBe(true)
    expect(screen.queryByLabelText("Sample token")).toBeNull()
  })

  it("copies the sample token on an insecure origin through the textarea fallback", async () => {
    stub(INFO)
    Object.defineProperty(navigator, "clipboard", { value: undefined, configurable: true })
    let copied = ""
    document.execCommand = mock(() => {
      copied = (document.activeElement as HTMLTextAreaElement).value
      return true
    }) as unknown as typeof document.execCommand
    open()
    fireEvent.click(await screen.findByText("Copy token"))
    await screen.findByText("Copied")
    expect(copied).toBe("sample.token.value")
  })

  it("says so when copying did not work, and never shows Copied", async () => {
    stub(INFO)
    Object.defineProperty(navigator, "clipboard", { value: undefined, configurable: true })
    document.execCommand = mock(() => false) as unknown as typeof document.execCommand
    open()
    fireEvent.click(await screen.findByText("Copy token"))
    await screen.findByText(/Could not copy — select the text and copy it/)
    expect(screen.queryByText("Copied")).toBeNull()
  })
})

describe("ShareDialog: embed publisher coverage guard (SEC-90)", () => {
  // SEC-90 Opus R1 review fix (SHOULD-FIX 4): pinned verbatim to
  // `dashboard_visibility::EMBED_COVERAGE_OBLIGATIONS`.
  const COVERAGE_REASON =
    "Signed embeds read as the Dashboard Viewer role, which does not apply your account's column masks or row filters on this dashboard."

  it("shows the coverage refusal reason instead of 'not configured', omits the sample token, and disables turning embedding on", async () => {
    stub({
      enabled: false,
      supported: false,
      reason: COVERAGE_REASON,
      maxLifetimeSeconds: 86400,
      revokedBefore: null,
      allowedOrigins: [],
    })
    open()
    await screen.findByText(COVERAGE_REASON)
    expect(screen.queryByText(/EMBED_SECRET/)).toBeNull()
    expect(screen.queryByLabelText("Sample token")).toBeNull()
    expect(screen.queryByText("Withdraw all embed tokens")).toBeNull()
    expect(screen.queryByText("Sites allowed to show embeds")).toBeNull()
    const toggle = screen.getByLabelText("Signed embedding") as HTMLButtonElement
    expect(toggle.getAttribute("aria-disabled") === "true" || toggle.disabled).toBe(true)
  })

  it("still allows turning embedding off and withdrawing tokens when it is already enabled and the caller is narrower (SHOULD-FIX 3)", async () => {
    const calls = stub(
      {
        enabled: true,
        supported: false,
        reason: COVERAGE_REASON,
        maxLifetimeSeconds: 86400,
        revokedBefore: null,
        allowedOrigins: [],
      },
      (call) => {
        if ((call.body as Record<string, unknown> | undefined)?.embedRevokeAll) {
          return json({ ok: true, embedRevokedBefore: 1_700_000_000 })
        }
        return json({ ok: true })
      },
    )
    open()
    await screen.findByText(COVERAGE_REASON)
    expect(screen.queryByLabelText("Sample token")).toBeNull()
    expect(screen.getByText("Withdraw tokens")).toBeDefined()
    // SEC-111: the narrower manager is not offered the allowed-sites editor
    // on an already-enabled board (the server refuses the write too).
    expect(screen.queryByText("Sites allowed to show embeds")).toBeNull()

    fireEvent.click(screen.getByText("Withdraw all embed tokens"))
    fireEvent.click(await screen.findByText("Withdraw all"))
    await screen.findByText(/All embed tokens issued so far are withdrawn/)
    expect(writes(calls)[0]).toEqual({
      url: "/api/dashboard/boards",
      method: "PUT",
      body: { id: "b_1", embedRevokeAll: true },
    })

    const toggle = screen.getByLabelText("Signed embedding") as HTMLButtonElement
    expect(Boolean(toggle.getAttribute("aria-disabled") === "true" || toggle.disabled)).toBe(false)
    fireEvent.click(toggle)
    await waitFor(() => expect(writes(calls)).toHaveLength(2))
    expect(writes(calls)[1]).toEqual({
      url: "/api/dashboard/boards",
      method: "PUT",
      body: { id: "b_1", embed: false },
    })
  })

  it("renders a 403 refusal from enabling embedding without the permission_denied prefix", async () => {
    stub(
      { ...INFO, enabled: false, sampleToken: undefined },
      () => json({ error: `permission_denied: ${COVERAGE_REASON}` }, 403),
    )
    open()
    const toggle = await screen.findByLabelText("Signed embedding")
    await waitFor(() => {
      expect(Boolean(toggle.getAttribute("aria-disabled") === "true" || (toggle as HTMLButtonElement).disabled)).toBe(false)
    })
    fireEvent.click(toggle)
    await screen.findByText(COVERAGE_REASON)
    expect(document.body.textContent).not.toMatch(/permission_denied/)
  })
})


function jwtWithExp(expSeconds: number, tag: string): string {
  const b64u = (value: unknown) =>
    btoa(JSON.stringify(value)).replace(/=+$/g, "").replace(/\+/g, "-").replace(/\//g, "_")
  return `${b64u({ alg: "HS256" })}.${b64u({ exp: expSeconds, tag })}.sig`
}

function stubChartSamples(sample: (chart: string | null) => string): string[] {
  const calls: string[] = []
  global.fetch = mock(async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.startsWith("/api/dashboard/embed-info")) {
      calls.push(url)
      const chart = new URL(url, "http://localhost").searchParams.get("chart")
      return json({ ...INFO, sampleToken: sample(chart) })
    }
    if (url.startsWith("/api/dashboard/specs")) {
      return json({ charts: [
        { id: "u_1", title: "Chart A", board: "b_1", kind: "bar" },
        { id: "u_2", title: "Chart B", board: "b_1", kind: "line" },
      ] })
    }
    if (url === "/api/dashboard/boards" && url.includes("GET")) return json({ boards: [{ id: "b_1", publicToken: "" }] })
    if (url.startsWith("/api/dashboard/access")) {
      return json({ kind: "board", id: "b_1", yourLevel: "manage", restricted: false, rules: [], inherited: [], restrictedAbove: [] })
    }
    return json({ ok: true })
  }) as unknown as typeof fetch
  return calls
}

describe("ShareDialog: one-chart sample token and expiry (BI-81, QA LH-BI-26-01)", () => {
  it("names the chosen chart and refreshes the sample when the chart or target changes", async () => {
    const nowSeconds = Math.floor(Date.now() / 1000)
    const tokens = {
      dashboard: jwtWithExp(nowSeconds + 3600, "dashboard"),
      u_1: jwtWithExp(nowSeconds + 3600, "chart-a"),
      u_2: jwtWithExp(nowSeconds + 3600, "chart-b"),
    }
    const calls = stubChartSamples((chart) => (chart === null ? tokens.dashboard : tokens[chart as keyof typeof tokens]))
    open()
    expect(((await screen.findByLabelText("Sample token")) as HTMLInputElement).value).toBe(tokens.dashboard)

    fireEvent.click(screen.getByLabelText("One chart"))
    await screen.findByText("Choose a chart to create the sample token.")
    expect(screen.queryByLabelText("Sample token")).toBeNull()
    const picker = await screen.findByRole("combobox", { name: "Chart" })
    await act(async () => {})
    chooseOption(picker, "Chart A")
    await waitFor(() =>
      expect(((screen.getByLabelText("Sample token")) as HTMLInputElement).value).toBe(tokens.u_1),
    )
    expect(screen.getByText(/Preview/).getAttribute("href")).toContain(`/embed/signed/${tokens.u_1}`)
    expect(calls).toContain("/api/dashboard/embed-info?board=b_1&chart=u_1")

    chooseOption(screen.getByRole("combobox", { name: "Chart" }), "Chart B")
    await waitFor(() =>
      expect(((screen.getByLabelText("Sample token")) as HTMLInputElement).value).toBe(tokens.u_2),
    )
    expect(screen.getByText(/Preview/).getAttribute("href")).toContain(`/embed/signed/${tokens.u_2}`)
    expect(calls).toContain("/api/dashboard/embed-info?board=b_1&chart=u_2")

    fireEvent.click(screen.getByLabelText("Dashboard"))
    await waitFor(() =>
      expect(((screen.getByLabelText("Sample token")) as HTMLInputElement).value).toBe(tokens.dashboard),
    )
    expect(calls.at(-1)).toBe("/api/dashboard/embed-info?board=b_1")
  })

  it("marks an expired sample token expired, blocks Copy and Preview, and regenerates it", async () => {
    const nowSeconds = Math.floor(Date.now() / 1000)
    const expired = jwtWithExp(nowSeconds - 300, "old")
    const fresh = jwtWithExp(nowSeconds + 3600, "new")
    let mints = 0
    stubChartSamples(() => {
      mints += 1
      return mints === 1 ? expired : fresh
    })
    open()
    const field = (await screen.findByLabelText("Sample token")) as HTMLInputElement
    expect(field.value).toBe(expired)
    expect(screen.getByText(/This sample token has expired/)).toBeDefined()
    expect((screen.getByRole("button", { name: /Copy token/ }) as HTMLButtonElement).disabled).toBe(true)
    expect(screen.queryByText(/Preview ↗/)).toBeNull()
    expect(screen.queryByRole("button", { name: "Show preview" })).toBeNull()

    fireEvent.click(screen.getByRole("button", { name: "Regenerate" }))
    await waitFor(() =>
      expect(((screen.getByLabelText("Sample token")) as HTMLInputElement).value).toBe(fresh),
    )
    expect(screen.queryByText(/This sample token has expired/)).toBeNull()
    expect((screen.getByRole("button", { name: /Copy token/ }) as HTMLButtonElement).disabled).toBe(false)
    expect(screen.getByText(/Preview ↗/).getAttribute("href")).toContain(`/embed/signed/${fresh}`)
    expect(mints).toBe(2)
  })
})
