"use client"

import * as React from "react"
import Link from "next/link"
import { useRouter, useSearchParams } from "next/navigation"
import { AlertCircleIcon, BoxIcon, CodeIcon, DatabaseIcon, ListChecksIcon, PlayIcon, PlusIcon, TableIcon } from "lucide-react"
import { FormPage } from "@/components/patterns/form-page"
import { ConfirmActionDialog } from "@/components/patterns/confirm-action-dialog"
import { EmptyState } from "@/components/patterns/page-states"
import { SelectField } from "@/components/patterns/select-field"
import { SuggestInput } from "@/components/patterns/suggest-input"
import { SqlColumnChips, SqlRowsTable } from "@/components/patterns/sql-rows-table"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { Textarea } from "@/components/ui/textarea"
import { useAuth } from "@/features/auth/auth-provider"
import { useService, useServiceAction } from "@/hooks/use-service"
import { catalogRefusal } from "@/lib/catalog-refusal"
import {
  editTextProblems,
  parsePipelineText,
  pipelineText,
  type PipelineTextMaterialization,
  type PipelineTextProblem,
} from "@/lib/pipeline-text"
import { withNotify } from "@/lib/notify"
import {
  MAX_INPUTS,
  MAX_PUBLISHED,
  MAX_STEPS,
  READS_AS_YOU_NOTICE,
  addInput,
  addStep,
  canAddInput,
  canAddStep,
  canPublish,
  blockingRulesFor,
  canonicalZone,
  columnsRead,
  definitionBody,
  definitionChanged,
  displayErrorMessage,
  droppedPublished,
  editorProblems,
  editorStateFrom,
  effectiveInputs,
  errorItemId,
  errorTarget,
  hasProblems,
  initialColumnChange,
  saveBlockers,
  moveStep,
  noStepLine,
  outputSourceLine,
  previewAsRecords,
  previewRequest,
  previewKey,
  publishStep,
  publishedEntry,
  readColumns,
  readableItems,
  readableNames,
  sqlStepHint,
  readsName,
  readsAsYouAfterSave,
  removeItem,
  renameItem,
  setInputTable,
  switchToSql,
  unpublishStep,
  updateInput,
  updatePublished,
  updateStep,
  writtenTables,
  type Column,
  type EditorSelection,
  type EditorState,
  type EditorStep,
  type SaveBlocker,
} from "@/lib/pipeline-editor"
import { cn } from "@/lib/utils"
import { assetService, connectorService, governanceService, lakehouseService, pipelineService } from "@/services"
import type {
  Pipeline,
  PipelineDetail,
  PipelinePreview,
  PipelinePreviewInput,
  PipelineStep,
  PipelineStepSqlInput,
  TargetLag,
} from "@/services/contracts/pipelines"
import { connectorLoadTriggerOn, withConnectorLoadTrigger } from "./pipeline-connector-trigger"
import {
  AggregateStepPane,
  FilterStepPane,
  StepSqlSection,
  InputPane,
  JoinStepPane,
  OutputPane,
  PANE_REFUSAL_ID,
  PaneProblem,
  PublishSection,
  type BlockingRules,
  SqlStepPane,
  TransformStepPane,
  UnknownStepPane,
  type ConnectorSource,
  type FailedRow,
  type InputColumnsState,
  type Invalid,
} from "./pipeline-editor-panes"
import { isSchedulable, PipelineScheduleField } from "./pipeline-schedule-field"
import { PipelineTextTab } from "./pipeline-text-tab"
import { BRONZE_ZONE, reuploadTriggerOn, showsReuploadSwitch, withReuploadTrigger } from "./pipeline-reupload-trigger"
import {
  catalogAssetId,
  catalogNamespaceForZone,
  INPUT_ZONE_VALUES,
  OUTPUT_ZONE_VALUES,
  ZONE_LABELS,
} from "./pipeline-zones"

/** The key a selection is filed under: the item's id, or `output`. */
function selectionKey(selection: EditorSelection): string {
  return selection.kind === "output" ? "output" : selection.id
}

/**
 * The pipeline editor behind both `/pipelines/create` and
 * `/pipelines/[pipelineId]/edit` (BLD-1 part 1 D17, decision 7). It replaces
 * the five-step wizard: a pipeline is inputs, steps and an output (D1), and
 * the page edits them as such.
 *
 * - `FormPage` is the shell; two tabs, **Build** and **Schedule and
 *   settings**. Build is a rail (Inputs, Steps, Output) and, beside it, the
 *   pane of the selected item above its preview, the chart builder's layout.
 * - Every save sends `inputs` and `steps`, never the fields of before (D3).
 *   The Materialization section on the Settings tab owns `kind` and the
 *   BLD-12 fields: a full rebuild, or an incremental append / partition
 *   replace with a cursor column, granularity and lookback window.
 * - A refusal that names `inputs[i]` or `steps[i]` selects that item and
 *   shows the message in its pane (D7).
 * - The preview runs the selected input or step as the person looking
 *   (decision 13, D16) and says when the definition changed since it ran.
 * - Saving a change to the inputs or steps of a pipeline that reads as
 *   someone else says first that it will read as you from now on (D17a,
 *   decision 14).
 *
 * The connector (`BLD-7`, `BLD-9`) and the two trigger switches (`DATA-19`
 * D3, `BLD-7` decision 4) are on the second tab and concern the first
 * input, as the API's rules do (D12).
 */
