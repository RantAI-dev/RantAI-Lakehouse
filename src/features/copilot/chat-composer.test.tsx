// The chat box is back to its pre-#568 presentation (UX-4 decision 4): no
// visible "Message" label, no "* Required" line, no tooltip, no hidden
// requirement text. What must survive is behaviour: the textarea/input keep
// `aria-required` (UX-4 decision 3), the animated example still sits inside
// a `relative` containing block with only the textarea and the overlay, and
// the send button stays disabled until something is typed.
import { fireEvent, render, screen, within } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"

import { ChatComposer, COMPOSER_TEXT_CLASSES, MAX_TABLE_MENTIONS } from "./chat-composer"

const base = {
  mode: "ask" as const,
  setMode: mock(),
  onSend: mock(),
  busy: false,
}

describe("ChatComposer after the required marks were removed (UX-4)", () => {
  it("keeps the animated example inside a relative wrapper with the textarea", () => {
    const { container } = render(<ChatComposer {...base} examples={["one example"]} />)
    const view = within(container)
    const textarea = view.getByLabelText("Message AI Copilot")
    expect(textarea.getAttribute("aria-required")).toBe("true")
    const wrapper = textarea.parentElement as HTMLElement

    // The absolutely positioned overlay needs a positioned ancestor, and
    // that wrapper contains only the textarea and the overlay.
    expect(wrapper.className).toContain("relative")
    const overlay = wrapper.querySelector(".absolute")
    expect(overlay).not.toBeNull()
    expect(overlay?.parentElement).toBe(wrapper)
    expect(wrapper.querySelector("label")).toBeNull()
    // No visible label, no legend.
    expect(container.querySelector('label[for="copilot-message"]')).toBeNull()
    expect(view.queryByText(/Required/)).toBeNull()
  })

  it("keeps the compact pill label-free but still required", () => {
    const { container } = render(<ChatComposer {...base} compact />)
    const view = within(container)
    const input = view.getByLabelText("Message AI Copilot")
    expect(input.getAttribute("aria-required")).toBe("true")
    // No visible "Message" label, no tooltip, no hidden requirement text.
    expect(container.querySelector('label[for="copilot-compact-message"]')).toBeNull()
    expect(input.getAttribute("aria-describedby")).toBeNull()
    expect(view.queryByText(/message is required/i)).toBeNull()
    expect(view.queryByText(/Required/)).toBeNull()
  })
})

afterEach(() => mock.restore())

/** A table whose display name has a space, so the inline token reads `@Mart Wisman`. */
const MART = {
  id: "mart",
  name: "Mart Wisman",
  type: "table",
  layer: "gold",
  tableKey: "serving.mart_wisman",
}

/** Seven tables: six picks are tried, only five may be kept. */
const TABLES = [
  MART,
  ...Array.from({ length: 6 }, (_, i) => ({
    id: `t${i + 1}`,
    name: `Table ${i + 1}`,
    type: "table",
    layer: "gold",
    tableKey: `serving.table_${i + 1}`,
  })),
]

/** The catalog URLs asked for, so a test can prove the term comes from the textarea. */
function stubCatalog(body: unknown, status = 200): string[] {
  const urls: string[] = []
  spyOn(globalThis, "fetch").mockImplementation((async (input: RequestInfo | URL) => {
    const url = String(input)
    if (url.startsWith("/api/catalog")) {
      urls.push(url)
      return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } })
    }
    return new Response("not stubbed", { status: 404 })
  }) as unknown as typeof fetch)
  return urls
}

const messageBox = () => screen.getByLabelText("Message AI Copilot") as HTMLTextAreaElement
const listbox = () => screen.findByRole("listbox", { name: "Tables to mention" })

async function typeMention(text: string) {
  fireEvent.change(messageBox(), { target: { value: text } })
  return listbox()
}

