import type {
  CheckStatus,
  Classification,
  DataLayer,
  EngineCategory,
  Health,
  StorageTier,
} from "@/lib/status"
import type { CountsWithheld, Measured } from "@/lib/measured"

export type AssetType =
  | "table"
  | "view"
  | "iceberg-table"
  | "vector-dataset"
  | "external-source"
  | "knowledge-source"

export const ASSET_TYPE_LABEL: Record<AssetType, string> = {
  table: "Table",
  view: "View",
  "iceberg-table": "Open table",
  "vector-dataset": "Vector dataset",
  "external-source": "External source",
  "knowledge-source": "Knowledge source",
}

export type Asset = {
  id: string
  name: string
  namespace: string
  type: AssetType
  layer: DataLayer
  tier: StorageTier
  classification: Classification
  owner: string
  domain: string
  description: string
  format: string
  engine: EngineCategory
  // Silver rows are not queried; WS1 task 1.9 — null rather than a literal 0.
  rows: Measured
  // WS1 task 1.9 — not measured until WS2 reads Iceberg manifests.
  sizeBytes: Measured
  /**
   * `GOV-27`: `"row_filter"` when the API left `rows` and `sizeBytes` out
   * (`null`) because a row filter applies to the caller on this table: a
   * count before the filter says how many rows are hidden. Absent otherwise.
   */
  countsWithheld?: CountsWithheld
  columnCount: number
  // WS1 task 1.9 — not measured until WS2 reads Iceberg snapshot timestamps.
  freshnessLagSeconds: Measured
  /**
   * The age, in seconds, beyond which this asset is late, and whose word
   * that is: `"sla"` for an authored freshness SLA (used as written),
   * `"frequency"` for the registry's refresh cadence (one and a half
   * intervals). Absent or `null` when nothing says how often the asset
   * should refresh — its age is then shown without a verdict.
   */
  freshnessTargetSeconds?: number | null
  freshnessTargetSource?: "sla" | "frequency" | null
  // WS1 task 1.9 — null in place of the empty-string placeholder for "unknown".
  lastUpdated: string | null
  health: Health
  /**
   * The signals `health` rests on, one line each ("Late: written 8d 3h
   * ago, expected within 36h 00m", "1 of 2 quality checks passed"). Empty
   * when nothing measures the asset and it is `unknown`.
   */
  healthReasons?: string[]
  /**
   * `"rule"` when a classification rule names the asset or one of its
   * columns; `"default"` when none does and `classification` is the
   * deployment's default level.
   */
  classificationSource?: "rule" | "default"
  residency: string
  /**
   * Recorded by people in the console (`asset_annotation`), not by the
   * registry: who looks after the data day to day, and free-form tags.
   * Absent when not set. A set annotation `owner`/`description` already
   * replaces the registry's in `owner`/`description` above.
   */
  steward?: string | null
  tags?: string[]
  /**
   * `DATA-12` part 2: governed tags, `key -> value`, each value one the key
   * allows (`/api/governance/tag-keys`). Beside `tags`, not instead of them.
   * Absent when the asset has none.
   */
  governedTags?: Record<string, string>
  /**
   * `DATA-12`: the mark a person with `governance:write` set. Absent when
   * the asset has none. `certificationNote` and `replacementAssetId` come
   * only with `"deprecated"`; `certifiedBy` is the display name of whoever
   * set it and `certifiedAt` an RFC 3339 time.
   */
  certification?: "certified" | "deprecated" | string
  certificationNote?: string
  replacementAssetId?: string
  /** The replacement's name; absent when it is no longer in the catalog. */
  replacementName?: string
  certifiedBy?: string
  certifiedAt?: string
  /**
   * Why a search returned this asset (`DATA-11`): present only on a result
   * of a search with a term, and absent when every word matched the name.
   * With several words it explains the first word, in typed order, that the
   * name does not (`DATA-11` review `SHOULD-FIX 8`).
   * `field` is `"table"`, `"namespace"`, `"tag"`, `"column"`, `"owner"`,
   * `"description"` or `"columnDescription"`; `value` is the tag, the
   * column, the table key or a piece of the description, and `""` for the
   * rest; `approximate` is true when the match forgave a typo. `"table"`
   * names the physical name a person types (QA `LH-DATA-11-05`,
   * `DATA-54`); an API build older than that sends `"id"` instead.
   * `"name"` is the one field outside that list (`DATA-32` D1): the server
   * reports it when the name forgave a typo and no other field explains the
   * hit, so `value` is `""` and `approximate` is true.
   */
  matchedOn?: { field: string; value: string; approximate: boolean }
  /**
   * The `<schema>.<table>` key the lineage graph, policies and quality rules
   * name this asset by. A Bronze list row carries `bronze.<table_name>` —
   * the registry's own table name beside the `id` slug — or `null` when the
   * registry records no table name (`GOV-7` D9, `bronze_catalog_row`). A
   * Silver or Gold list row carries none: its `id` already is its key, and
   * its builder emits no `tableKey` (`silver_catalog_row`,
   * `gold_catalog_row`). The detail body of every asset carries it
   * (`clickhouse_detail_body`, `bronze_detail_body`). Absent from an older
   * API build; fall back to `id` then.
   */
  tableKey?: string | null
}

