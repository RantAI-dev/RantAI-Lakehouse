// WEB-22 review SHOULD-FIX 1: this test of the pre-paint Background mark lived in the
// deleted `app-shell-skeleton.test.tsx`; `HOME_BACKGROUND_SCRIPT` still runs in the root
// layout before first paint, so it moves here unchanged.
import { afterEach, describe, expect, it } from "bun:test"
import { HOME_BACKGROUND_SCRIPT } from "@/lib/home-background"

describe("the Background mark before first paint (WEB-17 T5)", () => {
  afterEach(() => {
    window.localStorage.clear()
    document.documentElement.removeAttribute("data-home-bg")
  })

  // WEB-22 review SHOULD-FIX 1: restored from app-shell-skeleton.test.tsx.
  it("marks <html> only when this browser chose Off, and never throws", () => {
    window.localStorage.setItem("home-background", "off")
    new Function(HOME_BACKGROUND_SCRIPT)()
    expect(document.documentElement.getAttribute("data-home-bg")).toBe("off")

    document.documentElement.removeAttribute("data-home-bg")
    window.localStorage.setItem("home-background", "ascii")
    new Function(HOME_BACKGROUND_SCRIPT)()
    expect(document.documentElement.hasAttribute("data-home-bg")).toBe(false)
  })
})
