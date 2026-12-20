"use client"

import { RefreshCwIcon } from "lucide-react"
import * as React from "react"
import { PageHeader } from "@/components/patterns/page-header"
import { ErrorState, LoadingSkeleton } from "@/components/patterns/page-states"
import { WithheldCount } from "@/components/patterns/withheld-count"
import { Button } from "@/components/ui/button"
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table"
import { useService, useServiceAction, type ServiceState } from "@/hooks/use-service"
import { formatCompactNumber, formatDateTime } from "@/lib/format"
import { consumerState, consumerTooltip } from "@/lib/gold-consumers"
import { canPublishNow, publicationLabel, syncModeLabel } from "@/lib/gold-freshness"
import { fmtMeasuredString } from "@/lib/measured"
import { goldService } from "@/services"
import type {
  GoldConsumers,
  GoldExportRun,
  GoldMart,
  GoldPublication,
  GoldReadBack,
} from "@/services/contracts/gold"

/**
 * The "Enabled" and "Sync" cells of one row, from the row's ONE
 * publication read (`DATA-66` D2: the same three labels the card shows).
 * The sync mode here is read-only — the card is where it changes — so a
 * reader who cannot edit still sees how the table follows `ClickHouse`.
 *
 * QA `LH-DATA-1-03` (`DATA-70`): the read lives in the row, not in this
 * component, because the "Publish now" cell must offer the button under
 * the same condition the mart's card does (publishing on and
 * `gold:export`), and two reads could disagree while one is reloading.
 */
function MartPublicationCells({ state }: { state: ServiceState<GoldPublication> }) {
  if (state.status === "loading") {
    return (
      <>
        <TableCell className="text-muted-foreground">…</TableCell>
        <TableCell className="text-muted-foreground">…</TableCell>
      </>
    )
  }
  if (state.status === "error") {
    return (
      <>
        <TableCell className="text-destructive">—</TableCell>
        <TableCell className="text-destructive">—</TableCell>
      </>
    )
  }
  return (
    <>
      <TableCell className={state.data.canEdit ? "" : "text-muted-foreground"}>
        {publicationLabel(state.data)}
      </TableCell>
      <TableCell className="text-muted-foreground">
        {state.data.enabled ? syncModeLabel(state.data.syncMode) : "—"}
      </TableCell>
    </>
  )
}

/**
 * The "Consumers (7d)" cell: how many outside tools read the published
 * mart in the last 7 days, with one tooltip line per tool — its name,
 * its reads and its last read (DATA-5 D10).
 *
 * Three states, never a fourth: the number of tools that read it,
 * "No reads in 7 days" for a measured zero, and "Not measured" with
 * the route's reason when outside reading is not set up. The last one
 * must never read as a zero.
 */
function ConsumersCell({ data }: { data: GoldConsumers }) {
  const state = consumerState(data)
  if (state.kind === "not_measured") {
    return (
      <span className="text-muted-foreground" title={state.reason}>
        Not measured
      </span>
    )
  }
  if (state.kind === "unknown") {
    return (
      <span
        className="text-muted-foreground"
        title="Outside reading is set up, but the route sent no reader list."
      >
        —
      </span>
    )
  }
  if (state.kind === "no_reads") {
    return <span className="text-muted-foreground">No reads in 7 days</span>
  }
  return <span title={consumerTooltip(state.readers)}>{state.readers.length}</span>
}

/**
 * One mart's row: publish state, last published time (read straight back
 * from Iceberg), publish history count, the count of outside tools that
 * read it, and a "Publish now" trigger. Each sub-fetch is independent.
 *
 * QA `LH-DATA-1-03` (`DATA-70`): this page and the mart's own card name the
 * same act, so the overview says "publish" everywhere the card does —
 * "Last published", "Never published", "Publish now". It used to say
 * "export", which read as a different feature on the same data.
 *
 * A mart never published answers 200 with `published: false` (`DATA-49`,
 * D11), so that is read from the answer and shown as "Never published". A
 * failed request is a failure: the cell shows a dash like its neighbours,
 * never "Never published" (`QA LH-DATA-1-01`).
 */
