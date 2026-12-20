"use client"

import * as React from "react"
import Link from "next/link"
import { useParams, usePathname, useRouter, useSearchParams } from "next/navigation"
import {
  CalendarClockIcon,
  EllipsisIcon,
  HandIcon,
  HistoryIcon,
  PauseIcon,
  PencilIcon,
  PlayIcon,
  RadarIcon,
  RefreshCwIcon,
  RotateCcwIcon,
  Trash2Icon,
} from "lucide-react"
import { ConfirmActionDialog } from "@/components/patterns/confirm-action-dialog"
import { FreshnessIndicator } from "@/components/patterns/freshness-indicator"
import { MetadataList } from "@/components/patterns/metadata-list"
import { EmptyState, ErrorState, LoadingSkeleton } from "@/components/patterns/page-states"
import { SelectField } from "@/components/patterns/select-field"
import { Button } from "@/components/ui/button"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { useService, useServiceAction } from "@/hooks/use-service"
import { useAuth } from "@/features/auth/auth-provider"
import { formatDateTime, formatDuration, formatRelativeTime } from "@/lib/format"
import { withNotify } from "@/lib/notify"
import { readableErrorMessage } from "@/lib/notify-message"
import type { EntityStatus } from "@/lib/status"
import { cn } from "@/lib/utils"
import { identityService, pipelineService } from "@/services"
import type { PipelineDetail, PipelineRun } from "@/services/contracts/pipelines"
import { AuthoredFlow, DagsterDefinition } from "./pipeline-definition"
import { PipelineMasthead, PipelineVitals } from "./pipeline-detail-header"
import { isLiveRun, runDurationMs, summarizeRuns } from "./pipeline-run-stats"
import {
  describeCron,
  isLagTrigger,
  isScheduleRunning,
  localizeScheduleTime,
  parseSchedule,
  triggerSummary,
} from "./pipeline-schedule"
import { RunHistoryStrip, runFill, statusLabel } from "./run-history-strip"
import { authorChoices, readsAs } from "./pipeline-reads-as"
import { RunInspector } from "./run-inspector"
import { ReuploadChainNote } from "./reupload-chain-note"
import { ScheduleHistory } from "./schedule-history"
import { PipelineFreshnessPanel } from "./pipeline-freshness-panel"
import { PipelineHistoryDialog } from "./pipeline-history-dialog"
import { usePipelinesChanged } from "./pipeline-events"
import { lineageFocusKey } from "./pipeline-zones"

/** Poll cadence while a run is non-terminal or one was just launched (BLD-27, LH-BLD-1-01/07). */
const LIVE_POLL_MS = 4000
/** How long after a launch to keep polling fast: the new run may take a few seconds to be listed. */
const LAUNCH_WINDOW_MS = 20_000
/** BLD-11 D10: bounded detail poll while a just-marked-ready job is loading. */
const JOB_LOAD_POLL_MS = 4000
/** 30 looks x 4 s = the 2-minute bound on that poll. */
const JOB_LOAD_MAX_TICKS = 30
/** BLD-32: slow background refresh while the page is open and no run is live. */
const IDLE_POLL_MS = 30_000

type TabId = "runs" | "definition" | "settings"

function TriggerGlyph({ run }: { run: PipelineRun }) {
  const kind = run.trigger?.kind
  const Icon =
    kind === "schedule" ? CalendarClockIcon : kind === "sensor" ? RadarIcon : kind === "retry" ? RotateCcwIcon : HandIcon
  return <Icon className="size-3.5 shrink-0 text-muted-foreground" aria-label={kind ?? "manual"} />
}

