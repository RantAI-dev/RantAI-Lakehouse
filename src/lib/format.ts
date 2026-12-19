/**
 * Shared display formatters. All modules must use these instead of local
 * helpers so dates, durations, bytes, rates, and costs read identically.
 */

/**
 * 1234567 → "1.2M"; 950 → "950".
 * `null` means the number is not known, and reads as "—".
 */
export function formatCompactNumber(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—"
  return Intl.NumberFormat("en", {
    notation: "compact",
    maximumFractionDigits: 1,
  }).format(value)
}

/** 1234567 → "1,234,567"; `null` → "—". */
export function formatNumber(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—"
  return Intl.NumberFormat("en").format(value)
}

/**
 * A number a person reads in the chart builder (`BI-58` T6: the preview's
 * rows, the result line, a table's row count), in the browser's own locale
 * with its thousands separators: 1571564 reads "1,571,564" in English and
 * "1.571.564" in Indonesian. `null` and anything not finite read as "—".
 */
export function formatLocaleNumber(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—"
  return value.toLocaleString(undefined, { maximumFractionDigits: 2 })
}

/**
 * An error text from the server as a sentence (`BI-58` T6): the server's own
 * messages start in lower case ("invalid or missing measure column"), so the
 * first letter is raised and a full stop is added when it has none.
 */
export function asSentence(text: string): string {
  const t = text.trim()
  if (!t) return t
  const first = t.charAt(0).toUpperCase() + t.slice(1)
  return /[.!?…]$/.test(first) ? first : `${first}.`
}

/**
 * Bytes → short human string, e.g. 1536 → "1.5 KB", 2.4e12 → "2.4 TB".
 * `null` means the size is not measurable from here, and reads as "—".
 */
export function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return "—"
  const units = ["B", "KB", "MB", "GB", "TB", "PB"]
  let v = bytes
  let i = 0
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i += 1
  }
  return `${v >= 100 || i === 0 ? Math.round(v) : v.toFixed(1)} ${units[i]}`
}

/** Milliseconds → "840 ms", "2.4 s", "3m 12s", "1h 04m". */
export function formatDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "—"
  if (ms < 1000) return `${Math.round(ms)} ms`
  const s = ms / 1000
  if (s < 60) return `${s.toFixed(1)} s`
  const m = Math.floor(s / 60)
  const rs = Math.round(s % 60)
  if (m < 60) return `${m}m ${String(rs).padStart(2, "0")}s`
  const h = Math.floor(m / 60)
  return `${h}h ${String(m % 60).padStart(2, "0")}m`
}

/**
 * Agent token budget, e.g. 128000 → "128K tokens". WS7 item G2: WS7
 * redefined an agent's budget unit as tokens, not a currency/cost-unit
 * figure — `formatCost`'s "cu" suffix (below) is for pipeline run cost
 * units only; a `budgetSpent`/`budgetLimit` figure must use this
 * formatter instead, never `formatCost`.
 */
export function formatTokens(count: number): string {
  if (!Number.isFinite(count)) return "—"
  return `${formatCompactNumber(count)} tokens`
}

/** Internal cost units, e.g. 0.0421 → "0.0421 cu". */
export function formatCost(units: number | null | undefined): string {
  if (units == null || !Number.isFinite(units)) return "—"
  const digits = units >= 10 ? 1 : units >= 1 ? 2 : 4
  return `${units.toFixed(digits)} cu`
}

/** Percentage with one decimal, e.g. 0.634 → "63.4%". */
export function formatPercent(fraction: number): string {
  if (!Number.isFinite(fraction)) return "—"
  return `${(fraction * 100).toFixed(1)}%`
}

/**
 * Timestamp string → `Date`.
 *
 * ClickHouse's `toString(DateTime)` gives `"2026-09-13 07:09:40"`: no `T`, no
 * zone. The server runs in UTC, but a zoneless string parses as local time, so
 * in WIB every such stamp read 7 hours old. Treat that exact shape as UTC;
 * anything carrying its own `T` or offset parses as written.
 */
export function parseTimestamp(value: string): Date {
  if (/^\d{4}-\d{2}-\d{2} \d{2}:\d{2}(:\d{2}(\.\d+)?)?$/.test(value)) {
    return new Date(`${value.replace(" ", "T")}Z`)
  }
  // Rust `time`'s `OffsetDateTime::to_string()` writes an unpadded hour and a
  // space before the offset ("2026-11-19 8:22:19.679267 +00:00:00"), which
  // `new Date` rejects. Normalize that exact shape to ISO 8601.
  const rust = /^(\d{4}-\d{2}-\d{2}) (\d{1,2}):(\d{2}):(\d{2}(?:\.\d+)?) ([+-])(\d{2}):(\d{2})(?::(\d{2}))?$/.exec(value)
  if (rust) {
    const [, date, hour, minute, second, sign, offsetHour, offsetMinute] = rust
    return new Date(`${date}T${hour.padStart(2, "0")}:${minute}:${second}${sign}${offsetHour}:${offsetMinute}`)
  }
  return new Date(value)
}