describe("ChatComposer inline table mentions (AI-26)", () => {
  it("filters the catalog to the text typed after @, with no separate search field", async () => {
    const urls = stubCatalog({ assets: [MART], namespaces: [] })
    render(<ChatComposer {...base} />)
    expect(screen.queryByRole("listbox")).toBeNull()

    await typeMention("@")
    expect(screen.queryByLabelText("Search tables")).toBeNull()
    await typeMention("@mar")

    const list = await listbox()
    expect(within(list).getByRole("option", { name: "Mention Mart Wisman" })).toBeTruthy()
    expect(urls.at(-1)).toContain("q=mar")
  })

  it("inserts @Mart Wisman for @mar with Arrow Down and Arrow Up then Enter, and sends the mention", async () => {
    stubCatalog({ assets: [MART, TABLES[1]], namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} />)
    await typeMention("@mar")

    const list = await listbox()
    const option = within(list).getByRole("option", { name: "Mention Mart Wisman" })
    const box = messageBox()
    // The first match is highlighted by default, so Enter alone would pick it.
    expect(option.getAttribute("aria-selected")).toBe("true")
    expect(box.getAttribute("aria-activedescendant")).toBe(option.id)
    fireEvent.keyDown(box, { key: "ArrowDown" })
    expect(option.getAttribute("aria-selected")).toBe("false")
    fireEvent.keyDown(box, { key: "ArrowUp" })
    expect(option.getAttribute("aria-selected")).toBe("true")

    fireEvent.keyDown(box, { key: "Enter" })
    expect(box.value).toBe("@Mart Wisman ")
    expect(screen.queryByRole("listbox")).toBeNull()
    fireEvent.click(screen.getByRole("button", { name: "Send" }))
    expect(onSend).toHaveBeenCalledWith("@Mart Wisman", [{ kind: "table", key: MART.tableKey, name: MART.name }])
  })

  it("picks @Mart Wisman with Arrow Down then Tab", async () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} />)
    await typeMention("@mar")
    const box = messageBox()
    fireEvent.keyDown(box, { key: "ArrowDown" })
    fireEvent.keyDown(box, { key: "Tab" })
    expect(box.value).toBe("@Mart Wisman ")
    fireEvent.click(screen.getByRole("button", { name: "Send" }))
    expect(onSend).toHaveBeenCalledWith("@Mart Wisman", [{ kind: "table", key: MART.tableKey, name: MART.name }])
  })

  it("Enter with the list open picks the first match", async () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} />)
    await typeMention("@mar")
    const box = messageBox()
    fireEvent.keyDown(box, { key: "Enter" })
    expect(box.value).toBe("@Mart Wisman ")
    expect(screen.queryByRole("listbox")).toBeNull()
    expect(onSend).not.toHaveBeenCalled()
    fireEvent.click(screen.getByRole("button", { name: "Send" }))
    expect(onSend).toHaveBeenCalledWith("@Mart Wisman", [{ kind: "table", key: MART.tableKey, name: MART.name }])
  })

  it("Tab picks the first match", async () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} examples={["One example prompt"]} />)
    await typeMention("@mar")
    const box = messageBox()
    fireEvent.keyDown(box, { key: "Tab" })
    expect(box.value).toBe("@Mart Wisman ")
    expect(screen.queryByRole("listbox")).toBeNull()
    expect(onSend).not.toHaveBeenCalled()
  })

  it("Esc then Enter sends the raw text", async () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} />)
    await typeMention("@mar")
    const box = messageBox()
    fireEvent.keyDown(box, { key: "Escape" })
    expect(screen.queryByRole("listbox")).toBeNull()
    fireEvent.keyDown(box, { key: "Enter" })
    expect(onSend).toHaveBeenCalledWith("@mar", [])
  })

  it("a query with no match: Enter sends the raw text", async () => {
    stubCatalog({ assets: [], namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} examples={["One example prompt"]} />)
    await typeMention("@zzz")
    expect(await screen.findByText(/No tables matched/)).toBeTruthy()
    const box = messageBox()
    // Tab with no match stays put (never the example); Enter is not blocked.
    fireEvent.keyDown(box, { key: "Tab" })
    expect(box.value).toBe("@zzz")
    fireEvent.keyDown(box, { key: "Enter" })
    expect(onSend).toHaveBeenCalledWith("@zzz", [])
  })

  it("the highlight resets to the first match when the query changes", async () => {
    stubCatalog({ assets: [MART, TABLES[1]], namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} />)
    await typeMention("@mar")
    const box = messageBox()
    fireEvent.keyDown(box, { key: "ArrowDown" })
    let list = await listbox()
    expect(within(list).getByRole("option", { name: "Mention Table 1" }).getAttribute("aria-selected")).toBe("true")

    await typeMention("@mart")
    list = await listbox()
    expect(within(list).getByRole("option", { name: "Mention Mart Wisman" }).getAttribute("aria-selected")).toBe("true")
    expect(within(list).getByRole("option", { name: "Mention Table 1" }).getAttribute("aria-selected")).toBe("false")
    fireEvent.keyDown(box, { key: "Enter" })
    expect(box.value).toBe("@Mart Wisman ")
  })

  it("closes the list on Escape and keeps @mar as plain text with no mention", async () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} />)
    await typeMention("@mar")
    expect(await listbox()).toBeTruthy()

    fireEvent.keyDown(messageBox(), { key: "Escape" })
    expect(screen.queryByRole("listbox")).toBeNull()
    expect(messageBox().value).toBe("@mar")
    fireEvent.click(screen.getByRole("button", { name: "Send" }))
    expect(onSend).toHaveBeenCalledWith("@mar", [])
  })

  it("removes the whole token and its mention on Backspace right after it", async () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} />)
    await typeMention("Show @mar")

    const list = await listbox()
    fireEvent.click(within(list).getByRole("option", { name: "Mention Mart Wisman" }))
    const box = messageBox()
    expect(box.value).toBe("Show @Mart Wisman ")
    box.setSelectionRange(box.value.length, box.value.length)

    fireEvent.keyDown(box, { key: "Backspace" })
    expect(box.value).toBe("Show ")
    fireEvent.click(screen.getByRole("button", { name: "Send" }))
    expect(onSend).toHaveBeenCalledWith("Show", [])
  })

  it("refuses a sixth pick and sends only the first five mentions", async () => {
    stubCatalog({ assets: TABLES, namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} />)

    let text = ""
    for (const table of TABLES.slice(0, MAX_TABLE_MENTIONS)) {
      await typeMention(`${text}@${table.name}`)
      fireEvent.click(within(await listbox()).getByRole("option", { name: `Mention ${table.name}` }))
      text = messageBox().value
    }

    await typeMention(`${text}@`)
    expect(await screen.findByText("A message can mention at most five tables.")).toBeTruthy()
    expect(screen.queryByRole("option")).toBeNull()

    const question = `${text}What columns do they have?`
    fireEvent.change(messageBox(), { target: { value: question } })
    fireEvent.click(screen.getByRole("button", { name: "Send" }))
    expect(onSend).toHaveBeenCalledWith(question, TABLES.slice(0, MAX_TABLE_MENTIONS).map((t) => ({
      kind: "table",
      key: t.tableKey,
      name: t.name,
    })))
  })

  it("keeps the picker out of the composer's flow, portalled with its own scroll", async () => {
    stubCatalog({ assets: TABLES, namespaces: [] })
    const { container } = render(<ChatComposer {...base} />)
    await typeMention("@table")

    const list = await listbox()
    const content = list.closest('[data-slot="popover-content"]') as HTMLElement
    expect(content).toBeTruthy()
    const composer = container.querySelector('[data-slot="chat-composer"]') as HTMLElement
    expect(composer.contains(content)).toBe(false)
    // Radix's Popper wraps the portalled content in a positioning div on <body>.
    expect(content.parentElement?.parentElement?.tagName).toBe("BODY")
    expect(list.className).toContain("overflow-y-auto")
    expect(list.className).toMatch(/max-h-/)
  })

  it("does not offer a Bronze asset in the catalog response", async () => {
    const bronze = {
      id: "bronze.raw_orders",
      name: "Bronze raw orders",
      type: "iceberg-table",
      layer: "bronze",
      tableKey: "bronze.raw_orders",
    }
    stubCatalog({ assets: [bronze], namespaces: [] })
    render(<ChatComposer {...base} />)
    await typeMention("@raw_orders")

    expect(await screen.findByText(/No tables matched/)).toBeTruthy()
    expect(screen.queryByRole("option")).toBeNull()
  })

  it("offers a Silver and a Gold asset and sends the picked key unchanged", async () => {
    const silver = {
      id: "silver.orders",
      name: "Silver orders",
      type: "iceberg-table",
      layer: "silver",
    }
    const gold = {
      id: "gold.daily",
      name: "Gold daily",
      type: "table",
      layer: "gold",
    }
    stubCatalog({ assets: [silver, gold], namespaces: [] })
    const onSend = mock()
    render(<ChatComposer {...base} onSend={onSend} />)
    await typeMention("@silver")
    fireEvent.click(within(await listbox()).getByRole("option", { name: "Mention Silver orders" }))

    await typeMention(`${messageBox().value}@gold`)
    fireEvent.click(within(await listbox()).getByRole("option", { name: "Mention Gold daily" }))

    const question = `${messageBox().value}What columns do they have?`
    fireEvent.change(messageBox(), { target: { value: question } })
    fireEvent.click(screen.getByRole("button", { name: "Send" }))
    // Neither asset carries a tableKey, so the sent key is the id itself.
    expect(onSend).toHaveBeenCalledWith(question, [
      { kind: "table", key: "silver.orders", name: "Silver orders" },
      { kind: "table", key: "gold.daily", name: "Gold daily" },
    ])
  })

  it("says so and offers no tables when the catalog search is refused", async () => {
    stubCatalog({ supported: false, reason: "The tenant search index is not available." })
    render(<ChatComposer {...base} />)
    await typeMention("@orders")

    expect(await screen.findByRole("alert")).toBeTruthy()
    expect(screen.getByText(/tenant search index is not available/)).toBeTruthy()
    expect(screen.queryByRole("option")).toBeNull()
  })
})

