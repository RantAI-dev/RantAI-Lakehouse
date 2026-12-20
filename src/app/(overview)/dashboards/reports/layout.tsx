import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14: written reports under `/dashboards/reports` follow the `reports` module (and D6's dashboards dependency). */
export default function ReportsLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="reports">{children}</ModuleGate>
}
