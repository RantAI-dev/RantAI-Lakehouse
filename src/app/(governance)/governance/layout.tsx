import { ModuleGate } from "@/components/module-gate"

/** `ADM-5` D14: governance pages under `/governance` (policies, quality, approvals) follow the `governance` module; `/audit` and health stay core. */
export default function GovernanceLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="governance">{children}</ModuleGate>
}
