"use client"

import type { ColumnDef } from "@tanstack/react-table"
import Link from "next/link"
import {
  Activity,
  ArrowRight,
  Calendar,
  CheckCircle2,
  Clock,
  Database,
  Eye,
  GitBranch,
  Layers,
  MoreHorizontal,
  Pause,
  Play,
  Timer,
  User,
  XCircle,
} from "lucide-react"

import { Copyable } from "@/components/copyable"
import { DataTableColumnHeader } from "@/components/data-table/data-table-column-header"
import { FreshnessIndicator } from "@/components/patterns/freshness-indicator"
import { Pill, StatusBadge } from "@/components/patterns/status-badge"
import { Badge } from "@/components/ui/badge"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { canonicalZone } from "@/lib/pipeline-editor"
import { copyTextWithToast } from "@/lib/copy-text"
import { formatRelativeTime } from "@/lib/format"
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip"
import { ENTITY_STATUS_LABEL, type EntityStatus } from "@/lib/status"
import type { Pipeline, PipelineKind } from "@/services/contracts/pipelines"
import { knownStatus } from "./pipeline-detail-header"
import { describeCron, isLagTrigger, isScheduleRunning, parseSchedule, triggerSummary } from "./pipeline-schedule"

// BLD-12: only the two kinds a pipeline may be authored as remain in the
// filter. `Pipeline.kind` still widens to `string` so a legacy row that
// reports `document`/`vector` renders safely (it just has no filter option).
export const PIPELINE_KIND_OPTIONS: { value: PipelineKind | string; label: string }[] = [
  { value: "batch", label: "Full rebuild" },
  { value: "incremental", label: "Incremental" },
]

/** BLD-33: a legacy `gold.x` output is stored as serving today; show the zone it writes. */
function targetLabel(target: string | null | undefined): string | null {
  if (!target) return null
  const dot = target.indexOf(".")
  return dot < 0 ? target : `${canonicalZone(target.slice(0, dot))}${target.slice(dot)}`
}

export const PIPELINE_STATUS_OPTIONS: { value: EntityStatus; label: string }[] =
  Object.entries(ENTITY_STATUS_LABEL).map(([value, label]) => ({
    value: value as EntityStatus,
    label,
  }))

/**
 * `Pipeline` carries no `origin` field — the API never sends one. An
 * authored (console-created) pipeline's id is always `pl-<slug>-<base36
 * millis>` (`lakehouse_store::pipelines`'s id generator); a Dagster job id
 * is never prefixed `pl-`. Derived here rather than trusting a field that
 * does not exist on the wire.
 */
function pipelineOrigin(pipeline: Pipeline): "orchestrator" | "authored" {
  return pipeline.id.startsWith("pl-") ? "authored" : "orchestrator"
}

