"use client"

import * as React from "react"
import { HistoryIcon } from "lucide-react"
import { CodeBlock } from "@/components/patterns/code-block"
import { ConfirmActionDialog } from "@/components/patterns/confirm-action-dialog"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { useService, useServiceAction } from "@/hooks/use-service"
import { formatRelativeTime } from "@/lib/format"
import { pipelineText, snapshotPipelineValues, storedPipelineValues } from "@/lib/pipeline-text"
import { readableErrorMessage } from "@/lib/notify-message"
import { cn } from "@/lib/utils"
import { pipelineService } from "@/services"
import type { PipelineDetail } from "@/services/contracts/pipelines"

/** The words the API's fixed event vocabulary reads as. */
const EVENT_WORDS: Record<string, string> = {
  created: "Created",
  updated: "Updated",
  restored: "Restored",
  deleted: "Deleted",
  baseline: "Baseline",
}

/**
 * The history of an authored pipeline (BLD-30, QA `LH-BLD-15-04`).
 *
 * The API has had the version routes since Plan R4 2b, but the page offered
 * only Edit and Delete, so a restore was reachable only through the API (QA
 * finding 1). This dialog is the console's door: the versions newest first
 * (the server's order), the selected version's definition beside the current
 * one as the same text the editor's Text tab writes, and a restore that goes
 * through the existing route after a confirmation.
 *
 * The restore writes a new `restored` version row naming the version it
 * replayed (`restoredFromVersion`, BLD-30 finding 2), so the row that appears
 * after a restore says where it came from instead of leaving the reader to
 * diff snapshots. The newest row is the live definition, so it offers no
 * restore — that would write a copy of itself.
 */