export function PipelineEditor({ existing }: { existing?: PipelineDetail }) {
  const router = useRouter()
  const searchParams = useSearchParams()
  const { user } = useAuth()
  const def = existing?.definition ?? null
  const [tab, setTab] = React.useState<"build" | "settings" | "text">("build")
  const [name, setName] = React.useState(existing?.name ?? "")
  const [description, setDescription] = React.useState(existing?.description ?? "")
  const [editor, setEditor] = React.useState<EditorState>(() => editorStateFrom(def))
  // BLD-17 P7: the stored published entries by the ids the editor gave
  // their steps (`editorStateFrom` hands out the same ids every time), so a
  // step turned off can say which stored table stops being refreshed.
  const storedPublished = React.useMemo(() => editorStateFrom(def).published, [def])
  const [selection, setSelection] = React.useState<EditorSelection>(() => {
    const first = editorStateFrom(def).inputs[0]
    return first ? { kind: "input", id: first.id } : { kind: "output" }
  })
  const [targetZone, setTargetZone] = React.useState(def ? canonicalZone(def.targetZone) : "silver")
  const [targetTable, setTargetTable] = React.useState(def?.targetTable ?? "")
  // BLD-10 D2: a copy with no step is legitimate, but it has to be chosen.
  // A stored pipeline with no step IS a plain copy, so it starts on; a new
  // one starts off.
  const [plainCopy, setPlainCopy] = React.useState(() => Boolean(existing) && (def?.steps.length ?? 0) === 0)
  // A cron by default: the free-text default used to be "Every hour", which
  // reads like a schedule but is not one the orchestrator can run.
  const [schedule, setSchedule] = React.useState(existing?.schedule ?? "0 * * * *")
  const connectorIdFromUrl = searchParams.get("connectorId") ?? ""
  const [connectorId, setConnectorId] = React.useState(def?.connectorId ?? connectorIdFromUrl)
  const hasConnector = connectorId.trim().length > 0
  // BLD-10 D1: FBIC does nothing in this version; a new pipeline sends it
  // off and an edit sends the stored value back unchanged. It is not on the
  // page (D17 lists what the second tab holds, and FBIC is not in it).
  const fbicEnabled = def?.fbicEnabled ?? false
  // BLD-12: the materialization section on the Settings tab. An edit sends
  // the stored values back; a create starts on the full rebuild the console
  // has always produced. `batch` still stores the values (the API resets
  // them) so toggling back and forth does not silently lose an author's
  // configuration before they save.
  const [kind, setKind] = React.useState<"batch" | "incremental">(
    existing?.kind === "incremental" ? "incremental" : "batch"
  )
  const [incrementalColumn, setIncrementalColumn] = React.useState(def?.incrementalColumn ?? "")
  const [incrementalStrategy, setIncrementalStrategy] = React.useState<"append" | "partition_replace">(
    def?.incrementalStrategy === "partition_replace" ? "partition_replace" : "append"
  )
  const [partitionGranularity, setPartitionGranularity] = React.useState<"day" | "month">(
    def?.partitionGranularity === "month" ? "month" : "day"
  )
  const [lookbackHours, setLookbackHours] = React.useState(String(def?.lookbackHours ?? 0))
  // BLD-17 P9, P10: what a run does when the columns change.
  const [columnChange, setColumnChange] = React.useState(() => initialColumnChange(def?.onColumnChange, !existing))
  // BLD-17 P13: the rules a run will check before publishing, read once;
  // which of them apply follows the tables as they are edited.
  const qualityRules = useService((signal) => governanceService.listQuality(signal), [])
  // Plan X5: on Create, the target lag a pasted text carries, sent with the
  // create body. On Edit the target lag is the pipeline page's (X4).
  const [textTargetLag, setTextTargetLag] = React.useState<TargetLag | null>(null)
  // Plan X4: an edit of the text that is not applied yet (`null`: none), the
  // last Apply's problems, and a counter that remounts the schedule picker
  // after an Apply (it keeps its own preset-or-custom mode).
  const [textDraft, setTextDraft] = React.useState<string | null>(null)
  const [textProblems, setTextProblems] = React.useState<PipelineTextProblem[]>([])
  const [applied, setApplied] = React.useState(0)

  const connectors = useService((signal) => connectorService.listConnectors(signal), [])
  // BLD-7 decision 5: the connector's ingest targets, from the read the
  // connector page already uses (`GET /api/connectors/{id}/ingest-spec`).
  const connectorSpec = useService(
    (signal) => (hasConnector ? connectorService.getIngestSpec(connectorId.trim(), signal) : Promise.resolve(null)),
    [connectorId, hasConnector]
  )
  const connectorTargets = React.useMemo(() => {
    if (!hasConnector || connectorSpec.status !== "success" || connectorSpec.data === null) return null
    const targets = connectorSpec.data.sourceObjects.map((object) => object.target).filter(Boolean)
    return Array.from(new Set(targets)).sort()
  }, [hasConnector, connectorSpec.status, connectorSpec.data])
  const connector: ConnectorSource | null = hasConnector
    ? { connectorId: connectorId.trim(), targets: connectorTargets, failed: connectorSpec.status === "error" }
    : null
  // The inputs as they will be saved: with a connector, its own first input.
  // BLD-1 part 1 S3 review R1-S4: until the connector's tables are read (or
  // when that read fails) nothing is known about them, so the stored input
  // stays as it is; otherwise the page would empty its table, flag it and
  // count a change nobody made (D17a's sentence with it).
  const inputs = React.useMemo(
    () => effectiveInputs(editor.inputs, hasConnector ? connectorTargets : null),
    [editor.inputs, hasConnector, connectorTargets]
  )
  const shownState = React.useMemo(() => ({ ...editor, inputs }), [editor, inputs])
  const firstZone = inputs[0]?.zone.trim() ?? ""
  const firstTable = inputs[0]?.table.trim() ?? ""

  // DATA-19 D3 and BLD-7 decision 4: the two switches, each owning one
  // entry of the stored chain (`existing.dependsOn`); every other upstream
  // is carried through untouched.
  const [reuploadOn, setReuploadOn] = React.useState(() =>
    reuploadTriggerOn(existing?.dependsOn, def?.inputs[0]?.zone ?? "bronze", Boolean(existing))
  )
  const [connectorLoadOn, setConnectorLoadOn] = React.useState(() =>
    connectorLoadTriggerOn(existing?.dependsOn, hasConnector ? BRONZE_ZONE : (def?.inputs[0]?.zone ?? "bronze"), hasConnector, Boolean(existing))
  )
  function dependsOnFor(zone: string): string[] {
    return withConnectorLoadTrigger(
      withReuploadTrigger(existing?.dependsOn, zone, hasConnector ? false : reuploadOn),
      zone,
      hasConnector,
      connectorLoadOn
    )
  }

  // The zone pickers offer the product's medallion zones, not Lakekeeper's
  // Iceberg namespaces: the latter leak `default` and hide ClickHouse's
  // `silver` and `serving`. Both lists are fixed, so neither picker has a
  // loading or failed state. `pipeline-zones.ts` explains the mapping.

  // Every input's columns with their types, read per input by
  // `InputColumnsReader` below (BLD-1 part 1 S3 review R1-S6: one read keyed
  // on every input re-read all of them on each keystroke in one table name).
  const [inputColumns, setInputColumns] = React.useState<Record<string, Column[] | null>>({})
  // BLD-27 (LH-BLD-1-08): track table-level access refusals per input so the
  // input pane surfaces an honest refusal instead of "once the table exists".
  const [inputInaccessible, setInputInaccessible] = React.useState<Record<string, string | null>>({})
  // BLD-34: whether the input's columns are loading, could not be loaded, or
  // are ready, so the input pane says the honest state for a chosen table.
  const [inputColumnsState, setInputColumnsState] = React.useState<Record<string, InputColumnsState>>({})
  const reportColumns = React.useCallback(
    (id: string, columns: Column[] | null, inaccessible: string | null, state: InputColumnsState) => {
      setInputColumns((prev) => (prev[id] === columns ? prev : { ...prev, [id]: columns }))
      setInputInaccessible((prev) => (prev[id] === inaccessible ? prev : { ...prev, [id]: inaccessible }))
      setInputColumnsState((prev) => (prev[id] === state ? prev : { ...prev, [id]: state }))
    },
    []
  )
  // Cursor suggestions: the columns already known for the inputs. Free text
  // stays allowed — a column the editor has not read yet is still valid.
  const cursorSuggestions = React.useMemo(
    () => Array.from(new Set(Object.values(inputColumns).flatMap((c) => c?.map((x) => x.name) ?? []))).sort(),
    [inputColumns]
  )

  // ── the preview (D16) ──────────────────────────────────────────────
  const preview = useServiceAction((signal, body: PipelinePreviewInput) => pipelineService.previewPipelineStep(body, signal))
  /**
   * The item and the key of the preview that ran last, and which editor item
   * each input and step of its body was, so its refusal can be put on the
   * item it names (R1-S5).
   */
  const [ran, setRan] = React.useState<{ item: string; key: string; inputIds: string[]; stepIds: string[] } | null>(null)
  /** The last successful preview of each item, with the key it was made for. */
  const [results, setResults] = React.useState<Record<string, { key: string; data: PipelinePreview }>>({})
  React.useEffect(() => {
    if (preview.status !== "success" || ran === null) return
    const data = preview.data
    setResults((prev) => (prev[ran.item]?.data === data ? prev : { ...prev, [ran.item]: { key: ran.key, data } }))
  }, [preview.status, preview.data, ran])
  const request = previewRequest(inputs, editor.steps, selection)
  const currentBody = "body" in request ? request.body : null
  const currentKey = currentBody ? previewKey(currentBody) : null
  const itemKey = selectionKey(selection)
  async function runPreview() {
    if (!("body" in request) || currentKey === null) return
    setRan({ item: itemKey, key: currentKey, inputIds: request.inputIds, stepIds: request.stepIds })
    await preview.run(request.body)
  }
  /**
   * BLD-16 / J9: runs the preview of ONE read item, without selecting it, so
   * a form step's pane can load the columns of what it reads (D16) while the
   * person keeps editing the step.
   */
  async function previewReadItem(itemId: string) {
    const isInput = editor.inputs.some((input) => input.id === itemId)
    const target: EditorSelection = isInput ? { kind: "input", id: itemId } : { kind: "step", id: itemId }
    const itemRequest = previewRequest(inputs, editor.steps, target)
    if (!("body" in itemRequest)) return
    setRan({
      item: selectionKey(target),
      key: previewKey(itemRequest.body),
      inputIds: itemRequest.inputIds,
      stepIds: itemRequest.stepIds,
    })
    await preview.run(itemRequest.body)
  }
  // BLD-1 part 1 S3 review R1-S5: the item a preview's refusal names, read
  // through the body that was sent (a preview sends a part of the
  // definition, so `inputs[0]` there may be the editor's third input).
  const previewError = preview.status === "error" ? preview.error.message : null
  const previewErrorDisplay = previewError ? displayErrorMessage(previewError) : null
  const previewErrorItem = previewError && ran ? errorItemId(ran, errorTarget(previewError)) : null
  // A step's columns are known once it was previewed: they feed the pickers
  // of a form step that reads it.
  const stepColumns = React.useMemo(() => {
    const out: Record<string, Column[] | null> = {}
    for (const step of editor.steps) out[step.id] = results[step.id]?.data.columns ?? null
    return out
  }, [editor.steps, results])

  // ── a form step as SQL (BLD-16 / J6) ─────────────────────────────────
  const stepSql = useServiceAction((signal, body: PipelineStepSqlInput) => pipelineService.stepSql(body, signal))
  /** The step whose SQL was shown, the body it was shown for, and the route's own text. */
  const [shownSql, setShownSql] = React.useState<{ step: string; key: string; data: string } | null>(null)
  /** The step a Switch was asked for; the confirm dialog is open while this is set. */
  const [switching, setSwitching] = React.useState<string | null>(null)
  /** The step the last route call was for, so a refusal is shown on it (D7). */
  const [ranSql, setRanSql] = React.useState<string | null>(null)
  /** The body a "Show as SQL" of `stepId` sends now: the definition and the step's name. */
  function stepSqlBody(stepId: string): PipelineStepSqlInput | null {
    const index = editor.steps.findIndex((step) => step.id === stepId)
    if (index < 0) return null
    return { ...definitionBody(inputs, editor.steps), step: editor.steps[index].name.trim() }
  }
  async function showStepSql(stepId: string) {
    const body = stepSqlBody(stepId)
    if (body === null) return
    setRanSql(stepId)
    const data = await stepSql.run(body)
    if (data === null) return
    setShownSql({ step: stepId, key: JSON.stringify(body), data: data.sql })
  }
  /**
   * J6, the one-way switch: asked for through a confirm (the page's dialog),
   * then the step is REPLACED with the route's own text, unformatted — same
   * id, same name, same place — and nothing is saved until Save. The route's
   * refusal is shown in the pane, so a person never switches into SQL the
   * API would not accept.
   */
  async function switchStepToSql(stepId: string) {
    const body = stepSqlBody(stepId)
    if (body === null) {
      setSwitching(null)
      return
    }
    setRanSql(stepId)
    const data = await stepSql.run(body)
    if (data === null) return
    setEditor((prev) => switchToSql(prev, stepId, data.sql))
    setShownSql(null)
    setSwitching(null)
  }
  /** The section every form pane carries (J6); `null` for the kinds it is not for. */
  function sqlSectionFor(step: EditorStep): React.ReactNode {
    if (step.kind !== "transform" && step.kind !== "join" && step.kind !== "aggregate" && step.kind !== "filter")
      return null
    const key = stepSqlBody(step.id)
    const currentKey = key === null ? null : JSON.stringify(key)
    const shown = shownSql !== null && shownSql.step === step.id ? shownSql : null
    return (
      <StepSqlSection
        text={shown ? shown.data : null}
        stale={shown !== null && currentKey !== shown.key}
        error={ranSql === step.id && stepSql.status === "error" ? displayErrorMessage(stepSql.error.message) : null}
        pending={ranSql === step.id && stepSql.status === "pending"}
        onShow={() => void showStepSql(step.id)}
        onSwitch={() => setSwitching(step.id)}
      />
    )
  }

  // ── checks and the save ────────────────────────────────────────────
  const problems = editorProblems(shownState, { targetZone, targetTable, plainCopy, hasConnector })
  const changed = def ? definitionChanged(inputs, editor.steps, def) : true
  const readsAsYou = Boolean(existing) && readsAsYouAfterSave(existing?.runAs, user?.id ?? null, changed)
  const save = useServiceAction(
    withNotify(
      existing
        ? { success: "Pipeline saved", error: "Failed to save pipeline" }
        : { success: "Pipeline created", error: "Failed to create pipeline" },
      (signal, body: ReturnType<typeof saveBody>): Promise<Pipeline> =>
        existing
          ? pipelineService.updatePipeline(
              existing.id,
              {
                // BLD-12: the Materialization section now owns these. The
                // store writes `incremental_column` from the body with no
                // COALESCE (`lakehouse-store/src/pipelines.rs`, `update`), so
                // every save sends all four fields — a `batch` save is reset
                // by the API, never by the page guessing what to keep.
                kind,
                incrementalColumn: kind === "incremental" ? incrementalColumn.trim() : undefined,
                incrementalStrategy,
                partitionGranularity,
                lookbackHours: Number(lookbackHours) || 0,
                ...body.definition,
                onColumnChange: body.onColumnChange,
                fbicEnabled,
                targetZone: body.targetZone,
                targetTable: body.targetTable,
                schedule: body.schedule,
                description: body.description,
                // DATA-19 D3 + BLD-7 D4: sent on every save, so switching
                // one off CLEARS its stored upstream.
                dependsOn: body.dependsOn,
                // BLD-9 / decision 7: sent on every save, so "No connector"
                // clears the stored one (an omitted field means "unchanged").
                connectorId: connectorId.trim() || null,
              },
              signal
            )
          : pipelineService.createPipeline(
              {
                name: body.name,
                kind,
                incrementalColumn: kind === "incremental" ? incrementalColumn.trim() : undefined,
                incrementalStrategy,
                partitionGranularity,
                lookbackHours: Number(lookbackHours) || 0,
                ...body.definition,
                onColumnChange: body.onColumnChange,
                fbicEnabled,
                targetZone: body.targetZone,
                targetTable: body.targetTable,
                schedule: body.schedule,
                connectorId: connectorId.trim() || undefined,
                description: body.description || undefined,
                dependsOn: body.dependsOn,
                // Plan X5: a pipeline made from a text keeps its target lag.
                ...(textTargetLag !== null ? { targetLag: textTargetLag } : {}),
              },
              signal
            ),
      // BLD-34: the toast repeats the 1-based label the pane shows, not the
      // wire `inputs[i]`/`steps[i]` path (the API sentence itself is unchanged).
      displayErrorMessage
    )
  )
  function saveBody() {
    return {
      name: name.trim(),
      // BLD-17 D3: every save sends the list the page shows, so a step
      // turned off is unpublished rather than kept by an absent field.
      definition: definitionBody(inputs, editor.steps, editor.published),
      targetZone: targetZone.trim(),
      targetTable: targetTable.trim(),
      onColumnChange: columnChange,
      schedule: schedule.trim(),
      description: description.trim(),
      dependsOn: dependsOnFor(firstZone),
    }
  }
  // The ids of what was sent, so a refusal's `steps[1]` names the item it
  // meant even if the steps were moved since (D7).
  const [sent, setSent] = React.useState<{
    inputIds: string[]
    stepIds: string[]
    /** The body the save sent, so a refusal goes away once the definition changes (BLD-34). */
    bodyKey: string
    /** Each form step's operations as sent, so a refused one is marked only while they are unchanged (R1-S7). */
    transforms: Record<string, string[]>
    /** BLD-16: each form step's body as sent, so a refused `<field>[j]` row is marked only while the step is unchanged (R1-S7's rule, kept for the form kinds). */
    forms: Record<string, PipelineStep>
  } | null>(null)
  /** The whole save body plus the materialization fields, for stale-refusal checks (BLD-34). */
  function saveRequestKey(): string {
    return JSON.stringify({
      ...saveBody(),
      kind,
      incrementalColumn: kind === "incremental" ? incrementalColumn.trim() : undefined,
      incrementalStrategy,
      partitionGranularity,
      lookbackHours: Number(lookbackHours) || 0,
      fbicEnabled,
      connectorId: connectorId.trim() || null,
    })
  }
  async function handleSubmit() {
    // The bodies a save sends, once: the step a refusal names is found in
    // them by id, and the row it marks stays marked only while the step's
    // body is still this one.
    const bodies = definitionBody(inputs, editor.steps)
    const body = saveBody()
    setSent({
      inputIds: inputs.map((input) => input.id),
      stepIds: editor.steps.map((step) => step.id),
      bodyKey: saveRequestKey(),
      transforms: Object.fromEntries(editor.steps.flatMap((step) => (step.kind === "transform" ? [[step.id, step.transforms]] : []))),
      forms: Object.fromEntries(editor.steps.map((step, index) => [step.id, bodies.steps[index]])),
    })
    const result = await save.run(body)
    // Straight to the pipeline's own page, where it can be marked ready and
    // run; the list is one click away.
    if (result) router.push(`/pipelines/${encodeURIComponent(existing?.id ?? result.id)}`)
  }
  // BLD-34: a stale refusal is cleared when the definition it was for
  // changes, instead of lingering until the next submit.
  const saveStale = sent !== null && saveRequestKey() !== sent.bodyKey
  const saveError = save.status === "error" && !saveStale ? save.error.message : null
  const saveErrorDisplay = saveError ? displayErrorMessage(saveError) : null
  const saveTarget = saveError ? errorTarget(saveError) : null
  const errorItem = sent ? errorItemId(sent, saveTarget) : null
  // D7: a refusal that names an item selects it, on the Build tab.
  // Only a new refusal moves the selection; editing afterwards does not.
  React.useEffect(() => {
    if (!errorItem) return
    const isInput = sent?.inputIds.includes(errorItem) ?? false
    setSelection({ kind: isInput ? "input" : "step", id: errorItem })
    setTab("build")
  }, [errorItem, saveError, sent])

  const scheduleOk = schedule.trim() !== "" && isSchedulable(schedule)
  // BLD-12: a cursor is the one field this page makes mandatory for an
  // incremental pipeline; the API refuses a missing one with a 400, so say
  // it here instead of sending a save that cannot succeed.
  const cursorMissing = kind === "incremental" && incrementalColumn.trim() === ""
  const lookbackInvalid = !/^\d+$/.test(lookbackHours.trim()) || Number(lookbackHours) < 0 || Number(lookbackHours) > 720
  const materializationProblem = cursorMissing
    ? "Incremental pipelines need a cursor column."
    : lookbackInvalid
      ? "Lookback hours must be a whole number between 0 and 720."
      : null
  // ── the Text tab (plan X3, X4) ─────────────────────────────────────
  const materialization: PipelineTextMaterialization =
    kind === "batch"
      ? { kind: "batch" }
      : incrementalStrategy === "append"
        ? { kind: "incremental", strategy: "append", cursor: incrementalColumn.trim() }
        : {
            kind: "incremental",
            strategy: "partition_replace",
            cursor: incrementalColumn.trim(),
            partitionBy: partitionGranularity,
            lookbackHours: Number(lookbackHours) || 0,
          }
  const definitionNow = definitionBody(inputs, editor.steps, editor.published)
  // The text of the page as it is now: what the other tabs would save.
  const currentText = pipelineText({
    name: name.trim(),
    description: description.trim(),
    inputs: definitionNow.inputs,
    steps: definitionNow.steps,
    published: definitionNow.published ?? [],
    output: { zone: targetZone.trim(), table: targetTable.trim(), onColumnChange: columnChange },
    materialization,
    schedule: schedule.trim(),
    targetLag: existing ? (existing.targetLag ?? null) : textTargetLag,
  })
  const textPending = textDraft !== null && textDraft !== currentText
  function applyText() {
    const source = textDraft ?? currentText
    const result = parsePipelineText(source)
    if ("problems" in result) {
      setTextProblems(result.problems)
      return
    }
    const values = result.values
    if (existing) {
      const refused = editTextProblems(source, values, { name: existing.name, targetLag: existing.targetLag })
      if (refused.length > 0) {
        setTextProblems(refused)
        return
      }
    }
    // X4: the inputs, steps, published steps, output, column choice,
    // materialization, schedule and description are replaced; on Create the
    // name and the target lag too. New ids count on from the state's own, so
    // no applied item takes an old item's preview or error.
    const next = editorStateFrom({ inputs: values.inputs, steps: values.steps, published: values.published }, editor.seq)
    setEditor(next)
    setSelection(next.inputs[0] ? { kind: "input", id: next.inputs[0].id } : { kind: "output" })
    // `BLD-10` D2: `steps: []` is the plain-copy choice.
    setPlainCopy(values.steps.length === 0)
    setTargetZone(values.output.zone)
    setTargetTable(values.output.table)
    setColumnChange(values.output.onColumnChange)
    setKind(values.materialization.kind)
    if (values.materialization.kind === "incremental") {
      setIncrementalStrategy(values.materialization.strategy)
      setIncrementalColumn(values.materialization.cursor)
      if (values.materialization.strategy === "partition_replace") {
        setPartitionGranularity(values.materialization.partitionBy)
        setLookbackHours(String(values.materialization.lookbackHours))
      }
    }
    // X2 writes `""` for "manual only"; the page's picker stores that as
    // `manual` (`pipeline-schedule-field.tsx`), and `parseSchedule` reads
    // both the same.
    setSchedule(values.schedule.trim() === "" ? "manual" : values.schedule)
    setDescription(values.description)
    if (!existing) {
      setName(values.name)
      setTextTargetLag(values.targetLag)
    }
    setTextProblems([])
    setTextDraft(null)
    setApplied((n) => n + 1)
  }
  function discardText() {
    setTextDraft(null)
    setTextProblems([])
  }

  const canSubmit =
    name.trim() !== "" && !hasProblems(problems) && scheduleOk && materializationProblem === null && !textPending
  const blockers = saveBlockers(shownState, problems, { name, scheduleOk, textPending })
  if (materializationProblem) blockers.push({ text: materializationProblem, target: { kind: "materialization" } })
  const nameRef = React.useRef<HTMLInputElement>(null)
  function goTo(target: SaveBlocker["target"]) {
    if (target.kind === "name") {
      nameRef.current?.focus()
      return
    }
    if (target.kind === "schedule" || target.kind === "materialization") {
      setTab("settings")
      return
    }
    if (target.kind === "text") {
      setTab("text")
      return
    }
    setTab("build")
    setSelection(target)
  }

  function select(next: EditorSelection) {
    setSelection(next)
  }
  function onAddInput() {
    const added = addInput(editor, hasConnector)
    if (added.id) {
      setEditor(added.state)
      select({ kind: "input", id: added.id })
    }
  }
  function onAddStep(kind: "transform" | "sql" | "join" | "aggregate" | "filter") {
    const added = addStep(editor, kind)
    if (!added.id) return
    setEditor(added.state)
    select({ kind: "step", id: added.id })
    // BLD-10 D2: a pipeline with a step is never also a plain copy.
    setPlainCopy(false)
  }
  function onRemove(id: string) {
    const next = removeItem(editor, id)
    setEditor(next)
    const first = next.inputs[0]
    select(first ? { kind: "input", id: first.id } : { kind: "output" })
  }

  /** An input's or a step's current name, by id. */
  function itemName(id: string): string {
    return [...editor.inputs, ...editor.steps].find((item) => item.id === id)?.name ?? ""
  }

  // ── the pane of the selected item ──────────────────────────────────
  const errorMessageId = PANE_REFUSAL_ID
  function problemFor(id: string): React.ReactNode {
    if (errorItem === id && saveErrorDisplay)
      return <PaneProblem id={errorMessageId} message={saveErrorDisplay} tone="error" />
    const problem = problems.items[id]
    return problem ? <PaneProblem id={`problem-${id}`} message={problem.message} tone="hint" /> : null
  }
  /** The control the item's own problem is about, and its sentence's id (R1-S10). */
  function invalidFor(id: string): Invalid {
    const problem = problems.items[id]
    return problem && !(errorItem === id && saveError) ? { field: problem.field, describedBy: `problem-${id}` } : null
  }
  /**
   * What a rail item is described by: the refusal or the problem said about
   * it. R1-S10: it pointed at the pane's sentence, which exists only while
   * that item's pane is open, so the rail now carries its own.
   */
  function railDescription(id: string): string | undefined {
    if (errorItem === id && saveErrorDisplay) return saveErrorDisplay
    if (previewErrorItem === id && previewErrorDisplay) return previewErrorDisplay
    return problems.items[id]?.message
  }
  /**
   * BLD-16 / J9: what a save refusal named on a form step, and the message
   * it said, marked only while the step's body is still the one that was
   * sent (R1-S7's rule for a refused transform row, kept for a refused
   * `<field>[j]` row).
   */
  function failedFor(stepId: string): FailedRow {
    const base = { field: null as string | null, row: null as number | null, message: errorItem === stepId ? saveErrorDisplay : null }
    if (sent === null || saveTarget === null || saveTarget.kind !== "step") return base
    if (sent.stepIds[saveTarget.index] !== stepId) return base
    const index = editor.steps.findIndex((step) => step.id === stepId)
    const body = definitionBody(inputs, editor.steps).steps[index]
    const unchanged = JSON.stringify(sent.forms[stepId]) === JSON.stringify(body)
    if (!unchanged) return base
    return { field: saveTarget.field, row: saveTarget.row, message: errorItem === stepId ? saveErrorDisplay : null }
  }

  /**
   * BLD-17: the publish section of step `index`, or nothing for the last
   * step unless it is still published (then the switch that turns it off
   * stands next to the problem that says why, P1).
   */
  function publishFor(step: EditorStep, index: number): React.ReactNode {
    const entry = publishedEntry(editor, step.id)
    const last = index === editor.steps.length - 1
    if (last && entry === null) return null
    const stored = storedPublished.find((candidate) => candidate.stepId === step.id)
    return (
      <PublishSection
        stepId={step.id}
        entry={entry}
        canTurnOn={canPublish(editor, step.id)}
        offReason={`At most ${MAX_PUBLISHED} steps of a pipeline can be published.`}
        storedTable={stored ? `${stored.zone}.${stored.table}` : null}
        zones={OUTPUT_ZONE_VALUES}
        zoneLabels={ZONE_LABELS}
        invalid={invalidFor(step.id)}
        onToggle={(on) =>
          setEditor((prev) => (on ? publishStep(prev, step.id, { targetZone, targetTable }) : unpublishStep(prev, step.id)))
        }
        onZone={(zone) => setEditor((prev) => updatePublished(prev, step.id, { zone }))}
        onTable={(table) => setEditor((prev) => updatePublished(prev, step.id, { table }))}
      />
    )
  }

  let pane: React.ReactNode = null
  let paneTitle = "Output"
  if (selection.kind === "input") {
    const index = editor.inputs.findIndex((input) => input.id === selection.id)
    const input = editor.inputs[index]
    if (input) {
      paneTitle = `Input ${input.name || index + 1}`
      pane = (
        <InputPane
          key={input.id}
          input={input}
          shown={inputs[index]}
          index={index}
          canRemove={editor.inputs.length > 1}
          connector={connector}
          zones={INPUT_ZONE_VALUES}
          zoneLabels={ZONE_LABELS}
          columns={inputColumns[input.id] ?? null}
          inaccessible={inputInaccessible[input.id] ?? null}
          columnsState={inputColumnsState[input.id] ?? (input.table.trim() === "" ? "none" : "loading")}
          problem={problemFor(input.id)}
          invalid={invalidFor(input.id)}
          onRename={(next) => setEditor((prev) => renameItem(prev, input.id, next))}
          onZone={(zone) => setEditor((prev) => updateInput(prev, input.id, { zone }))}
          onTable={(table) => setEditor((prev) => setInputTable(prev, input.id, table))}
          onRemove={() => onRemove(input.id)}
        />
      )
    }
  } else if (selection.kind === "step") {
    const index = editor.steps.findIndex((step) => step.id === selection.id)
    const step = editor.steps[index]
    if (step) {
      paneTitle = `Step ${step.name || index + 1}`
      const common = {
        index,
        count: editor.steps.length,
        problem: problemFor(step.id),
        invalid: invalidFor(step.id),
        onRename: (next: string) => setEditor((prev) => renameItem(prev, step.id, next)),
        onMove: (delta: -1 | 1) => setEditor((prev) => moveStep(prev, step.id, delta)),
        onRemove: () => onRemove(step.id),
        publish: publishFor(step, index),
      }
      pane =
        step.kind === "transform" ? (
          <React.Fragment key={step.id}>
            <TransformStepPane
              key={step.id}
              {...common}
              step={step}
              readable={readableItems(shownState, index)}
              readsName={readsName(shownState, step.reads)}
              columns={columnsRead(step, inputColumns, stepColumns)}
              readsStep={editor.steps.some((other) => "id" in step.reads && other.id === step.reads.id)}
              // BLD-1 part 1 S3 review R1-S7: `steps[i].transforms[j]` names a
              // row of what was sent. Once the operations change, row j may be
              // another one, so the row is marked only while they are the ones
              // sent; the message stays on the step.
              failedTransform={
                errorItem === step.id &&
                saveTarget?.kind === "step" &&
                sameList(sent?.transforms[step.id], step.transforms)
                  ? saveTarget.transform
                  : null
              }
              failedMessage={errorItem === step.id ? saveErrorDisplay : null}
              failedMessageId={errorMessageId}
              onChange={(patch) => setEditor((prev) => updateStep(prev, step.id, patch))}
            />
            {sqlSectionFor(step)}
          </React.Fragment>
        ) : step.kind === "sql" ? (
          <SqlStepPane
            key={step.id}
            {...common}
            step={step}
            state={shownState}
            inputColumns={inputColumns}
            hint={sqlStepHint(step.sql, readableNames(shownState, index))}
            onSql={(sql) => setEditor((prev) => updateStep(prev, step.id, { sql }))}
          />
        ) : step.kind === "join" ? (
          <React.Fragment key={step.id}>
          <JoinStepPane
            key={step.id}
            {...common}
            step={step}
            readable={readableItems(shownState, index)}
            leftName={readsName(shownState, step.left)}
            rightName={readsName(shownState, step.right)}
            inputColumns={inputColumns}
            stepColumns={stepColumns}
            failed={failedFor(step.id)}
            onChange={(patch) => setEditor((prev) => updateStep(prev, step.id, patch))}
            onPreviewItem={(itemId) => void previewReadItem(itemId)}
          />
          {sqlSectionFor(step)}
          </React.Fragment>
        ) : step.kind === "aggregate" ? (
          <React.Fragment key={step.id}>
          <AggregateStepPane
            key={step.id}
            {...common}
            step={step}
            readable={readableItems(shownState, index)}
            readsName={readsName(shownState, step.reads)}
            columns={readColumns(step.reads, inputColumns, stepColumns)}
            failed={failedFor(step.id)}
            onChange={(patch) => setEditor((prev) => updateStep(prev, step.id, patch))}
            onPreviewItem={(itemId) => void previewReadItem(itemId)}
          />
          {sqlSectionFor(step)}
          </React.Fragment>
        ) : step.kind === "filter" ? (
          <React.Fragment key={step.id}>
          <FilterStepPane
            key={step.id}
            {...common}
            step={step}
            readable={readableItems(shownState, index)}
            readsName={readsName(shownState, step.reads)}
            columns={readColumns(step.reads, inputColumns, stepColumns)}
            failed={failedFor(step.id)}
            onChange={(patch) => setEditor((prev) => updateStep(prev, step.id, patch))}
            onPreviewItem={(itemId) => void previewReadItem(itemId)}
          />
          {sqlSectionFor(step)}
          </React.Fragment>
        ) : (
          <UnknownStepPane key={step.id} {...common} step={step} />
        )
    }
  }
  if (pane === null) {
    const blocking: BlockingRules =
      qualityRules.status === "loading"
        ? { status: "loading" }
        : qualityRules.status === "error"
          ? { status: "error", message: qualityRules.error.message }
          : {
              status: "ready",
              rules: blockingRulesFor(qualityRules.data, writtenTables({ targetZone, targetTable }, editor.published)),
            }
    pane = (
      <OutputPane
        targetZone={targetZone}
        targetTable={targetTable}
        zones={OUTPUT_ZONE_VALUES}
        zoneLabels={ZONE_LABELS}
        writtenFrom={outputSourceLine({ inputs, steps: editor.steps }, plainCopy)}
        plainCopy={plainCopy}
        plainCopyAllowed={editor.steps.length === 0}
        problem={problems.output ? <PaneProblem id="problem-output" message={problems.output.message} tone="hint" /> : null}
        invalid={problems.output ? { field: problems.output.field, describedBy: "problem-output" } : null}
        notPublished={droppedPublished(def?.published, definitionBody(inputs, editor.steps, editor.published).published ?? [])}
        columnChange={columnChange}
        blocking={blocking}
        incremental={kind === "incremental"}
        onColumnChange={setColumnChange}
        onZone={setTargetZone}
        onTable={setTargetTable}
        onPlainCopy={setPlainCopy}
      />
    )
  }

  // Decision 13: the preview reads as the person looking, never the author.
  const readsAsOther = Boolean(existing?.runAs) && existing?.runAs !== user?.id
  const result = results[itemKey]
  const thisRun = ran?.item === itemKey
  const previewPane = (
    <section aria-label="Preview" className="flex min-w-0 min-h-72 flex-col gap-3 border-t border-border px-5 py-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="min-w-0">
          <p className="break-words text-sm font-medium">Preview of {currentBody?.upTo ?? "this item"}</p>
          <p className="text-xs text-muted-foreground">
            First 100 rows, as you may see them.
            {readsAsOther
              ? ` The pipeline reads as ${existing?.runAsName ?? "its author"}, so what it writes can differ.`
              : ""}
          </p>
        </div>
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={!currentBody || (thisRun && preview.status === "pending")}
          onClick={() => void runPreview()}
        >
          <PlayIcon aria-hidden />
          {thisRun && preview.status === "pending" ? "Running…" : result ? "Run again" : "Preview"}
        </Button>
      </div>
      {"reason" in request ? <p className="text-xs text-muted-foreground">{request.reason}</p> : null}
      {thisRun && previewErrorDisplay ? (
        <div className="flex min-w-0 flex-col gap-1.5">
          <p role="alert" className="min-w-0 whitespace-pre-wrap break-words text-sm text-destructive">
            {previewErrorDisplay}
          </p>
          {ran && ran.key !== currentKey ? (
            // R1-S5: an old refusal is marked as an old answer is.
            <p role="status" className="text-xs font-medium text-amber-700 dark:text-amber-400">
              Stale: the definition changed since this preview was refused.
            </p>
          ) : null}
          {previewErrorItem && previewErrorItem !== itemKey ? (
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="w-fit"
              onClick={() =>
                select(
                  ran?.inputIds.includes(previewErrorItem)
                    ? { kind: "input", id: previewErrorItem }
                    : { kind: "step", id: previewErrorItem }
                )
              }
            >
              Show {itemName(previewErrorItem) || "the item it names"}
            </Button>
          ) : null}
        </div>
      ) : null}
      {result ? (
        <div className="flex min-h-0 flex-col gap-2">
          {result.key !== currentKey ? (
            <p role="status" className="text-xs font-medium text-amber-700 dark:text-amber-400">
              Stale: the definition changed since this preview ran.
            </p>
          ) : null}
          {/* R1-S7: the no-rows line is said once, by the rows table. */}
          <SqlColumnChips result={previewAsRecords(result.data)} noRowsText={null} />
          <SqlRowsTable
            result={previewAsRecords(result.data)}
            stale={result.key !== currentKey}
            staleText=" These are the rows from before your last edit."
            noRowsText="It returned no rows."
            className="min-w-0 max-h-80"
          />
          {result.data.truncated ? (
            <p className="text-xs text-muted-foreground">There are more rows; the preview shows the first 100.</p>
          ) : null}
        </div>
      ) : !(thisRun && previewErrorDisplay) && currentBody ? (
        <EmptyState className="py-6" title="Not previewed yet" description="Run the preview to see its first rows." />
      ) : null}
    </section>
  )

  const backHref = existing ? `/pipelines/${encodeURIComponent(existing.id)}` : "/pipelines"
  return (
    <FormPage
      title={existing ? `Edit ${existing.name}` : "Create Pipeline"}
      description={
        existing
          ? "Change the inputs, steps, output or schedule. A ready pipeline keeps running with the new definition."
          : "A pipeline reads its inputs, runs its steps in order, and writes what the last step returns."
      }
      backHref={backHref}
      backLabel={existing ? "Back to the pipeline" : "Back to pipelines"}
      submitLabel={existing ? "Save changes" : "Create pipeline"}
      submittingLabel={existing ? "Saving…" : "Creating…"}
      canSubmit={canSubmit}
      submitting={save.status === "pending"}
      // A refusal that names an item is shown in that item's pane (D7).
      error={saveErrorDisplay && !errorItem ? saveErrorDisplay : null}
      onSubmit={() => void handleSubmit()}
      onCancel={() => router.push(backHref)}
      className="min-w-0 max-w-6xl"
    >
      {inputs.map((input) => (
        <InputColumnsReader
          key={input.id}
          id={input.id}
          zone={input.zone.trim()}
          table={input.table.trim()}
          onColumns={reportColumns}
        />
      ))}
      <div className="grid min-w-0 gap-3 sm:grid-cols-2">
        <div className="min-w-0 space-y-1.5">
          {/* On edit the name is a fixed, disabled value that cannot be
              cleared, so it is not starred; on create a blank name is refused. */}
          <Label htmlFor="pipeline-name" required={!existing}>Pipeline name</Label>
          <Input
            id="pipeline-name"
            ref={nameRef}
            aria-required={existing ? undefined : true}
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder="orders_curated"
            disabled={Boolean(existing)}
            title={existing ? "The name is fixed: the pipeline's id and job derive from it" : undefined}
          />
        </div>
      </div>
      <Tabs
        value={tab}
        className="min-w-0"
        onValueChange={(next) => setTab(next === "settings" ? "settings" : next === "text" ? "text" : "build")}
      >
        <TabsList variant="line" className="max-w-full flex-wrap gap-4 border-b border-border pb-1">
          <TabsTrigger value="build">Build</TabsTrigger>
          <TabsTrigger value="settings">Schedule and settings</TabsTrigger>
          <TabsTrigger value="text">Text</TabsTrigger>
        </TabsList>
        <TabsContent value="build" className="mt-3 min-w-0">
          <div className="grid min-h-[32rem] min-w-0 overflow-hidden rounded-xl border border-border lg:grid-cols-[15rem_minmax(0,1fr)]">
            <nav aria-label="Pipeline parts" className="flex min-h-0 min-w-0 flex-col gap-4 border-b border-border bg-muted/30 p-3 lg:border-r lg:border-b-0">
              <RailGroup title={`Inputs · ${editor.inputs.length} of ${hasConnector ? 1 : MAX_INPUTS}`}>
                {inputs.map((input) => (
                  <RailItem
                    key={input.id}
                    icon={<DatabaseIcon aria-hidden />}
                    label={input.name || "Unnamed input"}
                    detail={input.table ? `${input.zone}.${input.table}` : "No table yet"}
                    selected={selection.kind === "input" && selection.id === input.id}
                    description={railDescription(input.id)}
                    onSelect={() => select({ kind: "input", id: input.id })}
                  />
                ))}
                {/* D2 and D12: past the limit the action is not offered at all. */}
                {canAddInput(editor, hasConnector) ? (
                  <Button type="button" variant="ghost" size="sm" className="justify-start" onClick={onAddInput}>
                    <PlusIcon aria-hidden />
                    Add input
                  </Button>
                ) : null}
              </RailGroup>
              <RailGroup title={`Steps · ${editor.steps.length} of ${MAX_STEPS}`}>
                {editor.steps.length === 0 ? (
                  <p className="px-2 text-xs text-muted-foreground">{noStepLine(editor.inputs.length, plainCopy)}</p>
                ) : null}
                {editor.steps.map((step, index) => (
                  <RailItem
                    key={step.id}
                    icon={
                      step.kind === "sql" ? (
                        <CodeIcon aria-hidden />
                      ) : step.kind === "transform" ? (
                        <ListChecksIcon aria-hidden />
                      ) : (
                        <BoxIcon aria-hidden />
                      )
                    }
                    label={`${index + 1}. ${step.name || "Unnamed step"}`}
                    detail={
                      step.kind === "sql"
                        ? "SQL"
                        : step.kind === "transform"
                          ? `Operations · reads ${readsName(shownState, step.reads) || "…"}`
                          : step.kind === "join"
                            ? `Join · ${readsName(shownState, step.left) || "…"} + ${readsName(shownState, step.right) || "…"}`
                            : step.kind === "aggregate"
                              ? `Aggregate · reads ${readsName(shownState, step.reads) || "…"}`
                              : step.kind === "filter"
                                ? `Filter · reads ${readsName(shownState, step.reads) || "…"}`
                                : // R1-S2: a kind this console does not know.
                                  `${step.stored.kind} · not editable here`
                    }
                    selected={selection.kind === "step" && selection.id === step.id}
                    description={railDescription(step.id)}
                    onSelect={() => select({ kind: "step", id: step.id })}
                  />
                ))}
                {canAddStep(editor) ? (
                  <div className="flex flex-wrap gap-1">
                    {/* BLD-16 / J9: with four kinds of form the word "Form"
                        names none of them, so the buttons (and the pane
                        headers) say what each one is. */}
                    <Button type="button" variant="ghost" size="sm" onClick={() => onAddStep("sql")}>
                      <PlusIcon aria-hidden />
                      SQL
                    </Button>
                    <Button type="button" variant="ghost" size="sm" onClick={() => onAddStep("join")}>
                      <PlusIcon aria-hidden />
                      Join
                    </Button>
                    <Button type="button" variant="ghost" size="sm" onClick={() => onAddStep("aggregate")}>
                      <PlusIcon aria-hidden />
                      Aggregate
                    </Button>
                    <Button type="button" variant="ghost" size="sm" onClick={() => onAddStep("filter")}>
                      <PlusIcon aria-hidden />
                      Filter
                    </Button>
                    <Button type="button" variant="ghost" size="sm" onClick={() => onAddStep("transform")}>
                      <PlusIcon aria-hidden />
                      Operations
                    </Button>
                  </div>
                ) : null}
              </RailGroup>
              <RailGroup title="Output">
                <RailItem
                  icon={<TableIcon aria-hidden />}
                  label={targetTable ? `${targetZone}.${targetTable}` : "No table yet"}
                  detail="Rebuilt every run"
                  selected={selection.kind === "output"}
                  description={problems.output?.message}
                  onSelect={() => select({ kind: "output" })}
                />
              </RailGroup>
            </nav>
            <div className="flex min-h-0 min-w-0 flex-col">
              <section aria-label={paneTitle} className="min-w-0 px-5 py-4">
                {pane}
              </section>
              {previewPane}
            </div>
          </div>
        </TabsContent>
        <TabsContent value="settings" className="mt-3 min-w-0">
          <div className="grid min-w-0 gap-4">
            <div className="space-y-1.5">
              <Label htmlFor="pipeline-description">Description</Label>
              {/* Stored and shown on the pipeline's page. */}
              <Textarea
                id="pipeline-description"
                value={description}
                onChange={(e) => setDescription(e.target.value)}
                rows={2}
                placeholder="What this pipeline is for, and anything the next person should know."
              />
            </div>
            <div className="space-y-1.5">
              <Label>Schedule</Label>
              <PipelineScheduleField
                key={applied}
                value={schedule}
                onChange={setSchedule}
                hasTargetLag={existing ? Boolean(existing.targetLag) : textTargetLag !== null}
              />
            </div>
            <section className="space-y-3 rounded-xl border border-border p-3">
              <div>
                <h3 className="text-sm font-medium">Materialization</h3>
                <p className="text-xs text-muted-foreground">How this pipeline writes its target on each run.</p>
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="pipeline-materialization-mode">Mode</Label>
                <SelectField
                  id="pipeline-materialization-mode"
                  className="w-full"
                  value={kind}
                  options={[
                    { value: "batch", label: "Full rebuild" },
                    { value: "incremental", label: "Incremental" },
                  ]}
                  onValueChange={(value) => setKind(value === "incremental" ? "incremental" : "batch")}
                />
                <p className="text-xs text-muted-foreground">
                  Full rebuild replaces the whole target atomically. Incremental writes only new or changed rows.
                </p>
              </div>
              {kind === "incremental" ? (
                <div className="space-y-3 rounded-lg border border-border/60 p-3">
                  <div className="space-y-1.5">
                    <Label htmlFor="pipeline-incremental-strategy">Strategy</Label>
                    <SelectField
                      id="pipeline-incremental-strategy"
                      className="w-full"
                      value={incrementalStrategy}
                      options={[
                        { value: "append", label: "Append new rows" },
                        { value: "partition_replace", label: "Replace time partitions" },
                      ]}
                      onValueChange={(value) =>
                        setIncrementalStrategy(value === "partition_replace" ? "partition_replace" : "append")
                      }
                    />
                    <p className="text-xs text-muted-foreground">
                      {incrementalStrategy === "append"
                        ? "Append: for immutable logs and events — adds rows newer than the last cursor."
                        : "Partition replace: for mutable tables, rollups and late-arriving data — rewrites whole time partitions."}
                    </p>
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor="pipeline-incremental-column">Cursor column</Label>
                    {/* PR #635 review: semantic conflict with BLD-12 (#715) — suggest via SuggestInput, not a datalist. */}
                    <SuggestInput
                      id="pipeline-incremental-column"
                      value={incrementalColumn}
                      onValueChange={setIncrementalColumn}
                      suggestions={cursorSuggestions.map((name) => ({ value: name }))}
                      placeholder="e.g. updated_at"
                      aria-invalid={cursorMissing}
                      aria-describedby={cursorMissing ? "pipeline-cursor-error" : undefined}
                    />
                    {cursorMissing ? (
                      <p id="pipeline-cursor-error" role="alert" className="text-xs text-destructive">
                        A cursor column is required for an incremental pipeline.
                      </p>
                    ) : null}
                  </div>
                  {incrementalStrategy === "partition_replace" ? (
                    <div className="grid gap-3 sm:grid-cols-2">
                      <div className="space-y-1.5">
                        <Label htmlFor="pipeline-partition-granularity">Partition by</Label>
                        <SelectField
                          id="pipeline-partition-granularity"
                          className="w-full"
                          value={partitionGranularity}
                          options={[
                            { value: "day", label: "Day" },
                            { value: "month", label: "Month" },
                          ]}
                          onValueChange={(value) => setPartitionGranularity(value === "month" ? "month" : "day")}
                        />
                      </div>
                      <div className="space-y-1.5">
                        <Label htmlFor="pipeline-lookback-hours">Lookback window (hours)</Label>
                        <Input
                          id="pipeline-lookback-hours"
                          type="number"
                          min={0}
                          max={720}
                          step={1}
                          value={lookbackHours}
                          onChange={(e) => setLookbackHours(e.target.value)}
                          aria-invalid={lookbackInvalid}
                        />
                        <p className="text-xs text-muted-foreground">0–720. Late rows land in the partition being replaced.</p>
                      </div>
                    </div>
                  ) : null}
                </div>
              ) : null}
            </section>
            <div className="space-y-1.5">
              <Label htmlFor="pipeline-connector">Connector</Label>
              {!existing && connectorIdFromUrl ? (
                // The connector page's own entry: the connector is the page
                // the user came from, shown with a way back rather than a
                // picker that could silently drop it.
                <div className="flex items-center justify-between rounded-lg border border-border px-3 py-1.5 text-sm">
                  <span className="font-mono">{connectorIdFromUrl}</span>
                  <Button variant="outline" size="sm" render={<Link href="/connectors" />}>
                    Change
                  </Button>
                </div>
              ) : (
                // BLD-9 / decision 7: "No connector" is a real choice that
                // sends `null`. A pipeline with a connector reads one of its
                // Bronze tables as its one input (decision 5, D12).
                <SelectField
                  id="pipeline-connector"
                  className="w-full"
                  aria-label="Connector"
                  value={connectorId}
                  options={[
                    { value: "", label: "No connector (read a ClickHouse table directly)" },
                    ...(connectors.data ?? []).map((c) => ({ value: c.id, label: c.name })),
                  ]}
                  onValueChange={setConnectorId}
                />
              )}
            </div>
            {hasConnector ? (
              // BLD-7 decision 4: a pipeline made from the connector page runs
              // after that connector loads its table, and the user may turn it
              // off. A connector always loads Bronze.
              <TriggerRow
                title="Run after this connector loads the table"
                detail={
                  <>
                    When the connector&apos;s ingest loads <span className="font-mono">{BRONZE_ZONE}.{firstTable || "…"}</span>,
                    this pipeline runs. Each pipeline waits for its own table only.
                  </>
                }
                checked={connectorLoadOn}
                onChange={setConnectorLoadOn}
              />
            ) : showsReuploadSwitch(firstZone) ? (
              <TriggerRow
                title="Run again after this table is re-uploaded"
                detail={
                  <>
                    Uploads load into <span className="font-mono">{firstZone}.{firstTable || "…"}</span>, the first
                    input; with this on, uploading it again runs this pipeline.
                  </>
                }
                checked={reuploadOn}
                onChange={setReuploadOn}
              />
            ) : null}
          </div>
        </TabsContent>
        <TabsContent value="text" className="mt-3 min-w-0">
          <PipelineTextTab
            text={textDraft ?? currentText}
            pending={textPending}
            problems={textProblems}
            fileName={`${name.trim() || "pipeline"}.pipeline.yml`}
            onChange={setTextDraft}
            onApply={applyText}
            onDiscard={discardText}
          />
        </TabsContent>
      </Tabs>
      {blockers.length > 0 && save.status !== "pending" ? (
        // BLD-1 part 1 S3 review R1-S3: said beside the disabled button, each
        // line taking the user to what it is about.
        <div role="status" aria-label="Why it cannot be saved yet" className="flex flex-col gap-1 text-sm">
          <p className="text-muted-foreground">{existing ? "It cannot be saved yet:" : "It cannot be created yet:"}</p>
          <ul className="flex flex-col gap-0.5">
            {blockers.map((blocker) => (
              <li key={blocker.text}>
                <button
                  type="button"
                  className="text-left text-amber-700 underline-offset-2 hover:underline dark:text-amber-400"
                  onClick={() => goTo(blocker.target)}
                >
                  {blocker.text}
                </button>
              </li>
            ))}
          </ul>
        </div>
      ) : null}
      {readsAsYou ? (
        // D17a: said before the save, beside it, not after.
        <p role="status" className="rounded-md border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-sm text-amber-700 dark:text-amber-400">
          {READS_AS_YOU_NOTICE}
        </p>
      ) : null}
      {switching !== null ? (
        // BLD-16 / J6: the one-way switch, asked for before anything changes.
        // Spec: it cannot be turned back into a form — the sentence is the
        // dialog's own, and cancelling leaves the step exactly as it was.
        <ConfirmActionDialog
          open
          onOpenChange={(open) => (open ? undefined : setSwitching(null))}
          title="Switch to SQL step"
          description="This step becomes a SQL step. It cannot be turned back into a form."
          impact="You can still edit its SQL; the form's fields are gone."
          confirmLabel="Switch"
          confirming={ranSql === switching && stepSql.status === "pending"}
          onConfirm={() => void switchStepToSql(switching)}
        />
      ) : null}
    </FormPage>
  )
}

