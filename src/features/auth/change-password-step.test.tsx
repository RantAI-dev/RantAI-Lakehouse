// QA LH-ADM-16-01 (ADM-20): the forced step is shown for a temporary
// credential from either origin — a brand-new invite, and an existing
// account an administrator just reset. Its sentence used to say the account
// "was created with a temporary password", which is false for a reset.
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { afterEach, describe, expect, it } from "bun:test"
import { ChangePasswordStep } from "./change-password-step"

const originalFetch = global.fetch

afterEach(() => {
  cleanup()
  global.fetch = originalFetch
})

describe("the forced password step (LH-ADM-16-01)", () => {
  it("does not claim the account was created with a temporary password", () => {
    render(<ChangePasswordStep forced onDone={() => {}} />)

    expect(
      screen.getByText("Your account needs a new password before you continue. Choose one now."),
    ).toBeTruthy()
    // The reset case: an existing account reached this screen, so the copy
    // must not describe how the account came to exist.
    expect(screen.queryByText(/created with a temporary password/i)).toBeNull()
    // A forced rotation does not ask for a current password: the server does
    // not read one while the flag is set.
    expect(screen.queryByLabelText("Current password")).toBeNull()
  })

  it("keeps the voluntary explanation and the current-password field for a voluntary change", () => {
    render(<ChangePasswordStep forced={false} onDone={() => {}} />)

    expect(screen.getByLabelText("Current password")).toBeTruthy()
    expect(screen.getByText("Choose a new password for your account.")).toBeTruthy()
    expect(screen.queryByText(/Your account needs a new password/)).toBeNull()
  })

  // ADM-27 (QA LH-ADM-11-05): a wrong current password is an inline 400
  // refusal; the person stays on the form with the server's fixed sentence,
  // not redirected to sign in as if their session had expired.
  it("shows the server's wrong-current-password sentence inline and does not finish", async () => {
    global.fetch = (async () =>
      new Response(JSON.stringify({ error: "The current password is not right." }), {
        status: 400,
        headers: { "Content-Type": "application/json" },
      })) as unknown as typeof fetch
    let finished = false
    render(<ChangePasswordStep forced={false} onDone={() => { finished = true }} />)

    fireEvent.change(screen.getByLabelText("Current password"), {
      target: { value: "wrong-current-password" },
    })
    fireEvent.change(screen.getByLabelText("New password"), {
      target: { value: "An0ther!Passw0rd7" },
    })
    fireEvent.change(screen.getByLabelText("Confirm new password"), {
      target: { value: "An0ther!Passw0rd7" },
    })
    fireEvent.click(screen.getByRole("button", { name: "Update password" }))

    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toBe("The current password is not right."),
    )
    expect(finished).toBe(false)
    expect(screen.getByLabelText("Current password")).toBeTruthy()
  })
})
