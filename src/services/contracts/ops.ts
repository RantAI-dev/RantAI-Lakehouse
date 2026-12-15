import type { Health } from "@/lib/status"
import type { Measured } from "@/lib/measured"

export type PlatformService = {
  id: string
  name: string
  health: Health
  /** `true` when this service was configured and actually probed on this request. */
  checked: boolean
  /** Fixed, classified reason when `health` is `"degraded"` or `"unhealthy"` (`OPS-42`). */
  reason?: string
  version: string | null
  site: string
  replicas: Measured
  errorRate: Measured
  latencyMs: Measured
  dependencies: string[]
}

/**
 * `GET /api/ops/services`: the probe rows, and beside them how many audit
 * rows the API could not write since the process started (`GOV-1`). The count
 * rides on the services answer so the page makes no second request.
 */
export type ServicesReport = {
  services: PlatformService[]
  auditWriteFailures: number
}

export interface OpsService {
  listServices(signal?: AbortSignal): Promise<ServicesReport>
}