/** One part of the rail, a labelled group so a screen reader says which part an item is in. */
function RailGroup({ title, children }: { title: string; children: React.ReactNode }) {
  const id = React.useId()
  return (
    <div role="group" aria-labelledby={id} className="flex flex-col gap-1">
      <p id={id} className="px-2 text-[11px] font-semibold uppercase tracking-wide text-muted-foreground">
        {title}
      </p>
      {children}
    </div>
  )
}

/**
 * One item of the rail: a button, so it is reached with Tab and chosen with
 * Enter or Space; `aria-current` says which one the pane shows. An item with
 * a problem or a refusal is marked, and is described by that sentence,
 * which the rail itself carries (BLD-1 part 1 S3 review R1-S10: it used to
 * point at the pane's copy, which exists only while that pane is open).
 */
function RailItem({
  icon,
  label,
  detail,
  selected,
  description,
  onSelect,
}: {
  icon: React.ReactNode
  label: string
  detail: string
  selected: boolean
  /** The problem or refusal said about the item, if any. */
  description?: string
  onSelect: () => void
}) {
  const descriptionId = React.useId()
  return (
    <>
      <button
        type="button"
        aria-current={selected ? "true" : undefined}
        aria-describedby={description ? descriptionId : undefined}
        onClick={onSelect}
        className={cn(
          "flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-sm transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring [&_svg]:size-4 [&_svg]:shrink-0",
          selected ? "bg-primary/10 font-medium text-foreground" : "text-muted-foreground hover:bg-muted hover:text-foreground"
        )}
      >
        <span className={selected ? "text-primary" : "opacity-70"}>{icon}</span>
        <span className="min-w-0 flex-1">
          <span className="block truncate font-mono">{label}</span>
          <span className="block truncate text-[11px] text-muted-foreground">{detail}</span>
        </span>
        {description ? (
          <>
            <AlertCircleIcon className="text-amber-600 dark:text-amber-400" aria-hidden />
            <span className="sr-only">needs attention</span>
          </>
        ) : null}
      </button>
      {description ? (
        <span id={descriptionId} className="sr-only">
          {description}
        </span>
      ) : null}
    </>
  )
}

