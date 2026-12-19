"use client";

import { ArrowDown, ArrowUp, Minus } from "lucide-react";
import { readKpi, signedAmount, signedPercent, sparklinePoints, type KpiReading } from "@/lib/kpi-compare";
import { bucketLabel, isGrain } from "@/lib/time-grain";
import type { TableDefFields } from "@/lib/table-types";
import { cn } from "@/lib/utils";
import { decimalsFor } from "@/lib/chart-axis";
import type { StyleFields } from "@/lib/chart-style";
import { formatValue } from "@/lib/value-format";
import { compactKpiText } from "@/lib/kpi-fit";
import { KpiValue, OverflowText } from "./fit-text";
import { conditionalCss } from "./table-cell";
import { useReporting } from "./reporting-context";
import type { Rows } from "./tile-dialogs";

const TONE: Record<KpiReading["tone"], string> = {
  good: "text-emerald-600 dark:text-emerald-400",
  bad: "text-red-600 dark:text-red-400",
  flat: "text-muted-foreground",
};

/**
 * A KPI with a comparison (`BI-16` part A): the number, how it differs from
 * the previous period or from a goal, as an amount and a percent coloured for
 * better or worse, and a trend line over the periods the server returned.
 * Colour is never the only cue: the arrow and the sign say the same.
 */
export function KpiCard({ def, cell, caption }: { readonly def: TableDefFields & StyleFields; readonly cell: Rows; readonly caption?: string }) {
  const r = readKpi(cell.rows, def.compare, def.goodDirection, typeof cell.grain === "string" ? cell.grain : undefined);
  // R4: one convention for the value and its change, the charts' (`decimalsFor`).
  const { numberLocale } = useReporting();
  const paint = r.value === null ? undefined : conditionalCss(def.conditional, null, r.value);
  const dec = decimalsFor([r.value ?? 0, r.reference ?? 0, r.delta ?? 0, ...r.series]);
  const grain = isGrain(cell.grain) ? cell.grain : null;
  const label = (bucket: unknown) => (grain && bucket !== undefined ? bucketLabel(grain, bucket) : "");
  // `BI-84` (QA `LH-BI-2-03`): an incomplete current period says so beside its label.
  const periodLabel = (bucket: unknown) => {
    const text = label(bucket);
    return r.partial ? (text ? `${text} · partial` : "Partial period") : text;
  };
  const Arrow = r.delta === null || r.delta === 0 ? Minus : r.delta > 0 ? ArrowUp : ArrowDown;
  return (
    // Owner QA 2026-11-15: one column as wide as the tile (`minmax(0,1fr)`), so every line is held to
    // the tile's width: the number fits it (`KpiValue`), the caption stops at two lines.
    <div className="grid h-full grid-cols-[minmax(0,1fr)] content-center px-2 text-center">
      <KpiValue
        className="text-4xl font-semibold tabular-nums text-foreground" style={paint}
        full={r.value === null ? "—" : formatValue(r.value, def.format, numberLocale, dec)}
        compact={r.value === null ? null : compactKpiText(r.value, def.format, numberLocale, dec)}
      />
      {(r.mode === "previous" || r.mode === "last_year") && r.value !== null ? (
        <p className="mt-0.5 text-xs text-muted-foreground">{periodLabel(r.valueBucket)}</p>
      ) : null}
      {r.delta !== null ? (
        <p className={cn("mt-1 inline-flex items-center justify-center gap-1 text-sm font-medium tabular-nums", TONE[r.tone])}>
          <Arrow className="size-4" aria-hidden />
          {r.mode === "goal" ? (
            <span>
              {r.percent !== null ? `${r.percent.toLocaleString("en-US", { maximumFractionDigits: 1 })}% of goal` : "of goal"}
              <span className="font-normal text-muted-foreground"> · {signedAmount(r.delta, dec)} {r.delta < 0 ? "to go" : "over"}</span>
            </span>
          ) : (
            <span>
              {signedAmount(r.delta, dec)}{r.percent !== null ? ` (${signedPercent(r.percent)})` : ""}
              {r.referenceBucket !== undefined ? <span className="font-normal text-muted-foreground"> vs {label(r.referenceBucket)}</span> : null}
            </span>
          )}
        </p>
      ) : (r.mode === "previous" || r.mode === "last_year") && r.value !== null ? (
        <p className="mt-1 text-xs text-muted-foreground">
          {r.partial
            ? "No like-for-like comparison for this partial period."
            : r.mode === "last_year" ? "No data a year earlier." : "No earlier period to compare with."}
        </p>
      ) : null}
      {r.mode === "last_year" && r.previous ? (
        <p className={cn("mt-0.5 inline-flex items-center justify-center gap-1 text-xs font-medium tabular-nums", TONE[r.previous.tone])} aria-label="Change against the previous period">
          {signedAmount(r.previous.delta, dec)}{r.previous.percent !== null ? ` (${signedPercent(r.previous.percent)})` : ""}
          <span className="font-normal text-muted-foreground"> vs {label(r.previous.bucket)}</span>
        </p>
      ) : null}
      {r.series.length > 1 ? (
        <svg viewBox="0 0 120 28" role="img" aria-label="Trend over the last periods" className={cn("mx-auto mt-2 h-7 w-32", TONE[r.tone])}>
          <polyline points={sparklinePoints(r.series, 120, 28)} fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinejoin="round" strokeLinecap="round" />
        </svg>
      ) : null}
      {caption ? <OverflowText as="p" lines={2} text={caption} className="mt-1 text-xs text-muted-foreground" /> : null}
    </div>
  );
}
