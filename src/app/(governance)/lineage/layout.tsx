import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14: `/lineage` shows the switched-off page when `lineage` is off. */
export default function LineageLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="lineage">{children}</ModuleGate>
}