/** One trigger switch with its sentence. `aria-label`, because the text beside a toggle is a description, not a caption. */
function TriggerRow({
  title,
  detail,
  checked,
  onChange,
}: {
  title: string
  detail: React.ReactNode
  checked: boolean
  onChange: (on: boolean) => void
}) {
  return (
    <div className="flex items-center justify-between gap-3 rounded-lg border border-border px-3 py-2">
      <div>
        <p className="text-sm font-medium">{title}</p>
        <p className="text-xs text-muted-foreground">{detail}</p>
      </div>
      <Switch checked={checked} onCheckedChange={onChange} aria-label={title} />
    </div>
  )
}

/** One catalog column, read defensively: a tenant refusal has no `schema` at all. */
function catalogColumn(field: unknown): Column | null {
  if (typeof field !== "object" || field === null) return null
  const value = field as { name?: unknown; dataType?: unknown }
  if (typeof value.name !== "string" || typeof value.dataType !== "string") return null
  return { name: value.name, type: value.dataType }
}

/**
 * The value once it has stopped changing for `delay` ms. QA LH-WEB-13-01
 * (WEB-20) finding 2: a table name typed into the input pane was a read per
 * keystroke, so `g9_lo` asked the API for `bronze/g9_lo` and got a 404 for
 * every letter. The field may still hold any name (`UX-7`, `DATA-19` D4), so
 * what is read is the name the person stopped on, not each prefix of it.
 * The first value is used as given, so a saved pipeline's columns load at
 * once instead of after a pause.
 */