/**
 * What `PUT /api/catalog/{id}/certification` takes (`DATA-12`): `status:
 * null` clears the mark; a note and a replacement are allowed only with
 * `"deprecated"`.
 */
export type AssetCertificationInput = {
  status: "certified" | "deprecated" | null
  note?: string
  replacementAssetId?: string
}

/** What `PUT /api/catalog/{id}/annotation` stores; `null` clears a field. */
export type AssetAnnotation = {
  owner: string | null
  steward: string | null
  tags: string[]
  description: string | null
  /**
   * `DATA-12` part 2. Left out of a save, it leaves the asset's governed tags
   * alone; sent, it replaces the whole set (`{}` clears it). The API checks
   * each value against its key and refuses with a sentence naming the key and
   * the allowed values. The detail's `annotation` carries the stored set.
   */
  governedTags?: Record<string, string>
}

export type AssetColumn = {
  name: string
  dataType: string
  description?: string
  masked?: boolean
  classification?: Classification
  /**
   * When the connector that loads this Bronze table found the column gone
   * from its source (`SRC-8`): the column and its old values are kept.
   * `null` for a column the source still has. Absent on tables that no
   * connector loads (Silver, Serving), which carry no such fact.
   */
  inactiveSince?: string | null
}

/**
 * What the query history says about an asset over `days` days (`DATA-15`).
 * Query text appears only without its literals (`frequentQueries`), because
 * SQL can carry a customer id or a name.
 */
export type AssetUsage = {
  days: number
  queries: number
  users: number
  avgLatencyMs: number
  /** How many history rows the figures were read from. */
  basedOn: number
  /** True when that read was full, so the oldest queries of the window are not in the figures. */
  truncated: boolean
  /** `name` is the person's display name, or "Unknown user" (`DATA-52`); the id is never sent. */
  frequentUsers: { name: string; queries: number }[]
  /** `sql` has every literal replaced by `?`; queries are grouped by that form. */
  frequentQueries: { sql: string; runs: number; lastAt: string }[]
  /** Queries left out of `frequentQueries` because they do not parse. */
  unparsed: number
  /** Other tables read in the same statement; `assetId` when the table is a catalog asset. */
  joinedTables: { table: string; assetId: string | null; queries: number }[]
  /** Counted only from statements that read this table alone. */
  columns: { name: string; queries: number }[]
  columnsNote: string
}

