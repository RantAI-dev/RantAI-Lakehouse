// QA LH-ADM-16-01 (ADM-20): the forced step is shown for a temporary
// credential from either origin — a brand-new invite, and an existing
// account an administrator just reset. Its sentence used to say the account
// "was created with a temporary password", which is false for a reset.
import { cleanup, render, screen } from "@testing-library/react"
import { afterEach, describe, expect, it } from "bun:test"
import { ChangePasswordStep } from "./change-password-step"

afterEach(cleanup)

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
})
