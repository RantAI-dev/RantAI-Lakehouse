import { ModuleGate } from "@/components/module-gate"

/**
 * `ADM-5` D14: `/embed/*` is a token-only surface (no session probe), so the
 * gate uses the session's disabled list when the browser has one; an
 * anonymous viewer instead sees the API's 404 `module_disabled` answer
 * rendered as the same switched-off sentence by `EmbedView`.
 */
export default function EmbedLayout({ children }: { children: React.ReactNode }) {
  return <ModuleGate module="embed">{children}</ModuleGate>
}
