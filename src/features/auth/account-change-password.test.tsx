// QA LH-ADM-11-03 (ADM-20): the console's own change-password screen is where
// a pending rotation lands. It must therefore render the forced variant —
// no current-password field, because the server does not read one while the
// rotation is pending — and say why the person is here.
const pushed: string[] = []
mock.module("next/navigation", () => ({
  usePathname: () => "/account/change-password",
  useSearchParams: () => new URLSearchParams(""),
  useRouter: () => ({
    push: (href: string) => {
      pushed.push(href)
    },
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { cleanup, render, screen, waitFor } from "@testing-library/react"
import { afterEach, describe, expect, it, mock } from "bun:test"
import { AuthProvider } from "@/features/auth/auth-provider"
import { AccountChangePassword } from "./account-change-password"

const originalFetch = global.fetch

afterEach(() => {
  cleanup()
  global.fetch = originalFetch
  pushed.length = 0
})

/** The session route's answer for a rotating account, or a current one. */
function signIn(opts: { mustChangePassword: boolean }): void {
  global.fetch = mock(
    async () =>
      new Response(
        JSON.stringify({
          id: "u1",
          name: "Rina",
          email: "rina@meridian.example",
          roles: [],
          permissions: [],
          mustChangePassword: opts.mustChangePassword,
          tenants: [],
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      ),
  ) as unknown as typeof fetch
}

function renderPage() {
  return render(
    <AuthProvider>
      <AccountChangePassword />
    </AuthProvider>,
  )
}

describe("the console's password screen follows the session's rotation state (LH-ADM-11-03)", () => {
  it("asks for no current password when the rotation is pending, and says why", async () => {
    signIn({ mustChangePassword: true })
    renderPage()

    // The session check resolves first; the form follows it.
    expect(await screen.findByLabelText("New password")).toBeTruthy()
    expect(screen.queryByLabelText("Current password")).toBeNull()
    // The reason is on the page the person was sent to, not a permission
    // refusal on the page they asked for; the consequence is the header's.
    expect(
      screen.getByText("Your account needs a new password before you continue. Choose one now."),
    ).toBeTruthy()
    expect(
      screen.getByText("Changing it ends every session, and you sign in again with the new one."),
    ).toBeTruthy()
  })

  it("asks for the current password for a voluntary change", async () => {
    signIn({ mustChangePassword: false })
    renderPage()

    expect(await screen.findByLabelText("Current password")).toBeTruthy()
    await waitFor(() => expect(screen.getByText("Update the password for your account.")).toBeTruthy())
  })
})