/** ISO timestamp → "12 Jun 2026, 09:41". */
export function formatDateTime(iso: string): string {
  const d = parseTimestamp(iso)
  if (Number.isNaN(d.getTime())) return "—"
  return Intl.DateTimeFormat("en", {
    day: "2-digit",
    month: "short",
    year: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    hour12: false,
  }).format(d)
}

/**
 * Date only, with the parts caller-selectable — used by the data table's
 * date/date-range filter chips, which render compact labels like
 * `"Mar 4 - Mar 18"` rather than the fixed shape [`formatDateTime`] emits.
 *
 * Accepts a `Date`, an ISO string, or an epoch number because filter
 * values arrive from the URL as strings but from the calendar as `Date`s.
 * Returns `""` (not `"—"`) for missing/invalid input: the callers here
 * concatenate the result into a chip label, where an em dash would read as
 * a real value.
 */
export function formatDate(
  date: Date | string | number | undefined,
  opts: Intl.DateTimeFormatOptions = {}
): string {
  if (!date) return ""
  const d = new Date(date)
  if (Number.isNaN(d.getTime())) return ""
  return Intl.DateTimeFormat("en", {
    month: opts.month ?? "long",
    day: opts.day ?? "numeric",
    year: opts.year ?? "numeric",
    ...opts,
  }).format(d)
}

/** ISO timestamp → relative age, e.g. "4m ago", "3h ago", "2d ago". */
/**
 * Whether a timestamp has already passed.
 *
 * Kept here beside the formatters so components never reach for
 * `Date.now()` in render — the same reason `formatRelativeTime` takes
 * `now` as a defaulted parameter.
 */
export function isPast(
  iso: string | null | undefined,
  now = Date.now()
): boolean {
  if (!iso) return false
  const t = parseTimestamp(iso).getTime()
  return !Number.isNaN(t) && t < now
}

export function formatRelativeTime(
  iso: string | null | undefined,
  now = Date.now()
): string {
  if (!iso) return "—"
  const t = parseTimestamp(iso).getTime()
  if (Number.isNaN(t)) return "—"
  const diffMs = now - t
  if (diffMs < 0) return "just now"
  const mins = Math.floor(diffMs / 60_000)
  if (mins < 1) return "just now"
  if (mins < 60) return `${mins}m ago`
  const hours = Math.floor(mins / 60)
  if (hours < 24) return `${hours}h ago`
  const days = Math.floor(hours / 24)
  if (days < 30) return `${days}d ago`
  const months = Math.floor(days / 30)
  return `${months}mo ago`
}

/** ISO timestamp in the future → "in 4m", "in 3h", "in 2d"; "now" once
 * it has passed (a next run that is due is about to start). */
export function formatTimeUntil(
  iso: string | null | undefined,
  now = Date.now()
): string {
  if (!iso) return "—"
  const t = parseTimestamp(iso).getTime()
  if (Number.isNaN(t)) return "—"
  const mins = Math.ceil((t - now) / 60_000)
  if (mins <= 0) return "now"
  if (mins < 60) return `in ${mins}m`
  const hours = Math.floor(mins / 60)
  if (hours < 24) return `in ${hours}h`
  return `in ${Math.floor(hours / 24)}d`
}

/**
 * Freshness lag in seconds → "8 s", "4m", "3h 20m", and from two days up
 * "8d 2h": past that the minutes are noise and "194h" is arithmetic left
 * to the reader.
 */
export function formatLagSeconds(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return "—"
  if (seconds < 60) return `${Math.round(seconds)} s`
  const m = Math.floor(seconds / 60)
  if (m < 60) return `${m}m`
  const h = Math.floor(m / 60)
  if (h < 48) return `${h}h ${String(m % 60).padStart(2, "0")}m`
  return `${Math.floor(h / 24)}d ${h % 24}h`
}

/** Events/records per second, e.g. 15400 → "15.4K rec/s". */
export function formatRate(perSecond: number): string {
  if (!Number.isFinite(perSecond)) return "—"
  return `${formatCompactNumber(perSecond)} rec/s`
}
