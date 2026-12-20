/**
 * Board addresses (`BI-78`): a dashboard's own page is `/dashboards/<id>`,
 * never the old query shape `/dashboards?board=<id>` (which now redirects to
 * this address). One helper keeps every link and the redirect agreeing on
 * the encoding.
 */

/** The address of one board's page. */
export function boardHref(id: string): string {
  return `/dashboards/${encodeURIComponent(id)}`
}

/**
 * Where an old `/dashboards?board=<id>` address should go, or `null` when no
 * board was named (the Dashboards list stays).
 */
export function legacyBoardRedirect(
  query: Record<string, string | string[] | undefined>
): string | null {
  const raw = query.board
  const board = Array.isArray(raw) ? raw[0] : raw
  const id = board?.trim()
  return id ? boardHref(id) : null
}
