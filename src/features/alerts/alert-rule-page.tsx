"use client"

import * as React from "react"
import { useRouter } from "next/navigation"
import { FormPage } from "@/components/patterns/form-page"
import { EmptyState, ErrorState, LoadingSkeleton } from "@/components/patterns/page-states"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import Link from "next/link"
import { useAuth } from "@/features/auth/auth-provider"
import { useService, useServiceAction } from "@/hooks/use-service"
import { alertRuleService, connectorService, dashboardService, metricService, settingsService } from "@/services"
import { HelpHint } from "@/components/patterns/help-hint"
import { FormHint } from "@/components/patterns/form-fields"
import {
  DEFAULT_SCHEDULE, draftFromSchedule, LEGACY_DIGEST_SCHEDULE, ScheduleFields, scheduleOfDraft, zoneOfDraft,
  type ScheduleDraft,
} from "@/features/dashboards/schedule-fields"
import {
  LOAD_ALERT_KINDS,
  QUALITY_ALERT_KIND,
  type AlertRule,
  type SaveAlertRuleInput,
} from "@/services/contracts/alerts"
import { isLoadAlertKind, isQualityAlertKind, mayManageRule, ruleKindLabel } from "./rules-columns"
import { ConfirmActionDialog } from "@/components/patterns/confirm-action-dialog"
import { readableErrorMessage } from "@/lib/notify-message"
import { TablePicker, useTableCatalog } from "@/features/governance/table-picker"
import type { Metric } from "@/services/contracts/metrics"

/**
 * `/alerts/rules/new` and `/alerts/rules/[id]/edit` (`WEB-7` T7, D2/D4/D7):
 * the alert rule form as its own page.
 *
 * `RuleEditDialog` was the last pop-up of the alerts list. The form itself is
 * moved here unchanged: `alertRuleFormFields` and `alertRuleSaveInput` stay
 * pure functions and are reused by the list, which still has to write a rule
 * back when it is switched on or off.
 *
 * Edit loads the rule through `alertRuleService.listRules` (there is no
 * by-id read), so a reload works; an id that names no rule shows the
 * not-found state. The boards and the marts come from `dashboardService`
 * now, which is the layering fix D7 asks for: no feature file calls
 * `/api/dashboard/boards` or `/api/dashboard/fields` by hand.
 */

const OPS = [">", ">=", "<", "<=", "=="]
const AGGS = ["sum", "avg", "max", "min", "count"]

const EMPTY_FORM: AlertRule = {
  id: "", name: "", type: "alert", agg: "sum", op: ">", threshold: 0, channel: "webhook", target: "", enabled: true,
};

/**
 * D5, corrected by `SRC-17` D-c: the line under the two kinds with something
 * special to say. `connector_disabled` is raised since `SRC-11`: once, when a
 * connector fails runs in a row and is paused (30 by default, a setting of the
 * API). `connector_schema_change` is raised: schema change
 * detection (`SRC-8`) sends it when a source table's columns change or a new
 * table appears, so the page no longer tells the user a working rule does not
 * work.
 */
const KIND_NOTES: Record<string, string> = {
  connector_disabled:
    "Raised once when a connector fails runs in a row (30 by default) and is paused. Resume it from its page.",
  connector_schema_change:
    "Raised when a source table's columns change or a new table appears at the source.",
  connector_lag:
    "Raised once when a change-capture connector falls further behind the source than its limit (set on the connector's Change capture tab, 15 minutes by default), and once more when it is back under.",
}

/**
 * Whether the signed-in user sees every tenant: the one grant the API's
 * `is_unrestricted` checks, the literal `*:*` token (a Platform Admin's set).
 * Only such a user may save a rule for all connectors or for uploads (`SRC-7`
 * D7); the API enforces it, this only decides what the form offers.
 */
export function seesEveryTenant(permissions: readonly string[] | undefined): boolean {
  return permissions?.includes("*:*") ?? false
}

/** BI-2: a threshold rule that watches a metric (an empty name is a metric rule not yet filled in). */
export function isMetricRule(rule: { metric?: string }): boolean {
  return rule.metric !== undefined
}

