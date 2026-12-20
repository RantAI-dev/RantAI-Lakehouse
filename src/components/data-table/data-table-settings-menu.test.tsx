// `UX-10` (`LH-BI-18-05`): on a 390 px phone the Catalog's ⋯ → Columns submenu
// opened past the left edge and cut its labels off ("ame", "amespace",
// "ertification", "sset ID"). Radix's side flyout only flips once and does not
// shift horizontally when neither side fits, so below the mobile breakpoint the
// shared settings menu renders Columns, Reorder and Group as inline
// disclosures in the parent menu instead. These tests pin that structure at
// phone width and the submenu path at desktop width.

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import type { Table } from "@tanstack/react-table"
import { afterEach, describe, expect, it } from "bun:test"

import { DataTableSettingsMenu } from "./data-table-settings-menu"

type Row = { name: string }

const COLUMN_LABELS = ["Name", "Namespace", "Owner", "Certification", "Asset ID"] as const

interface Calls {
  visibility: [string, boolean][]
  order: string[][]
  groupBy: (string | null)[]
}

function fakeTable(): { table: Table<Row>; calls: Calls } {
  const calls: Calls = { visibility: [], order: [], groupBy: [] }
  const visible = new Map<string, boolean>(
    COLUMN_LABELS.map((label, index) => [`c${index}`, true])
  )
  const columns = COLUMN_LABELS.map((label, index) => ({
    id: `c${index}`,
    accessorFn: () => null,
    columnDef: {
      meta: { label, enableGrouping: index > 0 },
    },
    getCanHide: () => true,
    getIsVisible: () => visible.get(`c${index}`) ?? true,
    toggleVisibility: (next: boolean) => {
      visible.set(`c${index}`, next)
      calls.visibility.push([`c${index}`, next])
    },
  }))

  const table = {
    options: {
      meta: {
        groupBy: null,
        setGroupBy: (id: string | null) => calls.groupBy.push(id),
        resetLayout: () => {},
      },
    },
    getAllLeafColumns: () => columns,
    getCenterVisibleLeafColumns: () => columns,
    getVisibleLeafColumns: () => columns.filter((column) => visible.get(column.id)),
    getRowModel: () => ({ rows: [] }),
    setColumnOrder: (ids: string[]) => calls.order.push(ids),
  } as unknown as Table<Row>

  return { table, calls }
}

function setViewportWidth(width: number): () => void {
  const happyDOM = (window as unknown as {
    happyDOM?: { setViewport: (viewport: { width?: number }) => void }
  }).happyDOM
  const previousWidth = window.innerWidth
  const ownDescriptor = Object.getOwnPropertyDescriptor(window, "innerWidth")

  happyDOM?.setViewport({ width })
  const viaViewport = window.innerWidth === width
  if (!viaViewport) {
    Object.defineProperty(window, "innerWidth", {
      configurable: true,
      value: width,
    })
  }

  return () => {
    if (viaViewport) {
      happyDOM?.setViewport({ width: previousWidth })
    } else if (ownDescriptor) {
      Object.defineProperty(window, "innerWidth", ownDescriptor)
    } else {
      delete (window as { innerWidth?: number }).innerWidth
    }
  }
}

function renderMenu(
  variant: "page" | "settings",
  table: Table<Row>,
  label = "More catalog actions"
) {
  return render(
    <DataTableSettingsMenu
      table={table}
      variant={variant}
      label={label}
      exportName="Catalog"
    />
  )
}

function openMenu(name: string) {
  fireEvent.pointerDown(screen.getByRole("button", { name }))
}

afterEach(() => {
  cleanup()
})