function MartRow({ mart }: { mart: GoldMart }) {
  const lastExport = useService<GoldReadBack>(
    (signal) => goldService.getLastExport(mart.name, signal),
    [mart.name]
  )
  const runs = useService<GoldExportRun[]>(
    (signal) => goldService.listExportRuns(mart.name, signal),
    [mart.name]
  )
  const consumers = useService<GoldConsumers>(
    (signal) => goldService.getConsumers(mart.name, signal),
    [mart.name]
  )
  const exportNow = useServiceAction((signal) => goldService.triggerExport(mart.name, signal))
  // Bumped after a publish so the label reads again (`DATA-49`, review round 1 R1):
  // the publication `useService` is keyed on the mart's name alone.
  const [publicationKey, setPublicationKey] = React.useState(0)
  // QA `LH-DATA-1-03` (`DATA-70`): one publication read for the row, so the
  // "Enabled" label and the "Publish now" button can never disagree.
  const publication = useService<GoldPublication>(
    (signal) => goldService.getPublication(mart.name, signal),
    [mart.name, publicationKey]
  )
  // The mart's card (open-format card) offers "Publish now" only when
  // publishing is on and the person holds `gold:export`; the overview used to
  // offer "Export now" whatever the mart's state, including a switched-off one.
  const mayPublish =
    publication.status === "success" && canPublishNow(publication.data)

  return (
    <TableRow>
      <TableCell className="font-medium">{mart.name}</TableCell>
      <TableCell>
        {mart.rows === null ? (
          <WithheldCount />
        ) : (
          formatCompactNumber(mart.rows)
        )}
      </TableCell>
      <MartPublicationCells state={publication} />
      <TableCell>
        {lastExport.status === "loading" ? (
          <span className="text-muted-foreground">…</span>
        ) : lastExport.status === "error" ? (
          <span className="text-destructive">—</span>
        ) : !lastExport.data.published || !lastExport.data.exportedAt ? (
          <span className="text-muted-foreground">Never published</span>
        ) : (
          formatDateTime(lastExport.data.exportedAt)
        )}
      </TableCell>
      <TableCell className="font-mono text-xs">
        {lastExport.status === "success" && lastExport.data.published
          ? fmtMeasuredString(lastExport.data.snapshotId)
          : "—"}
      </TableCell>
      <TableCell>
        {runs.status === "loading" ? (
          <span className="text-muted-foreground">…</span>
        ) : runs.status === "error" ? (
          <span className="text-destructive">—</span>
        ) : (
          runs.data.length
        )}
      </TableCell>
      <TableCell>
        {consumers.status === "loading" ? (
          <span className="text-muted-foreground">…</span>
        ) : consumers.status === "error" ? (
          <span className="text-destructive">—</span>
        ) : (
          <ConsumersCell data={consumers.data} />
        )}
      </TableCell>
      <TableCell>
        <div className="flex flex-col items-end gap-1">
          {mayPublish ? (
            <Button
              size="sm"
              variant="outline"
              disabled={exportNow.status === "pending"}
              onClick={() => {
                // QA LH-DATA-1-01 (DATA-49), review round 1 R1: a failed publish answers
                // `lastFailure` and records a run, so the label and the count are read
                // again whatever the result. Only a success can change the read-back.
                void exportNow.run().then((result) => {
                  setPublicationKey((key) => key + 1)
                  runs.reload()
                  if (result) lastExport.reload()
                })
              }}
            >
              <RefreshCwIcon data-icon="inline-start" />
              {exportNow.status === "pending" ? "Publishing…" : "Publish now"}
            </Button>
          ) : null}
          {exportNow.status === "error" ? (
            <p role="alert" className="text-xs text-destructive">
              {exportNow.error.message}
            </p>
          ) : null}
        </div>
      </TableCell>
    </TableRow>
  )
}

/**
 * Publish overview (WS6 item 10; QA `LH-DATA-1-03`, `DATA-70`) — every
 * `serving.*` mart (`GET /api/dashboard/fields`), each with its last
 * publish (read back from Iceberg, independent of what the publish
 * claimed), publish history count, the count of outside tools that read it
 * (DATA-5), and a manual "Publish now" action.
 */
export function GoldExportsPage() {
  const marts = useService<GoldMart[]>((signal) => goldService.listMarts(signal), [])

  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        title="Publish overview"
        description="Every Gold table and its publish state. Publishing is set per mart; switch it on from the mart's page in Data. Each row's snapshot and published time come from reading Iceberg back, not from what the last publish claimed."
      />
      {marts.status === "loading" ? <LoadingSkeleton /> : null}
      {marts.status === "error" ? (
        <ErrorState error={marts.error} onRetry={marts.reload} />
      ) : null}
      {marts.status === "success" ? (
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead>Mart</TableHead>
              <TableHead>Rows</TableHead>
              <TableHead>Enabled</TableHead>
              <TableHead>Sync</TableHead>
              <TableHead>Last published</TableHead>
              <TableHead>Snapshot</TableHead>
              <TableHead>History (runs)</TableHead>
              <TableHead>Consumers (7d)</TableHead>
              <TableHead />
            </TableRow>
          </TableHeader>
          <TableBody>
            {marts.data.map((mart) => (
              <MartRow key={mart.name} mart={mart} />
            ))}
          </TableBody>
        </Table>
      ) : null}
    </div>
  )
}
