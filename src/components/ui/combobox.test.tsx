// QA LH-WEB-13-01 (WEB-20) finding 1: in the Create Pipeline pane at 768 px
// the Table popup was the trigger's own width, so its options were cut to
// "g9_lon…" and two tables sharing a prefix could not be told apart.
//
// happy-dom lays nothing out, so the measured fit stays a manual check on the
// WEB-13 acceptance page; what is pinned here is the width contract the popup
// carries: it may grow to the width its rows need, never narrower than the
// trigger, and is clamped to the space the positioner measured. The chips
// variant is the box the input sits in, so it keeps the anchor's width.
import * as React from "react"
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { afterEach, describe, expect, it } from "bun:test"
import {
  Combobox,
  ComboboxChips,
  ComboboxChipsInput,
  ComboboxContent,
  ComboboxInput,
  ComboboxItem,
  ComboboxList,
  useComboboxAnchor,
} from "./combobox"

afterEach(cleanup)

const LONG_NAMES = [
  "g9_long_1b1812c7_x_orders_events_daily",
  "g9_long_1b1812c7_x_orders_events_monthly",
]

/** The popup Base UI draws, once it exists. */
async function popup(): Promise<HTMLElement> {
  return waitFor(() => {
    const found = document.querySelector<HTMLElement>('[data-slot="combobox-content"]')
    if (!found) throw new Error("no popup yet")
    return found
  })
}

describe("the combobox popup's width (WEB-13)", () => {
  it("grows to fit the longest option and stays inside the available width", async () => {
    render(
      <Combobox items={LONG_NAMES}>
        <ComboboxInput aria-label="Table" />
        <ComboboxContent>
          <ComboboxList>
            {(name: string) => (
              <ComboboxItem key={name} value={name}>
                <span className="min-w-0 flex-1 truncate">{name}</span>
              </ComboboxItem>
            )}
          </ComboboxList>
        </ComboboxContent>
      </Combobox>
    )

    fireEvent.keyDown(screen.getByLabelText("Table"), { key: "ArrowDown" })
    const content = await popup()
    const classes = content.className
    // The width comes from the rows; the trigger is only the floor.
    expect(classes).toContain("w-max")
    expect(classes).toContain("min-w-[calc(var(--anchor-width)+--spacing(7))]")
    // The clamp that keeps a long identifier from scrolling the page sideways.
    expect(classes).toContain("max-w-(--available-width)")
    // No bare anchor-width class: only the chips variant may name it.
    expect(classes.split(/\s+/)).not.toContain("w-(--anchor-width)")
  })

  it("keeps the anchor's width for a chips box", async () => {
    function ChipsField() {
      const anchor = useComboboxAnchor()
      return (
        <Combobox items={LONG_NAMES} multiple defaultValue={[]} inputValue="" onInputValueChange={() => {}}>
          <div ref={anchor}>
            <ComboboxChips>
              <ComboboxChipsInput aria-label="Tables" />
            </ComboboxChips>
          </div>
          <ComboboxContent anchor={anchor}>
            <ComboboxList>
              {(name: string) => (
                <ComboboxItem key={name} value={name}>
                  {name}
                </ComboboxItem>
              )}
            </ComboboxList>
          </ComboboxContent>
        </Combobox>
      )
    }
    render(<ChipsField />)

    fireEvent.keyDown(screen.getByLabelText("Tables"), { key: "ArrowDown" })
    const content = await popup()
    expect(content.getAttribute("data-chips")).toBe("true")
    expect(content.className).toContain("data-[chips=true]:w-(--anchor-width)")
  })
})
