import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import { toast } from "sonner"
import { copyText, copyTextWithToast } from "./copy-text"

const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard")
const originalExec = document.execCommand

afterEach(() => {
  if (originalClipboard) Object.defineProperty(navigator, "clipboard", originalClipboard)
  else Reflect.deleteProperty(navigator, "clipboard")
  document.execCommand = originalExec
  Object.defineProperty(globalThis, "isSecureContext", { value: true, configurable: true })
})

function setClipboard(value: unknown) {
  Object.defineProperty(navigator, "clipboard", { value, configurable: true })
}

describe("copyText", () => {
  it("uses the async clipboard when it is there", async () => {
    const writeText = mock(async () => {})
    setClipboard({ writeText })
    expect(await copyText("hello")).toBe(true)
    expect(writeText).toHaveBeenCalledWith("hello")
  })

  it("falls back to a temporary textarea when there is no clipboard (an http origin)", async () => {
    setClipboard(undefined)
    let copied = ""
    document.execCommand = mock((cmd: string) => {
      copied = (document.activeElement as HTMLTextAreaElement).value
      return cmd === "copy"
    }) as unknown as typeof document.execCommand
    expect(await copyText("from http")).toBe(true)
    expect(copied).toBe("from http")
    expect(document.querySelector("textarea")).toBeNull()
  })

  it("falls back when the context is not secure even if the object exists", async () => {
    const writeText = mock(async () => {})
    setClipboard({ writeText })
    Object.defineProperty(globalThis, "isSecureContext", { value: false, configurable: true })
    document.execCommand = mock(() => true) as unknown as typeof document.execCommand
    expect(await copyText("x")).toBe(true)
    expect(writeText).not.toHaveBeenCalled()
  })

  it("falls back when the async write is refused", async () => {
    setClipboard({ writeText: async () => { throw new Error("denied") } })
    document.execCommand = mock(() => true) as unknown as typeof document.execCommand
    expect(await copyText("x")).toBe(true)
  })

  it("resolves false when nothing worked, so the caller can say so", async () => {
    setClipboard(undefined)
    document.execCommand = mock(() => false) as unknown as typeof document.execCommand
    expect(await copyText("x")).toBe(false)
    document.execCommand = mock(() => { throw new Error("no") }) as unknown as typeof document.execCommand
    expect(await copyText("x")).toBe(false)
    expect(document.querySelector("textarea")).toBeNull()
  })

  it("puts the fallback textarea inside an open menu when focus is held there (UX-13)", async () => {
    setClipboard(undefined)
    const menu = document.createElement("div")
    menu.setAttribute("role", "menu")
    const item = document.createElement("div")
    item.setAttribute("role", "menuitem")
    item.tabIndex = -1
    menu.appendChild(item)
    document.body.appendChild(menu)
    item.focus()

    const captured: { value: string; inMenu: boolean }[] = []
    document.execCommand = mock((cmd: string) => {
      const area = document.activeElement as HTMLTextAreaElement | null
      captured.push({
        value: area?.value ?? "",
        inMenu: area?.closest('[role="menu"]') !== null,
      })
      return cmd === "copy"
    }) as unknown as typeof document.execCommand
    try {
      expect(await copyText("a-user-id")).toBe(true)
      expect(captured).toEqual([{ value: "a-user-id", inMenu: true }])
    } finally {
      menu.remove()
    }
  })
})

/**
 * `UX-6` review R1: every copy site wrote the same pair -- a success toast
 * when the copy worked, the fixed "Could not copy" toast when it did not.
 * This is that pair stated once, so these three cases are the contract the
 * sites now rely on. `navigator.clipboard` is absent here, as it is on the
 * console opened over plain http; `document.execCommand` is the browser's
 * answer.
 */
describe("copyTextWithToast", () => {
  it("shows the caller's success toast when the copy worked, and no failure toast", async () => {
    setClipboard(undefined)
    document.execCommand = mock(() => true) as unknown as typeof document.execCommand
    const successes = spyOn(toast, "success").mockImplementation(() => 1)
    const errors = spyOn(toast, "error").mockImplementation(() => 1)

    const copied = await copyTextWithToast("tenant_slug", "Copied “tenant_slug”")

    expect(copied).toBe(true)
    expect(successes).toHaveBeenCalledTimes(1)
    expect(successes.mock.calls[0]?.[0]).toBe("Copied “tenant_slug”")
    expect(errors).not.toHaveBeenCalled()
    successes.mockRestore()
    errors.mockRestore()
  })

  it("stays silent on success when the site has no success toast to give", async () => {
    setClipboard(undefined)
    document.execCommand = mock(() => true) as unknown as typeof document.execCommand
    const successes = spyOn(toast, "success").mockImplementation(() => 1)
    const errors = spyOn(toast, "error").mockImplementation(() => 1)

    const copied = await copyTextWithToast("row-1")

    expect(copied).toBe(true)
    expect(successes).not.toHaveBeenCalled()
    expect(errors).not.toHaveBeenCalled()
    successes.mockRestore()
    errors.mockRestore()
  })

  it("shows the fixed failure toast and no success toast when the browser refuses", async () => {
    setClipboard(undefined)
    document.execCommand = mock(() => false) as unknown as typeof document.execCommand
    const successes = spyOn(toast, "success").mockImplementation(() => 1)
    const errors = spyOn(toast, "error").mockImplementation(() => 1)

    const copied = await copyTextWithToast("row-1", "Copied row 1")

    expect(copied).toBe(false)
    expect(errors).toHaveBeenCalledTimes(1)
    expect(errors.mock.calls[0]?.[0]).toBe("Could not copy")
    expect(errors.mock.calls[0]?.[1]?.description).toBe(
      "The browser refused the copy. Select the text and copy it by hand.",
    )
    expect(successes).not.toHaveBeenCalled()
    successes.mockRestore()
    errors.mockRestore()
  })
})
