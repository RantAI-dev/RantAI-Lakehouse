"use client"

import * as React from "react"
import Link from "next/link"
import { MetadataList } from "@/components/patterns/metadata-list"
import { EmptyState, ErrorState } from "@/components/patterns/page-states"
import { SectionCard } from "@/components/patterns/section-card"
import { Pill } from "@/components/patterns/status-badge"
import { WithheldCount } from "@/components/patterns/withheld-count"
import { Button } from "@/components/ui/button"
import { Skeleton } from "@/components/ui/skeleton"
import { useService, type ServiceState } from "@/hooks/use-service"
import { BRONZE_NAMESPACE } from "@/lib/asset-query"
import { formatBytes, formatDateTime, formatNumber, formatRelativeTime } from "@/lib/format"
import {
  isIcebergCandidate,
  lakehouseTableHref,
  msToIso,
  snapshotRelativeTime,
} from "@/lib/lakehouse-view"
import { COUNTS_WITHHELD_HINT, fmtMeasured } from "@/lib/measured"
import { cn } from "@/lib/utils"
import { lakehouseService } from "@/services"
import type { AssetDetail } from "@/services/contracts/assets"
import type {
  LakehouseMaintenance,
  LakehouseSnapshot,
  LakehouseTableDetail,
} from "@/services/contracts/lakehouse"

/**
 * The asset's Iceberg table, loaded once for every tab that shows a part
 * of it (Storage on the overview, Snapshots under Activity). `data` is
 * `null` when the asset is not an Iceberg candidate at all; a candidate
 * whose table does not exist fails with `not_found`.
 */
export type IcebergTableState = ServiceState<LakehouseTableDetail | null> & {
  reload: () => void
}

export function useIcebergTable(asset: AssetDetail): IcebergTableState {
  const tableName = isIcebergCandidate(asset) && asset.tableName ? asset.tableName : null
  return useService(
    (s) =>
      tableName === null
        ? Promise.resolve(null)
        : lakehouseService.getTableDetail(BRONZE_NAMESPACE, tableName, s),
    [tableName]
  )
}

/** The loaded table, or `null` while loading, on failure, or when there is none. */
export function icebergTableOf(state: IcebergTableState): LakehouseTableDetail | null {
  return state.status === "success" ? state.data : null
}

/** `day(_ingested_at)` — how Iceberg itself writes a partition field. */
function partitionLabel(detail: LakehouseTableDetail) {
  return detail.partitionSpec.map((p) => {
    const source = detail.schema.find((f) => f.id === p.sourceId)?.name ?? `#${p.sourceId}`
    return p.transform === "identity" ? source : `${p.transform}(${source})`
  })
}

function maintenanceLabel(m: LakehouseMaintenance) {
  if (!m.configured) return "Not configured"
  return m.schedule ? `Scheduled · ${m.schedule}` : "Configured, no schedule"
}

/**
 * Row count after each snapshot, oldest first. A snapshot whose summary
 * did not report `totalRecords` is left out rather than drawn as zero.
 */
function volumePoints(snapshots: LakehouseSnapshot[]) {
  return [...snapshots]
    .sort((a, b) => a.timestampMs - b.timestampMs)
    .flatMap((s) =>
      s.summary.totalRecords === null
        ? []
        : [{ id: s.id, t: s.timestampMs, rows: s.summary.totalRecords, op: s.operation }]
    )
}

type VolumePoint = ReturnType<typeof volumePoints>[number]

const CHART_W = 600
const CHART_H = 96

/**
 * Row count across snapshots: one series, so no legend — the card title
 * names it. The y-axis starts at zero because this is a magnitude, and a
 * cropped axis would turn a 1% append into a cliff. The Snapshots card
 * under Activity is this chart's table view.
 */
