"use client";

import * as React from "react";

/**
 * "A pipeline or its freshness policy changed somewhere — reload."
 *
 * BLD-27 (LH-BLD-2-07): mirrors `dashboards/dashboard-events.ts`. When the
 * Pipeline Copilot mutates a pipeline (e.g. setting or clearing target lag,
 * pausing, resuming, marking ready, or triggering a run), the open pipeline
 * detail and list pages subscribe here so the Freshness card and run state
 * update immediately without a manual reload.
 */
const EVENT = "pipelines:changed";

export function notifyPipelinesChanged(): void {
  try {
    window.dispatchEvent(new Event(EVENT));
  } catch {
    /* not in a browser */
  }
}

export function usePipelinesChanged(onChange: () => void): void {
  React.useEffect(() => {
    window.addEventListener(EVENT, onChange);
    return () => window.removeEventListener(EVENT, onChange);
  }, [onChange]);
}