/** The run list beside the inspector: newest first, retries marked with the run they repeat. */
function RunList({
  runs,
  selectedId,
  onSelect,
  now,
}: {
  runs: readonly PipelineRun[]
  selectedId: string | null
  onSelect: (id: string) => void
  now: number
}) {
  return (
    <ol className="flex max-h-[44rem] flex-col gap-0.5 overflow-y-auto pr-1" aria-label="Runs">
      {runs.map((run) => {
        const selected = run.id === selectedId
        const d = runDurationMs(run, now)
        return (
          <li key={run.id}>
            <button
              type="button"
              onClick={() => onSelect(run.id)}
              aria-current={selected ? "true" : undefined}
              className={cn(
                "group relative grid w-full grid-cols-[auto_1fr_auto] items-center gap-2.5 rounded-lg px-2.5 py-2 text-left transition-colors",
                selected ? "bg-primary/8" : "hover:bg-muted/60"
              )}
            >
              {selected ? <span aria-hidden className="absolute inset-y-1.5 left-0 w-0.5 rounded-full bg-primary" /> : null}
              <span
                aria-hidden
                className={cn("size-2.5 rounded-full ring-4 ring-transparent", runFill(run.status), isLiveRun(run) && "animate-pulse")}
              />
              <span className="min-w-0">
                <span className="flex items-center gap-1.5 text-sm font-medium">
                  <span className="truncate">{formatRelativeTime(run.startedAt, now)}</span>
                  <TriggerGlyph run={run} />
                </span>
                <span className="block truncate font-mono text-[11px] text-muted-foreground">
                  {run.parentRunId ? `↳ retry of ${run.parentRunId.slice(0, 8)}` : run.id.slice(0, 8)}
                </span>
              </span>
              <span className="flex flex-col items-end gap-0.5">
                <span className="font-mono text-xs tabular-nums text-muted-foreground">{d === null ? "—" : formatDuration(d)}</span>
                <span className="sr-only">{statusLabel(run.status)}</span>
              </span>
            </button>
          </li>
        )
      })}
    </ol>
  )
}

function SettingsTab({ p, scheduleText }: { p: PipelineDetail; scheduleText: string }) {
  return (
    <div className="flex flex-col gap-4">
      <section className="rounded-xl border border-border bg-card p-4">
        <h3 className="mb-3 font-mono text-[11px] font-medium uppercase tracking-[0.14em] text-muted-foreground">Pipeline</h3>
        <MetadataList
          columns={3}
          items={[
            { label: "Id", value: <span className="font-mono text-xs">{p.id}</span> },
            { label: "Engine", value: p.engine === "authored" ? "Authored (Postgres definition)" : "Dagster job" },
            { label: "Kind", value: p.kind },
            { label: "Owner", value: p.owner },
            { label: "Schedule", value: scheduleText },
            { label: "Next run", value: p.nextRunAt ? formatDateTime(p.nextRunAt) : "—" },
            { label: "Last run", value: p.lastRunAt ? formatDateTime(p.lastRunAt) : "—" },
            // No SLA is defined per job: `dataset_sla` is keyed by table,
            // so one job-level boolean would not be honest (routes::pipelines).
            { label: "SLA", value: p.slaOk === null ? "Not defined per pipeline" : p.slaOk ? "OK" : "Breached" },
            { label: "Freshness", value: <FreshnessIndicator lagSeconds={p.freshnessLagSeconds} /> },
            // BLD-12: the materialization config is a fact about the stored
            // definition, so it belongs beside the other pipeline settings.
            {
              label: "Materialization",
              value: p.kind === "incremental" ? "Incremental" : "Full rebuild",
            },
            ...(p.kind === "incremental"
              ? [
                  {
                    label: "Strategy",
                    value: p.incrementalStrategy === "partition_replace" ? "Replace time partitions" : "Append new rows",
                  },
                  { label: "Cursor column", value: p.incrementalColumn ?? "—" },
                  ...(p.incrementalStrategy === "partition_replace"
                    ? [
                        {
                          label: "Partition granularity",
                          value: p.partitionGranularity === "month" ? "Month" : "Day",
                        },
                        { label: "Lookback hours", value: String(p.lookbackHours ?? 0) },
                      ]
                    : []),
                ]
              : []),
          ]}
        />
      </section>
      <section className="rounded-xl border border-border bg-card p-4">
        <h3 className="mb-3 font-mono text-[11px] font-medium uppercase tracking-[0.14em] text-muted-foreground">Run configuration</h3>
        {p.config.length === 0 ? (
          <p className="text-sm text-muted-foreground">This pipeline has no recorded run configuration.</p>
        ) : (
          <MetadataList columns={2} items={p.config.map((c) => ({ label: c.key, value: <span className="font-mono text-xs">{c.value}</span> }))} />
        )}
      </section>
    </div>
  )
}

