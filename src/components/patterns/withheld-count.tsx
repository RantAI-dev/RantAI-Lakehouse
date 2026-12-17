import { COUNTS_WITHHELD_HINT } from "@/lib/measured"

/**
 * The value shown where the API withheld a row count or a size from a caller
 * behind a row filter (`GOV-27`): a dash with the reason as its tooltip and as
 * text for a screen reader.
 */
export function WithheldCount() {
  return (
    <span title={COUNTS_WITHHELD_HINT}>
      —<span className="sr-only">{COUNTS_WITHHELD_HINT}</span>
    </span>
  )
}
