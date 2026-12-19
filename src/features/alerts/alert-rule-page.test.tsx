// `WEB-7` T7 (D2/D4/D7): the alert rule form is its own page. These render
// the page and read the body it sends, so the moved form is exercised through
// the same service calls the list used to make.
//
// `next/navigation` is stubbed before any import resolves (`mock.module` is
// hoisted), and every service read is spied, so nothing leaves the test.

let pushed: string[] = []
mock.module("next/navigation", () => ({
  usePathname: () => "/alerts/rules/new",
  useSearchParams: () => new URLSearchParams(),
  useRouter: () => ({
    push: (href: string) => {
      pushed.push(href)
    },
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import * as realAuth from "@/features/auth/auth-provider"
const real = { ...realAuth }
let permissions: string[] = []
mock.module("@/features/auth/auth-provider", () => ({
  ...real,
  useAuth: () => ({
    user: { id: "u1", permissions },
    hasPermission: (perm: string) => permissions.includes(perm),
    signOut: () => {},
    refresh: () => {},
    loading: false,
  }),
}))

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { afterAll, afterEach, beforeEach, describe, expect, it, mock, spyOn } from "bun:test"
import { alertRuleService, assetService, connectorService, dashboardService, metricService, settingsService } from "@/services"
import { ServiceError } from "@/services/errors"
import type { AlertRule } from "@/services/contracts/alerts"
import { AlertRulePage } from "./alert-rule-page"

afterAll(() => {
  mock.module("@/features/auth/auth-provider", () => real)
})

afterEach(() => {
  cleanup()
  mock.restore()
  pushed = []
  permissions = []
})

beforeEach(() => {
  pushed = []
  // Most cases exercise the manager form; a read-only case overrides this.
  permissions = ["alert:write"]
})

const RULE: AlertRule = {
  id: "al_1234",
  name: "Visitors in Bali",
  type: "alert",
  mart: "mart_wisman",
  measure: "jumlah",
  agg: "sum",
  op: ">",
  threshold: 100,
  channel: "email",
  target: "sari@meridian.example",
  enabled: true,
}

/** Every read the page makes, answered without a network. */
function stubReads(rules: AlertRule[] = []) {
  spyOn(alertRuleService, "listRules").mockResolvedValue(rules)
  spyOn(dashboardService, "listBoards").mockResolvedValue([{ id: "default", name: "Main" }])
  spyOn(dashboardService, "listMarts").mockResolvedValue([{ name: "mart_wisman" }])
  spyOn(dashboardService, "listMartMeasures").mockResolvedValue(["jumlah", "nights"])
  spyOn(connectorService, "listConnectors").mockResolvedValue([])
  spyOn(metricService, "list").mockResolvedValue([])
  // BI-65: a digest's schedule opens in the report time zone.
  spyOn(settingsService, "getReporting").mockResolvedValue({ timeZone: "Asia/Jakarta" } as never)
  // WEB-8 D8: the table pickers read the catalog.
  // Shaped like the API's list rows (`DATA-54`): a Silver row's `id` is its
  // table key; a Bronze row's `id` is a registry slug and its table is named
  // by `tableKey`.
  spyOn(assetService, "listAssets").mockResolvedValue([
    { id: "silver.orders", name: "Orders", namespace: "silver" },
    { id: "raw-orders", name: "Raw Orders", namespace: "primer", tableKey: "bronze.raw_orders" },
  ] as never)
}

/** base-ui's Select commits on the pointer sequence, not on a bare click. */
function pickOption(option: HTMLElement) {
  fireEvent.pointerDown(option, { button: 0, pointerType: "mouse" })
  fireEvent.mouseDown(option, { button: 0 })
  fireEvent.pointerUp(option, { button: 0, pointerType: "mouse" })
  fireEvent.mouseUp(option, { button: 0 })
  fireEvent.click(option)
}

describe("the alert rule page (WEB-7 T7)", () => {
  it("creates a rule from its own page and goes back to the list", async () => {
    stubReads()
    const create = spyOn(alertRuleService, "createRule").mockResolvedValue(RULE)
    render(<AlertRulePage />)

    fireEvent.change(await screen.findByPlaceholderText("e.g. Foreign visitors dropped"), {
      target: { value: "  Visitors in Bali " },
    })
    fireEvent.change(screen.getByPlaceholderText("https://hooks.slack.com/services/…"), {
      target: { value: " https://hooks.example.com/x " },
    })
    fireEvent.click(screen.getByRole("button", { name: "Create" }))

    await waitFor(() => expect(create).toHaveBeenCalledTimes(1))
    // A threshold rule goes out as the form holds it, but only the fields the
    // API takes (BI-65: it refuses the rest).
    expect(create.mock.calls[0]?.[0]).toEqual({
      name: "  Visitors in Bali ",
      type: "alert",
      agg: "sum",
      op: ">",
      threshold: 0,
      channel: "webhook",
      target: " https://hooks.example.com/x ",
      enabled: true,
    })
    await waitFor(() => expect(pushed).toEqual(["/alerts?tab=rules"]))
  })

  it("loads a saved rule by id and writes the change back with its id", async () => {
    stubReads([RULE])
    const update = spyOn(alertRuleService, "updateRule").mockResolvedValue(RULE)
    render(<AlertRulePage ruleId="al_1234" />)

    const name = (await screen.findByDisplayValue("Visitors in Bali")) as HTMLInputElement
    expect((screen.getByRole("heading", { level: 1 }) as HTMLElement).textContent).toBe(
      "Edit rule"
    )
    expect((screen.getByDisplayValue("sari@meridian.example") as HTMLInputElement).value).toBe(
      "sari@meridian.example"
    )
    fireEvent.change(name, { target: { value: "Visitors in Jakarta" } })
    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    await waitFor(() => expect(update).toHaveBeenCalledTimes(1))
    expect(update.mock.calls[0]?.[0]).toMatchObject({
      id: "al_1234",
      name: "Visitors in Jakarta",
      channel: "email",
    })
    await waitFor(() => expect(pushed).toEqual(["/alerts?tab=rules"]))
  })

  it("has no Cancel button: the back arrow is the one way out, and it leaves without asking when nothing changed", async () => {
    stubReads([RULE])
    render(<AlertRulePage ruleId="al_1234" />)
    await screen.findByDisplayValue("Visitors in Bali")
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull()
    fireEvent.click(screen.getByText("Back to Alerts"))
    expect(pushed).toEqual(["/alerts?tab=rules"])
    expect(screen.queryByText("Discard your changes?")).toBeNull()
  })

  it("asks before the back arrow throws away unsaved changes", async () => {
    stubReads([RULE])
    render(<AlertRulePage ruleId="al_1234" />)
    fireEvent.change(await screen.findByDisplayValue("Visitors in Bali"), { target: { value: "Visitors in Jakarta" } })
    fireEvent.click(screen.getByText("Back to Alerts"))
    expect(pushed).toEqual([])
    expect(await screen.findByText("Discard your changes?")).toBeTruthy()
    fireEvent.click(await screen.findByText("Discard changes"))
    expect(pushed).toEqual(["/alerts?tab=rules"])
  })

  it("shows the dashboard's name, not its id, on a saved digest", async () => {
    const DIGEST: AlertRule = {
      id: "al_digest", name: "Weekly", type: "digest", board: "b_813fc488", channel: "email",
      target: "sari@meridian.example", enabled: true,
      schedule: { kind: "daily", hour: 8, minute: 0 },
    } as AlertRule
    stubReads([DIGEST])
    spyOn(dashboardService, "listBoards").mockResolvedValue([{ id: "b_813fc488", name: "qa-accept delivery" }])
    render(<AlertRulePage ruleId="al_digest" />)
    const trigger = await screen.findByRole("combobox", { name: /dashboard/i })
    await waitFor(() => expect(trigger.textContent).toContain("qa-accept delivery"))
    expect(trigger.textContent).not.toContain("b_813fc488")
  })

  it("shows the not-found state for an id nothing has", async () => {
    stubReads()
    render(<AlertRulePage ruleId="gone" />)

    expect(await screen.findByText("Rule not found")).toBeDefined()
    expect(screen.getByText("Back to Alerts").closest("a")?.getAttribute("href")).toBe("/alerts?tab=rules")
  })

  // DEC-16 (QA LH-SRC-7-04, SRC-42): the API sends a rule without its target to
  // a caller who may not manage it, and the page says so instead of rendering a
  // form whose Save the API would refuse.
  it("says a rule whose target is hidden cannot be changed", async () => {
    permissions = []
    stubReads([{ ...RULE, target: undefined, targetHidden: true }])
    render(<AlertRulePage ruleId="al_1234" />)

    expect(await screen.findByText("You cannot change this rule")).toBeDefined()
    expect(
      screen.getByText(
        "Seeing where a rule sends, or changing it, needs the alert:write permission."
      )
    ).toBeDefined()
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull()
    expect(screen.getByText("Back to Alerts").closest("a")?.getAttribute("href")).toBe("/alerts?tab=rules")
  })

  it("still renders the form for a caller who may manage the rule", async () => {
    permissions = ["alert:write"]
    stubReads([RULE])
    render(<AlertRulePage ruleId="al_1234" />)

    expect(await screen.findByRole("button", { name: "Save" })).toBeDefined()
    expect(screen.queryByText("You cannot change this rule")).toBeNull()
  })

  // `SEC-109`: an owner of a mart rule without alert:write cannot update it
  // (the API's may_manage is alert:write or own chart rule), so the edit page
  // offers no Save button; an own chart rule remains editable without it.
  it("says a read-only owner of a mart rule cannot change it", async () => {
    permissions = ["alert:read"]
    stubReads([{ ...RULE, ownerId: "u1" }])
    render(<AlertRulePage ruleId="al_1234" />)

    expect(await screen.findByText("You cannot change this rule")).toBeDefined()
    expect(screen.getByText("Changing this rule needs the alert:write permission.")).toBeDefined()
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull()
  })

  it("lets the owner of a chart rule edit it without alert:write", async () => {
    permissions = ["alert:read"]
    stubReads([{ ...RULE, chart: "c1", condition: "above", ownerId: "u1" }])
    render(<AlertRulePage ruleId="al_1234" />)

    expect(await screen.findByRole("button", { name: "Save" })).toBeDefined()
    expect(screen.queryByText("You cannot change this rule")).toBeNull()
  })

  // SEC-91 (amending DEC-16): a non-owner holding `alert:write` receives
  // `targetHidden: true`, may still edit the rule, sees a clear placeholder,
  // and can save without entering a new target so the backend preserves the
  // stored one.
  it("lets an alert:write user edit a rule with a hidden target and save with blank target (SEC-91)", async () => {
    permissions = ["alert:read", "alert:write"]
    const hiddenRule: AlertRule = { ...RULE, target: undefined, targetHidden: true }
    stubReads([hiddenRule])
    const update = spyOn(alertRuleService, "updateRule").mockResolvedValue(hiddenRule)
    render(<AlertRulePage ruleId="al_1234" />)

    const name = (await screen.findByDisplayValue("Visitors in Bali")) as HTMLInputElement
    const targetInput = screen.getByPlaceholderText(
      "Hidden — leave blank to keep current target"
    ) as HTMLInputElement
    expect(targetInput.value).toBe("")

    fireEvent.change(name, { target: { value: "Visitors renamed" } })
    fireEvent.click(screen.getByRole("button", { name: "Save" }))

    await waitFor(() => expect(update).toHaveBeenCalledTimes(1))
    expect(update.mock.calls[0]?.[0]).toMatchObject({
      id: "al_1234",
      name: "Visitors renamed",
      channel: "email",
    })
    expect(update.mock.calls[0]?.[0]?.target ?? "").toBe("")
    await waitFor(() => expect(pushed).toEqual(["/alerts?tab=rules"]))
  })

  it("says which field is missing instead of saving", async () => {
    stubReads()
    const create = spyOn(alertRuleService, "createRule").mockResolvedValue(RULE)
    render(<AlertRulePage />)

    fireEvent.click(await screen.findByRole("button", { name: "Create" }))

    expect((await screen.findByRole("alert")).textContent).toBe("Name required.")
    expect(create).not.toHaveBeenCalled()
    expect(pushed).toEqual([])
  })

  it("warns that a rule saved before owners will read as the person who saves it (BI-39 D4)", async () => {
    stubReads([{ ...RULE, ownerId: undefined }])
    render(<AlertRulePage ruleId="al_1234" />)

    expect(
      await screen.findByText(
        "This alert was set before alerts had owners and reads as the Dashboard Viewer role. Saving it makes it read as you."
      )
    ).toBeDefined()
  })

  it("shows the server's refusal in the form's own alert", async () => {
    stubReads()
    spyOn(alertRuleService, "createRule").mockRejectedValue(
      new Error("That webhook address is not allowed.")
    )
    render(<AlertRulePage />)

    fireEvent.change(await screen.findByPlaceholderText("e.g. Foreign visitors dropped"), {
      target: { value: "R" },
    })
    fireEvent.change(screen.getByPlaceholderText("https://hooks.slack.com/services/…"), {
      target: { value: "https://hooks.example.com/x" },
    })
    fireEvent.click(screen.getByRole("button", { name: "Create" }))

    expect((await screen.findByRole("alert")).textContent).toBe(
      "That webhook address is not allowed."
    )
    expect(pushed).toEqual([])
  })
})

// WEB-8 D8: the tables a quality-incident or freshness rule watches are
// picked from the catalog instead of typed.
describe("the table pickers on the alert rule page (WEB-8 D8)", () => {
  async function chooseType(label: string) {
    fireEvent.click(screen.getByRole("combobox", { name: "Type" }))
    pickOption(await screen.findByRole("option", { name: label }))
  }

  it("picks a quality alert's table from the catalog, with Every table still offered", async () => {
    // Only a user who sees every tenant is offered a quality rule (the API
    // enforces it too), which is the kind whose table is picked here.
    permissions = ["*:*"]
    stubReads()
    const create = spyOn(alertRuleService, "createRule").mockResolvedValue(RULE)
    render(<AlertRulePage />)
    fireEvent.change(await screen.findByPlaceholderText("e.g. Foreign visitors dropped"), {
      target: { value: "Quality" },
    })
    await chooseType("Quality incident opened")

    const field = await screen.findByRole("button", {
      name: "Table (zone.table, or * for every table)",
    })
    fireEvent.click(field)
    const options = await screen.findAllByRole("option")
    expect(options.map((o) => o.textContent)).toEqual([
      "Every table",
      "bronze.raw_orders",
      "silver.orders",
    ])
    fireEvent.click(options[2] as HTMLElement)

    fireEvent.change(screen.getByPlaceholderText("https://hooks.slack.com/services/…"), {
      target: { value: "https://hooks.example.com/x" },
    })
    fireEvent.click(screen.getByRole("button", { name: "Create" }))
    await waitFor(() => expect(create).toHaveBeenCalledTimes(1))
    expect(create.mock.calls[0]?.[0]).toMatchObject({ type: "quality_incident", asset: "silver.orders" })
  })

  it("picks a freshness rule's table from the catalog", async () => {
    stubReads()
    const create = spyOn(alertRuleService, "createRule").mockResolvedValue(RULE)
    render(<AlertRulePage />)
    fireEvent.change(await screen.findByPlaceholderText("e.g. Foreign visitors dropped"), {
      target: { value: "Fresh" },
    })
    await chooseType("Dataset freshness")

    const field = await screen.findByRole("button", { name: "Table (namespace.table)" })
    fireEvent.click(field)
    const options = await screen.findAllByRole("option")
    expect(options.map((o) => o.textContent)).toEqual(["bronze.raw_orders", "silver.orders"])
    fireEvent.click(options[0] as HTMLElement)

    fireEvent.change(screen.getByPlaceholderText("https://hooks.slack.com/services/…"), {
      target: { value: "https://hooks.example.com/x" },
    })
    fireEvent.click(screen.getByRole("button", { name: "Create" }))
    await waitFor(() => expect(create).toHaveBeenCalledTimes(1))
    expect(create.mock.calls[0]?.[0]).toMatchObject({ type: "freshness", mart: "bronze.raw_orders" })
  })
})

// QA LH-SRC-7-10 (SRC-40 D8): the form and its reads say a refusal in words,
// never the API's own `permission_denied: connector:manage` text.
describe("a refusal on the alert rule page (LH-SRC-7-10)", () => {
  async function chooseType(label: string) {
    fireEvent.click(screen.getByRole("combobox", { name: "Type" }))
    pickOption(await screen.findByRole("option", { name: label }))
  }

  it("says in words that the connector cannot be chosen, not the API's code", async () => {
    stubReads()
    // `GET /api/connectors` takes `connector:manage`; the form only needs
    // `alert:write`.
    // The shape the connector client produces for a 403 since WEB-11 (deniedFor).
    spyOn(connectorService, "listConnectors").mockRejectedValue(
      new ServiceError("permission_denied", "You don't have access. This needs the connector:manage permission.", 403)
    )
    render(<AlertRulePage />)
    fireEvent.change(await screen.findByPlaceholderText("e.g. Foreign visitors dropped"), {
      target: { value: "Load" },
    })
    await chooseType("Connector run failed")

    expect(
      await screen.findByText("You do not have permission to choose a connector for this rule.")
    ).toBeTruthy()
    expect(document.body.textContent).not.toMatch(/permission_denied/)
  })

  it("shows the shared sentence when the save is refused", async () => {
    stubReads()
    spyOn(alertRuleService, "createRule").mockRejectedValue(
      new ServiceError("permission_denied", "permission_denied: alert:write", 403)
    )
    render(<AlertRulePage />)
    fireEvent.change(await screen.findByPlaceholderText("e.g. Foreign visitors dropped"), {
      target: { value: "Visitors in Bali" },
    })
    fireEvent.change(screen.getByPlaceholderText("https://hooks.slack.com/services/…"), {
      target: { value: "https://hooks.example.com/x" },
    })
    fireEvent.click(screen.getByRole("button", { name: "Create" }))

    expect(
      await screen.findByText("You don't have access. This needs the alert:write permission.")
    ).toBeTruthy()
    expect(document.body.textContent).not.toMatch(/permission_denied/)
  })
})

/** The label and the control beside it, for a field whose Label wraps with its input/select. */
function field(labelText: string) {
  const label = screen.getByText(labelText)
  const control = label.parentElement?.querySelector('[role="combobox"], input, textarea') as HTMLElement | null
  return { label, control }
}

function expectRequiredField(labelText: string) {
  const { label, control } = field(labelText)
  expect(label.getAttribute("data-required")).toBe("")
  expect(control?.getAttribute("aria-required")).toBe("true")
}

function expectOptionalField(labelText: string) {
  const { label, control } = field(labelText)
  expect(label.hasAttribute("data-required")).toBe(false)
  expect(control?.hasAttribute("aria-required")).toBe(false)
}

async function chooseRuleType(label: string) {
  fireEvent.click(screen.getByRole("combobox", { name: "Type" }))
  pickOption(await screen.findByRole("option", { name: label }))
}

/**
 * UX-1-R9: the new page marked only Name. Every field a kind's save guard
 * refuses blank must carry the shared star and required semantics, while
 * kind-defaulted selects stay optional.
 */
describe("required-field indicators on the alert rule page (UX-1-R9)", () => {
  // UX-5: the form explains no "* Required" convention; the star itself stays
  // on the required Name of this mixed form.
  it("renders no '* Required' line while the mixed form still stars Name", async () => {
    stubReads()
    render(<AlertRulePage />)
    await screen.findByPlaceholderText("e.g. Foreign visitors dropped")
    expect(screen.queryByText("Required")).toBeNull()
    expectRequiredField("Name")
  })

  it("requires name, target, mart and measure on a threshold alert, not the defaulted selects", async () => {
    stubReads()
    render(<AlertRulePage />)
    await screen.findByPlaceholderText("e.g. Foreign visitors dropped")
    expectRequiredField("Name")
    expectRequiredField("Webhook URL")
    expectRequiredField("Mart (Gold)")
    expectRequiredField("Measure")
    expectOptionalField("Type")
    expectOptionalField("Delivery")
    expectOptionalField("Severity")
    expectOptionalField("Aggregate")
    expectOptionalField("Operator")
    expectOptionalField("Threshold")
  })

  it("requires a metric and drops mart/measure when watching a metric", async () => {
    stubReads()
    render(<AlertRulePage />)
    await screen.findByPlaceholderText("e.g. Foreign visitors dropped")
    fireEvent.click(screen.getByRole("combobox", { name: "Watch" }))
    pickOption(await screen.findByRole("option", { name: "A metric" }))
    expectRequiredField("Metric")
    expect(screen.queryByText("Mart (Gold)")).toBeNull()
    expect(screen.queryByText("Measure")).toBeNull()
  })

  it("requires a dashboard on a digest and a connector on a connector rule", async () => {
    stubReads()
    render(<AlertRulePage />)
    await screen.findByPlaceholderText("e.g. Foreign visitors dropped")
    await chooseRuleType("Dashboard digest")
    expectRequiredField("Dashboard")
    await chooseRuleType("Connector run failed")
    expectRequiredField("Connector")
  })

  it("saves a digest with its schedule: weekly on Monday at 08:00 in the report time zone to start", async () => {
    stubReads()
    spyOn(dashboardService, "listBoards").mockResolvedValue([{ id: "b_sales", name: "Sales" }])
    const create = spyOn(alertRuleService, "createRule").mockResolvedValue(RULE)
    render(<AlertRulePage />)
    fireEvent.change(await screen.findByPlaceholderText("e.g. Foreign visitors dropped"), { target: { value: "Monday digest" } })
    await chooseRuleType("Dashboard digest")
    // The same fields the Subscriptions dialog has.
    expect(screen.getByText("Repeat")).toBeTruthy()
    expect(screen.getByText("Time zone")).toBeTruthy()
    expect((screen.getByLabelText("Time") as HTMLInputElement).value).toBe("08:00")
    fireEvent.click(screen.getByRole("combobox", { name: /dashboard/i }))
    pickOption(await screen.findByRole("option", { name: "Sales" }))
    fireEvent.change(screen.getByPlaceholderText("https://hooks.slack.com/services/…"), { target: { value: "https://hooks.example.com/x" } })
    fireEvent.click(screen.getByRole("button", { name: "Create" }))
    await waitFor(() => expect(create).toHaveBeenCalledTimes(1))
    expect(create.mock.calls[0]?.[0]).toMatchObject({
      type: "digest",
      board: "b_sales",
      schedule: { kind: "weekly", weekday: 1, hour: 8, minute: 0 },
      timeZone: "Asia/Jakarta",
    })
  })

  it("stars the table picker on a freshness and a quality rule without a false button attribute", async () => {
    permissions = ["*:*"]
    stubReads()
    render(<AlertRulePage />)
    await screen.findByPlaceholderText("e.g. Foreign visitors dropped")
    await chooseRuleType("Dataset freshness")
    // The catalog-backed TablePicker trigger is a button, which has no
    // supported aria-required; the star is the supported indicator.
    expect(screen.getByText("Table (namespace.table)").getAttribute("data-required")).toBe("")
    await chooseRuleType("Quality incident opened")
    expect(screen.getByText("Table (zone.table, or * for every table)").getAttribute("data-required")).toBe("")
  })
})
