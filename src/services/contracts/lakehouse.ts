/**
 * Read-only Iceberg warehouse/namespace/table surface (WS2 §4). Mirrors
 * `rust/crates/lakehouse-api/src/routes/lakehouse.rs`'s JSON bodies field
 * for field — every numeric value the backend cannot always measure is a
 * `Measured` rather than a fabricated `0`, and every optional string is
 * `string | null`, never an empty-string placeholder.
 *
 * There is no `health` field anywhere in this contract — this workstream
 * never populates one; `health` continues to live only on
 * `contracts/assets.ts`'s catalog contract.
 */
import type { CountsWithheld, Measured } from "@/lib/measured"

export type LakehouseNamespace = {
  name: string
  /** `null` when the per-namespace table listing did not finish in budget. */
  tableCount: Measured
}

export type LakehouseTableSummary = {
  namespace: string
  name: string
  /** `null` when the per-table load did not finish in budget or failed. */
  formatVersion: Measured
  /**
   * A 64-bit Iceberg snapshot id, sent as a string because it routinely
   * exceeds `Number.MAX_SAFE_INTEGER` and a JSON number would be rounded
   * by `JSON.parse`. Not a `Measured` — it is an identifier, not a metric.
   */
  currentSnapshotId: string | null
  lastUpdatedAt: string | null
  fileCount: Measured
  recordCount: Measured
  totalBytes: Measured
}

export type LakehouseSchemaField = {
  id: number
  name: string
  // Iceberg primitive/nested type name, e.g. "long", "string", "struct<...>".
  type: string
  required: boolean
}

export type LakehousePartitionField = {
  sourceId: number
  transform: string
  name: string
}

export type LakehouseSnapshotSummary = {
  addedRecords: Measured
  deletedRecords: Measured
  totalRecords: Measured
  totalDataFiles: Measured
}

export type LakehouseSnapshot = {
  /** A 64-bit Iceberg snapshot id — a string, for the reason documented on `currentSnapshotId` above. */
  id: string
  parentId: string | null
  timestampMs: number
  // Iceberg snapshot operation — known values widened with `| string` since
  // the catalog is free to report an operation this contract doesn't list.
  operation: "append" | "replace" | "overwrite" | "delete" | string
  /**
   * Who made the commit, where the product recorded it (the snapshot summary
   * key `rantai.author`, `DATA-15`); `null` where it did not, and the page then
   * says "unknown". A file upload records `<name> (file upload)` (`DATA-52`) and
   * a connector's replace or append its run; a merge load, which `dlt` writes
   * itself, and a version written before 2026-11-12 record none.
   */
  author: string | null
  summary: LakehouseSnapshotSummary
}

export type LakehouseTableStats = {
  fileCount: Measured
  /**
   * Live data files below `smallFileThresholdBytes`, measured from the
   * current snapshot's manifests (OPS-21). `null` only when those manifests
   * could not be read — never a fabricated zero.
   */
  smallFileCount: Measured
  /**
   * The read threshold a data file must be strictly below to be counted as
   * small (OPS-21). A documented backend constant, so it is present even when
   * `smallFileCount` is `null`.
   */
  smallFileThresholdBytes: Measured
  recordCount: Measured
  totalBytes: Measured
  snapshotCount: number
  metadataLogCount: number
}

/** One schema the table has had (`rest::SchemaVersionDetail`). */
export type LakehouseSchemaVersion = {
  /** Rises as the schema changes. */
  schemaId: number
  /**
   * Commit time of the first snapshot written with this schema, epoch ms.
   * `null` when no snapshot the table still keeps was written with it.
   */
  sinceMs: number | null
  current: boolean
  /** A field keeps its `id` across versions: a rename is the same id. */
  fields: LakehouseSchemaField[]
}

export type LakehouseTableDetail = {
  schema: LakehouseSchemaField[]
  /** The table's schema history, oldest first. Absent from an older API build. */
  schemaVersions?: LakehouseSchemaVersion[]
  partitionSpec: LakehousePartitionField[]
  properties: Record<string, string>
  /** Oldest first, exactly as the API returns them. */
  snapshots: LakehouseSnapshot[]
  stats: LakehouseTableStats
  /**
   * Whether compaction can actually run on this deployment (OPS-21):
   * `checked && ok` on the same probe set Services reports. `trino` always
   * has a URL in compose, so config alone cannot distinguish "profile on"
   * from "never started". `false` means the `trino` profile is off or its
   * coordinator is unreachable; only then may the console warn.
   */
  compactionAvailable: boolean
  /**
   * `GOV-27`: `"row_filter"` when the API sent `stats.recordCount`,
   * `stats.totalBytes` and each snapshot's added, deleted and total records
   * as `null` because a row filter applies to the caller on this table.
   * Absent otherwise.
   */
  countsWithheld?: CountsWithheld
}

/** One row of `GET /api/lakehouse/compaction-status`'s `tables[]` (OPS-21). */
export type LakehouseCompactionTable = {
  namespace: string
  name: string
  /** Measured from manifests; only tables at/above the need count are listed. */
  smallFileCount: number
}