export function getPipelineColumns({
  onView,
  onTrigger,
  onPause,
  onResume,
}: {
  onView?: (pipeline: Pipeline) => void
  onTrigger?: (pipeline: Pipeline) => void
  /** BLD-18: pause an authored pipeline's automatic runs (cron, chain or freshness sensor). */
  onPause?: (pipeline: Pipeline) => void
  /** BLD-18: turn automatic runs back on after a pause. */
  onResume?: (pipeline: Pipeline) => void
} = {}): ColumnDef<Pipeline>[] {
  return [
    {
      id: "name",
      accessorKey: "name",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Pipeline" />
      ),
      cell: ({ row }) => {
        const pipeline = row.original
        return (
          <div className="flex flex-col gap-0.5">
            <Link
              href={`/pipelines/${pipeline.id}`}
              className="font-medium text-foreground hover:underline"
              onClick={(e) => {
                if (onView) {
                  e.preventDefault()
                  onView(pipeline)
                }
              }}
            >
              {pipeline.name}
            </Link>
            <Copyable
              value={pipeline.id}
              className="text-xs text-muted-foreground font-mono truncate max-w-48"
            >
              {pipeline.id}
            </Copyable>
          </div>
        )
      },
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Pipeline",
        placeholder: "Filter pipeline name…",
        variant: "text",
        icon: GitBranch,
      },
    },
    {
      id: "kind",
      accessorKey: "kind",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Kind" />
      ),
      cell: ({ row }) => {
        const pipeline = row.original
        const incremental = pipeline.kind === "incremental"
        return (
          <div className="flex flex-col gap-0.5">
            <Badge variant="outline" className="text-xs font-normal">
              {pipeline.kind === "batch" ? "Full rebuild" : pipeline.kind}
            </Badge>
            {incremental ? (
              <span className="text-[11px] text-muted-foreground">
                Incremental · {pipeline.incrementalStrategy === "partition_replace" ? "Partition" : "Append"}
              </span>
            ) : null}
          </div>
        )
      },
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Kind",
        variant: "select",
        options: PIPELINE_KIND_OPTIONS,
        icon: Layers,
      },
    },
    {
      id: "origin",
      accessorFn: (pipeline) => pipelineOrigin(pipeline),
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Origin" />
      ),
      // What a row can actually do follows from where it came from: only
      // an orchestrator job can be triggered, cancelled or retried.
      cell: ({ row }) => (
        <Tooltip>
          <TooltipTrigger
            render={
              <Badge variant="outline" className="text-xs font-normal">
                {pipelineOrigin(row.original) === "orchestrator" ? "Orchestrator" : "Authored"}
              </Badge>
            }
          />
          <TooltipContent>
            {pipelineOrigin(row.original) === "orchestrator"
              ? "A job in the orchestrator: it runs, and its history is here."
              : // BLD-11 F9/D12: an authored pipeline DOES run — the trigger
                // route launches it. The old "no engine attached" was a lie.
                "Authored in the console; the orchestrator runs it."}
          </TooltipContent>
        </Tooltip>
      ),
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Origin",
        variant: "multiSelect",
        options: [
          { value: "orchestrator", label: "Orchestrator" },
          { value: "authored", label: "Authored" },
        ],
        icon: Layers,
      },
    },
    {
      id: "status",
      accessorKey: "status",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Status" />
      ),
      // A Dagster job that has never run comes back as "unknown", outside
      // the shared status set, and rendered an empty badge.
      cell: ({ row }) => {
        const status = knownStatus(row.original.status)
        if (status) return <StatusBadge status={status} />
        return <Pill tone="neutral">{row.original.lastRunAt === null ? "Never run" : "Unknown"}</Pill>
      },
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Status",
        variant: "select",
        options: PIPELINE_STATUS_OPTIONS,
        icon: Activity,
      },
    },
    {
      id: "owner",
      accessorKey: "owner",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Owner" />
      ),
      cell: ({ row }) => (
        <span className="text-sm font-medium text-foreground truncate max-w-36 block">
          {row.original.owner}
        </span>
      ),
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Owner",
        placeholder: "Filter owner…",
        variant: "text",
        icon: User,
      },
    },
    {
      id: "source",
      accessorKey: "source",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Source" />
      ),
      cell: ({ row }) => (
        <span
          className="font-mono text-xs text-muted-foreground truncate max-w-36 block"
          title={row.original.source ?? undefined}
        >
          {/* Null for a Dagster job: no per-job lineage exists until an
              op-graph reader ships. */}
          {row.original.source ?? "—"}
        </span>
      ),
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Source",
        placeholder: "Filter source…",
        variant: "text",
        icon: Database,
      },
    },
    {
      id: "target",
      accessorKey: "target",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Target" />
      ),
      cell: ({ row }) => {
        const label = targetLabel(row.original.target)
        return (
          <span
            className="font-mono text-xs text-muted-foreground truncate max-w-36 block"
            title={label ?? undefined}
          >
            {label ?? "—"}
          </span>
        )
      },
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Target",
        placeholder: "Filter target…",
        variant: "text",
        icon: ArrowRight,
      },
    },
    {
      id: "schedule",
      accessorKey: "schedule",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Schedule" />
      ),
      cell: ({ row }) => {
        const parsed = parseSchedule(row.original.schedule)
        // BLD-11 F2/D3: a target-lag row is not "On demand" and its stored
        // cron never fires — name the lag, which is the real trigger.
        const trigger = triggerSummary(parsed, row.original.targetLag)
        if (isLagTrigger(trigger)) {
          // BLD-18: the lag sensor, not the stored cron, is what can run this
          // row — say `paused` here too, not only in the status column.
          return (
            <span className="text-xs text-foreground">
              {trigger.label}
              {row.original.status === "paused" ? (
                <span className="text-amber-600 dark:text-amber-400"> · paused</span>
              ) : null}
            </span>
          )
        }
        if (parsed.kind === "manual") return <span className="text-xs text-muted-foreground">On demand</span>
        if (parsed.kind === "other") {
          return <span className="font-mono text-xs text-muted-foreground">{parsed.raw}</span>
        }
        const words = describeCron(parsed.cron)
        const paused = parsed.state !== null && !isScheduleRunning(parsed.state)
        return (
          <span className="flex flex-col" title={`cron ${parsed.cron}`}>
            <span className="text-xs text-foreground">
              {words ?? "Cron"}
              {paused ? <span className="text-amber-600 dark:text-amber-400"> · paused</span> : null}
            </span>
            <span className="font-mono text-[11px] text-muted-foreground">{parsed.cron}</span>
          </span>
        )
      },
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Schedule",
        placeholder: "Filter schedule…",
        variant: "text",
        icon: Clock,
      },
    },
    {
      id: "lastRunAt",
      accessorKey: "lastRunAt",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Last Run" />
      ),
      cell: ({ row }) => {
        // BLD-27 (LH-BLD-1-09), BLD-27 review fix (SHOULD-FIX 3):
        // `formatRelativeTime` already returns "—" for missing or unparseable
        // timestamps, never blank text or "Invalid Date".
        return (
          <span className="text-xs text-muted-foreground whitespace-nowrap">
            {formatRelativeTime(row.original.lastRunAt)}
          </span>
        )
      },
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Last Run",
        variant: "date",
        icon: Calendar,
      },
    },
    {
      id: "lag",
      accessorFn: (row) => (row.targetLag ? row.lag?.status ?? "not_measured" : ""),
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Lag" />
      ),
      cell: ({ row }) => {
        const targetLag = row.original.targetLag
        const lag = row.original.lag
        if (!targetLag) {
          return <span className="text-xs text-muted-foreground">—</span>
        }
        // BLD-2 review R1 SHOULD-FIX 19: render "Not measured" when targetLag is set but lag has not run
        if (!lag || lag.status === "not_measured") {
          return (
            <Pill tone="neutral" title={lag?.reason ?? undefined}>
              Not measured
            </Pill>
          )
        }
        if (lag.status === "met") {
          return (
            <Pill tone="success" title={lag.reason ?? undefined}>
              Met
            </Pill>
          )
        }
        if (lag.status === "behind") {
          return (
            <Pill tone="destructive" title={lag.reason ?? undefined}>
              Behind
            </Pill>
          )
        }
        return (
          <Pill tone="neutral" title={lag.reason ?? undefined}>
            Not measured
          </Pill>
        )
      },
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Lag",
        variant: "select",
        options: [
          { value: "met", label: "Met" },
          { value: "behind", label: "Behind" },
          { value: "not_measured", label: "Not measured" },
        ],
        icon: Timer,
      },
    },
    {
      id: "freshnessLagSeconds",
      accessorKey: "freshnessLagSeconds",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Freshness" />
      ),
      cell: ({ row }) => (
        <FreshnessIndicator lagSeconds={row.original.freshnessLagSeconds} />
      ),
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "Freshness",
        variant: "number",
        icon: Timer,
      },
    },
    {
      id: "slaOk",
      accessorKey: "slaOk",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="SLA" />
      ),
      cell: ({ row }) => {
        // BLD-11 F8/D12: `slaOk` is null for EVERY authored row (no SLA is
        // defined per pipeline), so a falsy check labelled them all
        // "Breached" — a false alarm. Null is "not defined", neutral.
        const sla = row.original.slaOk
        if (sla === null) {
          return <span className="text-xs text-muted-foreground">Not defined</span>
        }
        return sla ? (
          <span className="inline-flex items-center gap-1 text-xs font-medium text-emerald-600 dark:text-emerald-400">
            <CheckCircle2 className="size-3.5" />
            OK
          </span>
        ) : (
          <span className="inline-flex items-center gap-1 text-xs font-medium text-destructive">
            <XCircle className="size-3.5" />
            Breached
          </span>
        )
      },
      enableColumnFilter: true,
      enableSorting: true,
      meta: {
        label: "SLA",
        variant: "select",
        options: [
          { value: "true", label: "OK" },
          { value: "false", label: "Breached" },
        ],
        icon: CheckCircle2,
      },
    },
    {
      id: "actions",
      header: () => null,
      cell: ({ row }) => {
        const pipeline = row.original
        return (
          <div className="flex items-center justify-end">
            <DropdownMenu>
              <DropdownMenuTrigger
                className="inline-flex size-7 items-center justify-center rounded-md text-muted-foreground hover:bg-muted hover:text-foreground focus:outline-none"
                aria-label="Pipeline actions"
              >
                <MoreHorizontal className="size-4" />
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end" className="w-48">
                <DropdownMenuItem asChild>
                  <Link href={`/pipelines/${pipeline.id}`}>
                    <Eye className="size-4" />
                    <span>View details</span>
                  </Link>
                </DropdownMenuItem>
                {onTrigger && pipelineOrigin(pipeline) === "orchestrator" ? (
                  <DropdownMenuItem
                    onClick={() => {
                      onTrigger(pipeline)
                    }}
                  >
                    <Play className="size-4" />
                    <span>Trigger run</span>
                  </DropdownMenuItem>
                ) : null}
                {onTrigger && pipelineOrigin(pipeline) === "authored" ? (
                  // BLD-11 F9/D12 / review R4: an authored row CAN be
                  // triggered whenever it is not a draft — the trigger route
                  // launches ready AND paused pipelines; only drafts are
                  // refused. A draft is offered disabled with that next step.
                  pipeline.status !== "draft" ? (
                    <DropdownMenuItem onClick={() => onTrigger(pipeline)}>
                      <Play className="size-4" />
                      <span>Trigger run</span>
                    </DropdownMenuItem>
                  ) : (
                    <DropdownMenuItem disabled>
                      <Play className="size-4" />
                      <span>Trigger run — mark it ready first</span>
                    </DropdownMenuItem>
                  )
                ) : null}
                {pipelineOrigin(pipeline) === "authored" && pipeline.status !== "draft" ? (
                  // BLD-18: Pause/Resume are no longer hidden for a row whose
                  // trigger is a target lag. The API stops the freshness
                  // sensor next to the cron schedule and dependency sensor,
                  // so the action is real for every automated authored row.
                  pipeline.status === "paused" ? (
                    onResume ? (
                      <DropdownMenuItem onClick={() => onResume(pipeline)}>
                        <Play className="size-4" />
                        <span>Resume</span>
                      </DropdownMenuItem>
                    ) : null
                  ) : pipeline.targetLag != null || parseSchedule(pipeline.schedule).kind === "cron" ? (
                    onPause ? (
                      <DropdownMenuItem onClick={() => onPause(pipeline)}>
                        <Pause className="size-4" />
                        <span>Pause</span>
                      </DropdownMenuItem>
                    ) : null
                  ) : null
                ) : null}
                <DropdownMenuSeparator />
                <DropdownMenuItem
                  onClick={() => {
                    void copyTextWithToast(pipeline.id)
                  }}
                >
                  <GitBranch className="size-4" />
                  <span>Copy pipeline ID</span>
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          </div>
        )
      },
      enableColumnFilter: false,
      enableSorting: false,
      enableHiding: false,
      size: 48,
      meta: {
        fitContent: true,
      },
    },
  ]
}
