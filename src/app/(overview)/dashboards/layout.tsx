import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14: Dashboards (with maps), charts and the nested reports tree are gated under `dashboards`. */
export default function DashboardsLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="dashboards">{children}</ModuleGate>
}