function VolumeTrend({ points }: { points: VolumePoint[] }) {
  const [hover, setHover] = React.useState<number | null>(null)
  const max = Math.max(...points.map((p) => p.rows), 1)
  const t0 = points[0].t
  const span = Math.max(points[points.length - 1].t - t0, 1)
  // Fractions of the plot, so HTML overlays line up with the stretched SVG.
  const fx = (p: VolumePoint) => (points.length === 1 ? 0.5 : (p.t - t0) / span)
  const fy = (p: VolumePoint) => 1 - p.rows / max
  const path = points
    .map((p, i) => `${i === 0 ? "M" : "L"}${fx(p) * CHART_W},${fy(p) * CHART_H}`)
    .join(" ")
  const active = hover === null ? null : points[hover]
  const last = points[points.length - 1]

  return (
    <div>
      <div className="mb-2 flex items-baseline gap-2">
        <span className="text-2xl font-semibold tabular-nums">{formatNumber(last.rows)}</span>
        <span className="text-xs text-muted-foreground">rows now</span>
      </div>
      <div
        className="relative text-primary"
        style={{ height: CHART_H }}
        onMouseLeave={() => setHover(null)}
      >
        <svg
          viewBox={`0 0 ${CHART_W} ${CHART_H}`}
          preserveAspectRatio="none"
          className="absolute inset-0 size-full overflow-visible"
          aria-hidden
        >
          <line
            x1={0}
            x2={CHART_W}
            y1={CHART_H}
            y2={CHART_H}
            className="stroke-border"
            vectorEffect="non-scaling-stroke"
          />
          {points.length > 1 ? (
            <path
              d={path}
              fill="none"
              stroke="currentColor"
              strokeWidth={2}
              strokeLinejoin="round"
              strokeLinecap="round"
              vectorEffect="non-scaling-stroke"
            />
          ) : null}
        </svg>
        {/* Markers in HTML so they stay round on the stretched plot. */}
        {points.map((p, i) => (
          <span
            key={p.id}
            className={cn(
              "pointer-events-none absolute size-2 -translate-x-1/2 -translate-y-1/2 rounded-full bg-current ring-2 ring-card",
              hover === i && "size-2.5"
            )}
            style={{ left: `${fx(p) * 100}%`, top: `${fy(p) * 100}%` }}
          />
        ))}
        {active ? (
          <>
            <span
              className="pointer-events-none absolute inset-y-0 w-px bg-border"
              style={{ left: `${fx(active) * 100}%` }}
            />
            <div
              className={cn(
                "pointer-events-none absolute -top-2 z-10 -translate-y-full whitespace-nowrap rounded-md border border-border bg-popover px-2 py-1 text-xs text-popover-foreground shadow-sm",
                fx(active) > 0.7 ? "-translate-x-full" : fx(active) < 0.3 ? "" : "-translate-x-1/2"
              )}
              style={{ left: `${fx(active) * 100}%` }}
            >
              <div className="font-medium tabular-nums">{formatNumber(active.rows)} rows</div>
              <div className="text-muted-foreground">
                {active.op} · {formatDateTime(msToIso(active.t))}
              </div>
            </div>
          </>
        ) : null}
        {/* Hit bands: each point owns the horizontal slice nearest to it. */}
        <div className="absolute inset-0 flex">
          {points.map((p, i) => (
            <div
              key={p.id}
              className="h-full flex-1"
              onMouseEnter={() => setHover(i)}
              aria-label={`${formatNumber(p.rows)} rows, ${formatDateTime(msToIso(p.t))}`}
            />
          ))}
        </div>
      </div>
      {points.length === 1 ? (
        <p className="mt-2 text-xs text-muted-foreground">
          One snapshot so far — the trend appears after the next load.
        </p>
      ) : null}
    </div>
  )
}

/** Placeholder shaped like the loaded cards, so loading never reads as "empty". */
function StorageSkeleton() {
  return (
    <div className="grid gap-2 lg:grid-cols-2" role="status" aria-label="Loading table metadata">
      {[0, 1].map((card) => (
        <SectionCard key={card} size="sm" title={card === 0 ? "Storage" : "Row count over snapshots"}>
          <div className="flex flex-col gap-2.5 py-1">
            <Skeleton className="h-4 w-2/3" />
            <Skeleton className="h-4 w-1/2" />
            <Skeleton className="h-4 w-3/5" />
          </div>
        </SectionCard>
      ))}
    </div>
  )
}

/**
 * Physical side of an Iceberg-backed asset: files, bytes, partitioning,
 * maintenance, and row count over snapshots. The table itself comes in as
 * `detail`, shared with the Snapshots card; maintenance is loaded here, as
 * only this card shows it.
 */
