import { ModuleGate } from "@/components/module-gate"

/**
 * `ADM-5` D14: `/public/*` follows the `embed` module. Like `/embed`, this
 * is a token-only surface; `openPublic` turns an API 404 `module_disabled`
 * into the same switched-off sentence for a viewer with no session.
 */
export default function PublicLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="embed">{children}</ModuleGate>
}
