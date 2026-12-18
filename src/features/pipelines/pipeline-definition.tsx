"use client"

import * as React from "react"
import Link from "next/link"
import { ChevronDownIcon, CopyIcon, FileCode2Icon, InfoIcon } from "lucide-react"
import { CodeView } from "@/components/patterns/code-view"
import { EmptyState, ErrorState, LoadingSkeleton } from "@/components/patterns/page-states"
import { Button } from "@/components/ui/button"
import { useService } from "@/hooks/use-service"
import { copyTextWithToast } from "@/lib/copy-text"
import { columnChangeLabel, initialColumnChange, knownStep } from "@/lib/pipeline-editor"
import { pipelineText, storedPipelineValues } from "@/lib/pipeline-text"
import { describeTransform } from "@/lib/transform-draft"
import { cn } from "@/lib/utils"
import { pipelineService } from "@/services"
import type { PipelineDetail, PipelineMeasure, PipelineOpNode, PipelineRunStep } from "@/services/contracts/pipelines"
import { authoredFlow, dagsterFlow } from "./pipeline-flow-layout"
import { PipelineFlowchart } from "./pipeline-flowchart"

function PanelTitle({ children }: { children: React.ReactNode }) {
  return (
    <h4 className="font-mono text-[11px] font-medium uppercase tracking-[0.14em] text-muted-foreground">{children}</h4>
  )
}

function PhraseList({ title, phrases }: { title: string; phrases: string[] }) {
  return (
    <div>
      <p className="text-xs font-medium text-muted-foreground">{title}</p>
      {phrases.length === 0 ? (
        <p className="mt-1 text-xs text-muted-foreground">Nothing declared.</p>
      ) : (
        <ul className="mt-1 flex flex-col gap-1">
          {phrases.map((p) => (
            <li key={p} className="rounded-md bg-muted/50 px-2 py-1 font-mono text-[11px] leading-4">
              {p}
            </li>
          ))}
        </ul>
      )}
    </div>
  )
}

/** A docstring's first paragraph, with the rest behind a toggle. */
function Docstring({ text }: { text: string | null }) {
  const [open, setOpen] = React.useState(false)
  const doc = text?.trim() ?? ""
  if (!doc) return <p className="text-xs text-muted-foreground">The op declares no description.</p>
  const [lead, ...rest] = doc.split(/\n\s*\n/)
  return (
    <div className="text-sm leading-6 text-foreground/90">
      <p className="whitespace-pre-line">{lead}</p>
      {rest.length > 0 ? (
        <>
          {open ? <p className="mt-2 whitespace-pre-line text-muted-foreground">{rest.join("\n\n")}</p> : null}
          <button
            type="button"
            onClick={() => setOpen((v) => !v)}
            className="mt-1 inline-flex items-center gap-1 text-xs font-medium text-primary hover:underline"
          >
            <ChevronDownIcon className={cn("size-3.5 transition-transform", open && "rotate-180")} aria-hidden />
            {open ? "Less" : "Read the full description"}
          </button>
        </>
      ) : null}
    </div>
  )
}

/**
 * One op's source, read from the code baked into the API image. A 404
 * (unknown op) or 409 (the op's image and the API's were built from
 * different commits, or with no commit recorded: `check_commit`) shows the
 * server's own message, because serving "the current file" then could
 * show code that is not what ran. The request is keyed by `sourceRef`,
 * which is what the route matches on.
 */
function OpSource({ pipelineId, op }: { pipelineId: string; op: PipelineOpNode }) {
  const sourceRef = op.sourceRef
  const source = useService(
    (s) => (sourceRef ? pipelineService.getPipelineSource(pipelineId, sourceRef, s) : Promise.resolve(null)),
    [pipelineId, sourceRef]
  )
  if (!sourceRef) {
    return (
      <p className="rounded-lg border border-dashed border-border p-4 text-sm text-muted-foreground">
        This op declares no source location, so there is no code to show.
      </p>
    )
  }
  if (source.status === "loading") return <LoadingSkeleton rows={8} />
  if (source.status === "error") {
    return (
      <div className="flex flex-col gap-2">
        <ErrorState error={source.error} onRetry={source.reload} />
        <p className="text-xs text-muted-foreground">
          Source is served only when the API and the Dagster images were built from the same commit (
          <code className="font-mono">GIT_SHA</code>); otherwise the file in the API image may not be the code that ran.
          This op reports commit <code className="font-mono">{op.commit ?? "none"}</code>.
        </p>
      </div>
    )
  }
  if (!source.data) return null
  return (
    <div className="flex flex-col gap-1.5">
      <p className="flex flex-wrap items-center gap-x-3 font-mono text-[11px] text-muted-foreground">
        <span>{source.data.sourceRef}</span>
        <span>commit {source.data.commit.slice(0, 12)}</span>
      </p>
      <CodeView text={source.data.text} language={source.data.language} className="max-h-[34rem] overflow-auto" />
    </div>
  )
}

