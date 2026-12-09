import type { Measured } from "@/lib/measured"
import type { EntityStatus } from "@/lib/status"

/** The kinds a pipeline can be authored as (BLD-12). Legacy rows may still carry `document` or `vector`, which is why `Pipeline.kind` widens with `| string`. */
export type PipelineKind = "batch" | "incremental"

/** How an incremental run materializes its output (BLD-12). */
export type IncrementalStrategy = "append" | "partition_replace"

/** The partition boundary of a `partition_replace` target (BLD-12). */
export type PartitionGranularity = "day" | "month"

/** The body of a manual full-refresh trigger (BLD-12). */
export type TriggerPipelineOptions = {
  /** Rebuild the whole target atomically instead of applying the incremental strategy. */
  fullRefresh?: boolean
  signal?: AbortSignal
}

/** Target lag setting (BLD-2 D2, widened with | string). */
export type TargetLag =
  | { kind: "lag"; minutes: number }
  | { kind: "downstream" }
  | { kind: string; minutes?: number }

/** Measured freshness lag status (BLD-2 D8, widened with | string). */
export type PipelineLag = {
  status: "met" | "behind" | "not_measured" | string
  lagSeconds: number | null
  lastCheckAt: string | null
  reason: string | null
}

export type Pipeline = {
  id: string
  name: string
  /** Widened: rows authored before WS1 may still carry `document` or `vector`, which the database constraint still permits. */
  kind: PipelineKind | string
  status: EntityStatus
  owner: string
  /** Null for a Dagster job: no per-job lineage exists until WS4 reads the op graph. Authored pipelines keep their real user-entered source. */
  source: string | null
  /** Null for a Dagster job: same as `source`. Authored pipelines keep their real user-entered target. */
  target: string | null
  /** Optional link to the ingress connector that feeds this pipeline. */
  connectorId?: string
  /** Catalog asset IDs for cross-navigation (mock → future API). */
  sourceAssetId?: string
  targetAssetId?: string
  schedule: string
  /** Null when the pipeline has never run — an authored draft always, a Dagster job until its first run. */
  lastRunAt: string | null
  nextRunAt?: string
  /** Null: no SLA is defined anywhere yet — WS5 adds `dataset_sla`. */
  slaOk: boolean | null
  /** Null until WS2 derives freshness from Iceberg snapshot timestamps. */
  freshnessLagSeconds: Measured
  incrementalColumn?: string
  /** BLD-12: how an incremental run materializes its output. */
  incrementalStrategy?: IncrementalStrategy
  /** BLD-12: the partition granularity of a `partition_replace` target. */
  partitionGranularity?: PartitionGranularity
  /** BLD-12: hours of lookback included in a replaced partition window. */
  lookbackHours?: number
  transforms?: string[]
  fbicEnabled?: boolean
  targetLag?: TargetLag | null
  lag?: PipelineLag | null
  /**
   * BLD-1 / D1 (`pipeline_definition.run_as`): the id of the user this
   * pipeline reads as. Every statement it runs is rewritten for that
   * user's current permissions, so this is a governance fact, not a label.
   *
   * ABSENT rather than `null` when no author is recorded — the Rust side
   * skips serializing the column when it is NULL. Absent means the pipeline
   * does not run: an administrator must assign an author through
   * `PUT /api/pipelines/{id}/run-as`.
   *
   * Only ever set on an authored pipeline. It changes when an
   * administrator assigns an author (`assignRunAs`), and when someone else
   * saves a change to the inputs or steps (BLD-1 part 1 D10, decision 14:
   * it then reads as that person; BLD-1 part 1 S3 review R1-S8).
   */
  runAs?: string
  /**
   * The author's display name, on the DETAIL read only (the list does not
   * join it). Present exactly when `runAs` is, and null when the row has
   * since lost its user — so the console never has to resolve a name
   * through `GET /api/identity/users`, which is `identity:read` and which
   * no ordinary role holds.
   */
  runAsName?: string | null
  /**
   * BLD-17 D2: the `zone.table` of every step this pipeline publishes
   * (`pipeline_definition.published_tables`, migration `0163`), the way
   * `target` names the output. Optional: an API older than BLD-17 S1 sends
   * none.
   */
  publishedTables?: string[]
  /**
   * The tenant this pipeline belongs to, absent when it has none
   * (`tenant_id` is NULL until one is assigned). Decides whose membership
   * counts when assigning a reader: the author must belong to the
   * pipeline's own tenant.
   */
  tenantId?: string
}