describe("ChatComposer mention pill overlay (AI-26)", () => {
  const pill = (container: HTMLElement) => container.querySelector("[data-mention-pill]")

  it("renders a pill over the picked token", async () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    const { container } = render(<ChatComposer {...base} />)
    await typeMention("@mar")
    fireEvent.keyDown(messageBox(), { key: "Enter" })

    expect(messageBox().value).toBe("@Mart Wisman ")
    expect(pill(container)?.textContent).toBe("@Mart Wisman")
    const classes = pill(container)?.className ?? ""
    expect(classes).toContain("bg-primary/30")
    expect(classes).toContain("ring-1")
    expect(classes).toContain("ring-inset")
    expect(classes).toContain("ring-primary/40")
  })

  it("renders no pill for text with no mention", () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    const { container } = render(<ChatComposer {...base} />)
    fireEvent.change(messageBox(), { target: { value: "just a question" } })

    expect(pill(container)).toBeNull()
    expect(container.querySelector("[data-mention-overlay]")).toBeNull()
  })

  it("removes the token, the pill and the mention on Backspace", async () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    const onSend = mock()
    const { container } = render(<ChatComposer {...base} onSend={onSend} />)
    await typeMention("Show @mar")
    fireEvent.keyDown(messageBox(), { key: "Enter" })
    expect(pill(container)?.textContent).toBe("@Mart Wisman")

    const box = messageBox()
    box.setSelectionRange(box.value.length, box.value.length)
    fireEvent.keyDown(box, { key: "Backspace" })

    expect(box.value).toBe("Show ")
    expect(pill(container)).toBeNull()
    fireEvent.click(screen.getByRole("button", { name: "Send" }))
    expect(onSend).toHaveBeenCalledWith("Show", [])
  })

  it("turns spellcheck off while a mention is held and back on when it goes", async () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    render(<ChatComposer {...base} />)
    expect(messageBox().getAttribute("spellcheck")).toBe("true")

    await typeMention("@mar")
    fireEvent.keyDown(messageBox(), { key: "Enter" })
    expect(messageBox().getAttribute("spellcheck")).toBe("false")

    const box = messageBox()
    box.setSelectionRange(box.value.length, box.value.length)
    fireEvent.keyDown(box, { key: "Backspace" })
    expect(messageBox().getAttribute("spellcheck")).toBe("true")
  })

  it("keeps the overlay and the textarea on one shared text class", async () => {
    stubCatalog({ assets: [MART], namespaces: [] })
    const { container } = render(<ChatComposer {...base} />)
    await typeMention("Show @mar")
    fireEvent.keyDown(messageBox(), { key: "Enter" })

    const overlay = container.querySelector("[data-mention-overlay]") as HTMLElement
    expect(overlay).not.toBeNull()
    for (const cls of COMPOSER_TEXT_CLASSES.split(" ")) {
      expect(messageBox().className).toContain(cls)
      expect(overlay.className).toContain(cls)
    }
  })
})

describe("ChatComposer Ask/Build toggle (AI-21 follow-up)", () => {
  it("hands the picked mode to chooseMode, not to setMode, so the choice is saved", () => {
    const chooseMode = mock()
    const setMode = mock()
    const { container } = render(<ChatComposer {...base} setMode={setMode} chooseMode={chooseMode} />)
    fireEvent.click(within(container).getByRole("button", { name: "Build" }))
    expect(chooseMode).toHaveBeenCalledWith("build")
    expect(setMode).not.toHaveBeenCalled()
  })

  // QA LH-ADM-13-05 (SEC-95): the Build side stays enabled for a role the
  // server keeps in Ask (no `assistant:use`), which reads as an offer the
  // assistant then refuses. It is disabled and says why instead.
  it("offers Build only when the role has it", () => {
    const { container } = render(<ChatComposer {...base} canBuild={false} />)
    const build = within(container).getByRole("button", { name: "Build" })
    expect(build.hasAttribute("disabled")).toBe(true)
    expect(build.getAttribute("title")).toContain("isn't available for your role")
    expect(within(container).getByRole("button", { name: "Ask" }).hasAttribute("disabled")).toBe(false)
  })
})
