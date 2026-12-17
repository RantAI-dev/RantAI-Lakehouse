import type {
  PipelineService,
  Pipeline,
  PipelineDetail,
  PipelineList,
  PipelineRun,
  PipelinePreview,
  PipelinePreviewInput,
  PipelineSource,
  PipelineStepSqlInput,
  PipelineRunStep,
  PipelineRunLogsPage,
  CreatePipelineInput,
  GeneratePipelineInput,
  ScheduleTicks,
  ReuploadChainStep,
  UpdatePipelineInput,
  PipelineVersion,
  PipelineDefinitionSnapshot,
} from "../contracts/pipelines";
import { apiFetch } from "../http";
import { ServiceError, deniedFor } from "../errors";

/**
 * PipelineService is real — Dagster jobs (lakehouse orchestration) via the
 * `/api/pipelines` route, plus (Task 2.5) pipeline definitions authored via
 * Postgres (`createPipeline`) and real Dagster mutations for
 * cancel/retry/pause/resume. There is no more delegation to mock — every
 * method here calls the Rust backend.
 */

async function getJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await apiFetch(url, init);
  const json = await res.json();
  // QA LH-BLD-2-03 (WEB-11): the pipeline page said "Service unavailable" for a missing permission.
  const denied = deniedFor(res.status, json);
  if (denied) throw denied;
  if (!res.ok) throw new ServiceError("unavailable", json?.error ?? `Failed (${res.status})`);
  return json as T;
}

async function postJson<T>(url: string, body: unknown, signal?: AbortSignal): Promise<T> {
  return sendJson<T>("POST", url, body, signal);
}

