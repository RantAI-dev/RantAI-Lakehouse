// WEB-8 D8: the table picker and its columns. The forms that use it
// (`quality-rule-create-page.test.tsx`, the Data Quality tabs, the alert rule
// page) prove the wiring; this pins the picker's own contract — the options
// come from the catalog, a held table the catalog does not list is kept, and
// a failed read goes back to free text with the reason instead of an empty
// list that would read as "there are no tables".
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import { assetService } from "@/services"
import type { Asset, AssetDetail } from "@/services/contracts/assets"
import { TablePicker, useTableCatalog, useTableColumns } from "./table-picker"

afterEach(() => {
  cleanup()
  mock.restore()
})

// cmdk scrolls the selected item into view; jsdom/happy-dom has no such method.
Element.prototype.scrollIntoView = Element.prototype.scrollIntoView ?? (() => {})

// Shaped like the API's list rows: a Silver row's `id` is its table key and
// its `name` is the display name; a Bronze row's `id` is a registry slug, its
// table is named by `tableKey`, and its `namespace` is the registry's.
const ASSETS = [
  { id: "silver.orders", name: "Orders", namespace: "silver" },
  { id: "raw-orders", name: "Raw Orders", namespace: "primer", tableKey: "bronze.raw_orders" },
] as unknown as Asset[]

function detailOf(asset: Asset): AssetDetail {
  return {
    ...asset,
    schema: [{ name: "id", dataType: "bigint" }, { name: "amount", dataType: "double" }],
    sample: [],
    qualityChecks: [],
    policySummary: [],
    usage: null,
  } as unknown as AssetDetail
}

/** The hook's answer, rendered into a picker. */
function CatalogPicker({
  value = "",
  allowEveryTable = false,
  onChange = () => {},
}: {
  value?: string
  allowEveryTable?: boolean
  onChange?: (next: string) => void
}) {
  const catalog = useTableCatalog()
  return (
    <TablePicker
      id="table"
      label="Table"
      value={value}
      onChange={onChange}
      catalog={catalog}
      allowEveryTable={allowEveryTable}
    />
  )
}

/** A component that shows what `useTableColumns` answered. */
function ColumnsOf({ id, table }: { id: string | null; table: string }) {
  const columns = useTableColumns(id, table)
  return (
    <>
      <p data-testid="columns">
        {columns.state === "ready" ? columns.columns.join(",") : columns.state}
      </p>
      {columns.state === "unavailable" ? <p data-testid="columns-note">{columns.note}</p> : null}
    </>
  )
}

describe("TablePicker", () => {
  // QA `LH-DATA-14-01` F2 (`DATA-54`): the option is the row's table key, not
  // `namespace.name` — a row's `name` is its display name and a Bronze row's
  // `namespace` is the registry's, so the pair named no table.
  it("offers each row's table key, never its display name", async () => {
    spyOn(assetService, "listAssets").mockResolvedValue([
      { id: "silver.orders_clean", name: "Orders Clean", namespace: "silver" },
      {
        id: "northwind-orders",
        name: "Northwind Orders",
        namespace: "primer",
        tableKey: "bronze.northwind_orders",
      },
      { id: "no-table", name: "No Table", namespace: "primer", tableKey: null },
    ] as unknown as Asset[])
    render(<CatalogPicker />)
    fireEvent.click(await screen.findByRole("button", { name: "Table" }))
    expect((await screen.findAllByRole("option")).map((option) => option.textContent)).toEqual([
      "bronze.northwind_orders",
      "silver.orders_clean",
    ])
  })

  it("offers the catalog's tables as their table keys and picks one", async () => {
    spyOn(assetService, "listAssets").mockResolvedValue(ASSETS)
    const onChange = mock<(next: string) => void>(() => {})
    render(<CatalogPicker onChange={onChange} />)

    const trigger = await screen.findByRole("button", { name: "Table" })
    expect(trigger.textContent).toContain("Pick a table")
    fireEvent.click(trigger)
    const options = await screen.findAllByRole("option")
    expect(options.map((option) => option.textContent)).toEqual(["bronze.raw_orders", "silver.orders"])
    fireEvent.click(options[1] as HTMLElement)
    expect(onChange.mock.calls[0][0]).toBe("silver.orders")
  })

  it("keeps a table the catalog does not list, marked, rather than dropping it", async () => {
    spyOn(assetService, "listAssets").mockResolvedValue(ASSETS)
    render(<CatalogPicker value="serving.old_orders" />)

    const trigger = await screen.findByRole("button", { name: "Table" })
    expect(trigger.textContent).toContain("serving.old_orders (not in the catalog)")
    fireEvent.click(trigger)
    expect((await screen.findAllByRole("option")).map((option) => option.textContent)).toContain(
      "serving.old_orders (not in the catalog)"
    )
  })

  it("offers * as Every table when the rule accepts every table", async () => {
    spyOn(assetService, "listAssets").mockResolvedValue(ASSETS)
    render(<CatalogPicker allowEveryTable />)
    fireEvent.click(await screen.findByRole("button", { name: "Table" }))
    expect((await screen.findAllByRole("option")).map((option) => option.textContent)).toEqual([
      "Every table",
      "bronze.raw_orders",
      "silver.orders",
    ])
  })

  it("is free text, with the reason, when the catalog cannot be read", async () => {
    spyOn(assetService, "listAssets").mockRejectedValue(new Error("catalog unavailable"))
    render(<CatalogPicker />)
    const input = (await screen.findByRole("textbox", { name: "Table" })) as HTMLInputElement
    expect(input.value).toBe("")
    // Review round 1 R11: the sentence names the shape the server accepts.
    expect(
      screen.getByText(
        "Could not read the catalog's tables; type the table as silver.<table>, serving.<table> or bronze.<table>."
      )
    ).toBeTruthy()
    expect(screen.queryByRole("button", { name: "Table" })).toBeNull()
  })
})

