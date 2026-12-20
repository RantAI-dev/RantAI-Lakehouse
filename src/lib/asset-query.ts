import { isIcebergCandidate } from "@/lib/lakehouse-view"
import { pinSnapshot } from "./snapshot-picker"
import { tokenizeSql, type SqlToken } from "./sql-text"
import type { AssetDetail } from "@/services/contracts/assets"
import type { LakehouseTableDetail } from "@/services/contracts/lakehouse"
import type { QueryEngine } from "@/services/contracts/queries"

/**
 * Past this many columns the snippet falls back to `*`: a 40-line column
 * list is not something anyone copies to "just look at the data".
 */
const SNIPPET_MAX_COLUMNS = 12

/** The fields that decide where an asset is queried. */
type Target = Pick<AssetDetail, "layer" | "type" | "tableName" | "namespace" | "name" | "queryTarget">

/** A simple identifier needs no quoting; anything else (spaces, dashes) does. */
export function quoteIdent(part: string) {
  return /^[A-Za-z_][A-Za-z0-9_]*$/.test(part) ? part : `"${part.replace(/"/g, '""')}"`
}

/**
 * Every Iceberg candidate lives in this namespace: `dlt` writes Bronze with
 * `dataset_name="bronze"` (see the module comment in `catalog.rs`).
 */
export const BRONZE_NAMESPACE = "bronze"

/**
 * The Iceberg catalog names the two engines read (`QS-16`, `LH-UX-9-01`).
 * Trino addresses Iceberg tables through `iceberg.<schema>.<table>`;
 * ClickHouse exposes the same tables through its `DataLakeCatalog` database
 * (`icecat_api`, the default `ICEBERG_QUERY_DB`) as one backtick-quoted
 * identifier named `<schema>.<table>`.
 */
export const TRINO_ICEBERG_CATALOG = "iceberg"
export const CLICKHOUSE_ICEBERG_CATALOG = "icecat_api"

/**
 * A Bronze table's name in Trino: `iceberg.bronze.<table>`.
 *
 * A table name that is not a plain identifier comes out quoted
 * (`iceberg.bronze."order lines"`). Completion reads such a name only up to
 * the quote, so an alias on it does not resolve; plain names are the
 * supported case.
 */
export function trinoBronzeName(tableName: string): string {
  return `${TRINO_ICEBERG_CATALOG}.bronze.${quoteIdent(tableName)}`
}

/**
 * Where a starter query for this asset should run, and what to call it
 * there. The API's own `queryTarget` wins whenever it sent one — it knows
 * which table actually exists (an Iceberg-only dataset is read through
 * ClickHouse's `DataLakeCatalog` database). Without it: an Iceberg
 * candidate is addressed through Trino's `iceberg` catalog
 * (`iceberg.bronze.<table>`), and anything else keeps the `namespace.name`
 * form Query Studio's autocomplete offers, quoted where needed (double
 * quotes, which both ClickHouse and Trino accept).
 */
export function assetQueryTarget(a: Target): {
  engine: QueryEngine
  table: string
} {
  if (a.queryTarget) return a.queryTarget
  if (isIcebergCandidate(a) && a.tableName) {
    return { engine: "trino", table: trinoBronzeName(a.tableName) }
  }
  return { engine: "clickhouse", table: `${quoteIdent(a.namespace)}.${quoteIdent(a.name)}` }
}

/**
 * The table an asset's rows are read from when that is not the asset's
 * own: a Bronze dataset whose Bronze table cannot be read is shown through
 * its Silver model (`routes::catalog_source`). `null` when the page reads
 * the asset itself, or when the API named no table at all.
 */
export function assetStandInTable(a: Pick<AssetDetail, "queryTarget" | "tableKey">): string | null {
  const read = a.queryTarget?.policyTable
  return read && a.tableKey && read !== a.tableKey ? read : null
}

/**
 * The ClickHouse target for this asset: the name the API resolved when it
 * sent one — the table it proved the console can read, the ClickHouse
 * `DataLakeCatalog` name for a Bronze table, the Silver name for a stand-in
 * — else the `namespace.name` form Query Studio's autocomplete offers,
 * quoted where needed.
 *
 * It stands apart from `assetQueryTarget`, which answers Trino for an
 * Iceberg candidate: a catalog link may only name an Iceberg table the page
 * has seen (owner, 2026-11-08).
 */
function assetClickHouseTarget(a: Target): {
  engine: QueryEngine
  table: string
} {
  if (a.queryTarget) return a.queryTarget
  return { engine: "clickhouse", table: `${quoteIdent(a.namespace)}.${quoteIdent(a.name)}` }
}

/**
 * Where Query Studio opens this asset, and what to call it there.
 *
 * A Bronze table opens on a Trino tab with `iceberg.bronze.<table>` only
 * when its Iceberg table is proven to exist: `table` is the detail the page
 * loaded, and `null` while it loads, after it failed, and when the table is
 * not there at all. The registry's `tableName` says a Bronze table might
 * exist, not that it does — a Trino tab on a table that is not there
 * answers "table does not exist" (owner, 2026-11-08; #409 opened the link
 * for every candidate).
 *
 * Without that proof the link is the ClickHouse one: the name the API
 * resolved, else the `namespace.name` form. A Silver stand-in keeps the
 * API's ClickHouse name: Trino has no table of its own for it.
 */