/**
 * A Dagster job as a flowchart: what its ops declare they read, the ops in
 * dependency order coloured by the selected run, what they declare they
 * write. Clicking an op opens its description and its source code below.
 */
export function DagsterDefinition({
  pipeline,
  steps,
  runLabel,
}: {
  pipeline: PipelineDetail
  steps: PipelineRunStep[] | null
  runLabel: string | null
}) {
  const graph = pipeline.graph
  const ops = React.useMemo(() => graph?.ops ?? [], [graph])
  const [selected, setSelected] = React.useState<string | null>(null)
  const flow = React.useMemo(
    () =>
      dagsterFlow(ops, graph?.edges ?? [], (name) => steps?.find((s) => s.stepKey === name)?.status),
    [ops, graph, steps]
  )
  const durations = React.useMemo(() => {
    const out: Record<string, number | null> = {}
    for (const s of steps ?? []) {
      out[`op:${s.stepKey}`] = s.startMs !== null && s.endMs !== null ? s.endMs - s.startMs : null
    }
    return out
  }, [steps])

  if (!graph || ops.length === 0) {
    return (
      <EmptyState
        title="No op graph for this job"
        description="The orchestrator could not resolve this job's graph for the running build."
      />
    )
  }
  const selectedId = selected ?? `op:${ops[0].name}`
  const op = ops.find((o) => `op:${o.name}` === selectedId)
  const dataNode = flow.nodes.find((n) => n.id === selectedId && n.kind !== "op")

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground">
        <span>
          {ops.length} {ops.length === 1 ? "op" : "ops"}
          {runLabel ? ` · statuses from ${runLabel}` : " · no run selected"}
        </span>
        <span className="inline-flex items-center gap-1.5">
          <InfoIcon className="size-3.5" aria-hidden />
          Reads and writes are declared in each op&apos;s code, not observed from a run
        </span>
      </div>
      <PipelineFlowchart
        nodes={flow.nodes}
        edges={flow.edges}
        selectedId={selectedId}
        onSelect={(n) => setSelected(n.id)}
        durations={durations}
        runSelected={steps !== null}
      />

      {op ? (
        <div className="grid gap-4 lg:grid-cols-[minmax(0,22rem)_minmax(0,1fr)]">
          <section className="flex flex-col gap-4 self-start rounded-xl border border-border bg-card p-4">
            <div>
              <PanelTitle>Op</PanelTitle>
              <p className="mt-1 font-mono text-sm font-semibold">{op.name}</p>
            </div>
            <Docstring text={op.description} />
            <PhraseList title="Reads" phrases={op.reads ?? []} />
            <PhraseList title="Writes" phrases={op.writes ?? []} />
            {op.sql ? (
              <div>
                <p className="text-xs font-medium text-muted-foreground">SQL</p>
                <CodeView text={op.sql} language="sql" className="mt-1" />
              </div>
            ) : null}
          </section>
          <section className="flex min-w-0 flex-col gap-2 rounded-xl border border-border bg-card p-4">
            <div className="flex items-center gap-2">
              <FileCode2Icon className="size-4 text-primary" aria-hidden />
              <PanelTitle>Source code</PanelTitle>
            </div>
            <OpSource pipelineId={pipeline.id} op={op} />
          </section>
        </div>
      ) : dataNode ? (
        <section className="rounded-xl border border-border bg-card p-4">
          <PanelTitle>{dataNode.kind === "source" ? "Read by" : "Written by"}</PanelTitle>
          <p className="mt-1 font-mono text-sm">{dataNode.label}</p>
          <p className="mt-2 text-xs text-muted-foreground">
            {flow.edges
              .filter((e) => e.from === dataNode.id || e.to === dataNode.id)
              .map((e) => (e.from === dataNode.id ? e.to : e.from).replace(/^op:/, ""))
              .join(", ")}
            , as declared in the op&apos;s code. Select the op to see that code.
          </p>
        </section>
      ) : null}
    </div>
  )
}

