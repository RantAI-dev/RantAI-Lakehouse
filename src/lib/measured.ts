/**
 * A metric the backend may or may not be able to measure.
 *
 * `null` means "not measured" — the API could not compute this value and said
 * so, rather than emitting a `0` that a reader would mistake for a real
 * measurement. `0` means a genuine measured zero. The distinction is the whole
 * point of the type; do not collapse it with `?? 0` at a call site.
 *
 * WS1 task 1.0 — see docs/superpowers/plans/2026-09-10-ws1-honesty-pass.md
 */
export type Measured = number | null

/**
 * A string value the backend may or may not have measured — e.g. a 64-bit
 * Iceberg snapshot id carried as a decimal string so `JSON.parse` never rounds
 * it. `null` means "not measured", the same honesty distinction as
 * {@link Measured}.
 */
export type MeasuredString = string | null

/** Renders a {@link Measured} for display, as `—` when it was not measured. */
export function fmtMeasured(v: Measured, f: (n: number) => string = String): string {
  return v === null ? "—" : f(v)
}

/** Renders a {@link MeasuredString} verbatim, as `—` when it was not measured. */
export function fmtMeasuredString(v: MeasuredString): string {
  return v === null ? "—" : v
}

/**
 * `GOV-27`: what a row count or a size says when the API withheld it because
 * a row filter applies to the caller (`countsWithheld: "row_filter"`). A
 * count taken before the filter would tell the caller how many rows are
 * hidden from them, so the API sends `null` and this is the reason.
 */
export const COUNTS_WITHHELD_HINT = "Hidden: a row filter applies to you"

/** Why a count is withheld. One word for now; the API may add more. */
export type CountsWithheld = "row_filter"