/**
 * `GET /api/pipelines` response. The Dagster half is a shared,
 * un-tenanted resource (`routes::pipelines::list_body`): a tenant-scoped
 * caller the shared-catalog rule refuses gets the authored half only,
 * plus `dagsterJobs: {supported:false, reason}` rather than a shorter
 * list that looks complete. `error` is set instead, with an empty
 * `pipelines`, when the whole call 503s (Dagster unreachable).
 */
export type PipelineList = {
  pipelines: Pipeline[]
  dagsterJobs?: { supported: false; reason: string }
  error?: string
}

export type PipelineRun = {
  id: string
  pipelineId: string
  status: EntityStatus
  startedAt: string
  endedAt?: string
  /** Row counts are not tracked yet — WS4 reads them from step materializations. */
  processed: Measured
  accepted: Measured
  rejected: Measured
  retried: Measured
  /**
   * ALWAYS null now: `costUnits` used to carry the run's duration under a
   * currency-sounding name; `durationSeconds` replaced it honestly, so
   * this field is never a fabricated cost (`routes::pipelines`, the
   * `duration_seconds` rename).
   */
  costUnits: Measured
  /** Derived from the run's own start/end time; null while it is still running. */
  durationSeconds?: number | null
  error?: string
  checkpoint?: string
  auditEventId?: string
  /** Output dataset produced by this run when known. */
  outputAssetId?: string
  /** When the orchestrator created (queued) the run; the gap to `startedAt` is queue and launch time. Absent on a mutation response. */
  queuedAt?: string | null
  /** The run this one re-executes, when it is a retry. */
  parentRunId?: string | null
  /** The first run of this retry chain. */
  rootRunId?: string | null
  /** What launched the run, read from the orchestrator's own run tags (`routes::pipelines::run_trigger`). `"manual"` means no schedule, sensor or backfill launched it. */
  trigger?: PipelineRunTrigger
}

export type PipelineRunTrigger = {
  kind: "schedule" | "sensor" | "backfill" | "retry" | "manual" | string
  name: string | null
}

/** How a retry picks the steps it runs again: every step, or only the failed ones (failed runs only). */
export type RetryStrategy = "allSteps" | "fromFailure"

/** One op node in a job's dependency graph (`GET /api/pipelines/{id}`'s `graph.ops`). */
export type PipelineOpNode = {
  name: string
  description: string | null
  sourceRef: string | null
  commit: string | null
  sql: string | null
  /** What the op's own code reads, one short phrase each, as the op declares it (`op_metadata.source_metadata`). Not observed from a run. */
  reads: string[]
  /** What the op's own code writes; see `reads`. */
  writes: string[]
}

/** One dependency edge: `from` runs before `to`. */
export type PipelineOpEdge = { from: string; to: string }

/**
 * BLD-1 part 1 / D1: one table a pipeline reads, and the short name its
 * steps read it by. Mirrors `lakehouse_store::pipelines::PipelineInput`.
 * The name is unique across inputs and steps without regard to case (D2);
 * a step names it exactly, case included (D6a).
 */
export type PipelineInput = {
  name: string
  zone: string
  table: string
}

/** A step that applies the five existing operations to the one input or earlier step it `reads`. */
export type PipelineTransformStep = { name: string; kind: "transform"; reads: string; transforms: string[] }

/** A step that is one `SELECT` over the inputs and earlier steps (D5, at most 20,000 characters). */
export type PipelineSqlStep = { name: string; kind: "sql"; sql: string }