export type AssetDetail = Asset & {
  schema: AssetColumn[]
  /**
   * The first rows, as the caller may read them. A cell is a string as
   * stored, or `null` for a `NULL`: an empty text is `""`, never `null`
   * (`routes/catalog.rs::governed_sample`).
   */
  sample: Record<string, string | null>[]
  /**
   * Checks that name this asset: verdicts a quality job recorded
   * (`origin: "observed"`) and rules people authored (`"rule"`). `status`
   * and `lastRun` are `null` for a rule nobody has run — never a
   * placeholder verdict.
   */
  qualityChecks: {
    id: string
    name: string
    /** Authored rules: the table the rule names (`bronze.orders`). */
    asset?: string
    dimension: string
    status: CheckStatus | null
    lastRun: string | null
    threshold?: string
    severity?: string
    origin?: "observed" | "rule"
    /** What the latest run measured, e.g. "97.2% not null". */
    value?: string | null
    /** Authored rules: whether the threshold can be run, and how to write one that can. */
    evaluable?: boolean
    hint?: string | null
  }[]
  /**
   * Policies whose condition binds one of this asset's tables
   * (`routes::catalog_governance`). `roles` and `rowFilter` are sent only
   * to a caller with `policy:read`; `mask` also to a caller the policy
   * applies to, who sees those columns as `***` anyway.
   */
  policySummary: {
    id: string
    name: string
    effect: string
    kind?: string
    /** `ready` is enforced; `draft` is not. */
    status?: string
    /** The table the policy binds, e.g. `silver.orders`. */
    table?: string
    /** Enforced on the caller's own reads. */
    appliesToYou?: boolean
    roles?: string[]
    mask?: string[]
    rowFilter?: string | null
  }[]
  /**
   * Queries that read this asset in the last `days` (30) days, by anyone:
   * how many, by how many people, and the average latency of the completed
   * ones, and who runs them, what they run, what they join and which
   * columns they use. `null` only when the query history could not be
   * read — a table nobody queried is a measured zero.
   */
  usage: AssetUsage | null
  /**
   * The caller's own recent queries on this asset. Other people's query
   * text is never sent: SQL can carry literals.
   */
  recentQueries: {
    id: string
    sql: string
    /** The caller's display name, or "Unknown user" (`DATA-52`); the id is never sent. */
    user: string
    at: string
    status?: string
    /** The audit event recorded for the run, when there is one. */
    auditEventId?: string | null
  }[]
  /**
   * Saved queries and dashboards whose SQL reads this asset
   * (`kind`: `"saved query"`, `"dashboard"`), each only for a caller who
   * may open it. Pipelines come from the lineage graph instead.
   */
  dependents: { id: string; name: string; kind: string; detail?: string }[]
  changeHistory: { id: string; at: string; actor: string; summary: string }[]
  snapshots: { id: string; committedAt: string; operation: string; records: number }[]
  /**
   * The versions of the table's schema, newest first. Where they come from
   * depends on the kind of table:
   * - `silver.*`/`serving.*`: recorded by the console itself (ADR 0015,
   *   `routes/schema_versions.rs`), because `ClickHouse` keeps only the current
   *   columns. A version is added each time a look at the table finds its
   *   ordered columns changed, so `at` is when the console *saw* the table in
   *   that shape, not when it changed, and the first version is dated by the
   *   first look. `change` is a sentence ("Added email (String)"; "First
   *   recorded with 4 columns" for the first); `current` is true on the newest
   *   only. Empty until the first look has recorded one.
   * - a Bronze Iceberg table: always `[]`. Its own versions are in the
   *   catalog's table detail (`useIcebergTable`, `LakehouseTableDetail`).
   */
  schemaVersions: { version: number; at: string; change: string; current: boolean }[]
  upstream: { id: string; name: string }[]
  downstream: { id: string; name: string }[]
  /**
   * WS2 §4 — the registry's own `table_name` for a Bronze asset, used to
   * try loading Iceberg snapshots for it (see `isIcebergCandidate` in
   * `@/lib/lakehouse-view`). Optional because only Bronze assets emit it;
   * Silver and Gold asset details omit this field (catalog.rs:4221-4223).
   * Consumers must treat `undefined` exactly like `null`.
   */
  // PR #106 review R2 SHOULD-FIX 6: re-justified against current code (mock is deleted)
  tableName?: string | null
  /**
   * The asset's annotation exactly as stored — what the edit form holds —
   * or `null` when nobody has annotated it. Absent from an older API build.
   */
  annotation?: AssetAnnotation | null
  /**
   * What the registry itself says, before any annotation replaced it: what
   * clearing an annotated field falls back to.
   */
  registry?: { owner: string | null; description: string | null }
  /**
   * The classification rules in force for this asset — the asset's own
   * first, then one per classified column — each removable by its id. An
   * older rule a newer one overrode is not listed. Absent from an older
   * API build.
   */
  classificationRules?: { id: string; column?: string; classification: Classification }[]
  /**
   * How ClickHouse holds a Silver or Gold asset's table: its engine and
   * keys, and what its active parts add up to. A field is `null` when it
   * could not be read or, for a key, when the table has none. Absent on a
   * Bronze asset, whose Iceberg table says this itself (`useIcebergTable`),
   * and from an older API build.
   */
  storage?: {
    /** `<database>.<table>`, as ClickHouse names it. */
    table: string
    engine: string | null
    partitionKey: string | null
    sortingKey: string | null
    parts: Measured
    partitions: Measured
    bytesOnDisk: Measured
    uncompressedBytes: Measured
    /** Every column of the table, system columns included. */
    tableColumns: number
  }
  /**
   * `true` when the API admitted the caller by a `query:read` grant made
   * from this table rather than by `catalog:read` (`GOV-11`, `DEC-20`;
   * review round 1 R2). The body then holds the table's own facts only:
   * `upstream`, `downstream`, `dependents` and the usage lists
   * (`joinedTables`, `frequentUsers`, `frequentQueries`) are empty because
   * they are withheld, not because nothing exists, and a deprecation's
   * `replacementAssetId`/`replacementName` are absent. The server decides
   * this from how the caller was admitted; the console must not infer it
   * from a permission. Absent for a `catalog:read` caller, and from an
   * older API build, which sent the whole body.
   */
  shownWithTableGrant?: boolean
  /**
   * `true` when `sample` is empty because the caller lacks `query:read`
   * (the API withholds rows from `catalog:read`-only callers), not
   * because the asset has none. Absent from older API builds.
   */
  sampleRestricted?: boolean
  /**
   * What to query this asset as in Query Studio, resolved by the API
   * (`routes::catalog_source`): e.g. an Iceberg-only Bronze dataset is
   * `icecat_api.\`bronze.orders\`` on ClickHouse. Absent when nothing
   * readable backs the asset, or from an older API build.
   */
  queryTarget?: {
    engine: "clickhouse" | "trino"
    table: string
    /** The table name a policy binds to to govern reads of `table`. */
    policyTable?: string
  }
  /**
   * Registry facts the detail route passes through from
   * `bronze_meta.dataset_sync` (`catalog.rs`): how often the dataset is
   * refreshed, its unit, and the publisher's own classification. Each may
   * be an empty string; absent on assets that did not come from the sync.
   */
  _meta?: { frekuensi?: string; satuan?: string; klasifikasi?: string }
}