describe("useTableColumns", () => {
  it("reads the picked table's own schema, and answers none for a table the catalog does not list", async () => {
    spyOn(assetService, "getAsset").mockImplementation(async (id: string) =>
      id === "silver.orders" ? detailOf(ASSETS[0] as Asset) : Promise.reject(new Error("not found"))
    )
    render(
      <>
        <ColumnsOf id="silver.orders" table="silver.orders" />
        <ColumnsOf id={null} table="" />
      </>
    )
    await waitFor(() =>
      expect(screen.getAllByTestId("columns").map((p) => p.textContent)).toEqual(["id,amount", "no-table"])
    )
  })

  // QA LH-WEB-13-01 (WEB-20) finding 3: a read in flight is not the same as a
  // table with no columns, so the field can stay a picker while it waits.
  it("says the columns of a picked table are being read before it answers", async () => {
    let answer: (detail: AssetDetail) => void = () => {}
    spyOn(assetService, "getAsset").mockImplementation(
      () => new Promise<AssetDetail>((resolve) => { answer = resolve })
    )
    render(<ColumnsOf id="silver.orders" table="silver.orders" />)
    expect(screen.getByTestId("columns").textContent).toBe("loading")
    answer(detailOf(ASSETS[0] as Asset))
    await waitFor(() => expect(screen.getByTestId("columns").textContent).toBe("id,amount"))
  })

  it("says why a picked table has no columns to offer", async () => {
    spyOn(assetService, "getAsset").mockRejectedValue(new Error("asset not found"))
    render(<ColumnsOf id="silver.orders" table="silver.orders" />)
    await waitFor(() =>
      expect(screen.getByTestId("columns").textContent).toBe("unavailable")
    )
    // The reason, in the client's own words, and what to do instead.
    expect(screen.getByTestId("columns-note").textContent).toBe(
      "Could not read the columns of silver.orders: asset not found. Type the column name instead."
    )
  })
})

// WEB-13: a long unbroken table key must stay whole in the option and bounded
// in the selected badge. happy-dom computes no geometry, so the wrapping is
// asserted as structure; the measured narrow/wide fit is a manual-QA item.
describe("TablePicker long identifiers (WEB-13)", () => {
  const LONG_TABLE = "silver." + "extremely_long_table_name_".repeat(4) + "final"

  it("keeps a long table key whole, wraps it in the option and picks it exactly", async () => {
    spyOn(assetService, "listAssets").mockResolvedValue([
      { id: LONG_TABLE, name: "Long table", namespace: "silver" },
    ] as unknown as Asset[])
    const onChange = mock<(next: string) => void>(() => {})
    render(<CatalogPicker onChange={onChange} />)

    fireEvent.click(await screen.findByRole("button", { name: "Table" }))
    const option = (await screen.findAllByRole("option")).find((o) => o.textContent === LONG_TABLE)
    expect(option).toBeTruthy()
    const optionText = screen.getByText(LONG_TABLE)
    expect(optionText.textContent).toBe(LONG_TABLE)
    expect(optionText.className).toContain("break-all")
    expect(optionText.className).toContain("min-w-0")

    fireEvent.click(option as HTMLElement)
    expect(onChange.mock.calls[0][0]).toBe(LONG_TABLE)
  })

  it("bounds the selected badge and keeps the full table key on the trigger title", async () => {
    spyOn(assetService, "listAssets").mockResolvedValue([
      { id: LONG_TABLE, name: "Long table", namespace: "silver" },
    ] as unknown as Asset[])
    render(<CatalogPicker value={LONG_TABLE} />)

    const trigger = await screen.findByRole("button", { name: "Table" })
    expect(trigger.getAttribute("title")).toBe(LONG_TABLE)
    expect(trigger.className).toContain("min-w-0")
    const badge = trigger.querySelector('[data-slot="badge"]') as HTMLElement
    expect(badge).toBeTruthy()
    expect(badge.className).toContain("max-w-full")
    // The min-w-0 is a CSS variant on the badge, applied to its child span in
    // a real browser; happy-dom does not evaluate the generated rule.
    expect(badge.className).toContain("[&>span]:min-w-0")
    const badgeText = badge.querySelector("span") as HTMLElement
    expect(badgeText.className).toContain("truncate")
    expect(badgeText.textContent).toBe(LONG_TABLE)
  })

  it("keeps a long held table the catalog does not list, marked, rather than dropping it", async () => {
    spyOn(assetService, "listAssets").mockResolvedValue(ASSETS)
    render(<CatalogPicker value={LONG_TABLE} />)

    const trigger = await screen.findByRole("button", { name: "Table" })
    expect(trigger.textContent).toContain(`${LONG_TABLE} (not in the catalog)`)
    expect(trigger.getAttribute("title")).toBe(LONG_TABLE)
    fireEvent.click(trigger)
    const tableOption = (await screen.findAllByRole("option")).find((o) =>
      o.textContent === `${LONG_TABLE} (not in the catalog)`
    )
    expect(tableOption).toBeTruthy()
    expect(tableOption?.querySelector(".break-all")?.textContent).toBe(
      `${LONG_TABLE} (not in the catalog)`
    )
  })
})
