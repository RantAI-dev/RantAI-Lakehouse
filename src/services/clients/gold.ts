import type {
  GoldService,
  GoldMart,
  GoldExportResult,
  GoldReadBack,
  GoldExportRun,
  GoldConsumers,
  GoldPublication,
  GoldZone,
} from "../contracts/gold"
import { apiFetch } from "../http"
import { ServiceError, deniedFor } from "../errors"

/**
 * GoldService is real — every method calls `lakehouse-api`'s `/api/gold/*`
 * routes (and `/api/dashboard/fields` for the mart list). No mock ever
 * existed for this domain: ADR 0010's Gold export was Rust-only from the
 * start, so there is nothing to delegate away from.
 */

/**
 * DATA-65: a Silver publication is addressed with `?zone=silver`; a Gold
 * one keeps the exact URL it had before, so no existing test or deployment
 * changes. Works for routes that already have a query (`?mart=`) too.
 */
function withZone(url: string, zone?: GoldZone): string {
  if (zone !== "silver") return url
  return url.includes("?") ? `${url}&zone=silver` : `${url}?zone=silver`
}

async function getJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await apiFetch(url, init)
  const json = await res.json()
  if (!res.ok) {
    // QA TC-1724 (WEB-12): a refusal goes through deniedFor.
    const denied = deniedFor(res.status, json)
    if (denied) throw denied
    throw new ServiceError("unavailable", json?.error ?? `Request failed (${res.status})`)
  }
  return json as T
}

async function postJson<T>(url: string, signal?: AbortSignal): Promise<T> {
  const res = await apiFetch(url, { method: "POST", signal })
  const json = await res.json()
  if (!res.ok) {
    // QA TC-1724 (WEB-12): a refusal goes through deniedFor.
    const denied = deniedFor(res.status, json)
    if (denied) throw denied
    const kind = res.status === 404 ? "not_found" : res.status >= 500 ? "unavailable" : "invalid_request"
    throw new ServiceError(kind, json?.error ?? `Request failed (${res.status})`)
  }
  return json as T
}

async function putJson<T>(url: string, body: unknown, signal?: AbortSignal): Promise<T> {
  const res = await apiFetch(url, {
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
    signal,
  })
  const json = await res.json()
  if (!res.ok) {
    // QA TC-1724 (WEB-12): a refusal goes through deniedFor.
    const denied = deniedFor(res.status, json)
    if (denied) throw denied
    const kind = res.status === 404 ? "not_found" : res.status >= 500 ? "unavailable" : "invalid_request"
    throw new ServiceError(kind, json?.error ?? `Request failed (${res.status})`, res.status)
  }
  return json as T
}

/**
 * QA `LH-DATA-4-01` (`DATA-4`) / `LH-DATA-66-01`/`-03` (`DATA-66`): an
 * Iceberg snapshot id is a signed 64-bit integer carried as a decimal JSON
 * string so a browser never rounds it above `Number.MAX_SAFE_INTEGER`. A
 * string passes through verbatim; a legacy numeric value is still accepted and
 * stringified; a missing value stays `null` (unmeasured).
 */
function snapshotIdString(value: unknown): string | null {
  if (typeof value === "string") return value
  if (typeof value === "number" && Number.isFinite(value)) return String(value)
  return null
}

function withExactSnapshotId<T extends { snapshotId: unknown }>(
  body: T
): Omit<T, "snapshotId"> & { snapshotId: string | null } {
  const { snapshotId, ...rest } = body
  return { ...rest, snapshotId: snapshotIdString(snapshotId) }
}

export const goldService: GoldService = {
  async listMarts(signal) {
    return (await getJson<{ marts: GoldMart[] }>("/api/dashboard/fields", { signal })).marts
  },
  async getLastExport(mart, signal, zone) {
    const body = await getJson<Omit<GoldReadBack, "snapshotId"> & { snapshotId: unknown }>(
      withZone(`/api/gold/export/${encodeURIComponent(mart)}`, zone),
      { signal }
    )
    return withExactSnapshotId(body)
  },
  async triggerExport(mart, signal, zone) {
    const body = await postJson<Omit<GoldExportResult, "snapshotId"> & { snapshotId: unknown }>(
      withZone(`/api/gold/export/${encodeURIComponent(mart)}`, zone),
      signal
    )
    return withExactSnapshotId(body)
  },
  async listExportRuns(mart, signal, zone) {
    const body = await getJson<{
      mart: string
      runs: (Omit<GoldExportRun, "snapshotId"> & { snapshotId: unknown })[]
    }>(
      withZone(`/api/gold/exports?mart=${encodeURIComponent(mart)}`, zone),
      { signal }
    )
    return body.runs.map((run) => withExactSnapshotId(run))
  },
  /**
   * The outside-reader count for a published mart (DATA-5 D7). The route
   * answers `supported: true` with the tool list when the door is set
   * up, and `supported: false` with a `reason` when it is not — the
   * console must show the reason, never a fabricated zero.
   */
  async getConsumers(mart, signal, zone) {
    return getJson<GoldConsumers>(withZone(`/api/gold/export/${encodeURIComponent(mart)}/consumers`, zone), { signal })
  },
  async getPublication(mart, signal, zone) {
    return getJson<GoldPublication>(withZone(`/api/gold/export/${encodeURIComponent(mart)}/publication`, zone), { signal })
  },
  async setPublication(mart, enabled, signal, zone, sync) {
    // DATA-66: the mode and its schedule travel with the switch in one
    // PUT; absent (`sync === undefined`) leaves the stored setting alone.
    const body: Record<string, unknown> = { enabled }
    if (sync) {
      body.syncMode = sync.syncMode
      if (sync.schedule) body.schedule = sync.schedule
      if (sync.timeZone) body.timeZone = sync.timeZone
    }
    return putJson<GoldPublication>(withZone(`/api/gold/export/${encodeURIComponent(mart)}/publication`, zone), body, signal)
  },
}
