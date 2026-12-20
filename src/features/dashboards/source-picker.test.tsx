import * as React from "react"
import { cleanup, fireEvent, render, screen } from "@testing-library/react"
import { afterEach, describe, expect, it } from "bun:test"

import { Label } from "@/components/ui/label"
import type { Mart } from "./mart-marks"
import { SourcePicker } from "./source-picker"

afterEach(cleanup)

const MARTS: Mart[] = [
  { name: "mart_wisman", rows: 720 },
  { name: "mart_visits", rows: 1571564 },
  { name: "mart_hotels", rows: 120 },
]

function Harness({ onPick, marts = MARTS }: { onPick: (next: string) => void; marts?: Mart[] }) {
  const [value, setValue] = React.useState("")
  return (
    <>
      <Label htmlFor="ch-source">Data source</Label>
      <SourcePicker
        id="ch-source"
        value={value}
        onChange={(next) => {
          setValue(next)
          onPick(next)
        }}
        marts={marts}
        sqlSources={[]}
        canWriteSql
        required
      />
    </>
  )
}

describe("the Chart Builder Data source picker (BI-82, LH-BI-58-01)", () => {
  it("opens the full list on click and filters a long mart list while typing", () => {
    render(<Harness onPick={() => {}} />)
    const input = screen.getByRole("combobox", { name: "Data source" }) as HTMLInputElement
    fireEvent.click(input)
    expect(screen.getAllByRole("option").map((o) => o.textContent?.trim())).toEqual([
      "mart_wisman · 720",
      "mart_visits · 1,571,564",
      "mart_hotels · 120",
      "Write custom SQL…",
    ])

    fireEvent.change(input, { target: { value: "wisman" } })
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual(["mart_wisman · 720"])
    expect(screen.queryByRole("option", { name: /mart_visits/ })).toBeNull()
  })

  it("selects the matching mart with the keyboard and shows its readable name", () => {
    const picked: string[] = []
    render(<Harness onPick={(next) => picked.push(next)} />)
    const input = screen.getByRole("combobox", { name: "Data source" }) as HTMLInputElement
    fireEvent.click(input)
    fireEvent.change(input, { target: { value: "vis" } })
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual(["mart_visits · 1,571,564"])
    fireEvent.keyDown(input, { key: "ArrowDown" })
    fireEvent.keyDown(input, { key: "Enter" })
    expect(picked).toEqual(["mart:mart_visits"])
    expect(input.value).toBe("mart_visits")
  })

  it("keeps the chosen source on focus and shows the list again for a new search", () => {
    const picked: string[] = []
    render(<Harness onPick={(next) => picked.push(next)} />)
    const input = screen.getByRole("combobox", { name: "Data source" }) as HTMLInputElement
    fireEvent.click(input)
    fireEvent.click(screen.getByRole("option", { name: /mart_visits/ }))
    expect(picked).toEqual(["mart:mart_visits"])
    expect(input.value).toBe("mart_visits")

    // Re-opening shows every source, not only the held one, so another can be picked.
    fireEvent.click(input)
    expect(screen.getAllByRole("option")).toHaveLength(4)
    fireEvent.change(input, { target: { value: "hotels" } })
    fireEvent.click(screen.getByRole("option", { name: /mart_hotels/ }))
    expect(picked).toEqual(["mart:mart_visits", "mart:mart_hotels"])
  })

  it("commits a source name typed in full on blur and restores the held one for text that matches nothing", () => {
    const picked: string[] = []
    render(<Harness onPick={(next) => picked.push(next)} />)
    const input = screen.getByRole("combobox", { name: "Data source" }) as HTMLInputElement
    fireEvent.change(input, { target: { value: "mart_hotels" } })
    fireEvent.blur(input)
    expect(picked).toEqual(["mart:mart_hotels"])
    expect(input.value).toBe("mart_hotels")

    fireEvent.change(input, { target: { value: "no such mart" } })
    fireEvent.blur(input)
    expect(input.value).toBe("mart_hotels")
    expect(picked).toEqual(["mart:mart_hotels"])
  })
})