/**
 * `/pipelines/[pipelineId]`: one pipeline, operated.
 *
 * Built around the run, the way the Dagster, Airflow and Databricks run
 * pages are: a masthead with the trigger and schedule, four vitals
 * computed from the run history, a strip of the last 30 runs, and an
 * inspector for the selected run (the error first, then the step timeline
 * and the log). The selected run and tab live in the URL (`?run=`,
 * `?tab=`), so a link opens the same view.
 *
 * Runs poll every 4 s while one is live, or for 20 s after a launch, since
 * a new run takes a few seconds to be listed, and every 30 s otherwise.
 * Polls keep the page on screen (`keepDataOnReload`); they never flash a
 * skeleton.
 */
export function PipelineDetailPage() {
  const { pipelineId } = useParams<{ pipelineId: string }>()
  const router = useRouter()
  const pathname = usePathname()
  const search = useSearchParams()

  const state = useService((s) => pipelineService.getPipeline(pipelineId, s), [pipelineId], { keepDataOnReload: true })
  const runsState = useService((s) => pipelineService.listRuns(pipelineId, s), [pipelineId], { keepDataOnReload: true })
  const runs = React.useMemo(() => (runsState.status === "success" ? runsState.data : []), [runsState])
  const summary = React.useMemo(() => summarizeRuns(runs), [runs])
  const anyLive = runs.some(isLiveRun)

  // BLD-11 F6/D10: a just-marked-ready authored pipeline has no job yet, and
  // the reload is now a background write. Poll its detail briefly so the
  // page notices when the orchestrator loads the job, then stop.
  const [jobLoadActive, setJobLoadActive] = React.useState(false)
  const jobLoadTicks = React.useRef(0)
  const detailNeedsJob =
    state.status === "success" &&
    state.data.engine === "authored" &&
    state.data.status === "ready" &&
    !state.data.orchestratorJob
  React.useEffect(() => {
    if (detailNeedsJob) {
      setJobLoadActive(true)
    } else {
      setJobLoadActive(false)
      jobLoadTicks.current = 0
    }
  }, [detailNeedsJob])
  React.useEffect(() => {
    if (!jobLoadActive || !detailNeedsJob) return
    const t = setInterval(() => {
      if (jobLoadTicks.current >= JOB_LOAD_MAX_TICKS) {
        setJobLoadActive(false)
        clearInterval(t)
        return
      }
      jobLoadTicks.current += 1
      state.reload()
    }, JOB_LOAD_POLL_MS)
    return () => clearInterval(t)
  }, [jobLoadActive, detailNeedsJob, state.reload])

  // BLD-1 / D2: who this pipeline reads as. The NAME rides along with the
  // detail read, so everyone sees it; the user LIST is only needed by the
  // assign control below, which is `identity:write` — and that list is
  // `identity:read`, which no ordinary role holds. So it is fetched only
  // for a caller who can use it, rather than 403-ing on every pipeline
  // page an ordinary operator opens.
  const { hasPermission } = useAuth()
  const canWrite = hasPermission("pipeline:write")
  const canAssignReadsAs = hasPermission("identity:write")
  const usersState = useService(
    (s) => (canAssignReadsAs ? identityService.listUsers(s) : Promise.resolve([])),
    [canAssignReadsAs]
  )
  const users = React.useMemo(
    () => (usersState.status === "success" ? usersState.data : []),
    [usersState]
  )
  // The user id chosen in the assign control, or `null` for "nothing
  // chosen". Reset whenever the pipeline changes, so an id chosen on one
  // pipeline can never be submitted for another.
  const [readsAsChoice, setReadsAsChoice] = React.useState<string | null>(null)
  React.useEffect(() => {
    setReadsAsChoice(null)
  }, [pipelineId])

  const [now, setNow] = React.useState(() => Date.now())
  const [launchWindowActive, setLaunchWindowActive] = React.useState(false)
  const reloadDetail = state.reload
  const reloadRuns = runsState.reload

  // BLD-27 (LH-BLD-2-07): refresh pipeline detail (including Freshness card)
  // and run history whenever Copilot mutates a pipeline.
  const onPipelineChanged = React.useCallback(() => {
    reloadDetail()
    reloadRuns()
  }, [reloadDetail, reloadRuns])
  usePipelinesChanged(onPipelineChanged)

  // BLD-27 (LH-BLD-1-01, LH-BLD-1-07): poll run history every 4 s while any
  // run is in a non-terminal state (or briefly after a launch until the new
  // run appears), then stop polling as soon as all runs reach terminal states
  // or on unmount. Previously `setTimeout` depended on `runsStatus`, which
  // never changed under `keepDataOnReload: true`, so polling stopped after the
  // very first tick.
  const shouldPollRuns = anyLive || launchWindowActive
  React.useEffect(() => {
    if (!shouldPollRuns) return
    const t = setInterval(() => {
      setNow(Date.now())
      reloadRuns()
    }, LIVE_POLL_MS)
    return () => clearInterval(t)
  }, [shouldPollRuns, reloadRuns])

  // BLD-32 (QA `LH-BLD-2-01`): a run a sensor started while the page is open
  // must show up without a reload. When no fast poll is active, refresh both
  // the detail (freshness/lag/last run) and the run list every 30 s while the
  // tab is visible.
  React.useEffect(() => {
    if (shouldPollRuns) return
    const t = setInterval(() => {
      if (document.visibilityState === "hidden") return
      setNow(Date.now())
      reloadRuns()
      reloadDetail()
    }, IDLE_POLL_MS)
    return () => clearInterval(t)
  }, [shouldPollRuns, reloadRuns, reloadDetail])

  // Clear the post-launch polling window once a live run shows up or the
  // bounded window elapses, so polling stops cleanly if the launch finished
  // before the first poll or never appeared.
  React.useEffect(() => {
    if (!launchWindowActive) return
    if (anyLive) {
      setLaunchWindowActive(false)
      return
    }
    const t = setTimeout(() => setLaunchWindowActive(false), LAUNCH_WINDOW_MS)
    return () => clearTimeout(t)
  }, [launchWindowActive, anyLive])

  // When all live runs finish, refresh the pipeline detail too so status,
  // lastRunAt and freshness lag reflect the completed run without a reload.
  const wasLiveRef = React.useRef(false)
  React.useEffect(() => {
    if (wasLiveRef.current && !anyLive) {
      reloadDetail()
    }
    wasLiveRef.current = anyLive
  }, [anyLive, reloadDetail])

  // A live run's clock ticks every second; the rest of the page does not need it.
  React.useEffect(() => {
    if (!anyLive) return
    const t = setInterval(() => setNow(Date.now()), 1000)
    return () => clearInterval(t)
  }, [anyLive])

  const setParam = React.useCallback(
    (key: string, value: string | null) => {
      const next = new URLSearchParams(search.toString())
      if (value === null) next.delete(key)
      else next.set(key, value)
      const qs = next.toString()
      router.replace(qs ? `${pathname}?${qs}` : pathname, { scroll: false })
    },
    [pathname, router, search]
  )
  const requestedRun = search.get("run")
  const selectedRun = runs.find((r) => r.id === requestedRun) ?? runs[0] ?? null
  const selectRun = (id: string) => setParam("run", id)

  const runNow = useServiceAction(
    withNotify({ success: "Run launched", error: "The run could not be launched" }, (signal, id: string) =>
      pipelineService.triggerRun(id, signal)
    )
  )
  // BLD-12: an authored incremental pipeline can be rebuilt in full without
  // editing its definition. The toast confirms what the launch actually does.
  const fullRefresh = useServiceAction(
    withNotify(
      { success: "Full refresh launched — the whole target is being rebuilt", error: "The full refresh could not be launched" },
      (_signal, id: string) => pipelineService.triggerPipeline(id, { fullRefresh: true })
    )
  )
  const pause = useServiceAction(
    withNotify({ success: "Pipeline paused", error: "The pipeline could not be paused" }, (signal, id: string) =>
      pipelineService.pausePipeline(id, signal)
    )
  )
  const resume = useServiceAction(
    withNotify({ success: "Pipeline resumed", error: "The pipeline could not be resumed" }, (signal, id: string) =>
      pipelineService.resumePipeline(id, signal)
    )
  )
  const activate = useServiceAction(
    withNotify({ success: "Pipeline marked ready", error: "The pipeline could not be marked ready" }, (signal, id: string) =>
      pipelineService.setPipelineStatus(id, "ready", signal)
    )
  )
  const [pauseOpen, setPauseOpen] = React.useState(false)
  const [deleteOpen, setDeleteOpen] = React.useState(false)
  // BLD-30 (QA LH-BLD-15-04): the version history and restore dialog.
  const [historyOpen, setHistoryOpen] = React.useState(false)
  const remove = useServiceAction(
    withNotify({ success: "Pipeline deleted", error: "The pipeline could not be deleted" }, async (signal, id: string) => {
      await pipelineService.deletePipeline(id, signal)
      return true
    })
  )

  // BLD-1 / D2: assign the user this pipeline reads as. The page reloads
  // afterwards because the detail read is what carries `runAsName` — the
  // row that just changed is the same one the masthead is describing.
  const assignReadsAs = useServiceAction(
    withNotify(
      { success: "Pipeline now reads as the chosen user", error: "The author could not be assigned" },
      async (signal, id: string) => {
        if (!readsAsChoice) return true
        await pipelineService.assignRunAs(id, readsAsChoice, signal)
        return true
      }
    )
  )

  const afterLaunch = React.useCallback(
    (focusNewest: boolean) => {
      setLaunchWindowActive(true)
      // Follow the new run: dropping `?run=` selects the newest one.
      if (focusNewest) setParam("run", null)
      reloadRuns()
      reloadDetail()
    },
    [reloadRuns, reloadDetail, setParam]
  )

  // Step statuses for the Definition tab's graph come from the selected run.
  const stepsState = useService(
    (s) => (selectedRun ? pipelineService.getRunSteps(pipelineId, selectedRun.id, s) : Promise.resolve([])),
    [pipelineId, selectedRun?.id, selectedRun?.status],
    { keepDataOnReload: true }
  )

  if (state.status === "loading") return <LoadingSkeleton rows={8} />
  if (state.status === "error") return <ErrorState error={state.error} onRetry={state.reload} />
  const p = state.data
  const authored = p.engine === "authored"
  const readsAsState = readsAs(p, users)
  // BLD-11 F5/D7: the panel must not say "nobody can read as it" when the
  // masthead names an author, nor when the user list failed to load.
  const authorChoicesState = authorChoices(
    users,
    p.tenantId,
    readsAsState,
    usersState.status === "error"
  )
  const schedule = parseSchedule(p.schedule)
  // A Dagster job's status is its newest run's, never "paused": whether it
  // is paused lives in its schedule's state. An authored pipeline carries
  // "paused" in its own status.
  const schedulePaused = authored
    ? p.status === "paused"
    : schedule.kind === "cron" && schedule.state !== null && !isScheduleRunning(schedule.state)
  const isDraft = p.status === "draft"
  // BLD-11 F2/D3: the trigger is the target lag when one is set, whatever
  // cron text is stored; a cron the orchestrator never builds must not be
  // named as if it fired.
  const trigger = triggerSummary(schedule, p.targetLag)
  // BLD-18: any automatic authored trigger can be paused. A target lag
  // runs a freshness sensor (not the stored cron), a dependency chain runs
  // an `_after` sensor, and a cron runs a schedule — pausing stops all
  // three in Dagster, so none of them is a reason to hide the button.
  const hasAutomaticTrigger =
    authored && (schedule.kind === "cron" || isLagTrigger(trigger) || (p.dependsOn?.length ?? 0) > 0)
  const scheduleText = isLagTrigger(trigger)
    ? trigger.label
    : schedule.kind === "manual"
      ? "Manual only"
      : schedule.kind === "cron"
        ? `${localizeScheduleTime(describeCron(schedule.cron) ?? "Cron", p.nextRunAt)} (cron ${schedule.cron})${schedule.state ? `, ${schedule.state.toLowerCase()}` : ""}`
        : schedule.raw

  const tabParam = search.get("tab")
  const tab: TabId =
    tabParam === "definition" || tabParam === "settings" || tabParam === "runs" ? tabParam : authored ? "definition" : "runs"

  // Edit and delete exist only for an authored pipeline: a Dagster job is
  // defined in its code location.
  // BLD-27 (LH-BLD-1-11): write actions require `pipeline:write`; read-only
  // callers (`pipeline:read`) still inspect runs, logs, lineage and settings.
  const authoredMenu = authored && canWrite ? (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={
          <Button variant="outline" size="icon-sm" aria-label="More actions">
            <EllipsisIcon />
          </Button>
        }
      />
      <DropdownMenuContent align="end">
        <DropdownMenuItem onClick={() => router.push(`/pipelines/${encodeURIComponent(p.id)}/edit`)}>
          <PencilIcon />
          Edit definition
        </DropdownMenuItem>
        {/* BLD-30 (QA LH-BLD-15-04): the versions the API has always exposed,
            and the restore that used to be reachable only through it. */}
        <DropdownMenuItem onClick={() => setHistoryOpen(true)}>
          <HistoryIcon />
          History
        </DropdownMenuItem>
        <DropdownMenuSeparator />
        <DropdownMenuItem variant="destructive" onClick={() => setDeleteOpen(true)}>
          <Trash2Icon />
          Delete pipeline
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  ) : null

  const actions = !canWrite ? null : isDraft ? (
    <>
      {authoredMenu}
      <Button
        size="sm"
        disabled={activate.status === "pending"}
        onClick={async () => {
          if (await activate.run(pipelineId)) {
            // BLD-11 D10: start a fresh bounded window — the job is built on
            // the background reload this page no longer waits for.
            jobLoadTicks.current = 0
            setJobLoadActive(true)
            state.reload()
          }
        }}
      >
        <PlayIcon data-icon="inline-start" />
        {activate.status === "pending" ? "Marking ready…" : "Mark ready"}
      </Button>
    </>
  ) : (
    <>
      {authoredMenu}
      {/* BLD-18: Pause is offered for target-lag pipelines too — the API
          now stops the freshness sensor explicitly before the reload. A
          paused pipeline always keeps Resume so it can be turned back on. */}
      {schedulePaused ? (
        <Button
          variant="outline"
          size="sm"
          disabled={resume.status === "pending"}
          onClick={async () => {
            if (await resume.run(pipelineId)) state.reload()
          }}
        >
          <PlayIcon data-icon="inline-start" />
          {resume.status === "pending" ? "Resuming…" : "Resume"}
        </Button>
      ) : hasAutomaticTrigger ? (
        <Button variant="outline" size="sm" disabled={pause.status === "pending"} onClick={() => setPauseOpen(true)}>
          <PauseIcon data-icon="inline-start" />
          Pause
        </Button>
      ) : null}
      <Button
        size="sm"
        disabled={runNow.status === "pending"}
        onClick={async () => {
          if (await runNow.run(pipelineId)) afterLaunch(true)
        }}
      >
        <PlayIcon data-icon="inline-start" />
        {runNow.status === "pending" ? "Launching…" : "Run now"}
      </Button>
      {p.engine === "authored" && p.kind === "incremental" ? (
        <Button
          variant="outline"
          size="sm"
          disabled={fullRefresh.status === "pending"}
          onClick={async () => {
            if (await fullRefresh.run(pipelineId)) afterLaunch(true)
          }}
          title="Rebuild the whole target atomically instead of applying the incremental strategy"
        >
          <RefreshCwIcon data-icon="inline-start" />
          {fullRefresh.status === "pending" ? "Rebuilding…" : "Full refresh"}
        </Button>
      ) : null}
    </>
  )

  return (
    <div className="flex flex-col gap-4">
      <PipelineMasthead
        pipeline={p}
        latest={runs[0] ?? null}
        schedule={schedule}
        schedulePaused={schedulePaused}
        actions={actions}
        readsAs={readsAsState}
      />

      {/* BLD-11 D10: a refused Run now is shown where the button is, not only
          in a toast that disappears. `useServiceAction.run` clears this on
          the next launch. */}
      {runNow.status === "error" && runNow.error ? (
        <p
          role="alert"
          className="rounded-lg border border-destructive/30 bg-destructive/10 px-3 py-2 text-xs text-destructive"
        >
          {readableErrorMessage(runNow.error.message)}
        </p>
      ) : null}

      {/* BLD-1 / D2: the one control that can change who a pipeline reads
          as. Platform Admin only (`identity:write`), the same grant the
          route requires — and the page hides it rather than offering a
          control the API would refuse. It offers only choices the API will
          accept: active users inside this pipeline's own tenant. */}
      {authored && canAssignReadsAs ? (
        <div className="flex flex-wrap items-center gap-2 rounded-lg border border-border bg-card/60 px-3 py-2">
          <label className="text-xs text-muted-foreground" htmlFor="pipeline-reads-as">
            Reads as
          </label>
          <SelectField
            id="pipeline-reads-as"
            className="min-w-52"
            value={readsAsChoice ?? ""}
            disabled={authorChoicesState.options.length === 0}
            /* WEB-9 D2: the empty value is a real choice ("nobody"), so it
               stays an option; its label is the same sentence as before. */
            options={[
              {
                value: "",
                label:
                  readsAsState.kind === "unset"
                    ? "Nobody — this pipeline cannot run"
                    : "Choose a user…",
              },
              ...authorChoicesState.options.map((option) => ({ value: option.id, label: option.name })),
            ]}
            onValueChange={(next) => setReadsAsChoice(next || null)}
          />
          <Button
            size="sm"
            variant="secondary"
            disabled={!readsAsChoice || assignReadsAs.status === "pending"}
            onClick={async () => {
              if (await assignReadsAs.run(pipelineId)) {
                setReadsAsChoice(null)
                state.reload()
              }
            }}
          >
            Assign
          </Button>
          {authorChoicesState.blocked ? (
            <span className="text-xs text-muted-foreground">{authorChoicesState.blocked}</span>
          ) : null}
        </div>
      ) : null}

      {authored && !isDraft && !p.orchestratorJob ? (
        <p className="rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs text-amber-700 dark:text-amber-300">
          {/* BLD-22 review fix (SHOULD-FIX S2, S3): state only what the page
              observed when `/runs` fails, and keep the fallback honest ("has
              not loaded … yet") while a reload may still be pending. */}
          {runsState.status === "error" ? (
            <>
              Runs could not be loaded and the orchestrator has no job for this pipeline; the orchestrator may be
              unreachable or unable to read the catalog. Try again in a minute, or ask an administrator to check the
              orchestrator.
            </>
          ) : jobLoadActive ? (
            "The orchestrator is loading this pipeline's job."
          ) : (
            <>
              The orchestrator has not loaded this pipeline&apos;s job yet. Run now asks it to reload first; if it still
              has no job, try again in a minute or ask an administrator to check the orchestrator.
            </>
          )}
        </p>
      ) : null}

      {!isDraft ? (
        <PipelineVitals
          summary={summary}
          latest={runs[0] ?? null}
          lastRunAt={p.lastRunAt}
          runsUnavailable={runsState.status === "error"}
          nextRunAt={p.nextRunAt}
          schedule={schedule}
          schedulePaused={schedulePaused}
          targetLag={p.targetLag}
          now={now}
        />
      ) : null}

      <PipelineFreshnessPanel pipeline={p} onUpdated={state.reload} />

      <Tabs value={tab} onValueChange={(v) => setParam("tab", String(v))}>
        <TabsList variant="line" className="gap-4 border-b border-border pb-1">
          <TabsTrigger value="runs">
            Runs
            {runs.length > 0 ? <span className="font-mono text-[11px] text-muted-foreground">{runs.length}</span> : null}
          </TabsTrigger>
          <TabsTrigger value="definition">Flow &amp; code</TabsTrigger>
          <TabsTrigger value="settings">Settings</TabsTrigger>
        </TabsList>

        <TabsContent value="runs" className="mt-3">
          {/* BLD-14 D8: why this pipeline did or did not run after a re-upload. */}
          {!isDraft && p.engine === "authored" ? <ReuploadChainNote pipelineId={p.id} /> : null}
          {runsState.status === "loading" ? (
            <LoadingSkeleton rows={6} />
          ) : runsState.status === "error" ? (
            <ErrorState error={runsState.error} onRetry={runsState.reload} />
          ) : runs.length === 0 ? (
            <EmptyState
              title={isDraft ? "A draft has no runs" : "No runs yet"}
              description={
                isDraft
                  ? "Mark it ready: the orchestrator then builds its job, and it can run on its schedule or on demand."
                  : "The orchestrator has no run of this pipeline. Run it now, or wait for its schedule."
              }
            />
          ) : (
            <div className="flex flex-col gap-4">
              <section className="rounded-xl border border-border bg-card px-4 pb-3 pt-3.5">
                <div className="mb-3 flex flex-wrap items-baseline justify-between gap-2">
                  <h2 className="font-mono text-[11px] font-medium uppercase tracking-[0.14em] text-muted-foreground">
                    Run history
                  </h2>
                  <div className="flex flex-wrap items-center gap-3 text-[11px] text-muted-foreground">
                    {(
                      [
                        ["completed", "Completed"],
                        ["failed", "Failed"],
                        ["running", "Running"],
                        ["cancelled", "Cancelled"],
                      ] as [EntityStatus, string][]
                    ).map(([status, label]) => (
                      <span key={status} className="inline-flex items-center gap-1.5">
                        <span className={cn("size-2 rounded-sm", runFill(status))} aria-hidden />
                        {label}
                      </span>
                    ))}
                    <span className="hidden sm:inline">bar height is wall time</span>
                  </div>
                </div>
                <RunHistoryStrip
                  runs={runs}
                  selectedId={selectedRun?.id ?? null}
                  onSelect={(r) => selectRun(r.id)}
                  p50Ms={summary.p50Ms}
                />
              </section>

              {requestedRun && !runs.some((r) => r.id === requestedRun) ? (
                <p className="rounded-lg border border-dashed border-border px-3 py-2 text-xs text-muted-foreground">
                  Run <span className="font-mono">{requestedRun.slice(0, 8)}</span> is older than the last {runs.length} runs
                  this page reads; showing the newest run instead.
                </p>
              ) : null}

              <div className="grid gap-4 lg:grid-cols-[17rem_minmax(0,1fr)]">
                <aside className="rounded-xl border border-border bg-card p-1.5 lg:sticky lg:top-4 lg:self-start">
                  <RunList runs={runs} selectedId={selectedRun?.id ?? null} onSelect={selectRun} now={now} />
                </aside>
                <div className="min-w-0 rounded-xl border border-border bg-card p-4">
                  {selectedRun ? (
                    <RunInspector
                      key={selectedRun.id}
                      run={selectedRun}
                      now={now}
                      lineageFocus={lineageFocusKey(p)}
                      canWrite={canWrite}
                      onSelectRun={selectRun}
                      onChanged={afterLaunch}
                    />
                  ) : null}
                </div>
              </div>
            </div>
          )}
        </TabsContent>

        <TabsContent value="definition" className="mt-3">
          {authored ? (
            <AuthoredFlow pipeline={p} />
          ) : (
            <DagsterDefinition
              pipeline={p}
              runLabel={selectedRun ? `run ${selectedRun.id.slice(0, 8)} (${formatRelativeTime(selectedRun.startedAt, now)})` : null}
              steps={selectedRun && stepsState.status === "success" ? stepsState.data : null}
            />
          )}
        </TabsContent>

        <TabsContent value="settings" className="mt-3">
          <SettingsTab p={p} scheduleText={scheduleText} />
          <ScheduleHistory pipelineId={p.id} hasSchedule={schedule.kind === "cron"} onSelectRun={(id) => {
            setParam("tab", "runs")
            selectRun(id)
          }} />
          {/* WEB-3 S3-D9: a pipeline that names its target table opens that
              table's Lineage tab; one that names none keeps the Lineage page. */}
          <p className="mt-3 text-xs text-muted-foreground">
            Lineage for this pipeline:{" "}
            {p.targetAssetId ? (
              <Link
                href={`/data/assets/${encodeURIComponent(p.targetAssetId)}?tab=lineage`}
                className="text-primary hover:underline"
              >
                open its target table&apos;s Lineage tab
              </Link>
            ) : (
              <Link href={`/lineage?focus=${encodeURIComponent(lineageFocusKey(p))}`} className="text-primary hover:underline">
                open in Lineage
              </Link>
            )}
          </p>
        </TabsContent>
      </Tabs>

      <ConfirmActionDialog
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        title="Delete pipeline"
        description={`Delete ${p.name}? Its definition is removed and its job and schedule stop existing.`}
        impact="Past runs stay in the orchestrator's history. This cannot be undone."
        confirmLabel="Delete pipeline"
        confirming={remove.status === "pending"}
        onConfirm={async () => {
          if ((await remove.run(pipelineId)) !== null) {
            setDeleteOpen(false)
            router.push("/pipelines")
          }
        }}
      />
      <ConfirmActionDialog
        open={pauseOpen}
        onOpenChange={setPauseOpen}
        title="Pause pipeline"
        description={`Pause ${p.name}'s automatic runs? Its schedule, dependency sensor and target-lag sensor stop until resumed.`}
        impact="Runs already in flight continue. Run now still works while paused."
        confirmLabel="Pause"
        confirming={pause.status === "pending"}
        onConfirm={async () => {
          if (await pause.run(pipelineId)) {
            setPauseOpen(false)
            state.reload()
          }
        }}
      />
      {historyOpen ? (
        <PipelineHistoryDialog
          pipeline={p}
          onClose={() => setHistoryOpen(false)}
          onRestored={state.reload}
        />
      ) : null}
    </div>
  )
}
