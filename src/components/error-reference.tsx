"use client";

import * as React from "react";
import { Check, Copy } from "lucide-react";

// `AI-40` / QA `LH-AI-33-02`: the reference is copied through the shared
// helper (never `navigator.clipboard` directly) so the plain-http textarea
// fallback works and a refusal gets the standard failure toast.
import { copyTextWithToast } from "@/lib/copy-text";
import { cn } from "@/lib/utils";

/**
 * A failure message with, when the server gave one, the reference it logged
 * the real error under (SEC-11). The reference is small and selectable so a
 * user can quote it to an administrator, and the Copy button puts the exact
 * id on the clipboard (`AI-40`, QA `LH-AI-33-02`). The message itself is the
 * fixed sentence the server chose, never the database's own text.
 */
export function ErrorWithReference({
  message,
  errorId,
  className,
  referenceClassName,
}: {
  message: string;
  errorId?: string | null;
  className?: string;
  referenceClassName?: string;
}) {
  const [copied, setCopied] = React.useState(false);

  React.useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), 1500);
    return () => window.clearTimeout(timer);
  }, [copied]);

  return (
    <span className={cn("block", className)}>
      {message}
      {errorId ? (
        <span
          className={cn(
            "mt-0.5 flex items-center gap-1 text-[10px] opacity-70",
            referenceClassName
          )}
        >
          <span className="select-text">
            Reference: <span className="font-mono">{errorId}</span>
          </span>
          <button
            type="button"
            aria-label={copied ? "Copied" : "Copy reference"}
            title={copied ? "Copied" : "Copy reference"}
            onClick={() => {
              // The confirmation shows only when the helper reports the copy
              // worked; a refusal gets the helper's failure toast (`UX-6` D2).
              void copyTextWithToast(errorId).then((ok) => {
                if (ok) setCopied(true);
              });
            }}
            className={cn(
              "inline-flex shrink-0 items-center gap-0.5 rounded p-0.5 leading-none text-muted-foreground transition-colors hover:bg-muted hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              copied && "text-emerald-600 dark:text-emerald-400"
            )}
          >
            {copied ? <Check className="size-3" /> : <Copy className="size-3" />}
            {copied ? <span aria-live="polite">Copied</span> : null}
          </button>
        </span>
      ) : null}
    </span>
  );
}
