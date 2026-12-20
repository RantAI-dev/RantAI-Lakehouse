import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14: `/alerts` (incidents, rules and digests) shows the switched-off page when `alerts` is off. */
export default function AlertsLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="alerts">{children}</ModuleGate>
}
