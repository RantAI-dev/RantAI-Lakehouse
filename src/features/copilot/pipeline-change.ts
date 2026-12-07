/**
 * Which confirmed assistant tools change a pipeline the open page may be
 * showing (BLD-27, LH-BLD-2-07; BLD-27 review fix SHOULD-FIX 1). Mirrors
 * `board-change.ts`: when Copilot mutates a pipeline (setting or clearing
 * `targetLag`, creating a pipeline, marking it ready, pausing/resuming its
 * schedule, or triggering/retrying/canceling a run), the pipeline page reloads
 * so the Freshness card and run history update without a manual page reload.
 */
const PIPELINE_TOOLS: ReadonlySet<string> = new Set([
  "set_pipeline_target_lag",
  "create_pipeline",
  "mark_pipeline_ready",
  "pause_pipeline",
  "resume_pipeline",
  "trigger_pipeline",
  "retry_pipeline_run",
  "cancel_pipeline_run",
])

/** Whether a tool step that ran changed a pipeline: it succeeded and its result is not an error or refusal. */
export function changedAPipeline(step: { tool?: string; ok?: boolean; result?: unknown }): boolean {
  if (!step.tool || !PIPELINE_TOOLS.has(step.tool) || step.ok === false) return false
  const result = step.result
  if (result && typeof result === "object") {
    const r = result as Record<string, unknown>
    if (r.error || r.cancelled || r.needsApproval || r.pending) return false
  }
  return true
}

/**
 * One reload per confirmed pipeline-changing result. `seen` is shared with
 * `takeNewBoardChanges`, so keys are prefixed with `pipeline:` to avoid
 * colliding with board keys. Returns whether open pipeline pages should reload.
 */
export function takeNewPipelineChanges(
  messageKey: string,
  steps: readonly { tool?: string; ok?: boolean; result?: unknown }[],
  seen: Set<string>,
): boolean {
  let fresh = false
  steps.forEach((step, i) => {
    const key = `pipeline:${messageKey}:${i}`
    if (seen.has(key) || !changedAPipeline(step)) return
    seen.add(key)
    fresh = true
  })
  return fresh
}