function useQuietValue(value: string, delay: number): string {
  const [quiet, setQuiet] = React.useState(value)
  React.useEffect(() => {
    if (value === quiet) return
    const timer = window.setTimeout(() => setQuiet(value), delay)
    return () => window.clearTimeout(timer)
  }, [value, quiet, delay])
  return quiet
}

/** How long a typed table name must rest before its columns are read (`useQuietValue`). */
const TABLE_READ_DELAY_MS = 350

/**
 * Reads one input's columns with their types and hands them to the editor; it
 * renders nothing. One per input, so an input's columns are read again only
 * when its own zone or table changes (R1-S6), and a table name being typed is
 * read once it rests rather than on every keystroke (QA LH-WEB-13-01).
 *
 * Bronze is an Iceberg table (`getTableDetail`). Silver and Gold (`serving`)
 * are ClickHouse tables in the catalog, read by asset id the way Query Studio
 * reads them. A zone that is neither, or a table that cannot be read, leaves
 * the fields as free text instead of asking a question with no answer. The
 * `useService` read is keyed on the zone and table: when either changes, the
 * old request is aborted and `null` is reported while the new one loads, so
 * a slow answer for the previous zone cannot overwrite the new one's columns.
 */
function InputColumnsReader({
  id,
  zone,
  table,
  onColumns,
}: {
  id: string
  zone: string
  table: string
  onColumns: (id: string, columns: Column[] | null, inaccessible: string | null, state: InputColumnsState) => void
}) {
  const quietTable = useQuietValue(table, TABLE_READ_DELAY_MS)
  const catalogNamespace = catalogNamespaceForZone(zone)
  const columns = useService<{ columns: Column[] | null; inaccessible: string | null; state: InputColumnsState }>(
    (signal) => {
      if (quietTable.trim() === "") {
        return Promise.resolve({ columns: null, inaccessible: null, state: "none" as const })
      }
      if (catalogNamespace !== null) {
        return assetService.getAsset(catalogAssetId(catalogNamespace, quietTable), signal).then((detail) => {
          // The tenant gate answers `200` with `{ supported: false }` and no
          // `schema`; read the refusal first so nothing throws in this handler.
          const refusal = catalogRefusal(detail)
          if (refusal) {
            return {
              columns: null,
              inaccessible: refusal.reason || "You don't have access to this table.",
              state: "unavailable" as const,
            }
          }
          const schema: unknown = detail.schema
          if (!Array.isArray(schema)) return { columns: null, inaccessible: null, state: "unavailable" as const }
          const read = schema.map(catalogColumn).filter((column): column is Column => column !== null)
          return {
            columns: read.length > 0 ? read : null,
            inaccessible: null,
            state: read.length > 0 ? ("ready" as const) : ("unavailable" as const),
          }
        })
      }
      if (zone === BRONZE_ZONE) {
        return lakehouseService.getTableDetail(zone, quietTable, signal).then((detail) => {
          if (!Array.isArray(detail.schema)) return { columns: null, inaccessible: null, state: "unavailable" as const }
          const read = detail.schema.map((field) => ({ name: field.name, type: field.type }))
          return {
            columns: read.length > 0 ? read : null,
            inaccessible: null,
            state: read.length > 0 ? ("ready" as const) : ("unavailable" as const),
          }
        })
      }
      return Promise.resolve({ columns: null, inaccessible: null, state: "unavailable" as const })
    },
    [catalogNamespace, zone, quietTable]
  )
  const ready = columns.status === "success" ? columns.data.columns : null
  const inaccessible =
    columns.status === "success"
      ? columns.data.inaccessible
      : columns.status === "error" && columns.error.code === "permission_denied"
        ? columns.error.message
        : null
  const state: InputColumnsState =
    quietTable.trim() === ""
      ? "none"
      : columns.status === "loading"
        ? "loading"
        : columns.status === "error"
          ? "unavailable"
          : columns.data.state
  React.useEffect(() => {
    onColumns(id, ready, inaccessible, state)
  }, [id, ready, inaccessible, state, onColumns])
  return null
}

function sameList(a: readonly string[] | undefined, b: readonly string[]): boolean {
  return a !== undefined && a.length === b.length && a.every((value, i) => value === b[i])
}