/**
 * BLD-16 / J2: one equality pair a join matches on — `left` is a column of
 * the join's left side, `right` of its right side. The API's compiler
 * checks and names the field at fault (`steps[i].on[j]`), never serde.
 */
export type PipelineJoinPair = { left: string; right: string }

/**
 * BLD-16 / J2: one output column of a join — a column of one side, under an
 * output name that defaults to `column` when `name` is absent.
 */
export type PipelineJoinColumn = { side: "left" | "right" | string; column: string; name?: string }

/**
 * BLD-16 / J2: one condition of a filter or a `having`. The `operator` is
 * the six the transform grammar allows (`| string` widened per
 * `CODE-STANDARD.md` 4.2); `value` is compared as `ClickHouse` compares a
 * column with a string literal, except a count, sum or average takes a
 * number.
 */
export type PipelineStepCondition = { column: string; operator: string; value: string }

/**
 * BLD-16 / J2: one measure of an aggregate. `column` is optional for
 * `count` only; a name may not be a column the step reads (the API refuses
 * it at `steps[i].measures[j]`).
 */
export type PipelineMeasure = {
  function: "count" | "countDistinct" | "sum" | "avg" | "min" | "max" | string
  column?: string
  name: string
}

/** BLD-16 / J1, J3: a join of two inputs or earlier steps on equality pairs, projecting the listed output columns. */
export type PipelineJoinStep = {
  name: string
  kind: "join"
  left: string
  right: string
  joinType: "inner" | "left" | "right" | "full" | string
  on: PipelineJoinPair[]
  columns: PipelineJoinColumn[]
}

/** BLD-16 / J1, J4: group-by columns and measures over one input or earlier step, with optional `having` conditions. */
export type PipelineAggregateStep = {
  name: string
  kind: "aggregate"
  reads: string
  groupBy: string[]
  measures: PipelineMeasure[]
  havingMatch?: "all" | "any" | string
  having?: PipelineStepCondition[]
}

/** BLD-16 / J1, J5: keep the rows of one input or earlier step that meet all — or any — of the conditions. */
export type PipelineFilterStep = {
  name: string
  kind: "filter"
  reads: string
  match?: "all" | "any" | string
  conditions: PipelineStepCondition[]
}

/**
 * A step of a kind this console does not know (`CODE-STANDARD.md` 4.2's
 * `| string` widening; BLD-1 part 2 adds kinds). Its other fields are not
 * known here, so the console shows it, does not edit it, and sends it back
 * exactly as stored (BLD-1 part 1 S3 review R1-S2). Tell the kinds apart
 * with `knownStep` (`lib/pipeline-editor.ts`), not with `kind` alone: a
 * `string` kind also matches `"sql"`.
 */
export type PipelineOtherStep = { name: string; kind: string; [field: string]: unknown }

/**
 * BLD-1 part 1 / D1: one named step, a table later steps read by `name`.
 * Mirrors `lakehouse_store::pipelines::PipelineStep`, serde's internally
 * tagged union on `kind`. The last step is the output. BLD-16 / J1 adds
 * the `join`, `aggregate` and `filter` form kinds.
 */
export type PipelineStep =
  | PipelineTransformStep
  | PipelineSqlStep
  | PipelineJoinStep
  | PipelineAggregateStep
  | PipelineFilterStep
  | PipelineOtherStep

/**
 * BLD-17 D2: a step published as its own table, so other pipelines can read
 * it. Mirrors `lakehouse_store::pipelines::PublishedStep`. `step` names a
 * step of the same pipeline exactly, never the last one (P1: that is the
 * output already); `zone` is `silver` or `serving` (Gold, `BLD-19`), never
 * Bronze (P2).
 */
export type PublishedStep = { step: string; zone: string; table: string }

/**
 * BLD-17 P9: what a run does when the columns of a table it writes change.
 * `fail` stops on any change, `add` stops on a removed or retyped column,
 * `replace` takes whatever the last step returns (the behaviour before
 * BLD-17). Widened with `| string` because the API owns the list.
 */
export type OnColumnChange = "fail" | "add" | "replace" | string