/**
 * An authored pipeline as a flowchart (BLD-1 part 1 D17): its inputs, its
 * steps and its output table. Below it, the selected item — an input's
 * table, a SQL step's SQL in `CodeView`, a form step's operations — and the
 * stored definition itself: the exact record the API compiles into the one
 * statement a run executes (D8), since an authored pipeline has no code of
 * its own.
 */
/** BLD-16 / J9: one measure in words — "sum of amount", "count" for a bare count. */
function measureWords(measure: PipelineMeasure): string {
  switch (measure.function) {
    case "count":
      return measure.column ? `count of ${measure.column}` : "count"
    case "countDistinct":
      return `count distinct of ${measure.column ?? ""}`
    case "sum":
      return `sum of ${measure.column ?? ""}`
    case "avg":
      return `average of ${measure.column ?? ""}`
    case "min":
      return `minimum of ${measure.column ?? ""}`
    case "max":
      return `maximum of ${measure.column ?? ""}`
    default:
      return `${measure.function} of ${measure.column ?? ""}`
  }
}

export function AuthoredFlow({ pipeline }: { pipeline: PipelineDetail }) {
  const def = pipeline.definition
  const [selected, setSelected] = React.useState<string>("input:0")
  const flow = React.useMemo(() => (def ? authoredFlow(def, describeTransform) : null), [def])
  // Plan X6: the stored definition as the pipeline text, the same text the
  // editor's Text tab writes, in place of the API's JSON.
  const text = React.useMemo(() => (def ? pipelineText(storedPipelineValues(pipeline, def)) : ""), [pipeline, def])
  if (!def || !flow) {
    return <EmptyState title="No definition stored" description="This authored pipeline has no stored definition to show." />
  }
  const node = flow.nodes.find((n) => n.id === selected) ?? flow.nodes[0]
  const index = node.ref !== undefined ? Number(node.ref) : null
  const input = node.kind === "source" && index !== null ? def.inputs[index] : undefined
  const stored = node.kind === "step" && index !== null ? def.steps[index] : undefined
  const publishedNode = node.id.startsWith("published:") && index !== null ? def.published?.[index] : undefined
  // BLD-17 X8, P10: the choice the API reports, and `replace` (how a
  // pipeline stored before migration `0163` runs) when it reports none.
  const columnChange = initialColumnChange(def.onColumnChange, false)
  const step = stored ? knownStep(stored) : null
  // The catalog links the pipeline's first input and its target (`source`
  // and `target` of the row); other inputs have no asset id on this read.
  const assetId = node.id === "input:0" ? pipeline.sourceAssetId : node.id === "target" ? pipeline.targetAssetId : undefined

  return (
    <div className="flex flex-col gap-4">
      <PipelineFlowchart
        nodes={flow.nodes}
        edges={flow.edges}
        selectedId={node.id}
        onSelect={(n) => setSelected(n.id)}
        dataCaption={{ source: "input", sink: "output table" }}
      />
      {def.steps.some((s) => s.kind === "sql") ? (
        <p className="text-xs text-muted-foreground">
          A SQL step&apos;s edges are the names it reads after <span className="font-mono">FROM</span> and{" "}
          <span className="font-mono">JOIN</span>; open the step to see all of its SQL.
        </p>
      ) : null}
      <div className="grid gap-4 lg:grid-cols-[minmax(0,22rem)_minmax(0,1fr)]">
        <section className="flex flex-col gap-3 self-start rounded-xl border border-border bg-card p-4 text-sm">
          {stored ? (
            <>
              <PanelTitle>
                Step {(index ?? 0) + 1} of {def.steps.length} ·{" "}
                {
                  // BLD-16 / J9: the same words the editor's panes use.
                  step === null
                    ? stored.kind
                    : step.kind === "transform"
                      ? "Operations"
                      : step.kind === "sql"
                        ? "SQL"
                        : step.kind === "join"
                          ? "Join"
                          : step.kind === "aggregate"
                            ? "Aggregate"
                            : step.kind === "filter"
                              ? "Filter"
                              : stored.kind
                }
              </PanelTitle>
              <p className="font-mono font-medium">{stored.name}</p>
              {step === null ? (
                // BLD-1 part 1 S3 review R1-S2: a kind this console does not
                // know, or a stored step whose fields do not parse to its
                // kind's shape (BLD-16's `knownStep`). What is stored is
                // shown as it is; nothing is guessed.
                <>
                  <p className="text-muted-foreground">
                    A step of kind <span className="font-mono text-foreground">{stored.kind}</span>, which this console
                    cannot show yet. Its stored record:
                  </p>
                  <CodeView text={JSON.stringify(stored, null, 2)} language="plain" />
                </>
              ) : step.kind === "transform" ? (
                <>
                  <p className="text-muted-foreground">
                    Reads <span className="font-mono text-foreground">{step.reads}</span>
                  </p>
                  {step.transforms.length === 0 ? (
                    <p className="text-muted-foreground">No operation.</p>
                  ) : (
                    <ol className="flex flex-col gap-1.5">
                      {step.transforms.map((raw, i) => {
                        const t = describeTransform(raw)
                        return (
                          <li key={`${i}:${raw}`} className="flex flex-col gap-0.5">
                            <span className="capitalize">{t ? `${t.verb}: ${t.detail}` : "transform"}</span>
                            <code className="rounded-md bg-muted/50 px-2 py-1 font-mono text-xs">{raw}</code>
                          </li>
                        )
                      })}
                    </ol>
                  )}
                </>
              ) : step.kind === "sql" ? (
                <CodeView text={step.sql} language="sql" />
              ) : step.kind === "join" ? (
                // BLD-16 / J9: each new kind in words — "left join of
                // orders and customers on customer_id = id", its output
                // columns, then what the other kinds compute.
                <>
                  <p className="text-muted-foreground">
                    {step.joinType === "full" ? "full outer" : step.joinType === "" ? "inner" : step.joinType} join of{" "}
                    <span className="font-mono text-foreground">{step.left}</span> and{" "}
                    <span className="font-mono text-foreground">{step.right}</span> on{" "}
                    <span className="font-mono text-foreground">
                      {step.on.map((pair) => `${pair.left} = ${pair.right}`).join(" and ")}
                    </span>
                  </p>
                  <p className="text-xs text-muted-foreground">Output columns:</p>
                  <p className="font-mono text-xs">
                    {step.columns
                      .map((column) => `${column.column}${column.name && column.name !== column.column ? ` as ${column.name}` : ""}`)
                      .join(", ")}
                  </p>
                </>
              ) : step.kind === "aggregate" ? (
                <>
                  <p className="text-muted-foreground">
                    {step.groupBy.length > 0 ? (
                      <>
                        Group by <span className="font-mono text-foreground">{step.groupBy.join(", ")}</span>
                        {step.measures.length > 0 ? ":" : ""}
                      </>
                    ) : (
                      "No group-by column: one row."
                    )}
                  </p>
                  {step.measures.length > 0 ? (
                    <ol className="flex flex-col gap-1.5">
                      {step.measures.map((measure) => (
                        <li key={measure.name}>
                          <span className="font-mono text-foreground">{measure.name}</span> = {measureWords(measure)}
                        </li>
                      ))}
                    </ol>
                  ) : null}
                  {(step.having ?? []).length > 0 ? (
                    // BLD-16 review R2: a having drops groups, and the words
                    // said only what the step groups by.
                    <p className="text-muted-foreground">
                      Keep groups where{" "}
                      <span className="font-mono text-foreground">
                        {(step.having ?? [])
                          .map((condition) => `${condition.column} ${condition.operator} ${condition.value}`)
                          .join(step.havingMatch === "any" ? " or " : " and ")}
                      </span>
                    </p>
                  ) : null}
                </>
              ) : step.kind === "filter" ? (
                <>
                  <p className="text-muted-foreground">
                    Keeps the rows matching{" "}
                    {(step.match === "any" ? "any" : "all")} of {step.conditions.length}{" "}
                    condition{step.conditions.length === 1 ? "" : "s"}.
                  </p>
                  <ol className="flex flex-col gap-1.5">
                    {step.conditions.map((condition, i) => (
                      <li key={`${i}:${condition.column}`} className="font-mono text-xs">
                        {condition.column} {condition.operator} {condition.value}
                      </li>
                    ))}
                  </ol>
                </>
              ) : (
                // A kind `knownStep` knows but this view does not spell out.
                <>
                  <p className="text-muted-foreground">
                    A step of kind <span className="font-mono text-foreground">{stored.kind}</span>, which this console
                    cannot show yet. Its stored record:
                  </p>
                  <CodeView text={JSON.stringify(stored, null, 2)} language="plain" />
                </>
              )}
            </>
          ) : input ? (
            <>
              <PanelTitle>Input {(index ?? 0) + 1} of {def.inputs.length}</PanelTitle>
              <p className="font-mono">{node.label}</p>
              <p className="text-muted-foreground">
                Steps read it as <span className="font-mono text-foreground">{input.name}</span>
              </p>
              {assetId ? (
                <Link href={`/data/assets/${assetId}`} className="text-xs text-primary hover:underline">
                  Open in the catalog
                </Link>
              ) : null}
            </>
          ) : publishedNode ? (
            <>
              <PanelTitle>Published table</PanelTitle>
              <p className="font-mono">{node.label}</p>
              <p className="text-muted-foreground">
                Step <span className="font-mono text-foreground">{publishedNode.step}</span> as its own table, rebuilt
                in full on every run so other pipelines can read it.
              </p>
            </>
          ) : (
            <>
              <PanelTitle>Output table</PanelTitle>
              <p className="font-mono">{node.label}</p>
              {assetId ? (
                <Link href={`/data/assets/${assetId}`} className="text-xs text-primary hover:underline">
                  Open in the catalog
                </Link>
              ) : null}
              {/* BLD-17: what else a run publishes, and what it does when
                  the columns change, for every table it writes. */}
              <div className="flex flex-col gap-1">
                <p className="text-xs font-medium text-muted-foreground">Published steps</p>
                {(def.published ?? []).length === 0 ? (
                  <p className="text-xs text-muted-foreground">None: only the output table is written.</p>
                ) : (
                  <ul aria-label="Published steps" className="flex flex-col gap-1">
                    {(def.published ?? []).map((entry) => (
                      <li key={`${entry.zone}.${entry.table}`} className="font-mono text-xs">
                        {entry.step} → {entry.zone}.{entry.table}
                      </li>
                    ))}
                  </ul>
                )}
              </div>
              <p className="text-xs">
                <span className="text-muted-foreground">When the columns change: </span>
                {columnChangeLabel(columnChange)}
              </p>
            </>
          )}
          <dl className="mt-1 grid grid-cols-2 gap-x-4 gap-y-2 border-t border-border pt-3 text-xs">
            {/* BLD-33: the load line follows the pipeline's kind, not a
                stale stored cursor. A batch pipeline says it is a full
                rebuild with no incremental cursor even if an old save kept
                `incrementalColumn` in the row. */}
            <dt className="text-muted-foreground">Load</dt>
            <dd>
              {pipeline.kind === "incremental"
                ? `Incremental on ${def.incrementalColumn || "…"}`
                : "Full rebuild every run (no incremental cursor)"}
            </dd>
            {/* BLD-10 D3: the same name the form used, and the same truth.
                FBIC does nothing in this version, so the row says that --
                and says what is stored, so a pipeline stored with it on is
                not mistaken for one that would use it. */}
            <dt className="text-muted-foreground">FBIC enrichment</dt>
            <dd>
              {def.fbicEnabled ? "Not available (stored as on; nothing runs it)" : "Not available"}
            </dd>
            <dt className="text-muted-foreground">Connector</dt>
            <dd className="font-mono">{def.connectorId ?? "—"}</dd>
          </dl>
        </section>
        <section className="flex min-w-0 flex-col gap-2 rounded-xl border border-border bg-card p-4">
          <div className="flex items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <FileCode2Icon className="size-4 text-primary" aria-hidden />
              <PanelTitle>Stored definition</PanelTitle>
            </div>
            <Button type="button" variant="outline" size="sm" onClick={() => void copyTextWithToast(text, "Pipeline text copied")}>
              <CopyIcon aria-hidden />
              Copy
            </Button>
          </div>
          <p className="text-xs text-muted-foreground">
            The record a run is made from, as the pipeline text: paste it into a new pipeline&apos;s Text tab to make
            one like it. An authored pipeline has no code of its own: before each run the orchestrator asks the API to
            compile this record into one statement, checked as the person the pipeline reads as, and runs that
            statement.
          </p>
          <CodeView text={text} language="plain" />
        </section>
      </div>
    </div>
  )
}
