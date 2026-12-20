mock.module("next/navigation", () => ({
  usePathname: () => "/pipelines",
  useSearchParams: () => new URLSearchParams(),
  useRouter: () => ({
    push: () => {},
    replace: () => {},
    refresh: () => {},
    back: () => {},
    forward: () => {},
    prefetch: () => {},
  }),
}))

import { cleanup, render, screen } from "@testing-library/react"
import { afterEach, describe, expect, it, mock, spyOn } from "bun:test"
import { AuthProvider, useAuth } from "@/features/auth/auth-provider"
import { ModuleGate, MODULE_DISABLED_MESSAGE } from "./module-gate"

const originalFetch = global.fetch

afterEach(() => {
  cleanup()
  global.fetch = originalFetch
  mock.restore()
})

const json = (body: unknown) =>
  new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } })

function signInWith(disabledModules: string[], disabledConnectorTypes: string[] = []) {
  spyOn(globalThis, "fetch").mockImplementation((() =>
    Promise.resolve(
      json({
        id: "u1",
        name: "Admin",
        email: null,
        roles: ["Platform Admin"],
        permissions: ["*:*"],
        tenants: [],
        disabledModules,
        disabledConnectorTypes,
      })
    )) as unknown as typeof fetch)
}

function Harness({ module }: { module: string }) {
  const { status } = useAuth()
  if (status !== "authenticated") return <span>checking</span>
  return (
    <ModuleGate module={module}>
      <p>Module content</p>
    </ModuleGate>
  )
}

describe("ModuleGate (ADM-5 D14)", () => {
  it("renders the module content when its module is on", async () => {
    signInWith([])
    render(
      <AuthProvider>
        <Harness module="pipelines" />
      </AuthProvider>
    )
    expect(await screen.findByText("Module content")).toBeTruthy()
    expect(screen.queryByText(MODULE_DISABLED_MESSAGE)).toBeNull()
  })

  it("shows the fixed switched-off page instead of the module content when its module is off", async () => {
    signInWith(["pipelines"])
    render(
      <AuthProvider>
        <Harness module="pipelines" />
      </AuthProvider>
    )
    expect(await screen.findByText("This feature is switched off on this installation.")).toBeTruthy()
    expect(screen.queryByText("Module content")).toBeNull()
  })

  it("keeps another module's content when only pipelines is off", async () => {
    signInWith(["pipelines"])
    render(
      <AuthProvider>
        <Harness module="alerts" />
      </AuthProvider>
    )
    expect(await screen.findByText("Module content")).toBeTruthy()
    expect(screen.queryByText(MODULE_DISABLED_MESSAGE)).toBeNull()
  })

  it("applies D6: dashboards off also switches reports and embed off", async () => {
    signInWith(["dashboards"])
    const reports = render(
      <AuthProvider>
        <Harness module="reports" />
      </AuthProvider>
    )
    expect(await screen.findByText(MODULE_DISABLED_MESSAGE)).toBeTruthy()
    reports.unmount()
    cleanup()
    render(
      <AuthProvider>
        <Harness module="embed" />
      </AuthProvider>
    )
    expect(await screen.findByText(MODULE_DISABLED_MESSAGE)).toBeTruthy()
  })

  it("treats an older /api/auth/me answer without the disabled lists as nothing switched off", async () => {
    spyOn(globalThis, "fetch").mockImplementation((() =>
      Promise.resolve(
        json({
          id: "u1",
          name: "Admin",
          email: null,
          roles: ["Platform Admin"],
          permissions: ["*:*"],
          tenants: [],
        })
      )) as unknown as typeof fetch)
    render(
      <AuthProvider>
        <Harness module="pipelines" />
      </AuthProvider>
    )
    expect(await screen.findByText("Module content")).toBeTruthy()
  })
})