/**
 * An authored pipeline's stored definition, exactly the fields
 * `rust/crates/lakehouse-api/src/routes/pipelines.rs`'s `authored_detail`
 * persists and returns (WS4 item D-series).
 *
 * BLD-1 part 1 / D3: `inputs` and `steps` are the definition. The fields
 * after them are the same definition in the form of before (the first
 * input; the transforms of a pipeline that is one input and at most one
 * `transform` step, otherwise empty), still returned so a reader of the old
 * fields does not break in the same release. The console reads and sends
 * `inputs` and `steps` only.
 */
export type AuthoredDefinition = {
  inputs: PipelineInput[]
  steps: PipelineStep[]
  sourceZone: string
  sourceTable: string
  incrementalColumn: string | null
  /** BLD-12: produced from `pipeline_definition.incremental_strategy` (migration 0156). Optional for a legacy fixture written before the column existed. */
  incrementalStrategy?: IncrementalStrategy
  /** BLD-12: produced from `pipeline_definition.partition_granularity`. */
  partitionGranularity?: PartitionGranularity
  /** BLD-12: produced from `pipeline_definition.lookback_hours`. */
  lookbackHours?: number
  transforms: string[]
  fbicEnabled: boolean
  targetZone: string
  targetTable: string
  connectorId: string | null
  /**
   * BLD-17 D2 (`pipeline_definition.published`, migration `0163`). Optional:
   * an API older than BLD-17 S1 sends neither this nor `onColumnChange`.
   */
  published?: PublishedStep[]
  /** BLD-17 P9, P10: a pipeline stored before migration `0163` reads `replace`. */
  onColumnChange?: OnColumnChange
}

/**
 * One version row of an authored pipeline
 * (`GET /api/pipelines/{id}/versions`, newest first). Mirrors
 * `lakehouse_store::pipelines::PipelineVersionMeta`'s serde `camelCase`
 * shape. No snapshot: the list stays small, and `getPipelineVersion`
 * reads one version's definition.
 */
export type PipelineVersion = {
  /** 1-based, gap-free per pipeline (`pipeline_definition_version.version`). */
  version: number
  /** `created`, `updated`, `restored`, `deleted`, or the `0071` backfill's `baseline`. Widened per `CODE-STANDARD.md` 4.2. */
  event: string
  /** The principal that wrote the row, `null` for rows with no recorded principal. */
  changedBy: string | null
  /** `pipeline_definition_version.changed_at`, ISO 8601 milliseconds. */
  changedAt: string
  /**
   * BLD-30 (QA `LH-BLD-15-04` finding 2): for a `restored` row, the version
   * whose definition was replayed. `null` for every other event and for a
   * restore written before migration `0170` (not knowable).
   */
  restoredFromVersion: number | null
  /** The tenant that owned the pipeline when the row was written. */
  tenantId?: string
}

/**
 * The editable state captured at one version
 * (`GET /api/pipelines/{id}/versions/{version}`). Mirrors
 * `lakehouse_store::pipelines::PipelineDefinitionSnapshot`; `name` and
 * `status` are the post-write row's, and a restore does not replay them.
 */
export type PipelineDefinitionSnapshot = {
  kind: PipelineKind | string
  inputs: PipelineInput[]
  steps: PipelineStep[]
  published: PublishedStep[]
  onColumnChange: OnColumnChange
  sourceZone: string
  sourceTable: string
  incrementalColumn: string | null
  incrementalStrategy: IncrementalStrategy | string
  partitionGranularity: PartitionGranularity | string
  lookbackHours: number
  transforms: string[]
  fbicEnabled: boolean
  targetZone: string
  targetTable: string
  schedule: string
  owner: string
  description: string | null
  maxRetries: number
  dependsOn: string[]
  name: string
  status: string
}

