import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14: `/pipelines` and its child routes show the switched-off page when `pipelines` is off. */
export default function PipelinesLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="pipelines">{children}</ModuleGate>
}