export function AssetStorage({
  tableName,
  detail,
}: {
  tableName: string
  detail: IcebergTableState
}) {
  // Maintenance is a nicety here: its failure hides one row, not the card.
  const maintenance = useService(
    (s) => lakehouseService.getMaintenance(BRONZE_NAMESPACE, tableName, s),
    [tableName]
  )

  const openTable = (
    <Button
      size="sm"
      variant="ghost"
      render={<Link href={lakehouseTableHref(BRONZE_NAMESPACE, tableName)} />}
    >
      Open table
    </Button>
  )

  if (detail.status === "loading") return <StorageSkeleton />
  if (detail.status === "error") {
    // A missing table is expected for a candidate the catalog guessed at.
    if (detail.error.code === "not_found") return null
    return (
      <SectionCard size="sm" title="Storage">
        <ErrorState error={detail.error} onRetry={detail.reload} />
      </SectionCard>
    )
  }
  if (detail.data === null) return null

  const d = detail.data
  const { fileCount, totalBytes } = d.stats
  const avgFile =
    fileCount !== null && totalBytes !== null && fileCount > 0 ? totalBytes / fileCount : null
  const partitions = partitionLabel(d)
  const withheld = d.countsWithheld === "row_filter"
  const points = volumePoints(d.snapshots)
  const latest = d.snapshots.reduce<LakehouseSnapshot | null>(
    (acc, s) => (acc === null || s.timestampMs > acc.timestampMs ? s : acc),
    null
  )

  return (
    <div className="grid gap-2 lg:grid-cols-2">
      <SectionCard
        size="sm"
        title="Storage"
        description={`Iceberg table ${BRONZE_NAMESPACE}.${tableName}`}
        action={openTable}
      >
        <MetadataList
          density="compact"
          columns={2}
          items={[
            {
              label: "Size",
              // GOV-27: withheld from a caller behind a row filter.
              value: withheld ? <WithheldCount /> : fmtMeasured(totalBytes, formatBytes),
            },
            { label: "Data files", value: fmtMeasured(fileCount, formatNumber) },
            { label: "Avg file size", value: withheld ? <WithheldCount /> : fmtMeasured(avgFile, formatBytes) },
            { label: "Snapshots", value: formatNumber(d.stats.snapshotCount) },
            {
              label: "Last load",
              value: latest ? snapshotRelativeTime(latest.timestampMs) : "—",
            },
            { label: "Table columns", value: formatNumber(d.schema.length) },
            {
              label: "Partitioned by",
              value:
                partitions.length === 0 ? (
                  "Unpartitioned"
                ) : (
                  <span className="flex flex-wrap gap-1">
                    {partitions.map((p) => (
                      <Pill key={p} tone="neutral" className="font-mono">
                        {p}
                      </Pill>
                    ))}
                  </span>
                ),
            },
            {
              label: "Maintenance",
              value:
                maintenance.status === "success"
                  ? maintenanceLabel(maintenance.data)
                  : maintenance.status === "loading"
                    ? "…"
                    : "—",
            },
          ]}
        />
      </SectionCard>

      <SectionCard size="sm" title="Row count over snapshots">
        {points.length === 0 ? (
          <EmptyState
            title={withheld ? COUNTS_WITHHELD_HINT : "No snapshot reported a row count"}
            className="py-4"
          />
        ) : (
          <VolumeTrend points={points} />
        )}
      </SectionCard>
    </div>
  )
}

/** What an engine does that someone reading the table should know. */
function engineNote(engine: string | null): string | null {
  if (engine?.includes("ReplacingMergeTree")) {
    return "Rows that share a sorting key are collapsed into the newest one when parts merge, so a query can still see duplicates until then."
  }
  return null
}

/** A key expression as ClickHouse writes it, or what its absence means. */
function keyValue(key: string | null, none: string, read: boolean) {
  if (!read) return "—"
  if (key === null) return none
  return (
    <Pill tone="neutral" className="font-mono">
      {key}
    </Pill>
  )
}

/**
 * Physical side of a Silver or Gold asset: the ClickHouse table behind it.
 * The counterpart of {@link AssetStorage}, from what the asset itself
 * carries — a ClickHouse table is rewritten in place, so there is no
 * history of snapshots to chart beside it.
 */
export function ClickHouseStorage({ asset: a }: { asset: AssetDetail }) {
  const s = a.storage
  if (!s) return null
  if (s.engine === "View") {
    return (
      <SectionCard size="sm" title="Storage" description={`ClickHouse view ${s.table}`}>
        <p className="text-sm text-muted-foreground">
          A view stores no rows of its own. Each query reads them from the tables the view is
          defined over.
        </p>
      </SectionCard>
    )
  }
  // The engine and the keys come from one read: without it, a missing key
  // is unknown, not "none".
  const read = s.engine !== null
  const note = engineNote(s.engine)
  const partitioned = s.partitionKey !== null && s.partitions !== null && s.partitions > 0

  return (
    <SectionCard size="sm" title="Storage" description={`ClickHouse table ${s.table}`}>
      <MetadataList
        density="compact"
        columns={4}
        items={[
          { label: "Size on disk", value: fmtMeasured(s.bytesOnDisk, formatBytes) },
          { label: "Uncompressed", value: fmtMeasured(s.uncompressedBytes, formatBytes) },
          { label: "Parts", value: fmtMeasured(s.parts, formatNumber) },
          {
            label: "Last write",
            value: a.lastUpdated === null ? "—" : formatRelativeTime(a.lastUpdated),
          },
          { label: "Engine", value: s.engine ?? "—" },
          { label: "Table columns", value: formatNumber(s.tableColumns) },
          { label: "Partitioned by", value: keyValue(s.partitionKey, "Unpartitioned", read) },
          { label: "Sorted by", value: keyValue(s.sortingKey, "Unsorted", read) },
          ...(partitioned
            ? [{ label: "Partitions", value: formatNumber(s.partitions ?? 0) }]
            : []),
        ]}
      />
      {note ? <p className="mt-3 text-xs text-muted-foreground">{note}</p> : null}
    </SectionCard>
  )
}