/**
 * One column of `GET /api/catalog/{id}/profile`
 * (`routes::catalog_profile`). Computed through the same policy rewrite as
 * Query Studio, so a masked column is profiled in its masked form.
 * `profiled: false` marks a column whose type (arrays, maps, …) or name
 * the profile does not aggregate; every stat is then absent.
 */
export type ColumnProfile = {
  name: string
  dataType: string
  profiled: boolean
  nullCount?: number | null
  /** 0–1 over `rowsProfiled`; `null` when no rows were read. */
  nullFraction?: number | null
  /** Approximate (`uniq`). */
  distinctCount?: number | null
  /** Numbers and dates only; free text gets none. */
  min?: string | null
  max?: string | null
  /** Most frequent values, only where the count is exact. */
  topValues?: { value: string; count: number }[]
}

/**
 * `supported: false` is an answer, not an error: e.g. an Iceberg-only
 * Bronze dataset has no ClickHouse table to profile, and `reason` says so.
 */
export type AssetProfile =
  | { supported: false; reason: string }
  | {
      supported: true
      /** The policy key of the table actually read (`silver.orders`, `bronze.orders`). */
      source: string
      /** Whether that table is a ClickHouse table or an Iceberg one read through ClickHouse. */
      sourceKind?: "clickhouse" | "iceberg"
      rowsProfiled: number
      rowLimit: number
      /** The row cap was reached — the table may hold more. */
      sampled: boolean
      /** The column cap was reached — some columns were left out. */
      columnsCapped: boolean
      columns: ColumnProfile[]
    }

