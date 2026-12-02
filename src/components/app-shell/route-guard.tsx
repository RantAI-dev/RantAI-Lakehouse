"use client"

import * as React from "react"
import { usePathname, useRouter } from "next/navigation"
import { useAuth } from "@/features/auth/auth-provider"
import { canOpen, isKnownRoute, NAV_GROUPS } from "./nav-config"
import { NotFoundState, PermissionState } from "@/components/patterns/page-states"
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
  const { hasPermission } = useAuth()

  const hasAssistant =
    hasPermission("assistant:use") || hasPermission("assistant:ask")

  const firstAllowedHref = React.useMemo(() => {
    for (const group of NAV_GROUPS) {
      for (const item of group.items) {
        if (item.href !== "/" && canOpen(item.href, hasPermission)) {
          return item.href
        }
      }
    }
    return null
  }, [hasPermission])

  React.useEffect(() => {
    if (pathname === "/" && !hasAssistant && firstAllowedHref) {
      router.replace(firstAllowedHref)
    }
  }, [pathname, hasAssistant, firstAllowedHref, router])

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
