// QA LH-ADM-11-03 (ADM-20): a session that still owes a password change may
// not mount a page. Before this, opening /catalog mid-rotation mounted the
// page, its request was refused with "password rotation required", and the
// page reported that as a permission problem the person could not fix from
// there. Only `fetch` is stubbed; the real `AuthProvider` and `RouteGuard`
// run, and `next/navigation`'s router records where they send the person.
let currentPathname = "/dashboards"
let replaced: string[] = []

mock.module("next/navigation", () => ({
  usePathname: () => currentPathname,
  useSearchParams: () => new URLSearchParams(""),
  useRouter: () => ({
    push: () => {},
    replace: (href: string) => {
      replaced.push(href)
    },
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { cleanup, render, screen, waitFor } from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, it, mock } from "bun:test"
import { RouteGuard } from "@/components/app-shell/route-guard"
import { AuthProvider, PASSWORD_CHANGE_PATH } from "@/features/auth/auth-provider"

const originalFetch = global.fetch

beforeEach(() => {
  replaced = []
})

afterEach(() => {
  cleanup()
  global.fetch = originalFetch
  currentPathname = "/dashboards"
  replaced = []
})

/** The session route's answer: a rotating session, or one whose password is current. */
function signIn(opts: { mustChangePassword: boolean }): void {
  global.fetch = mock(
    async () =>
      new Response(
        JSON.stringify({
          id: "u1",
          name: "Test User",
          email: "test@rantai.dev",
          roles: ["Viewer"],
          permissions: ["dashboard:read"],
          mustChangePassword: opts.mustChangePassword,
          tenants: [],
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      ),
  ) as unknown as typeof fetch
}

function renderGuard() {
  return render(
    <AuthProvider>
      <RouteGuard>
        <p>The page itself</p>
      </RouteGuard>
    </AuthProvider>,
  )
}

describe("a pending password rotation keeps the console closed until it is done (LH-ADM-11-03)", () => {
  it("sends a rotating session from another page to the password screen, without mounting that page", async () => {
    signIn({ mustChangePassword: true })
    renderGuard()

    await waitFor(() => expect(replaced).toContain(PASSWORD_CHANGE_PATH))
    // The page never mounts, so it makes none of the requests the API would
    // refuse with "password rotation required".
    expect(screen.queryByText("The page itself")).toBeNull()
    // And the wait is explained, with the way out, rather than a refusal.
    expect(
      await screen.findByText("Your account needs a new password before you can use the console. This page stays closed until it has one."),
    ).toBeTruthy()
    expect(screen.getByRole("button", { name: "Set a new password" }).getAttribute("href")).toBe(
      PASSWORD_CHANGE_PATH,
    )
  })

  it("lets the password screen itself render for a rotating session", async () => {
    currentPathname = PASSWORD_CHANGE_PATH
    signIn({ mustChangePassword: true })
    renderGuard()

    expect(await screen.findByText("The page itself")).toBeTruthy()
    expect(replaced).toEqual([])
  })

  it("leaves a session whose password is current on the page it opened", async () => {
    signIn({ mustChangePassword: false })
    renderGuard()

    expect(await screen.findByText("The page itself")).toBeTruthy()
    expect(replaced).toEqual([])
  })
})