export type AssetFilter = {
  search?: string
  /**
   * At most how many assets the server returns (`DATA-41` D3).
   *
   * The server ranks every match and returns the first `limit` of them,
   * and says how many matched in all. The command palette shows eight
   * results, so it asks for eight instead of being sent the whole
   * catalog to throw all but eight away.
   */
  limit?: number
  tier?: StorageTier | "all"
  layer?: DataLayer | "all"
  type?: AssetType | "all"
  classification?: Classification | "all"
}

export type CatalogNamespace = {
  id: string
  name: string
  description: string
  assetCount: number
  owner: string
  residency: string
  sourceEngine: string
}

import type { Pagination, PaginationQuery } from "./pagination"

/** `POST /api/catalog/{id}/access-request`'s body (WS7 item E2). */
export type RequestAccessInput = {
  permission: string
  reason: string
}

/**
 * Mirrors `lakehouse_store::agents::AccessGrant` — what an APPROVED
 * access request actually grants: one permission token, bounded by an
 * expiry.
 */
export type AccessGrant = {
  id: string
  approvalId: string
  userId: string
  permission: string
  grantedAt: string
  expiresAt: string
}

/**
 * `POST /api/catalog/access-requests/{id}/decide`'s response (WS7 item
 * E3). `grant` is present only for `status === "approved"` — a rejection
 * grants nothing (`lakehouse_store::agents::decide_access_request`
 * returns `Ok(None)` for `Decision::Rejected`).
 */
export type DecideAccessRequestResult = {
  status: "approved" | "rejected"
  grant?: AccessGrant
}

/**
 * One grant in force that was made from an asset's page
 * (`GET /api/catalog/{id}/grants`, `DATA-15`): a direct one, or that of an
 * approved access request for this asset. The permission is global — the
 * grant says only where it was made.
 */
export type AssetGrant = {
  id: string
  user: string
  userEmail: string
  permission: string
  grantedAt: string
  expiresAt: string
  via: "request" | "direct" | string
  /** Who granted it; `null` when that person was deleted or is not recorded. */
  grantedBy: string | null
}

/** `POST /api/catalog/{id}/grants`'s body (`DATA-15`). */
export type GrantAccessInput = {
  email: string
  permission: string
}

/**
 * `GET /api/catalog/{id}/restore` (`DATA-15`): whether a dropped Iceberg
 * table can be brought back. `supported: false` where restore does not
 * apply (a `ClickHouse` table) or is not configured on the install;
 * otherwise `restorable`, with the drop and expiry dates when a dropped copy
 * is kept, and the `reason` when there is nothing to restore.
 */
export type AssetRestoreStatus =
  | { supported: false; reason: string }
  | {
      supported?: undefined
      restorable: boolean
      reason?: string
      droppedAt?: string
      expiresAt?: string
    }

/**
 * `GET /api/catalog/{id}/drop` (`DATA-55`, QA `LH-DATA-15-06`, `TC-1731`):
 * whether this table may be dropped
 * from its page, and, only when asked for, how many rows it holds.
 *
 * `rowCount` is absent when the count was not asked for (`withRowCount`) and
 * `null` when the rows could not be counted — never 0 for "unknown", because 0
 * is a real answer for an empty table.
 */
export type AssetDropStatus =
  | { supported: false; reason: string }
  | { supported?: undefined; droppable: false; reason: string }
  | { supported?: undefined; droppable: true; table: string; keptDays: number; rowCount?: number | null }

