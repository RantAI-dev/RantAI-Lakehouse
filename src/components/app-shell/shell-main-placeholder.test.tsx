// WEB-22 review SHOULD-FIX 1: this test of Home's loading placeholder lived in the
// deleted `app-shell-skeleton.test.tsx`; `ShellMainPlaceholder` (through `app/loading.tsx`)
// still draws it for `/`, so it moves here unchanged, rendered through the placeholder.
import { afterEach, describe, expect, it } from "bun:test"
import { cleanup, render, screen } from "@testing-library/react"
import { ShellMainPlaceholder } from "./shell-main-placeholder"

afterEach(cleanup)

describe("ShellMainPlaceholder", () => {
  // WEB-22 review SHOULD-FIX 1: restored from app-shell-skeleton.test.tsx.
  it("draws Home's own placeholder on / (WEB-17 T5): the band's base, the composer, no generic rows", () => {
    render(<ShellMainPlaceholder pathname="/" />)
    expect(screen.getByRole("status", { name: "Loading Home" })).toBeTruthy()
    expect(screen.queryByRole("status", { name: "Loading" })).toBeNull()
    // The band in its solid base colour, no drawing yet; transparent by CSS when this browser
    // chose Off, but still there, so the hero keeps its place (owner QA 2026-11-14).
    const band = document.querySelector("[data-slot='lake-band']")
    expect(band).not.toBeNull()
    expect(band?.className).toContain("in-data-[home-bg=off]:opacity-0")
    expect(band?.className).not.toContain("hidden")
    expect(document.querySelector("canvas[data-slot='lake-scene']")).toBeNull()
    // The composer's own component, inert so nothing typed before the page mounts is lost.
    const box = screen.getByLabelText("Message AI Copilot", { selector: "textarea" })
    expect(box.closest("[inert]")).not.toBeNull()
    expect(screen.getByText(/Answers only, changes nothing/)).toBeTruthy()
  })
})