export function assetStudioTarget(
  a: Target & Pick<AssetDetail, "tableKey">,
  table: LakehouseTableDetail | null
): {
  engine: QueryEngine
  table: string
} {
  if (isIcebergCandidate(a) && a.tableName && assetStandInTable(a) === null && table !== null) {
    return { engine: "trino", table: trinoBronzeName(a.tableName) }
  }
  return assetClickHouseTarget(a)
}

/**
 * `QS-16` (`LH-UX-9-01`): whether a Query Studio link's engine is still
 * waiting on the asset page's Iceberg read.
 *
 * A Bronze table without a Silver stand-in opens on Trino once its Iceberg
 * table is proven there. Until that read settles, `assetStudioTarget` can
 * only name the ClickHouse fallback, so offering that link would quietly open
 * the wrong engine; the page holds it and says it is still checking instead.
 */
export function assetStudioTargetPending(
  a: Target & Pick<AssetDetail, "tableKey">,
  table: LakehouseTableDetail | null,
  loading: boolean
): boolean {
  return (
    loading &&
    table === null &&
    isIcebergCandidate(a) &&
    Boolean(a.tableName) &&
    assetStandInTable(a) === null
  )
}

/**
 * What an asset with no readable table shows, in place of a starter query
 * and a link to Query Studio (owner, 2026-11-09). One sentence, one place:
 * the Studio's schema browser says the same about a Bronze table that is
 * not there.
 */
export const NO_READABLE_TABLE = "No readable table for this asset yet."

/**
 * Whether this asset has a table the console can read, and so may offer a
 * Query Studio link for it.
 *
 * The proof is one of two: the API named a table it resolved — a Silver
 * model standing in for a Bronze table the console cannot read comes with
 * one — or the Iceberg table is there, proven by the detail the page loaded
 * (owner, 2026-11-09; #437). Without either, the link would name a table
 * that does not exist.
 *
 * `loading` says the Iceberg read is still in flight. While it is, the
 * asset is given the benefit of the doubt, so the sentence shows only once
 * the load has finished with no table.
 */
export function assetHasReadableTable(
  a: Target,
  table: LakehouseTableDetail | null,
  loading: boolean
): boolean {
  // The API's own target: the table it resolved and can read, or the Silver
  // model that stands in for a Bronze table the console cannot read (the
  // stand-in is read out of that same target).
  if (a.queryTarget) return true
  // The Iceberg table, proven by the detail the page loaded.
  if (table !== null) return true
  // The read is still running: the sentence waits for it.
  return loading
}

/**
 * A starter `SELECT` for this asset, with explicit columns when there are
 * few. It reads the table the studio link opens, so it names the same one.
 */
export function assetStarterSql(
  a: Target & Pick<AssetDetail, "schema" | "tableKey">,
  table: LakehouseTableDetail | null
) {
  const cols =
    a.schema.length > 0 && a.schema.length <= SNIPPET_MAX_COLUMNS
      ? a.schema.map((c) => `  ${quoteIdent(c.name)}`).join(",\n")
      : "  *"
  return `SELECT\n${cols}\nFROM ${assetStudioTarget(a, table).table}\nLIMIT 100`
}

/** Query Studio, opened on this asset's starter query and the engine it needs. */
export function assetQueryStudioHref(
  a: Target & Pick<AssetDetail, "schema" | "tableKey">,
  table: LakehouseTableDetail | null
) {
  const params = new URLSearchParams({
    sql: assetStarterSql(a, table),
    engine: assetStudioTarget(a, table).engine,
  })
  return `/query-studio?${params.toString()}`
}

/**
 * Query Studio, opened on a Trino tab with the starter query pinned to one
 * Iceberg snapshot, the table as it was after that load. `null` when the
 * asset is not an Iceberg candidate, when its Iceberg table is not there
 * (a version of a table that does not exist is nothing), when its rows do
 * not open on Trino (a Silver stand-in has no snapshots to go back to), or
 * when the id is not the plain number Iceberg issues.
 *
 * `pinSnapshot` writes the pin, so the two callers of it cannot drift. The
 * pin is on the table's own reference, the one `FOR VERSION AS OF` belongs
 * to (`DATA-21` D5). Past this link the API reads that clause on Trino
 * (`DATA-21`), which is why it is no longer withheld as it was while
 * `DATA-16` F6 refused it.
 */
export function assetSnapshotQueryHref(
  a: Target & Pick<AssetDetail, "schema" | "tableKey">,
  snapshotId: string,
  table: LakehouseTableDetail | null
): string | null {
  if (!isIcebergCandidate(a)) return null
  const target = assetStudioTarget(a, table)
  if (target.engine !== "trino") return null
  const sql = pinSnapshot(assetStarterSql(a, table), "trino", snapshotId, target.table)
  if (sql === null) return null
  const params = new URLSearchParams({ sql, engine: target.engine })
  return `/query-studio?${params.toString()}`
}