/**
 * `POST /api/catalog/{id}/drop` (`DATA-55`, QA `LH-DATA-15-06`, `TC-1731`):
 * what was dropped and until when.
 */
export type AssetDropResult = {
  table: string
  rowCount: number | null
  droppedAt: string
  expiresAt: string
}

/**
 * One row of `GET /api/catalog/dropped/tables` (`DATA-55` D13, QA
 * `LH-DATA-15-06`, `TC-1731`): a table the
 * caller's tenant dropped from the console, while it can still be restored.
 * `rowCount` is `null` when the rows could not be counted.
 */
export type DroppedTableEntry = {
  assetId: string
  table: string
  droppedBy: string
  rowCount: number | null
  droppedAt: string
  expiresAt: string
}

/**
 * A catalog search's answer: the best matches and how many matched in all
 * (`DATA-41` D3, `DATA-54`). The palette shows a few of them and says how
 * many more there are.
 */
export type AssetSearchResult = { assets: Asset[]; total: number }

export type BronzeListingStatus = "complete" | "partial" | string

/**
 * Full response of `GET /api/catalog`: assets, namespaces, optional search
 * total, and `bronzeListing` (`"partial"` when `Lakekeeper` was unreachable
 * and the server fell back to `bronze_meta` registry rows, `DATA-67`).
 */
export type CatalogListing = {
  assets: Asset[]
  namespaces: CatalogNamespace[]
  total?: number
  bronzeListing?: BronzeListingStatus
}

