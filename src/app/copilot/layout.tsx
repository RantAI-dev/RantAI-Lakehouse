import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14 / decision 5: `/copilot` (and the `/copilot/history` redirect target) is switched off with the assistant. */
export default function CopilotLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="assistant">{children}</ModuleGate>
}