describe("DataTableSettingsMenu on a phone (UX-10)", () => {
  it("opens Columns inline in the 390px menu with every label intact", async () => {
    const restore = setViewportWidth(390)
    try {
      const { table, calls } = fakeTable()
      renderMenu("page", table)
      openMenu("More catalog actions")

      const columns = await screen.findByRole("menuitem", { name: /Columns/ })
      expect(columns.getAttribute("aria-expanded")).toBe("false")
      fireEvent.click(columns)
      expect(columns.getAttribute("aria-expanded")).toBe("true")

      const group = await screen.findByRole("group", { name: "Columns" })
      for (const label of COLUMN_LABELS) {
        const item = within(group).getByRole("menuitemcheckbox", { name: label })
        expect(item.textContent).toBe(label)
      }
      fireEvent.click(within(group).getByRole("menuitemcheckbox", { name: "Name" }))
      expect(calls.visibility).toEqual([["c0", false]])
      expect(columns.getAttribute("aria-expanded")).toBe("true")
      expect(document.querySelector('[data-slot="dropdown-menu-sub-content"]')).toBeNull()
    } finally {
      restore()
    }
  })

  it("keeps Reorder and Group inline at 390px, with their actions working", async () => {
    const restore = setViewportWidth(390)
    try {
      const { table, calls } = fakeTable()
      renderMenu("page", table)
      openMenu("More catalog actions")

      fireEvent.click(await screen.findByRole("menuitem", { name: /Reorder/ }))
      const reorder = await screen.findByRole("group", { name: "Reorder" })
      const rows = within(reorder).getAllByRole("listitem")
      expect(rows).toHaveLength(COLUMN_LABELS.length)
      for (const [index, label] of COLUMN_LABELS.entries()) {
        expect(rows[index].textContent).toContain(label)
      }
      fireEvent.click(within(reorder).getByRole("button", { name: "Move Name down" }))
      expect(calls.order.at(-1)).toEqual(["c1", "c0", "c2", "c3", "c4"])

      fireEvent.click(await screen.findByRole("menuitem", { name: /Group/ }))
      const group = await screen.findByRole("group", { name: "Group" })
      // Index 0 (Name) has enableGrouping false, so the groupable list starts at Namespace.
      const option = within(group).getByRole("menuitem", { name: "Namespace" })
      fireEvent.click(option)
      await waitFor(() => expect(calls.groupBy).toContain("c1"))
      expect(document.querySelector('[data-slot="dropdown-menu-sub-content"]')).toBeNull()
    } finally {
      restore()
    }
  })

  it("keeps the settings variant's labels readable in the 390px inline menu", async () => {
    const restore = setViewportWidth(390)
    try {
      const { table } = fakeTable()
      renderMenu("settings", table, "More actions")
      openMenu("Table settings")

      const trigger = await screen.findByRole("menuitem", { name: /View/ })
      fireEvent.click(trigger)
      const group = await screen.findByRole("group", { name: "View" })
      for (const label of COLUMN_LABELS) {
        expect(within(group).getByRole("menuitemcheckbox", { name: label }).textContent).toBe(label)
      }

      const menu = document.querySelector('[data-slot="dropdown-menu-content"]')
      expect(menu?.className).toContain("w-56")
      expect(menu?.className).toContain("max-w-[calc(100vw-1rem)]")
    } finally {
      restore()
    }
  })
})

describe("DataTableSettingsMenu on desktop", () => {
  it("keeps the Columns submenu when there is room for a side flyout", async () => {
    const restore = setViewportWidth(1280)
    try {
      const { table } = fakeTable()
      renderMenu("page", table)
      openMenu("More catalog actions")

      const columns = await screen.findByRole("menuitem", { name: /Columns/ })
      expect(columns.getAttribute("data-slot")).toBe("dropdown-menu-sub-trigger")
      expect(screen.queryByRole("group", { name: "Columns" })).toBeNull()

      fireEvent.keyDown(columns, { key: "ArrowRight" })
      await waitFor(() =>
        expect(document.querySelector('[data-slot="dropdown-menu-sub-content"]')).toBeTruthy()
      )
    } finally {
      restore()
    }
  })
})
