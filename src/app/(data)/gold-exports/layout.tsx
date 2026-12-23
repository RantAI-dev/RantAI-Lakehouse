import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14: `/gold-exports` shows the switched-off page when `gold_exports` is off. */
export default function GoldExportsLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="gold_exports">{children}</ModuleGate>
}
