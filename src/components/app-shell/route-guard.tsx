"use client"

import * as React from "react"
import Link from "next/link"
import { usePathname, useRouter } from "next/navigation"
import { KeyRound } from "lucide-react"
import { PASSWORD_CHANGE_PATH, useAuth } from "@/features/auth/auth-provider"
import { ModuleSwitchedOff } from "@/components/module-gate"
import { isModuleDisabledIn, moduleForPath } from "@/lib/modules"
import { canOpen, isKnownRoute, NAV_GROUPS } from "./nav-config"
import { Button } from "@/components/ui/button"
import { EmptyState, NotFoundState, PermissionState } from "@/components/patterns/page-states"
import { ServiceError } from "@/services/errors"

/**
 * LH-QS-1-04 (QS-11): a person without `query:read` who opens Query Studio
 * is told which permission the page needs. The four Query Studio entries
 * that take `query:read` name it; `/query-studio/save-source` takes
 * `dashboard:sql` (`nav-config.ts`), so it keeps the generic sentence.
 */
function queryStudioDenial(pathname: string): ServiceError | undefined {
  const normPath = pathname.split("?")[0].replace(/\/+$/, "")
  const underStudio = normPath === "/query-studio" || normPath.startsWith("/query-studio/")
  if (!underStudio || normPath === "/query-studio/save-source") return undefined
  return new ServiceError(
    "permission_denied",
    "This needs the query:read permission.",
    undefined,
    undefined,
    "This needs the query:read permission.",
  )
}

/**
 * ADM-13 (D8): Route guard mounted in AppFrame around the page content.
 * When `canOpen` is false, renders `PermissionState` so the page component
 * never mounts and makes no data/API requests.
 *
 * An address the access map does not name shows `NotFoundState`, for
 * everyone; `PermissionState` is only for a page that exists.
 *
 * Exception: `/` for a user without an assistant permission redirects to the
 * first `canOpen` nav item. A Dashboard Viewer lands on `/dashboards`.
 * A user with nothing open gets `PermissionState`.
 */
export function RouteGuard({ children }: { children: React.ReactNode }) {
  const pathname = usePathname() ?? "/"
  const router = useRouter()
  const { hasPermission, user, disabledModules } = useAuth()

  const hasAssistant =
    hasPermission("assistant:use") || hasPermission("assistant:ask")

  const rotationPending = user?.mustChangePassword === true

  const firstAllowedHref = React.useMemo(() => {
    for (const group of NAV_GROUPS) {
      for (const item of group.items) {
        if (
          item.href !== "/" &&
          canOpen(item.href, hasPermission) &&
          // `ADM-5` D14: the landing fallback never sends a person to a
          // module the installation switched off.
          !isModuleDisabledIn(disabledModules, item.module)
        ) {
          return item.href
        }
      }
    }
    return null
  }, [hasPermission, disabledModules])

  React.useEffect(() => {
    if (pathname === "/" && !hasAssistant && firstAllowedHref) {
      router.replace(firstAllowedHref)
    }
  }, [pathname, hasAssistant, firstAllowedHref, router])

  // QA LH-ADM-11-03 (ADM-20): while a password rotation is pending, no page
  // but the password screen may mount. Mounting one would fire its requests,
  // which the API refuses with "password rotation required", and the page
  // would report that as a permission problem. The provider redirects in the
  // same commit; this keeps the tick before that redirect honest and offers
  // the way out even if the redirect never lands.
  if (rotationPending && pathname.replace(/\/+$/, "") !== PASSWORD_CHANGE_PATH) {
    return (
      <EmptyState
        icon={KeyRound}
        title="Set a new password"
        description="Your account needs a new password before you can use the console. This page stays closed until it has one."
        action={
          <Button size="sm" render={<Link href={PASSWORD_CHANGE_PATH} />}>
            Set a new password
          </Button>
        }
      />
    )
  }

  // `ADM-5` D14 / `ADM-5-AC3`: a switched-off module's URL shows the fixed
  // switched-off page, even for a caller whose role would not open the page
  // — never the module content, never a permission error, and the page
  // component never mounts or sends a request. Home is excluded: decision 5
  // gives it the Data Explorer fallback instead.
  const pathModule = moduleForPath(pathname)
  if (pathModule && isModuleDisabledIn(disabledModules, pathModule)) {
    return <ModuleSwitchedOff />
  }

  // Exception for Home ('/'):
  if (pathname === "/") {
    if (hasAssistant) {
      return <>{children}</>
    }
    if (firstAllowedHref) {
      return null
    }
    return <PermissionState />
  }

  // `adm-121`: an address the access map does not name has no page behind
  // it. That is "not found" for everyone, not "no access": the person is not
  // refused anything. The children are not rendered either way, so an
  // address that is somehow a page without a map entry still stays closed.
  if (!isKnownRoute(pathname)) {
    return <NotFoundState />
  }

  // All other pages: check canOpen
  if (!canOpen(pathname, hasPermission)) {
    return <PermissionState error={queryStudioDenial(pathname)} />
  }

  return <>{children}</>
}
