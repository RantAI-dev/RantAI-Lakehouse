import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14: Query Studio and its child routes are switched off in the console alone (D10). */
export default function QueryStudioLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="query_studio">{children}</ModuleGate>
}
