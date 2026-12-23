import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14: the agent run pages under `/agents` follow the `intelligence` module. */
export default function AgentRunsLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="intelligence">{children}</ModuleGate>
}
