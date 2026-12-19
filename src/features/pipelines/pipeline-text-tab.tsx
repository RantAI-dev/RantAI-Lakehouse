"use client"

import * as React from "react"
import { useTheme } from "next-themes"
import CodeMirror, { EditorView } from "@uiw/react-codemirror"
import { CopyIcon, DownloadIcon, Undo2Icon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { saveBlob } from "@/lib/browser-file"
import { copyTextWithToast } from "@/lib/copy-text"
import { problemLine, type PipelineTextProblem } from "@/lib/pipeline-text"

/**
 * The editor's Text tab (BLD-1 part 1, plan X4): the pipeline as one YAML
 * text (`lib/pipeline-text.ts`), to copy, download, or edit and apply.
 *
 * Editing changes nothing until Apply; a problem is listed here with its
 * path and line, and nothing is replaced. Apply does not save: the page then
 * behaves as after any edit. The rules are the page's and the module's; this
 * only shows and edits.
 *
 * The editor is CodeMirror mounted as `components/sql-editor.tsx` mounts it,
 * with no language extension: no YAML highlighting package is added (plan
 * section 5).
 */
export function PipelineTextTab({
  text,
  pending,
  problems,
  fileName,
  onChange,
  onApply,
  onDiscard,
}: {
  /** What the editor shows: the unapplied edit, or the text of the page's state. */
  text: string
  /** Whether `text` holds edits that are not applied yet. */
  pending: boolean
  /** The last Apply's problems; empty when it had none. */
  problems: readonly PipelineTextProblem[]
  /** `<name>.pipeline.yml`. */
  fileName: string
  onChange: (text: string) => void
  onApply: () => void
  onDiscard: () => void
}) {
  const { resolvedTheme } = useTheme()
  const labelId = React.useId()
  const problemsId = React.useId()
  const extensions = React.useMemo(
    () => [
      EditorView.lineWrapping,
      // The label is put on CodeMirror's own textbox, as `SqlEditor` does.
      EditorView.contentAttributes.of({
        "aria-labelledby": labelId,
        ...(problems.length > 0 ? { "aria-describedby": problemsId, "aria-invalid": "true" } : {}),
      }),
    ],
    [labelId, problemsId, problems.length]
  )

  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div>
          <p id={labelId} className="text-sm font-medium">
            Pipeline text
          </p>
          <p className="text-xs text-muted-foreground">
            What this pipeline computes and when, as one YAML file. Paste one here and Apply to fill the page; nothing
            is saved until you save. Not in the text: the connector, the trigger switches, the extra upstreams, who it
            reads as, its status, owner and retries.
          </p>
        </div>
        <div className="flex flex-wrap gap-1">
          <Button type="button" variant="outline" size="sm" onClick={() => void copyTextWithToast(text, "Pipeline text copied")}>
            <CopyIcon aria-hidden />
            Copy
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => saveBlob(new Blob([text], { type: "application/yaml" }), fileName)}
          >
            <DownloadIcon aria-hidden />
            Download
          </Button>
        </div>
      </div>
      <div className="min-w-0 max-w-full overflow-hidden rounded-md border border-border bg-background [&_.cm-editor]:outline-none [&_.cm-scroller]:font-mono [&_.cm-scroller]:text-sm">
        <CodeMirror
          value={text}
          height="28rem"
          extensions={extensions}
          onChange={onChange}
          theme={resolvedTheme === "dark" ? "dark" : "light"}
          basicSetup={{ lineNumbers: true, foldGutter: true, highlightActiveLine: true, autocompletion: false }}
        />
      </div>
      {problems.length > 0 ? (
        <div id={problemsId} role="alert" className="flex flex-col gap-1">
          <p className="text-sm text-destructive">The text was not applied:</p>
          <ul className="flex flex-col gap-0.5">
            {problems.map((problem) => (
              <li key={problemLine(problem)} className="font-mono text-xs text-destructive">
                {problemLine(problem)}
              </li>
            ))}
          </ul>
        </div>
      ) : null}
      <div className="flex flex-wrap items-center gap-2">
        <Button type="button" size="sm" onClick={onApply} disabled={!pending}>
          Apply
        </Button>
        <Button type="button" variant="outline" size="sm" onClick={onDiscard} disabled={!pending}>
          <Undo2Icon aria-hidden />
          Discard
        </Button>
        <p role="status" className="text-xs text-muted-foreground">
          {pending ? "Edited: apply it to change the page, or discard it." : "The text of the page as it is now."}
        </p>
      </div>
    </div>
  )
}
