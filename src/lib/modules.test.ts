import { describe, expect, it } from "bun:test"
import {
  KNOWN_MODULE_KEYS,
  MODULE_DISABLED_MESSAGE,
  isModuleDisabledIn,
  moduleForPath,
} from "./modules"

describe("ADM-5 module switch helpers", () => {
  it("carries the twelve canonical module keys and the fixed switched-off sentence", () => {
    expect(KNOWN_MODULE_KEYS).toEqual([
      "assistant",
      "dashboards",
      "reports",
      "embed",
      "query_studio",
      "pipelines",
      "uploads",
      "governance",
      "lineage",
      "alerts",
      "gold_exports",
      "intelligence",
    ])
    expect(MODULE_DISABLED_MESSAGE).toBe("This feature is switched off on this installation.")
  })

  it("treats an absent list, an unrelated module and a core route as on", () => {
    expect(isModuleDisabledIn(undefined, "pipelines")).toBe(false)
    expect(isModuleDisabledIn([], "pipelines")).toBe(false)
    expect(isModuleDisabledIn(["pipelines"], "reports")).toBe(false)
    expect(isModuleDisabledIn(["pipelines"], undefined)).toBe(false)
  })

  it("matches an exact disabled module and D6's dashboards → reports/embed dependency", () => {
    expect(isModuleDisabledIn(["pipelines"], "pipelines")).toBe(true)
    for (const key of ["dashboards", "reports", "embed"]) {
      expect(isModuleDisabledIn(["dashboards"], key)).toBe(true)
    }
    expect(isModuleDisabledIn(["reports"], "dashboards")).toBe(false)
    expect(isModuleDisabledIn(["embed"], "reports")).toBe(false)
  })

  it("maps every switchable console route tree and leaves core routes unguarded", () => {
    expect(moduleForPath("/copilot")).toBe("assistant")
    expect(moduleForPath("/copilot/history")).toBe("assistant")
    expect(moduleForPath("/dashboards")).toBe("dashboards")
    expect(moduleForPath("/dashboards/b1/charts/new")).toBe("dashboards")
    expect(moduleForPath("/dashboards/metrics")).toBe("dashboards")
    // The more specific reports tree wins over its dashboards parent.
    expect(moduleForPath("/dashboards/reports")).toBe("reports")
    expect(moduleForPath("/dashboards/reports/r1/edit")).toBe("reports")
    expect(moduleForPath("/query-studio/saved")).toBe("query_studio")
    expect(moduleForPath("/pipelines/p1/edit")).toBe("pipelines")
    expect(moduleForPath("/connectors/upload")).toBe("uploads")
    expect(moduleForPath("/governance/policies")).toBe("governance")
    expect(moduleForPath("/governance/approvals")).toBe("governance")
    expect(moduleForPath("/agents/approvals")).toBe("governance")
    expect(moduleForPath("/lineage")).toBe("lineage")
    expect(moduleForPath("/alerts/rules/new")).toBe("alerts")
    expect(moduleForPath("/gold-exports")).toBe("gold_exports")
    expect(moduleForPath("/agents/runs/r1")).toBe("intelligence")
    expect(moduleForPath("/embed/dashboard/tok")).toBe("embed")
    expect(moduleForPath("/public/dashboard/tok")).toBe("embed")

    for (const core of [
      "/",
      "/catalog",
      "/data/assets/silver.orders",
      "/connectors",
      "/connectors/create",
      "/connectors/conn-1",
      "/admin/settings",
      "/health",
      "/audit",
      "/usage",
      "/login",
      "/render/dashboard/tok",
    ]) {
      expect(moduleForPath(core)).toBeUndefined()
    }
  })
})