/**
 * `GET /api/lakehouse/compaction-status`'s body (OPS-21), mirroring
 * `routes::lakehouse::compaction_status_body` field for field. The backend
 * lists only Bronze tables whose measured count reaches
 * `needsCompactionFileCount`; unreadable ones are counted in
 * `unmeasuredTables`, never folded in as a zero.
 */
export type LakehouseCompactionStatus = {
  compactionAvailable: boolean
  smallFileThresholdBytes: number
  needsCompactionFileCount: number
  tables: LakehouseCompactionTable[]
  measuredTables: number
  unmeasuredTables: number
}

/**
 * One `bronze_meta.maintenance_run` row, mirroring
 * `routes/governance.rs::maintenance_run_row_json` exactly — every counter
 * is a `ClickHouse`-stringified number, not a JS number, matching what the
 * backend actually serializes.
 */
export type LakehouseMaintenanceRun = {
  tableName: string
  runAt: string
  dryRun: { deletedDataFiles: string; deletedManifestFiles: string }
  applied: { deletedDataFiles: string; deletedManifestFiles: string }
  skippedVerbs: string
}

/**
 * One `bronze_meta.maintenance_verb_run` row, mirroring
 * `routes/lakehouse.rs::maintenance_verb_run_row_json` exactly. `outcome`
 * is widened with `| string` since the job can record an outcome this
 * contract doesn't yet list — e.g. `"refused"` when `expire_snapshots` hits
 * the 7-day retention floor, which a caller must still be able to display
 * rather than have swallowed by a type mismatch.
 */
export type LakehouseVerbRun = {
  verb: string
  engine: string
  outcome: "applied" | "refused" | "skipped" | "failed" | string
  detail: string
  runAt: string
}

export type LakehouseMaintenance = {
  namespace: string
  tableName: string
  configured: boolean
  snapshotsToKeep: Measured
  orphanAgeHours: Measured
  /**
   * `false` when unconfigured — the maintenance job's real default behavior
   * skips compaction, not "unknown".
   */
  compactSmallFiles: boolean
  schedule: string | null
  lastRun: LakehouseMaintenanceRun | null
  /** Additive: newest recorded run of each verb, oldest-first is not implied. */
  lastVerbRuns: LakehouseVerbRun[]
}

/**
 * `POST /api/lakehouse/tables/{ns}/{table}/maintenance`'s body — camelCase
 * on the wire, matching `MaintenancePolicyBody` in
 * `routes/lakehouse.rs`. `snapshotsToKeep`/`orphanAgeHours` of `null` clear
 * that field to the maintenance job's default; setting either below 1 is
 * rejected both here (`validateMaintenancePolicyForm`) and by the route.
 */
export type MaintenancePolicyInput = {
  snapshotsToKeep: number | null
  orphanAgeHours: number | null
  compactSmallFiles: boolean
  schedule: string | null
}

/**
 * The route's POST response — the GET `LakehouseMaintenance` shape minus
 * `lastRun`/`lastVerbRuns`, which a save does not recompute (no
 * `ClickHouse` round trip happens on write; see `set_maintenance_policy`'s
 * doc comment).
 */
export type MaintenancePolicyResult = Omit<LakehouseMaintenance, "lastRun" | "lastVerbRuns">

/**
 * One `bucket_name`'s newest reading from `bronze_meta.capacity_snapshot`,
 * mirroring `routes/lakehouse.rs::capacity_body`'s `buckets[]` entries.
 * `bytes`/`objects` are plain numbers, not `Measured` — the backend's
 * `num_or_zero` already defaults an unparseable or missing column to `0`
 * before this ever reaches the wire, so there is no "not measured" state
 * left to represent here.
 */
export type LakehouseCapacityBucket = {
  name: string
  bytes: number
  objects: number
  measuredAt: string
}

/**
 * `GET /api/lakehouse/capacity`'s body, mirroring `capacity_body` exactly.
 * `growth7d` is `Measured` (not a plain `number`) because it really can be
 * absent by design: `null` whenever no reading falls within the ±12 hour
 * window around `latest - 7 days` (fewer than ~8 days of history, or a
 * missed daily run) — see `capacity_body`'s doc comment. Render it with
 * `fmtMeasured`, never `?? 0`.
 */
export type LakehouseCapacity = {
  buckets: LakehouseCapacityBucket[]
  clickhouse: { bytesOnDisk: number }
  growth7d: Measured
}

export interface LakehouseService {
  getCapacity(signal?: AbortSignal): Promise<LakehouseCapacity>
  listNamespaces(warehouse?: string, signal?: AbortSignal): Promise<LakehouseNamespace[]>
  listTables(
    namespace: string,
    warehouse?: string,
    signal?: AbortSignal
  ): Promise<LakehouseTableSummary[]>
  getTableDetail(namespace: string, table: string, signal?: AbortSignal): Promise<LakehouseTableDetail>
  getCompactionStatus(signal?: AbortSignal): Promise<LakehouseCompactionStatus>
  getMaintenance(namespace: string, table: string, signal?: AbortSignal): Promise<LakehouseMaintenance>
  setMaintenancePolicy(
    namespace: string,
    table: string,
    input: MaintenancePolicyInput,
    signal?: AbortSignal
  ): Promise<MaintenancePolicyResult>
}