export type PipelineDetail = Omit<Pipeline, "description"> & {
  /** `"dagster"` for a Dagster-native job, `"authored"` for a Postgres-defined pipeline. */
  engine: "dagster" | "authored"
  /**
   * Unlike `Pipeline.description` (omitted from the wire body when unset),
   * the detail route always sends this key — `Value::Null` for a Dagster
   * job (no free-text description exists for one today), the real value
   * or `null` for an authored pipeline.
   */
  description: string | null
  /** Null: no graph is knowable — an authored pipeline with no run yet, or a
   * Dagster job Dagster itself could not resolve. Real (populated from
   * `job_graph`) for a Dagster job whose graph resolved. */
  graph: { ops: PipelineOpNode[]; edges: PipelineOpEdge[] } | null
  /** Real per-run config when recorded; `[]` (not null) is a genuine
   * measurement of "no configuration recorded", distinct from `graph: null`'s
   * "not knowable at all". */
  config: { key: string; value: string }[]
  /** Non-null only for an authored (`pl-`) pipeline. */
  definition: AuthoredDefinition | null
  /**
   * Authored pipelines only: the orchestrator job built for it
   * (`authored__<id>`), or null while it has none (a draft, or one the
   * orchestrator has not loaded). Absent for a Dagster job.
   */
  orchestratorJob?: string | null
  /**
   * Authored pipelines only: the upstream ids whose successful runs must
   * precede this one's, exactly as `POST /api/pipelines` and
   * `PUT /api/pipelines/{id}` take it (migration `0052`). The detail
   * route returns it as part of the pipeline row
   * (`routes::pipelines::authored_detail`); a Dagster job has no row and
   * no such chain, so the key is absent for one — read it only on the
   * edit page, which is authored by definition.
   *
   * `"file_ingest_job"` in this list is what makes a re-upload of the
   * pipeline's own Bronze table run it again
   * (`docs/core/features/uploads-feed-pipelines.md`, decision 2).
   */
  dependsOn?: string[]
  /**
   * NOT part of `GET /api/pipelines/{id}`. `routes::pipelines::detail`
   * (WS4 item C1) returns no `runs` field -- runs have their own route,
   * `GET /api/pipelines/{id}/runs`, reached through `listRuns`. Declaring
   * it here made every detail page crash on `state.data.runs[0]`.
   */
  runs?: PipelineRun[]
}

/** `GET /api/pipelines/{id}/source?op=` response — one op's read-only source text. */
export type PipelineSource = {
  sourceRef: string
  commit: string
  language: "python" | "sql"
  text: string
}

/** One entry of `GET /api/pipelines/{id}/runs/{runId}/steps`. */
export type PipelineRunStep = {
  stepKey: string
  status: EntityStatus
  startMs: number | null
  endMs: number | null
  materializations: { assetKey: string | null; rows: Measured }[]
}

/** One bounded page of `GET /api/pipelines/{id}/runs/{runId}/logs`. */
export type PipelineRunLogsPage = {
  lines: { ts: number; level: string; stepKey: string | null; message: string }[]
  cursor: string
}

/**
 * `POST /api/pipelines`'s body. BLD-1 part 1 / D3: the API also takes the
 * form of before (`sourceZone`, `sourceTable`, `transforms`) and refuses
 * both forms at once (400). The console sends `inputs` and `steps` only
 * (D17), so the old fields are not on this type (BLD-1 part 1 S3 review
 * R1-S8, R1-S9).
 */
export type CreatePipelineInput = {
  name: string
  kind: PipelineKind
  /** BLD-1 part 1 / D1: 1 to 5 inputs. */
  inputs: PipelineInput[]
  /** BLD-1 part 1 / D1: 0 to 20 steps; none means a plain copy of the one input. */
  steps: PipelineStep[]
  incrementalColumn?: string
  /** BLD-12: defaults to `append` when omitted. Required to be valid when `kind` is `incremental`. */
  incrementalStrategy?: IncrementalStrategy
  /** BLD-12: defaults to `day` when omitted; only read by `partition_replace`. */
  partitionGranularity?: PartitionGranularity
  /** BLD-12: 0..720, defaults to 0. */
  lookbackHours?: number
  fbicEnabled?: boolean
  targetZone: string
  targetTable: string
  schedule: string
  owner?: string
  /** Optional ingress connector this pipeline reads through (WS4 item F5) — mirrors `Pipeline.connectorId`. */
  connectorId?: string
  description?: string
  /**
   * Upstream ids whose successful runs must precede this one's
   * (migration `0052`). `"file_ingest_job"` is accepted only for a
   * `bronze` source and means "re-upload of this table runs me again";
   * the server refuses it otherwise
   * (`routes::authored_pipelines::validate_per_table_upstream`).
   */
  dependsOn?: string[]
  /** BLD-2: the freshness promise this pipeline is created with, if any. */
  targetLag?: TargetLag | null
  /** BLD-17 D3: absent means no published step. */
  published?: PublishedStep[]
  /** BLD-17 D3, P10: absent means `add`. */
  onColumnChange?: OnColumnChange
}