async function sendJson<T>(method: string, url: string, body: unknown, signal?: AbortSignal): Promise<T> {
  const res = await apiFetch(url, {
    method,
    headers: body === undefined ? undefined : { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
    signal,
  });
  // `PUT .../run-as` and `DELETE /api/pipelines/{id}` answer 204 with no
  // body, and `res.json()` REJECTS on an empty one -- so parsing
  // unconditionally would throw on a request that in fact succeeded. The
  // 204 is checked first, the same way `clients/connectors.ts::sendJson`
  // already does it for `PUT .../tenant`.
  const json = res.status === 204 ? null : await res.json().catch(() => null);
  if (!res.ok) {
    // QA TC-1734, LH-DATA-19-03 (WEB-11): Create pipeline and the target lag showed the API's code.
    const denied = deniedFor(res.status, json);
    if (denied) throw denied;
    const kind = res.status === 404 ? "not_found" : res.status >= 500 ? "unavailable" : "invalid_request";
    throw new ServiceError(kind, json?.error ?? `Failed (${res.status})`);
  }
  return json as T;
}

export const dagsterPipelineService: PipelineService = {
  async listPipelines(signal) {
    // Unlike the other calls here, a non-ok response still carries a body
    // worth reading: a 503 sends `{pipelines: [], error}` rather than
    // nothing (`routes::pipelines::list`), and a refused tenant-scoped
    // caller gets `dagsterJobs: {supported:false, reason}` on an
    // otherwise-200 response. Both must reach the page honestly instead
    // of throwing away the Dagster-half explanation. A 401 or 403 carries
    // nothing worth listing and is thrown, so the page shows the refusal
    // and not the orchestrator banner (QA TC-1734 F3, LH-DATA-19-03).
    const res = await apiFetch("/api/pipelines", { signal });
    const body = (await res.json()) as PipelineList;
    const denied = deniedFor(res.status, body);
    if (denied) throw denied;
    return {
      pipelines: body.pipelines ?? [],
      dagsterJobs: body.dagsterJobs,
      error: body.error,
    };
  },
  async listRuns(pipelineId, signal) {
    const body = await getJson<{ runs: PipelineRun[]; unavailable?: string | null }>(
      `/api/pipelines/${encodeURIComponent(pipelineId)}/runs`,
      { signal }
    );
    // The route answers 200 with `unavailable` set when the orchestrator
    // could not be asked (`routes::pipelines::runs`). Returning the empty
    // list would read as "this job has never run".
    if (body.unavailable) throw new ServiceError("unavailable", body.unavailable);
    return body.runs;
  },
  async triggerRun(id, signal) {
    return getJson<PipelineRun>(`/api/pipelines/${encodeURIComponent(id)}/trigger`, { method: "POST", signal });
  },
  async triggerPipeline(id, options) {
    const { fullRefresh, signal } = options ?? {};
    return postJson<PipelineRun>(
      `/api/pipelines/${encodeURIComponent(id)}/trigger`,
      fullRefresh ? { fullRefresh: true } : undefined,
      signal
    );
  },
  // WS4 item F1: `GET /api/pipelines/{id}` now returns the real detail
  // (engine, op graph, config, authored definition) directly — no more
  // reconstructing a partial detail from the list + runs endpoints, the
  // WS1 task 1.1 placeholder this replaces.
  getPipeline(id, signal) {
    return getJson<PipelineDetail>(`/api/pipelines/${encodeURIComponent(id)}`, { signal });
  },

  createPipeline(input: CreatePipelineInput, signal) {
    return postJson<Pipeline>("/api/pipelines", input, signal);
  },
  cancelRun(runId, signal) {
    return postJson<PipelineRun>(`/api/pipelines/runs/${encodeURIComponent(runId)}/cancel`, undefined, signal);
  },
  retryRun(runId, signal, strategy) {
    return postJson<PipelineRun>(
      `/api/pipelines/runs/${encodeURIComponent(runId)}/retry`,
      strategy ? { strategy } : undefined,
      signal
    );
  },
  pausePipeline(id, signal) {
    return postJson<Pipeline>(`/api/pipelines/${encodeURIComponent(id)}/pause`, undefined, signal);
  },
  resumePipeline(id, signal) {
    return postJson<Pipeline>(`/api/pipelines/${encodeURIComponent(id)}/resume`, undefined, signal);
  },
  getPipelineSource(id, op, signal) {
    return getJson<PipelineSource>(
      `/api/pipelines/${encodeURIComponent(id)}/source?op=${encodeURIComponent(op)}`,
      { signal }
    );
  },
  async getRunSteps(id, runId, signal) {
    return (
      await getJson<{ steps: PipelineRunStep[] }>(
        `/api/pipelines/${encodeURIComponent(id)}/runs/${encodeURIComponent(runId)}/steps`,
        { signal }
      )
    ).steps;
  },
  getRunLogs(id, runId, cursor, signal) {
    const query = cursor ? `?cursor=${encodeURIComponent(cursor)}` : "";
    return getJson<PipelineRunLogsPage>(
      `/api/pipelines/${encodeURIComponent(id)}/runs/${encodeURIComponent(runId)}/logs${query}`,
      { signal }
    );
  },
  setPipelineStatus(id, status, signal) {
    return postJson<Pipeline>(`/api/pipelines/${encodeURIComponent(id)}/status`, { status }, signal);
  },
  generatePipeline(input: GeneratePipelineInput, signal) {
    return postJson<Pipeline>("/api/pipelines/generate", input, signal);
  },
  async updatePipeline(id, input: UpdatePipelineInput, signal) {
    return sendJson<Pipeline>("PUT", `/api/pipelines/${encodeURIComponent(id)}`, input, signal);
  },
  async deletePipeline(id, signal) {
    await sendJson<unknown>("DELETE", `/api/pipelines/${encodeURIComponent(id)}`, undefined, signal);
  },
  async assignRunAs(id, userId, signal) {
    await sendJson<unknown>(
      "PUT",
      `/api/pipelines/${encodeURIComponent(id)}/run-as`,
      { userId },
      signal
    );
  },
  async getScheduleTicks(id, signal) {
    const body = await getJson<ScheduleTicks>(
      `/api/pipelines/${encodeURIComponent(id)}/schedule-ticks`,
      { signal }
    );
    return { schedule: body.schedule ?? null, ticks: body.ticks ?? [], unavailable: body.unavailable ?? null };
  },
  // BLD-1 part 1 / D16. Through `sendJson`, so a 400 or 422 keeps the API's
  // own sentence (`steps[1]: ...`), which the editor reads to select the
  // step at fault (D7).
  previewPipelineStep(input: PipelinePreviewInput, signal) {
    return postJson<PipelinePreview>("/api/pipelines/preview", input, signal);
  },
  // BLD-16 / J6. Through `postJson` for the same reason as the preview
  // above: a 400's sentence (`steps[0].on[0]: ...`) is what the editor
  // reads to select the step and the row at fault (D7).
  stepSql(input: PipelineStepSqlInput, signal) {
    return postJson<{ sql: string }>("/api/pipelines/step-sql", input, signal);
  },
  setTargetLag(id, targetLag, signal) {
    return sendJson<Pipeline>(
      "PUT",
      `/api/pipelines/${encodeURIComponent(id)}/target-lag`,
      { targetLag },
      signal
    );
  },
  // BLD-14 D8: the page's one-sentence reason. Through `apiFetch` like every
  // other read; the route's `in_scope` gate answers another tenant's id as 404.
  async getReuploadChain(id, signal) {
    return getJson<{ last: ReuploadChainStep | null }>(
      `/api/pipelines/${encodeURIComponent(id)}/reupload-chain`,
      { signal }
    );
  },
  // BLD-30 (QA LH-BLD-15-04): the definition's version history. Reads through
  // `getJson` so a 404 (another tenant's id, or an unknown version) keeps the
  // API's own sentence and the `not_found` code the page shows.
  listPipelineVersions(id, signal) {
    return getJson<PipelineVersion[]>(`/api/pipelines/${encodeURIComponent(id)}/versions`, {
      signal,
    });
  },
  getPipelineVersion(id, version, signal) {
    return getJson<PipelineDefinitionSnapshot>(
      `/api/pipelines/${encodeURIComponent(id)}/versions/${version}`,
      { signal }
    );
  },
  // Through `postJson` like every other mutation: a 400/409/422 keeps the
  // route's own sentence (the restore re-runs the save-time checks).
  restorePipelineVersion(id, version, signal) {
    return postJson<Pipeline>(
      `/api/pipelines/${encodeURIComponent(id)}/versions/${version}/restore`,
      undefined,
      signal
    );
  },
};