/**
 * Which rule-editor fields apply to a given `AlertRule.type`. A
 * `freshness` rule reuses `mart` as its `<namespace>.<table>` target and
 * sends no `board` — the backend clears `measure`/`agg`/`threshold`/`board`
 * for that kind (`lakehouse-alerts::normalize_input`). The six `SRC-7` kinds
 * have none of mart, measure, aggregate, operator, threshold or board: the
 * five `connector_*` kinds pick a connector (`connector`), offering "All
 * connectors" (`allConnectors`) only when `canSeeAllTenants` and never for
 * `connector_success` (D4); `upload_failure` picks nothing. `note` is the
 * line under the kinds in `KIND_NOTES` (D5, `SRC-17` D-c). Kept pure and DOM-free so it
 * is unit-testable (WS5 item E3).
 */
export function alertRuleFormFields(
  type: string,
  canSeeAllTenants = false
): {
  martMeasure: boolean;
  board: boolean;
  freshnessTarget: boolean;
  connector: boolean;
  allConnectors: boolean;
  note: string | null;
} {
  const none = { connector: false, allConnectors: false, note: null }
  if (type === "freshness") return { martMeasure: false, board: false, freshnessTarget: true, ...none };
  // `DATA-14`: a quality incident rule has a table (`asset`), nothing else; the
  // table field is shown for it by `isQualityAlertKind`, so this return keeps
  // its shape.
  if (isQualityAlertKind(type)) return { martMeasure: false, board: false, freshnessTarget: false, ...none };
  if (type === "pipeline_behind_target") return { martMeasure: false, board: false, freshnessTarget: false, ...none };
  if (type === "alert") return { martMeasure: true, board: false, freshnessTarget: false, ...none };
  if (isLoadAlertKind(type)) {
    const picksConnector = type !== "upload_failure"
    return {
      martMeasure: false,
      board: false,
      freshnessTarget: false,
      connector: picksConnector,
      allConnectors: picksConnector && type !== "connector_success" && canSeeAllTenants,
      note: KIND_NOTES[type] ?? null,
    }
  }
  return { martMeasure: false, board: true, freshnessTarget: false, ...none };
}

/**
 * The body to save for the form `f`. The `SRC-7` kinds send exactly the fields
 * that apply (no mart, measure, aggregate, operator, threshold, board or
 * pipeline) and only a connector for the five connector kinds; every other
 * kind sends the form as it always did.
 */
export function alertRuleSaveInput(f: AlertRule): SaveAlertRuleInput {
  if (isQualityAlertKind(f.type)) {
    return {
      name: f.name.trim(),
      type: f.type,
      channel: f.channel,
      target: (f.target ?? "").trim(),
      enabled: f.enabled,
      ...(f.severity ? { severity: f.severity } : {}),
      asset: (f.asset ?? "").trim(),
    }
  }
  if (f.type === "pipeline_behind_target") {
    return {
      name: f.name.trim(),
      type: f.type,
      channel: f.channel,
      target: (f.target ?? "").trim(),
      enabled: f.enabled,
      pipeline: f.pipeline?.trim() || "*",
      ...(f.severity ? { severity: f.severity } : {}),
    }
  }
  if (!isLoadAlertKind(f.type)) {
    // BI-65 (decision 4): the API refuses a field it does not know, so this is
    // the fields of `SaveAlertRuleInput` and not the stored rule as it came
    // back (`createdAt`, `ownerId`, `chartTitle`, `lastDelivery` and the rest
    // are the server's, never sent). A schedule goes only with a digest.
    return {
      name: f.name,
      type: f.type,
      mart: f.mart,
      measure: f.measure,
      metric: f.metric,
      agg: f.agg,
      op: f.op,
      threshold: f.threshold,
      board: f.board,
      channel: f.channel,
      target: f.target,
      enabled: f.enabled,
      severity: f.severity,
      chart: f.chart,
      series: f.series,
      filters: f.filters,
      condition: f.condition,
      ...(f.type === "digest" && f.schedule ? { schedule: f.schedule, timeZone: f.timeZone } : {}),
    }
  }
  return {
    name: f.name.trim(),
    type: f.type,
    channel: f.channel,
    target: (f.target ?? "").trim(),
    enabled: f.enabled,
    ...(f.severity ? { severity: f.severity } : {}),
    ...(f.type === "upload_failure" ? {} : { connector: f.connector ?? "" }),
  }
}