/**
 * `POST /api/pipelines/generate`'s body — ask the LLM to name/scaffold a
 * pipeline from a natural-language instruction; the rest of the pipeline
 * is filled in deterministically (`routes::pipelines::generate`). Real,
 * not a mock: the route stays registered for the copilot/Agentic Builder
 * to call.
 */
export type GeneratePipelineInput = {
  instruction: string
  database: string
}

/** `PUT /api/pipelines/{id}` body: an authored pipeline's editable fields. The name is fixed at creation (the id, and the job name, derive from it). */
export type UpdatePipelineInput = {
  kind: PipelineKind | string
  /**
   * BLD-1 part 1 / D1, as on create. D10: when the caller is not the user
   * the pipeline reads as and `inputs` or `steps` differ from the stored
   * ones, the pipeline reads as the caller from then on.
   */
  inputs: PipelineInput[]
  steps: PipelineStep[]
  /**
   * Off the page (decision 18) but still stored: the store writes the
   * column from this field with no COALESCE, so an edit sends the stored
   * value back (BLD-1 part 1 S3 review R1-B1).
   */
  incrementalColumn?: string
  /** BLD-12: a `batch` save resets this to `append` server-side. */
  incrementalStrategy?: IncrementalStrategy
  /** BLD-12: a `batch` save resets this to `day` server-side. */
  partitionGranularity?: PartitionGranularity
  /** BLD-12: a `batch` save resets this to 0 server-side. */
  lookbackHours?: number
  fbicEnabled?: boolean
  targetZone: string
  targetTable: string
  schedule: string
  owner?: string
  description?: string
  /**
   * Replaces the stored chain; omitting it leaves the stored chain
   * alone (`routes::authored_pipelines::UpdateBody::depends_on`, PR #57
   * F1.8 — an absent field used to write `[]` and erase every upstream).
   * See [`CreatePipelineInput.dependsOn`] for the `file_ingest_job` rule.
   */
  dependsOn?: string[]
  /**
   * The pipeline's connector (`BLD-9` / decision 7). Omitting it leaves
   * the stored connector alone; `null` (or an empty string) clears it;
   * an id sets or replaces it. The API refuses an id whose connector is
   * not in the pipeline's tenant and a source that is not one of that
   * connector's Bronze tables (`BLD-7` decision 2), with a message that
   * names the tables to pick.
   */
  connectorId?: string | null
  /**
   * BLD-17 D3: absent keeps the stored list. The API still checks the
   * stored list against the new steps, so a renamed published step is
   * refused at `published[i].step`, never left dangling.
   */
  published?: PublishedStep[]
  /** BLD-17 D3: absent keeps the stored choice. */
  onColumnChange?: OnColumnChange
}

/**
 * `POST /api/pipelines/preview`'s body (BLD-1 part 1 / D16). Nothing is
 * stored, so a pipeline can be previewed before it is saved. The API checks
 * and compiles the definition up to `upTo` (an input's or a step's name,
 * exactly) and runs it as the caller, never the author (decision 13).
 */
export type PipelinePreviewInput = {
  inputs: PipelineInput[]
  steps: PipelineStep[]
  upTo: string
}

/**
 * `POST /api/pipelines/step-sql`'s body (BLD-16 / J6): the definition —
 * which need not be saved — and the name of the step whose SQL is asked
 * for. Nothing is stored and no table is read.
 */
