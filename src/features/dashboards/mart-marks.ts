import type { Asset } from "@/services/contracts/assets"
import type { ChartSourceChoice } from "@/lib/chart-source"
import type { CountsWithheld } from "@/lib/measured"

/**
 * A Gold mart as `GET /api/dashboard/fields` lists it (`DATA-12` part 3): its
 * name and row count, and, when someone marked it, the same certification
 * fields a catalog row carries, so the picker can show the mark and warn on a
 * deprecated one. Unmarked marts have none of the optional fields.
 *
 * `GOV-29`: `rows` is `null` with `countsWithheld` when the API withheld the
 * physical count because a row filter applies to the caller.
 */
export type Mart = { name: string; rows: number | null; countsWithheld?: CountsWithheld } & Pick<
  Asset,
  | "certification"
  | "certificationNote"
  | "replacementAssetId"
  | "replacementName"
  | "tags"
  | "governedTags"
>

/** The picker's text for a mart's count, honest when it was withheld (`GOV-29`). */
export function martRowsText(mart: Mart, format: (n: number) => string): string {
  return mart.rows === null ? "row count hidden" : format(mart.rows)
}

/** The mart a data-source choice names, or `undefined` for a SQL source or no choice. */
export function selectedMart(marts: Mart[], choice: ChartSourceChoice | null): Mart | undefined {
  return choice?.kind === "mart" ? marts.find((m) => m.name === choice.name) : undefined
}
