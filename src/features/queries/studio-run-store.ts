/**
 * The runs the Studio keeps while the person is on another page (`QS-18` (d),
 * `LH-UX-9-02`).
 *
 * Saved, History and Save are routes of their own, so opening one unmounts
 * `useQueryStudio` and its component state with it: coming back found every
 * result gone. The runs are held here instead, per tab, in this module's
 * memory.
 *
 * It is memory and nothing else, on purpose. A result can hold rows a policy
 * let one person read, so it is never written to `localStorage` or
 * `sessionStorage`, where it would outlive the session and the tab. A reload
 * empties it, as it always emptied the component. It is also emptied when a
 * tab closes (`forgetTabRuns`) and when the person signs out (`forgetAllRuns`,
 * called by `AuthProvider.logout`), and it is keyed by the owner's draft key,
 * so a second person on this browser never reads the first one's rows.
 *
 * It is generic in the run type so that `lib` and `auth` need not import the
 * Studio's own types.
 */

type Held<T> = {
  readonly owner: string
  readonly runs: Readonly<Record<string, readonly T[]>>
  readonly runIndex: Readonly<Record<string, number>>
}

let held: Held<unknown> | null = null

/** What `holdRuns` stored for `owner`, or empty when it is another person's or nothing. */
export function heldRuns<T>(owner: string | null): {
  runs: Record<string, T[]>
  runIndex: Record<string, number>
} {
  if (owner === null || held === null || held.owner !== owner) return { runs: {}, runIndex: {} }
  const runs: Record<string, T[]> = {}
  for (const [tab, list] of Object.entries(held.runs)) runs[tab] = [...(list as readonly T[])]
  return { runs, runIndex: { ...held.runIndex } }
}

/**
 * Replaces what is held for `owner` with these runs. `null` (no owner yet)
 * stores nothing, so a result is never kept under nobody's name.
 */
export function holdRuns<T>(
  owner: string | null,
  runs: Readonly<Record<string, readonly T[]>>,
  runIndex: Readonly<Record<string, number>>
): void {
  if (owner === null) return
  held = { owner, runs, runIndex }
}

/** Drops one tab's runs, when the tab closes. */
export function forgetTabRuns(tabId: string): void {
  if (held === null) return
  const runs = { ...held.runs }
  const runIndex = { ...held.runIndex }
  delete runs[tabId]
  delete runIndex[tabId]
  held = { owner: held.owner, runs, runIndex }
}

/** Drops every run: sign-out. */
export function forgetAllRuns(): void {
  held = null
}