export type PipelineStepSqlInput = {
  inputs: PipelineInput[]
  steps: PipelineStep[]
  step: string
}

/**
 * `POST /api/pipelines/preview`'s answer: at most 100 rows (decision 5),
 * each an array in the order of `columns`; `truncated` says the step
 * returned more.
 */
export type PipelinePreview = {
  columns: { name: string; type: string }[]
  rows: unknown[][]
  truncated: boolean
}

/** One schedule evaluation (`GET /api/pipelines/{id}/schedule-ticks`). */
export type ScheduleTick = {
  tickId: string
  /** `SUCCESS` (launched runs), `SKIPPED`, `FAILURE` or `STARTED`. */
  status: string
  /** Unix seconds. */
  timestamp: number
  runIds: string[]
  /** The schedule's own reason for not launching. */
  skipReason: string | null
  /** The orchestrator's error text is not sent (AGENTS.md principle 4); only that it failed. */
  failed: boolean
}

export type ScheduleTicks = {
  /** The schedule's name, or null when the pipeline has none. */
  schedule: string | null
  ticks: ScheduleTick[]
  /** Set when the orchestrator could not be asked. */
  unavailable: string | null
}

/**
 * `GET /api/pipelines/{id}/reupload-chain` — the newest outcome recorded for
 * a re-upload chain step (BLD-14 D8). The record holds codes and ids, never
 * orchestrator or engine text; a cause's name is present only when that
 * pipeline is in the same tenant.
 */
export type ReuploadChainStep = {
  rootRunId: string
  sourceTable: string
  outcome: "started" | "not_run" | "superseded" | string
  reason: "upstream_failed" | "upstream_cancelled" | "wait_expired" | string | null
  runId: string | null
  causePipelineId: string | null
  causePipelineName: string | null
  recordedAt: string
}

