import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import { toast } from "sonner"
import { ErrorWithReference } from "./error-reference"
import { TileBody } from "@/features/dashboards/tile-body"
import { chatErrorText } from "@/features/copilot/use-copilot"

// SEC-11: a failed tile shows the server's fixed sentence and, small and
// selectable, the reference the raw error was logged under. A message the
// product wrote itself carries no reference, and none is invented.
const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard")
const originalSecure = Object.getOwnPropertyDescriptor(globalThis, "isSecureContext")

afterEach(() => {
  cleanup()
  if (originalClipboard) Object.defineProperty(navigator, "clipboard", originalClipboard)
  else Reflect.deleteProperty(navigator, "clipboard")
  if (originalSecure) Object.defineProperty(globalThis, "isSecureContext", originalSecure)
  else Reflect.deleteProperty(globalThis, "isSecureContext")
})

const spec = { id: "c1", kind: "bar", title: "T" } as never

describe("ErrorWithReference", () => {
  it("shows the message and the reference when there is one", () => {
    const { container } = render(
      <ErrorWithReference message="This chart could not be loaded." errorId="ab12cd34ef" />,
    )
    expect(container.textContent).toContain("This chart could not be loaded.")
    expect(container.textContent).toContain("Reference: ab12cd34ef")
    expect(container.querySelector(".select-text")).not.toBeNull()
  })

  it("shows no reference line when the server gave none", () => {
    const { container } = render(<ErrorWithReference message="the SQL source no longer exists" />)
    expect(container.textContent).toBe("the SQL source no longer exists")
    expect(container.textContent).not.toContain("Reference")
    expect(container.querySelector("button")).toBeNull()
  })
})

describe("ErrorWithReference copy control (AI-40 / LH-AI-33-02)", () => {
  function withClipboard(writeText: (value: string) => Promise<void>) {
    Object.defineProperty(globalThis, "isSecureContext", { value: true, configurable: true })
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true })
  }

  it("copies the exact reference id through copyText and shows Copied", async () => {
    const writeText = mock(async (value: string) => void value)
    withClipboard(writeText)

    render(<ErrorWithReference message="This chart could not be loaded." errorId="ab12cd34ef" />)
    const button = screen.getByRole("button", { name: "Copy reference" })
    expect(button.getAttribute("type")).toBe("button")

    fireEvent.click(button)

    await waitFor(() => expect(writeText.mock.calls).toEqual([["ab12cd34ef"]]))
    await waitFor(() => expect(screen.getByRole("button", { name: "Copied" })).toBeTruthy())
    expect(screen.getByText("Copied")).toBeTruthy()
  })

  it("never shows Copied when the copy is refused", async () => {
    withClipboard(mock(async () => { throw new Error("denied") }))
    const errors = spyOn(toast, "error").mockImplementation(() => 1)
    try {
      render(<ErrorWithReference message="This chart could not be loaded." errorId="ab12cd34ef" />)
      fireEvent.click(screen.getByRole("button", { name: "Copy reference" }))

      await waitFor(() => expect(errors).toHaveBeenCalled())
      expect(screen.queryByText("Copied")).toBeNull()
      expect(screen.getByRole("button", { name: "Copy reference" })).toBeTruthy()
    } finally {
      errors.mockRestore()
    }
  })
})

describe("TileBody on a failed tile", () => {
  it("shows the fixed message and the reference", () => {
    const { container } = render(
      <TileBody
        spec={spec}
        cell={{ error: "This chart could not be loaded.", errorId: "ab12cd34ef" }}
        dark={false}
        loading={false}
      />,
    )
    expect(container.textContent).toContain("This chart could not be loaded.")
    expect(container.textContent).toContain("Reference: ab12cd34ef")
  })

  it("keeps showing our own message unchanged when it has no reference", () => {
    const { container } = render(
      <TileBody
        spec={spec}
        cell={{ error: "this chart's definition is invalid" }}
        dark={false}
        loading={false}
      />,
    )
    expect(container.textContent).toBe("this chart's definition is invalid")
  })
})

describe("chatErrorText", () => {
  it("appends the reference the server logged the provider's error under", () => {
    expect(
      chatErrorText({ error: "AI Copilot is unavailable.", detail: "Try again later.", errorId: "ab12" }),
    ).toBe("Try again later. Reference: ab12")
  })

  it("is unchanged without a reference", () => {
    expect(chatErrorText({ detail: "Try again later." })).toBe("Try again later.")
    expect(chatErrorText(null)).toBe("AI Copilot couldn't answer. Try again.")
  })
})