/** The connector to keep when the kind changes: "All connectors" does not survive a kind that cannot take it. */
export function connectorForKind(type: string, current: string | undefined, canSeeAllTenants: boolean): string | undefined {
  if (!alertRuleFormFields(type, canSeeAllTenants).connector) return undefined
  if (current === "*" && !alertRuleFormFields(type, canSeeAllTenants).allConnectors) return undefined
  return current
}

type AlertConditionProps = {
  readonly f: AlertRule
  readonly setF: React.Dispatch<React.SetStateAction<AlertRule>>
  readonly marts: string[]
  readonly martsError: string | null
  readonly fields: string[]
  readonly fieldsError: string | null
  readonly loadFields: (mart: string) => Promise<void>
  /** BI-2: the saved metrics a rule can watch. */
  readonly metrics: Metric[]
}

const WATCH_ITEMS = { column: "A column of a table", metric: "A metric" }

function AlertConditionFields({
  f,
  setF,
  marts,
  martsError,
  fields,
  fieldsError,
  loadFields,
  metrics,
}: AlertConditionProps) {
  const measurePlaceholder = fields.length > 0 ? "pick" : "pick mart first"
  const watching = isMetricRule(f) ? "metric" : "column"

  return (
    <>
      <div className="grid gap-1.5">
        <Label>Watch</Label>
        <Select
          value={watching}
          items={WATCH_ITEMS}
          onValueChange={(v) =>
            setF((prev) =>
              v === "metric" ? { ...prev, metric: prev.metric ?? "", mart: undefined, measure: undefined } : { ...prev, metric: undefined },
            )
          }
        >
          <SelectTrigger className="w-full" aria-label="Watch">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="column">{WATCH_ITEMS.column}</SelectItem>
            <SelectItem value="metric">{WATCH_ITEMS.metric}</SelectItem>
          </SelectContent>
        </Select>
      </div>
      {watching === "metric" ? (
        <div className="grid gap-1.5">
          {/* UX-1-R9: `save()` refuses an empty metric for a metric rule. */}
          <Label htmlFor="alert-rule-metric" required>Metric</Label>
          <Select
            value={f.metric ?? ""}
            onValueChange={(v) => setF((prev) => ({ ...prev, metric: v ?? "" }))}
          >
            <SelectTrigger id="alert-rule-metric" className="w-full" aria-label="Metric" aria-required>
              <SelectValue placeholder={metrics.length ? "pick a metric" : "no metrics yet"} />
            </SelectTrigger>
            <SelectContent>
              {metrics.map((m) => (
                <SelectItem key={m.id} value={m.name}>
                  {m.label || m.name}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
      ) : null}
      {watching === "metric" ? null : (
      <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
        <div className="grid gap-1.5">
          {/* UX-1-R9: a column-watch rule needs both a mart and a measure
              (the backend rejects an invalid/blank mart or measure). */}
          <Label htmlFor="alert-rule-mart" required>Mart (Gold)</Label>
          <Select
            value={f.mart ?? ""}
            onValueChange={(v) => {
              const mart = v ?? ""
              setF((prev) => ({ ...prev, mart, measure: "" }))
              void loadFields(mart)
            }}
          >
            <SelectTrigger id="alert-rule-mart" className="w-full" aria-required>
              <SelectValue placeholder="pick a mart" />
            </SelectTrigger>
            <SelectContent>
              {marts.map((m) => (
                <SelectItem key={m} value={m}>
                  {m}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          {martsError ? <p className="mt-1 text-xs text-destructive">{martsError}</p> : null}
        </div>
        <div className="grid gap-1.5">
          <Label htmlFor="alert-rule-measure" required>Measure</Label>
          <Select
            value={f.measure ?? ""}
            onValueChange={(v) => setF((prev) => ({ ...prev, measure: v ?? "" }))}
            disabled={fields.length === 0}
          >
            <SelectTrigger id="alert-rule-measure" className="w-full" aria-required>
              <SelectValue placeholder={measurePlaceholder} />
            </SelectTrigger>
            <SelectContent>
              {fields.map((m) => (
                <SelectItem key={m} value={m}>
                  {m}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          {fieldsError ? <p className="mt-1 text-xs text-destructive">{fieldsError}</p> : null}
        </div>
      </div>
      )}
      <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
        {watching === "metric" ? null : (
        <div className="grid gap-1.5">
          <Label>Aggregate</Label>
          <Select
            value={f.agg ?? "sum"}
            onValueChange={(v) => setF((prev) => ({ ...prev, agg: v ?? "sum" }))}
          >
            <SelectTrigger className="w-full">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {AGGS.map((a) => (
                <SelectItem key={a} value={a}>
                  {a}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        )}
        <div className="grid gap-1.5">
          <Label>Operator</Label>
          <Select
            value={f.op ?? ">"}
            onValueChange={(v) => setF((prev) => ({ ...prev, op: v ?? ">" }))}
          >
            <SelectTrigger className="w-full">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {OPS.map((o) => (
                <SelectItem key={o} value={o}>
                  {o}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        <div className="grid gap-1.5">
          <Label>Threshold</Label>
          <Input
            type="number"
            value={f.threshold ?? 0}
            onChange={(e) =>
              setF((prev) => ({ ...prev, threshold: Number(e.target.value) }))
            }
          />
        </div>
      </div>
    </>
  )
}

type DigestConditionProps = {
  readonly f: AlertRule
  readonly setF: React.Dispatch<React.SetStateAction<AlertRule>>
  readonly boards: { id: string; name: string }[]
  readonly boardsError: string | null
  /** BI-65: when it is sent. */
  readonly draft: ScheduleDraft
  readonly onDraftChange: (next: ScheduleDraft) => void
  readonly reportZone: string
}

function DigestConditionFields({ f, setF, boards, boardsError, draft, onDraftChange, reportZone }: DigestConditionProps) {
  return (
    <>
    <div className="grid gap-1.5">
      {/* UX-1-R9: the backend refuses a digest rule with no board. */}
      <Label htmlFor="alert-rule-dashboard" required>Dashboard</Label>
      {/* BI-65 (owner QA): the select only knows a label for the values it is given in `items`; without them the closed trigger showed the board id. A board no longer in the list (deleted) falls back to its id. */}
      <Select
        value={f.board ?? ""}
        items={boards.map((b) => ({ value: b.id, label: b.name }))}
        onValueChange={(v) => setF((prev) => ({ ...prev, board: v ?? "" }))}
      >
        <SelectTrigger id="alert-rule-dashboard" className="w-full" aria-required>
          <SelectValue placeholder="pick a dashboard" />
        </SelectTrigger>
        <SelectContent>
          {boards.map((b) => (
            <SelectItem key={b.id} value={b.id}>
              {b.name}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      {boardsError ? <p className="mt-1 text-xs text-destructive">{boardsError}</p> : null}
    </div>
    {/* BI-65: the same fields the Subscriptions dialog has (one component). */}
    <ScheduleFields id="alert-rule-when" draft={draft} onChange={onDraftChange} reportZone={reportZone} />
    <FormHint>
      <span className="min-w-0 truncate">Sent within 15 minutes of this time</span>
      <HelpHint>The alerts run every 15 minutes, so a digest goes out at the first run after its time.</HelpHint>
    </FormHint>
    </>
  )
}

/**
 * `BI-39` D4: a rule saved before alerts had owners still reads as the Dashboard
 * Viewer role, and the editor says so — saving it makes it read as the person
 * saving. `null` for a digest, an event rule, a new rule, or an owned one.
 */
export function legacyOwnerNote(
  rule: Pick<AlertRule, "type" | "ownerId"> | null
): string | null {
  if (!rule || rule.type !== "alert" || rule.ownerId) return null
  return "This alert was set before alerts had owners and reads as the Dashboard Viewer role. Saving it makes it read as you."
}

/** The stored rule these fields show, or `null` for a new one. */
export function AlertRulePage({ ruleId }: { ruleId?: string }) {
  const router = useRouter()
  const backHref = "/alerts?tab=rules"
  const { user, hasPermission } = useAuth()
  const canSeeAllTenants = seesEveryTenant(user?.permissions)
  const canWriteAlerts = hasPermission("alert:write")

  // The rule being edited, read from the list the page already has to ask
  // for (there is no by-id read). A new rule asks for nothing.
  const rules = useService(
    (signal) => (ruleId ? alertRuleService.listRules(signal) : Promise.resolve([] as AlertRule[])),
    [ruleId]
  )
  const boardsState = useService((signal) => dashboardService.listBoards(signal), [])
  const martsState = useService((signal) => dashboardService.listMarts(signal), [])
  const connectorList = useService((signal) => connectorService.listConnectors(signal), [])
  const metricsState = useService((signal) => metricService.list(signal), [])

  const [f, setF] = React.useState<AlertRule>(EMPTY_FORM)
  const [fields, setFields] = React.useState<string[]>([])
  const [fieldsError, setFieldsError] = React.useState<string | null>(null)
  // WEB-8 D8: the table fields a quality-incident or freshness rule takes are
  // picked from the catalog, not typed.
  const tableCatalog = useTableCatalog()
  const [formErr, setFormErr] = React.useState<string | null>(null)
  // BI-65: a digest's schedule. A new one starts every Monday at 08:00 in the
  // report time zone (an empty zone reads as it); one saved before schedules
  // opens as what it does, daily at 08:00.
  const reporting = useService((signal) => settingsService.getReporting(signal), [])
  const reportZone = reporting.status === "success" ? reporting.data.timeZone : "UTC"
  const [draft, setDraft] = React.useState<ScheduleDraft>(() => draftFromSchedule(DEFAULT_SCHEDULE, ""))
  // The saved rule the form was filled from: only it knows whether it was
  // ever given an owner, and a rename is not a save of what the form holds.
  const [stored, setStored] = React.useState<AlertRule | null>(null)
  const seeded = React.useRef(false)
  // BI-65 (owner QA): what the form held when it was filled (a new rule: empty),
  // to tell "unsaved changes" from none when the back arrow is pressed.
  const [baseline, setBaseline] = React.useState(() =>
    JSON.stringify({ f: EMPTY_FORM, draft: draftFromSchedule(DEFAULT_SCHEDULE, "") })
  )
  const [leaving, setLeaving] = React.useState(false)
  const dirty = JSON.stringify({ f, draft }) !== baseline

  const saveAction = useServiceAction(
    (signal, input: SaveAlertRuleInput, id: string | null) =>
      id ? alertRuleService.updateRule({ ...input, id }, signal) : alertRuleService.createRule(input, signal)
  )

  async function loadFields(mart: string) {
    setFieldsError(null)
    if (!mart) {
      setFields([])
      return
    }
    try {
      setFields(await dashboardService.listMartMeasures(mart))
    } catch (e) {
      // QA LH-SRC-7-10 (SRC-40 D8): the measures' error is a sentence, never
      // the API's code-first text.
      setFieldsError(
        e instanceof Error ? readableErrorMessage(e.message) : "Fields could not be loaded"
      )
      setFields([])
    }
  }

  const rule = ruleId
    ? rules.status === "success"
      ? (rules.data.find((candidate) => candidate.id === ruleId) ?? null)
      : undefined
    : null

  React.useEffect(() => {
    if (!rule || seeded.current) return
    seeded.current = true
    setStored(rule)
    setF({ ...rule })
    const seededDraft =
      rule.type === "digest"
        ? draftFromSchedule(rule.schedule ?? LEGACY_DIGEST_SCHEDULE, rule.timeZone ?? "")
        : draftFromSchedule(DEFAULT_SCHEDULE, "")
    if (rule.type === "digest") setDraft(seededDraft)
    setBaseline(JSON.stringify({ f: { ...rule }, draft: seededDraft }))
    // The rows this rule watches are the mart's, so the measure picker is
    // given them before the form is used.
    if (rule.mart && alertRuleFormFields(rule.type, canSeeAllTenants).martMeasure) {
      void loadFields(rule.mart)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- seed once, from the rule the read found
  }, [rule])

  if (ruleId) {
    if (rules.status === "loading") return <LoadingSkeleton rows={6} />
    if (rules.status === "error") return <ErrorState error={rules.error} onRetry={rules.reload} />
    // One frame between the read arriving and the form being filled from it:
    // a skeleton, never the not-found state that would flash on every visit.
    if (rule && !seeded.current) return <LoadingSkeleton rows={6} />
    if (!rule) {
      return (
        <EmptyState
          title="Rule not found"
          description="This rule was deleted, or the address names one that never existed."
          action={
            <Button variant="outline" size="sm" render={<Link href={backHref} />}>
              Back to Alerts
            </Button>
          }
        />
      )
    }
    // `SEC-91` (amending `DEC-16`) + `SEC-109`: a caller may edit a rule only
    // when the API's `may_manage` allows it (`alert:write`, or their own chart
    // rule). A shared non-owned rule with a hidden target or an owned rule the
    // caller cannot write still shows why instead of a form whose Save fails.
    if (rule && !mayManageRule(rule, { canWrite: canWriteAlerts, userId: user?.id })) {
      return (
        <EmptyState
          title="You cannot change this rule"
          description={
            rule.targetHidden === true
              ? "Seeing where a rule sends, or changing it, needs the alert:write permission."
              : "Changing this rule needs the alert:write permission."
          }
          action={
            <Button variant="outline" size="sm" render={<Link href={backHref} />}>
              Back to Alerts
            </Button>
          }
        />
      )
    }
  }

  const keepingHiddenTarget = Boolean(
    ruleId && stored?.targetHidden === true && f.channel === stored.channel
  )
  const targetPlaceholder = keepingHiddenTarget
    ? "Hidden — leave blank to keep current target"
    : f.channel === "email"
      ? "boss@company.com"
      : "https://hooks.slack.com/services/…"
  const formFields = alertRuleFormFields(f.type, canSeeAllTenants)
  const ownerNote = legacyOwnerNote(stored)
  const connectors =
    connectorList.status === "success"
      ? connectorList.data.map((c) => ({ id: c.id, name: c.name }))
      : []
  // QA LH-SRC-7-10 (SRC-40): `GET /api/connectors` takes `connector:manage`, so
  // a person with `alert:write` and without it saw the API's raw refusal
  // (`permission_denied: connector:manage`). That one gets a sentence that says
  // what the person can do; every other error goes through the shared
  // translation, so no text that starts with one of the API's codes is shown.
  // A refusal is `permission_denied`: the connector client maps a 401 or 403
  // through `deniedFor` (WEB-11, WEB-12).
  const connectorsError =
    connectorList.status === "error"
      ? connectorList.error.code === "permission_denied"
        ? "You do not have permission to choose a connector for this rule."
        : readableErrorMessage(connectorList.error.message)
      : null
  const marts = martsState.status === "success" ? martsState.data.map((m) => m.name) : []
  const martsError =
    martsState.status === "error" ? readableErrorMessage(martsState.error.message) : null
  const boards =
    boardsState.status === "success"
      ? boardsState.data
          .filter((b) => b.id !== "default")
          .map((b) => ({ id: b.id, name: b.name }))
      : []
  const boardsError =
    boardsState.status === "error" ? readableErrorMessage(boardsState.error.message) : null
  const metrics = metricsState.status === "success" ? metricsState.data : []

  async function save() {
    setFormErr(null)
    if (!f.name.trim()) { setFormErr("Name required."); return }
    if (!keepingHiddenTarget && !(f.target ?? "").trim()) {
      setFormErr("Webhook URL / email required.")
      return
    }
    if (f.type === "alert" && isMetricRule(f) && !f.metric) { setFormErr("Pick a metric."); return }
    if (alertRuleFormFields(f.type, canSeeAllTenants).connector && !f.connector) {
      setFormErr("Choose a connector.")
      return
    }
    if (isQualityAlertKind(f.type) && !(f.asset ?? "").trim()) {
      setFormErr("Name the table, or * for every table.")
      return
    }
    const input = alertRuleSaveInput(f)
    if (f.type === "digest") {
      const schedule = scheduleOfDraft(draft)
      if (!schedule) { setFormErr("Choose a time."); return }
      input.schedule = schedule
      input.timeZone = zoneOfDraft(draft, reportZone)
    }
    const saved = await saveAction.run(input, ruleId ?? null)
    if (saved) router.push(backHref)
  }

  return (
    <>
    <FormPage
      title={ruleId ? "Edit rule" : "New rule"}
      description="Alerts fire when a Gold metric crosses a threshold. Digests summarise a dashboard on a schedule. Connector and upload rules tell you when a load fails or succeeds."
      backHref={backHref}
      backLabel="Back to Alerts"
      submitLabel={ruleId ? "Save" : "Create"}
      submittingLabel={ruleId ? "Saving…" : "Creating…"}
      // The form checks on submit, as the dialog did: every message names the
      // field to fill in.
      canSubmit
      submitting={saveAction.status === "pending"}
      // QA LH-SRC-7-10 (SRC-40 D8): a refused save says the shared sentence, not
      // the API's code-first text; `formErr` is the form's own sentence.
      error={
        formErr ?? (saveAction.error ? readableErrorMessage(saveAction.error.message) : null)
      }
      onSubmit={() => void save()}
      // BI-65 (owner QA): one way out, the back arrow; unsaved changes ask first.
      onBack={() => (dirty ? setLeaving(true) : router.push(backHref))}
      className="max-w-xl"
    >
        <div className="grid gap-3">
          <div className="grid gap-1.5">
            <Label htmlFor="alert-rule-name" required>Name</Label>
            <Input
              id="alert-rule-name"
              aria-required
              value={f.name}
              onChange={(e) => setF((prev) => ({ ...prev, name: e.target.value }))}
              placeholder="e.g. Foreign visitors dropped"
            />
          </div>
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div className="grid gap-1.5">
              <Label>Type</Label>
              <Select
                value={f.type}
                onValueChange={(v) =>
                  setF((prev) => {
                    const type = v ?? "alert"
                    return { ...prev, type, connector: connectorForKind(type, prev.connector, canSeeAllTenants) }
                  })
                }
              >
                <SelectTrigger aria-label="Type" className="w-full">
                  <SelectValue>{ruleKindLabel(f.type)}</SelectValue>
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="alert">Threshold alert</SelectItem>
                  <SelectItem value="digest">Dashboard digest</SelectItem>
                  <SelectItem value="freshness">Dataset freshness</SelectItem>
                  <SelectItem value="pipeline_behind_target">Pipeline behind target lag</SelectItem>
                  {LOAD_ALERT_KINDS.map((kind) => (
                    <SelectItem key={kind} value={kind}>
                      {ruleKindLabel(kind)}
                    </SelectItem>
                  ))}
                  {/* DATA-14: only an administrator who sees every tenant may save
                      one (the API enforces it); the form offers what will save. */}
                  {canSeeAllTenants || isQualityAlertKind(f.type) ? (
                    <SelectItem value={QUALITY_ALERT_KIND}>{ruleKindLabel(QUALITY_ALERT_KIND)}</SelectItem>
                  ) : null}
                </SelectContent>
              </Select>
            </div>
            <div className="grid gap-1.5">
              <Label>Delivery</Label>
              <Select
                value={f.channel}
                onValueChange={(v) =>
                  setF((prev) => ({ ...prev, channel: v ?? "webhook" }))
                }
              >
                <SelectTrigger className="w-full">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="webhook">Webhook (Slack/Discord)</SelectItem>
                  <SelectItem value="email">Email (SMTP)</SelectItem>
                </SelectContent>
              </Select>
            </div>
          </div>

          <div className="grid gap-1.5">
            <Label>Severity</Label>
            {/* The backend's SEVERITIES accepts exactly these five strings
                and 400s on anything else; "(none)" must send no `severity`
                field at all, never an empty string or the literal "none"
                the backend would reject. */}
            <Select
              value={f.severity ?? "none"}
              onValueChange={(v) => setF((prev) => ({ ...prev, severity: !v || v === "none" ? undefined : v }))}
            >
              <SelectTrigger className="w-full">
                <SelectValue placeholder="Severity" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="none">(none)</SelectItem>
                <SelectItem value="critical">Critical</SelectItem>
                <SelectItem value="high">High</SelectItem>
                <SelectItem value="medium">Medium</SelectItem>
                <SelectItem value="low">Low</SelectItem>
                <SelectItem value="info">Info</SelectItem>
              </SelectContent>
            </Select>
          </div>

          {formFields.connector ? (
            <div className="grid gap-1.5">
              {/* UX-1-R9: `save()` refuses a connector rule with no connector. */}
              <Label htmlFor="alert-rule-connector" required>Connector</Label>
              <Select
                value={f.connector ?? ""}
                onValueChange={(v) => setF((prev) => ({ ...prev, connector: v ?? "" }))}
              >
                <SelectTrigger id="alert-rule-connector" aria-required>
                  <SelectValue placeholder="pick a connector">
                    {f.connector === "*"
                      ? "All connectors"
                      : (connectors.find((c) => c.id === f.connector)?.name ?? f.connector)}
                  </SelectValue>
                </SelectTrigger>
                <SelectContent>
                  {formFields.allConnectors ? <SelectItem value="*">All connectors</SelectItem> : null}
                  {connectors.map((c) => (
                    <SelectItem key={c.id} value={c.id}>
                      {c.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              {connectorsError ? <p className="mt-1 text-xs text-destructive">{connectorsError}</p> : null}
            </div>
          ) : null}
          {formFields.note ? <p className="text-xs text-muted-foreground">{formFields.note}</p> : null}

          {isQualityAlertKind(f.type) ? (
            // UX-1-R9: `save()` refuses a quality rule with no table scope.
            <TablePicker
              id="alert-rule-quality-table"
              label="Table (zone.table, or * for every table)"
              required
              value={f.asset ?? ""}
              onChange={(asset) => setF((prev) => ({ ...prev, asset }))}
              catalog={tableCatalog}
              allowEveryTable
              description="Sent when a quality incident opens on the table: a check that fails, or a load far smaller or later than usual. An incident that is still open is not sent again."
            />
          ) : null}

          {formFields.freshnessTarget ? (
            // UX-1-R9: a freshness rule's target table is mandatory; the
            // backend validates it as <namespace>.<table> on save.
            <TablePicker
              id="alert-rule-freshness-table"
              label="Table (namespace.table)"
              required
              value={f.mart ?? ""}
              onChange={(mart) => setF((prev) => ({ ...prev, mart }))}
              catalog={tableCatalog}
            />
          ) : formFields.martMeasure ? (
            <AlertConditionFields
              f={f}
              setF={setF}
              marts={marts}
              martsError={martsError}
              fields={fields}
              fieldsError={fieldsError}
              loadFields={loadFields}
              metrics={metrics}
            />
          ) : formFields.board ? (
            <DigestConditionFields f={f} setF={setF} boards={boards} boardsError={boardsError}
              draft={draft} onDraftChange={setDraft} reportZone={reportZone} />
          ) : null}

          <div className="grid gap-1.5">
            {/* UX-1-R9 & SEC-91: `save()` requires a target unless the caller is
                editing a rule whose target is hidden and keeping its channel. */}
            <Label htmlFor="alert-rule-target" required={!keepingHiddenTarget}>
              {f.channel === "email" ? "Recipient email" : "Webhook URL"}
            </Label>
            <Input
              id="alert-rule-target"
              aria-required={!keepingHiddenTarget || undefined}
              value={f.target ?? ""}
              onChange={(e) => setF((prev) => ({ ...prev, target: e.target.value }))}
              placeholder={targetPlaceholder}
            />
          </div>

          {ownerNote ? (
            <p className="text-xs text-muted-foreground">{ownerNote}</p>
          ) : null}
        </div>
    </FormPage>
    <ConfirmActionDialog
      open={leaving}
      onOpenChange={setLeaving}
      title="Discard your changes?"
      description="The rule keeps what it had before; what you changed here is not saved."
      confirmLabel="Discard changes"
      destructive
      onConfirm={() => router.push(backHref)}
    />
    </>
  )
}