export function PipelineHistoryDialog({
  pipeline,
  onClose,
  onRestored,
}: {
  /** The authored pipeline whose history is shown; its `definition` is the current side. */
  readonly pipeline: PipelineDetail
  readonly onClose: () => void
  /** After a successful restore, so the page reads its detail again. */
  readonly onRestored: () => void
}) {
  const history = useService(
    (signal) => pipelineService.listPipelineVersions(pipeline.id, signal),
    [pipeline.id]
  )
  const versions = React.useMemo(() => history.data ?? [], [history.data])
  // `null` means "follow the newest row", so the dialog has something to show
  // on open and a just-written restore row becomes the selection.
  const [chosen, setChosen] = React.useState<number | null>(null)
  const selected = chosen ?? versions[0]?.version ?? null
  const snapshotState = useService(
    (signal) =>
      selected === null
        ? Promise.resolve(null)
        : pipelineService.getPipelineVersion(pipeline.id, selected, signal),
    [pipeline.id, selected]
  )
  const restore = useServiceAction((signal, version: number) =>
    pipelineService.restorePipelineVersion(pipeline.id, version, signal)
  )
  const [asking, setAsking] = React.useState<number | null>(null)

  const currentText = React.useMemo(
    () =>
      pipeline.definition
        ? pipelineText(storedPipelineValues(pipeline, pipeline.definition))
        : "",
    [pipeline]
  )
  const versionText = React.useMemo(
    () => (snapshotState.data ? pipelineText(snapshotPipelineValues(snapshotState.data)) : ""),
    [snapshotState.data]
  )
  const newest = versions[0]?.version
  const selectedRow = versions.find((v) => v.version === selected)

  async function goBack(version: number) {
    const done = await restore.run(version)
    if (!done) return
    setAsking(null)
    setChosen(null)
    // The restore wrote a new version, so the history is read again.
    history.reload()
    onRestored()
  }

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) onClose()
      }}
    >
      <DialogContent className="sm:max-w-4xl">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <HistoryIcon className="size-4" aria-hidden />
            History of {pipeline.name}
          </DialogTitle>
          <DialogDescription>
            Every saved definition, newest first. Restoring one replays that definition and records
            a new version.
          </DialogDescription>
        </DialogHeader>

        {history.status === "loading" ? <p className="text-sm text-muted-foreground">Loading…</p> : null}
        {history.status === "error" ? (
          <p role="alert" className="text-sm text-destructive">
            {readableErrorMessage(history.error.message)}
          </p>
        ) : null}
        {history.status === "success" && versions.length === 0 ? (
          <p className="text-sm text-muted-foreground">
            No versions yet. The next save of this pipeline is the first.
          </p>
        ) : null}

        <div className="grid gap-4 md:grid-cols-[17rem_minmax(0,1fr)]">
          <ul className="flex max-h-[60vh] flex-col gap-1 overflow-y-auto pr-1" aria-label="Versions">
            {versions.map((version) => {
              const current = version.version === newest
              return (
                <li key={version.version}>
                  <button
                    type="button"
                    onClick={() => setChosen(version.version)}
                    aria-current={version.version === selected ? "true" : undefined}
                    className={cn(
                      "relative flex w-full flex-col gap-0.5 rounded-lg px-2.5 py-2 text-left transition-colors",
                      version.version === selected ? "bg-primary/8" : "hover:bg-muted/60"
                    )}
                  >
                    <span className="flex items-center gap-2 text-sm font-medium">
                      <span className="font-mono tabular-nums">v{version.version}</span>
                      <span>{EVENT_WORDS[version.event] ?? version.event}</span>
                      {current ? (
                        <span className="ml-auto text-xs text-muted-foreground">Current</span>
                      ) : null}
                    </span>
                    {version.restoredFromVersion !== null ? (
                      <span className="text-xs text-muted-foreground">
                        Restored from v{version.restoredFromVersion}
                      </span>
                    ) : null}
                    <span className="flex flex-wrap items-center gap-1 text-xs text-muted-foreground">
                      <span title={version.changedBy ?? undefined}>
                        {version.changedBy ? `by ${version.changedBy.slice(0, 8)}` : "no recorded author"}
                      </span>
                      <span aria-hidden="true">·</span>
                      <span>{formatRelativeTime(version.changedAt)}</span>
                    </span>
                  </button>
                </li>
              )
            })}
          </ul>

          <div className="flex min-w-0 flex-col gap-2">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h3 className="font-mono text-[11px] font-medium uppercase tracking-[0.14em] text-muted-foreground">
                {selectedRow ? `Version ${selectedRow.version}` : "Version"}
                {snapshotState.status === "loading" ? " · loading…" : ""}
              </h3>
              {selected !== null && selected !== newest ? (
                <Button
                  size="xs"
                  variant="outline"
                  onClick={() => {
                    restore.reset()
                    setAsking(selected)
                  }}
                >
                  Restore this version
                </Button>
              ) : null}
            </div>
            {snapshotState.status === "error" ? (
              <p role="alert" className="text-sm text-destructive">
                {readableErrorMessage(snapshotState.error.message)}
              </p>
            ) : null}
            <div className="grid gap-3 lg:grid-cols-2">
              <section className="flex min-w-0 flex-col gap-1.5">
                <p className="text-xs font-medium text-muted-foreground">
                  {selectedRow ? `Version ${selectedRow.version}` : "Selected version"}
                </p>
                {versionText ? (
                  <CodeBlock className="max-h-[46vh] overflow-y-auto">{versionText}</CodeBlock>
                ) : snapshotState.status === "success" ? (
                  <p className="text-sm text-muted-foreground">This version has no stored definition.</p>
                ) : null}
              </section>
              <section className="flex min-w-0 flex-col gap-1.5">
                <p className="text-xs font-medium text-muted-foreground">Current definition</p>
                {currentText ? (
                  <CodeBlock className="max-h-[46vh] overflow-y-auto">{currentText}</CodeBlock>
                ) : (
                  <p className="text-sm text-muted-foreground">The live row has no stored definition.</p>
                )}
              </section>
            </div>
          </div>
        </div>

        <DialogFooter>
          <DialogClose render={<Button variant="ghost" size="sm" />}>Close</DialogClose>
        </DialogFooter>

        {asking !== null ? (
          <ConfirmActionDialog
            open
            onOpenChange={(open) => {
              if (!open) setAsking(null)
            }}
            title={`Restore version ${asking}`}
            description={`${pipeline.name} goes back to the definition saved as version ${asking}. The restore writes a new version, so it can be undone by restoring another one.`}
            impact="The pipeline keeps its name, status and connector. Its next run uses the restored definition."
            confirmLabel={`Restore version ${asking}`}
            confirming={restore.status === "pending"}
            onConfirm={() => {
              void goBack(asking)
            }}
          >
            {restore.error ? (
              <p role="alert" className="text-sm text-destructive">
                {readableErrorMessage(restore.error.message)}
              </p>
            ) : null}
          </ConfirmActionDialog>
        ) : null}
      </DialogContent>
    </Dialog>
  )
}