export interface AssetService {
  /**
   * Loads the full catalog response including `bronzeListing` so callers
   * (such as the Roles table-access picker) can surface degraded Bronze
   * inventory honestly (`DATA-67`).
   */
  listCatalog(signal?: AbortSignal): Promise<CatalogListing>
  listAssets(filter: AssetFilter, signal?: AbortSignal): Promise<Asset[]>
  /**
   * The best matches for `term` and how many matched in all (`DATA-41` D3).
   *
   * `limit` is how many assets to return; the server ranks every match and
   * counts them, so a caller that shows eight still knows there are more.
   */
  searchAssets(term: string, limit: number, signal?: AbortSignal): Promise<AssetSearchResult>
  /**
   * One page of assets, with search/filter/sort/grouping applied on the
   * server (`GET /api/catalog/query`).
   *
   * Coexists with [`listAssets`] rather than replacing it: that method
   * returns the whole catalog and several screens still want exactly
   * that. This one backs the Advanced Data Table, where the query state
   * is richer than `AssetFilter` can express (multi-column sort, 14
   * filter operators, and/or joins) and the result set is paged.
   */
  listAssetsPage(
    query: PaginationQuery,
    signal?: AbortSignal
  ): Promise<Pagination<Asset>>
  getAsset(id: string, signal?: AbortSignal): Promise<AssetDetail>
  /**
   * `GET /api/catalog/{id}/profile` — per-column stats. Needs `query:read`,
   * since the stats are read from the data itself.
   */
  // PR #106 review R2 SHOULD-FIX 6: required method on AssetService
  getAssetProfile(id: string, signal?: AbortSignal): Promise<AssetProfile>
  /**
   * `GET /api/catalog/{id}/sample?limit=N` — more sample rows than the
   * detail body's five (the API caps the limit), masked and row-filtered
   * like any query the caller runs. Needs `query:read`.
   */
  // PR #106 review R2 SHOULD-FIX 6: required method on AssetService
  getAssetSample(
    id: string,
    limit: number,
    signal?: AbortSignal
  ): Promise<Record<string, string | null>[]>
  /**
   * `PUT /api/catalog/{id}/annotation` — replace the asset's annotation
   * (needs `catalog:write`).
   */
  // PR #106 review R2 SHOULD-FIX 6: required method on AssetService
  updateAnnotation(id: string, input: AssetAnnotation, signal?: AbortSignal): Promise<void>
  /**
   * `PUT /api/catalog/{id}/certification` — set, change or clear the
   * certified / deprecated mark (needs `governance:write`, not the
   * `catalog:write` of the details).
   */
  // PR #106 review R1 SHOULD-FIX repo 2 / D3: required method
  setCertification(
    id: string,
    input: AssetCertificationInput,
    signal?: AbortSignal
  ): Promise<void>
  listNamespaces(signal?: AbortSignal): Promise<CatalogNamespace[]>
  /**
   * `POST /api/catalog/{id}/access-request` — ask for a permission not
   * already held on this catalog entry. `400`s server-side
   * (`routes::catalog::access_request`) if the caller already holds
   * `input.permission`, so the caller must only ever offer permissions
   * `hasPermission` has already excluded (see `requestableAccessPermissions`
   * in `@/lib/access-requests`).
   */
  // PR #106 review R2 SHOULD-FIX 6: required method on AssetService
  requestAccess(
    catalogId: string,
    input: RequestAccessInput,
    signal?: AbortSignal
  ): Promise<void>
  /**
   * `POST /api/catalog/access-requests/{id}/decide` — a DEDICATED route
   * (N1 of the WS7 plan review): never reuses `agentService.decideApproval`,
   * which only ever decides a `kind = "tool_call"` approval. Refuses with
   * `403` (surfaced as a `ServiceError` with code `"permission_denied"`)
   * when the deciding principal is the same person who requested this
   * access (`routes::catalog::decide_access_request`, WS7 item E3).
   */
  // PR #106 review R2 SHOULD-FIX 6: required method on AssetService
  decideAccessRequest(
    approvalId: string,
    decision: "approved" | "rejected",
    comment: string | undefined,
    signal?: AbortSignal
  ): Promise<DecideAccessRequestResult>
  // PR #106 review R1 SHOULD-FIX repo 2 / D3: required methods (DATA-15)
  /**
   * `GET /api/catalog/{id}/grants` — the grants in force made from this
   * asset. Needs `access:approve`.
   */
  listGrants(id: string, signal?: AbortSignal): Promise<AssetGrant[]>
  /**
   * `POST /api/catalog/{id}/grants` — give a user a permission for 30 days.
   * Refused (as a `ServiceError` carrying the server's sentence) for an
   * unknown e-mail, for oneself, and for a permission the user already holds.
   */
  grantAccess(id: string, input: GrantAccessInput, signal?: AbortSignal): Promise<void>
  /**
   * `GET /api/catalog/{id}/restore` — whether the asset's dropped table can
   * be restored.
   */
  getRestoreStatus(id: string, signal?: AbortSignal): Promise<AssetRestoreStatus>
  /**
   * `POST /api/catalog/{id}/restore` — undrop the table (needs
   * `governance:write`). Refused with the server's sentence when a table of
   * that name exists again (409), nothing is kept (404) or the window has
   * passed (410).
   */
  restoreTable(id: string, signal?: AbortSignal): Promise<void>
  /**
   * `GET /api/catalog/{id}/drop` — whether this table may be dropped from its
   * page (`DATA-55`). The row count is a scan of the whole table, so it is
   * only asked for (`withRowCount`) when the confirmation dialog opens.
   */
  getDropStatus(
    id: string,
    options?: { withRowCount?: boolean },
    signal?: AbortSignal
  ): Promise<AssetDropStatus>
  /**
   * `POST /api/catalog/{id}/drop` — drop a table a file upload made, keeping it
   * restorable for 7 days (`DATA-55`, `governance:write`). Refused with the
   * server's sentence when the table is not an upload's, is already dropped, a
   * load is running into it, or the install cannot keep it.
   */
  dropTable(id: string, signal?: AbortSignal): Promise<AssetDropResult>
  /** `GET /api/catalog/dropped/tables` — the caller's tenants' restorable drops (`DATA-55`). */
  listDroppedTables(signal?: AbortSignal): Promise<DroppedTableEntry[]>
  /** `DELETE /api/catalog/{id}/grants/{grantId}` — end a grant made from this asset. */
  revokeGrant(id: string, grantId: string, signal?: AbortSignal): Promise<void>
}