export interface PipelineService {
  listPipelines(signal?: AbortSignal): Promise<PipelineList>
  getPipeline(id: string, signal?: AbortSignal): Promise<PipelineDetail>
  listRuns(pipelineId: string, signal?: AbortSignal): Promise<PipelineRun[]>
  createPipeline(input: CreatePipelineInput, signal?: AbortSignal): Promise<Pipeline>
  triggerRun(id: string, signal?: AbortSignal): Promise<PipelineRun>
  /**
   * `POST /api/pipelines/{id}/trigger`. BLD-12 adds `fullRefresh`: for an
   * incremental authored pipeline it launches the op with `full_refresh =
   * true`, which rebuilds the whole target atomically instead of applying
   * the configured incremental strategy.
   */
  triggerPipeline(id: string, options?: TriggerPipelineOptions): Promise<PipelineRun>
  cancelRun(runId: string, signal?: AbortSignal): Promise<PipelineRun>
  /** `POST /api/pipelines/runs/{runId}/retry`; `strategy` defaults to every step. */
  retryRun(runId: string, signal?: AbortSignal, strategy?: RetryStrategy): Promise<PipelineRun>
  pausePipeline(id: string, signal?: AbortSignal): Promise<Pipeline>
  resumePipeline(id: string, signal?: AbortSignal): Promise<Pipeline>
  /** `GET /api/pipelines/{id}/source?op=` — one op's read-only source text (WS4 item F1). */
  getPipelineSource(id: string, op: string, signal?: AbortSignal): Promise<PipelineSource>
  /** `GET /api/pipelines/{id}/runs/{runId}/steps` (WS4 item F1). */
  getRunSteps(id: string, runId: string, signal?: AbortSignal): Promise<PipelineRunStep[]>
  /** `GET /api/pipelines/{id}/runs/{runId}/logs?cursor=` — one bounded page,
   * forward from `cursor` when given (WS4 item F1). */
  getRunLogs(
    id: string,
    runId: string,
    cursor?: string,
    signal?: AbortSignal
  ): Promise<PipelineRunLogsPage>
  /** `POST /api/pipelines/{id}/status` — the only console caller is WS4 item
   * F4's "Activate" action, moving a draft authored pipeline to `"ready"`
   * (WS4 item F1, judge review V10). */
  setPipelineStatus(id: string, status: string, signal?: AbortSignal): Promise<Pipeline>
  /** `POST /api/pipelines/generate` — the Agentic Builder's real (non-mock)
   * draft-from-instruction call. */
  generatePipeline(input: GeneratePipelineInput, signal?: AbortSignal): Promise<Pipeline>
  /** `PUT /api/pipelines/{id}` — replace an authored pipeline's definition. */
  updatePipeline(id: string, input: UpdatePipelineInput, signal?: AbortSignal): Promise<Pipeline>
  /** `DELETE /api/pipelines/{id}` — delete an authored pipeline. */
  deletePipeline(id: string, signal?: AbortSignal): Promise<void>
  /** `GET /api/pipelines/{id}/schedule-ticks` — the schedule's recent evaluations. */
  getScheduleTicks(id: string, signal?: AbortSignal): Promise<ScheduleTicks>
  /** `GET /api/pipelines/{id}/reupload-chain` — the newest chain outcome (BLD-14 D8). */
  getReuploadChain(id: string, signal?: AbortSignal): Promise<{ last: ReuploadChainStep | null }>
  /** `PUT /api/pipelines/{id}/target-lag` — set or clear an authored pipeline's target lag (BLD-2 D8). */
  setTargetLag(id: string, targetLag: TargetLag | null, signal?: AbortSignal): Promise<Pipeline>
  /**
   * `PUT /api/pipelines/{id}/run-as` — assign the user this pipeline reads
   * as (BLD-1 / D2). The way out of the "no author, so no run" state. The
   * other way `runAs` changes is an edit of the inputs or steps by someone
   * else (BLD-1 part 1 D10, R1-S8).
   *
   * Platform Admin only (`identity:write`): deciding whose permissions
   * every future run of a row is governed by is a governance decision, not
   * a pipeline-operation grant. Answers 204, so there is nothing to
   * return; a 409 means the pipeline has no tenant yet (assign it one
   * first) and a 422 that the user is not a member of the pipeline's
   * tenant.
   */
  assignRunAs(id: string, userId: string, signal?: AbortSignal): Promise<void>
  /**
   * `POST /api/pipelines/preview` — the first rows of one input or step of
   * a definition that need not be saved (BLD-1 part 1 / D16,
   * `pipeline:write`). A 400 names the item at fault as `inputs[i]` or
   * `steps[i]` (D7); a 422 is a refusal by the access check.
   */
  previewPipelineStep(input: PipelinePreviewInput, signal?: AbortSignal): Promise<PipelinePreview>
  /**
   * `POST /api/pipelines/step-sql` — the SQL of one form step of a
   * definition that need not be saved (BLD-16 / J6, `pipeline:write`): the
   * body the compiler puts inside that step's `WITH` entry, over names,
   * before the access rewrite. A 400 names the item at fault as
   * `steps[i].<field>[j]` (D7).
   */
  stepSql(input: PipelineStepSqlInput, signal?: AbortSignal): Promise<{ sql: string }>
  /**
   * `GET /api/pipelines/{id}/versions` — the definition's version rows,
   * newest first (BLD-30, QA `LH-BLD-15-04`). Metadata only: the snapshot
   * of one version is `getPipelineVersion`.
   */
  listPipelineVersions(id: string, signal?: AbortSignal): Promise<PipelineVersion[]>
  /** `GET /api/pipelines/{id}/versions/{version}` — one version's editable definition. */
  getPipelineVersion(id: string, version: number, signal?: AbortSignal): Promise<PipelineDefinitionSnapshot>
  /**
   * `POST /api/pipelines/{id}/versions/{version}/restore` — replay that
   * version's definition (BLD-30). The restore writes a new `restored`
   * version row, so it can itself be undone by restoring an older one.
   */
  restorePipelineVersion(id: string, version: number, signal?: AbortSignal): Promise<Pipeline>
}