/** A quoted identifier token's value (`"x"` or `` `x` ``); `null` for strings and words. */
function quotedIdentifier(token: SqlToken | undefined): string | null {
  if (!token || token.kind !== "quoted" || token.text.length < 2) return null
  const quote = token.text[0]
  if ((quote !== '"' && quote !== "`") || token.text[token.text.length - 1] !== quote) {
    return null
  }
  return token.text
    .slice(1, -1)
    .split(quote + quote)
    .join(quote)
    .replace(/\\(.)/g, "$1")
}

/** A word or quoted identifier token's value. */
function identifierValue(token: SqlToken | undefined): string | null {
  if (!token) return null
  if (token.kind === "word") return token.text
  return quotedIdentifier(token)
}

function isDot(token: SqlToken | undefined): boolean {
  return token?.kind === "punctuation" && token.text === "."
}

function isCatalog(token: SqlToken | undefined, catalog: string): boolean {
  const value = identifierValue(token)
  return value !== null && value.toLowerCase() === catalog
}

function clickHouseIcebergName(schema: string, table: string): string {
  const identifier = `${schema}.${table}`.replace(/`/g, "``")
  return `${CLICKHOUSE_ICEBERG_CATALOG}.\`${identifier}\``
}

/**
 * `QS-16` (`LH-UX-9-01`): rewrites a SQL statement's Iceberg table names to
 * the catalog syntax `targetEngine` has.
 *
 * Switching a tab's engine used to leave the old engine's catalog in the
 * SQL: Trino has no `icecat_api` catalog and ClickHouse has no `iceberg`
 * database, so the statement failed with only a reference. The rewrite is
 * token-based (not a raw replace), so comments and string literals are left
 * alone, and both the ClickHouse shorthand
 * ``icecat_api.`<schema>.<table>` `` and Trino's
 * `iceberg.<schema>.<table>` (quoted or not) come out in the target
 * engine's form. SQL already written for `targetEngine`, or with no Iceberg
 * catalog name, is returned unchanged.
 */
export function rewriteStarterSqlForEngine(
  sql: string,
  targetEngine: QueryEngine
): string {
  if (!sql) return sql
  const tokens = tokenizeSql(sql)
  const replacements: { from: number; to: number; text: string }[] = []

  let i = 0
  while (i < tokens.length) {
    // A catalog name after a dot is a later qualifier, not a table reference.
    if (i > 0 && isDot(tokens[i - 1])) {
      i += 1
      continue
    }
    if (targetEngine === "trino" && isCatalog(tokens[i], CLICKHOUSE_ICEBERG_CATALOG)) {
      // ClickHouse's DataLakeCatalog form: ``icecat_api.`bronze.orders` ``.
      const dotted = quotedIdentifier(tokens[i + 2])
      if (isDot(tokens[i + 1]) && dotted?.includes(".")) {
        const at = dotted.indexOf(".")
        const schema = dotted.slice(0, at)
        const table = dotted.slice(at + 1)
        if (schema && table) {
          replacements.push({
            from: tokens[i].from,
            to: tokens[i + 2].to,
            text: `${TRINO_ICEBERG_CATALOG}.${quoteIdent(schema)}.${quoteIdent(table)}`,
          })
          i += 3
          continue
        }
      }
      // A three-part ClickHouse name typed as `icecat_api.bronze.orders`.
      const schema = identifierValue(tokens[i + 2])
      const table = identifierValue(tokens[i + 4])
      if (
        isDot(tokens[i + 1]) &&
        schema &&
        !schema.includes(".") &&
        isDot(tokens[i + 3]) &&
        table &&
        !table.includes(".")
      ) {
        replacements.push({
          from: tokens[i].from,
          to: tokens[i + 4].to,
          text: `${TRINO_ICEBERG_CATALOG}.${quoteIdent(schema)}.${quoteIdent(table)}`,
        })
        i += 5
        continue
      }
    }
    if (targetEngine === "clickhouse" && isCatalog(tokens[i], TRINO_ICEBERG_CATALOG)) {
      // Trino's `iceberg.<schema>.<table>` -> ClickHouse's one-quoted-name form.
      const schema = identifierValue(tokens[i + 2])
      const table = identifierValue(tokens[i + 4])
      if (
        isDot(tokens[i + 1]) &&
        schema &&
        !schema.includes(".") &&
        isDot(tokens[i + 3]) &&
        table &&
        !table.includes(".")
      ) {
        replacements.push({
          from: tokens[i].from,
          to: tokens[i + 4].to,
          text: clickHouseIcebergName(schema, table),
        })
        i += 5
        continue
      }
    }
    i += 1
  }

  if (replacements.length === 0) return sql
  let out = ""
  let cursor = 0
  for (const replacement of replacements) {
    out += sql.slice(cursor, replacement.from) + replacement.text
    cursor = replacement.to
  }
  return out + sql.slice(cursor)
}
