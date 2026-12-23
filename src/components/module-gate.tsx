"use client"

import * as React from "react"
import { PowerOff } from "lucide-react"
import { useAuth } from "@/features/auth/auth-provider"
import { MODULE_DISABLED_MESSAGE } from "@/lib/modules"
import type { ModuleKey } from "@/services"

export { MODULE_DISABLED_MESSAGE }

/**
 * The switched-off page (`ADM-5` D14): a clean status screen, not an error
 * and not the module's own page. It is rendered in place of the module's
 * content whenever `GET /api/auth/me` lists the module as disabled.
 */
export function ModuleSwitchedOff() {
  return (
    <div
      role="status"
      className="grid min-h-[50vh] place-items-center rounded-lg border border-dashed border-border bg-muted/20 px-6 py-12 text-center"
    >
      <div className="flex max-w-md flex-col items-center gap-2">
        <div className="flex size-10 items-center justify-center rounded-full bg-muted text-muted-foreground">
          <PowerOff className="size-5" aria-hidden />
        </div>
        <p className="text-sm font-semibold text-foreground">{MODULE_DISABLED_MESSAGE}</p>
      </div>
    </div>
  )
}

/**
 * Guards a switchable module's route tree (`ADM-5` D14). The module keys
 * come from the API's `/api/auth/me` (`disabledModules`); this component
 * never owns a copy of the server's rules. A core route is not wrapped, and
 * Home handles `assistant` off with the Data Explorer fallback instead
 * (decision 5).
 */
export function ModuleGate({
  module,
  children,
}: {
  module: ModuleKey
  children: React.ReactNode
}) {
  const { isModuleDisabled } = useAuth()
  if (isModuleDisabled(module)) return <ModuleSwitchedOff />
  return <>{children}</>
}
