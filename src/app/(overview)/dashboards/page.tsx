import { Suspense } from "react"
import { redirect } from "next/navigation"
import { DashboardListPage } from "@/features/dashboards/dashboard-list-page"
import { DashboardListPageSkeleton } from "@/features/dashboards/dashboard-list-skeleton"
import { legacyBoardRedirect } from "@/lib/dashboard-links"

/**
 * The Dashboards page (`/dashboards`, `BI-59`): every dashboard, report and
 * template in one list. Its earlier address `/dashboards/browse` renders the
 * same page. `/dashboards?board=<id>` is an older link shape that still names
 * a board: redirect to its own address `/dashboards/<id>` (`BI-78`), never to
 * whichever board was viewed last.
 */
export default async function Page({
  searchParams,
}: {
  searchParams: Promise<Record<string, string | string[] | undefined>>
}) {
  const target = legacyBoardRedirect(await searchParams)
  if (target) redirect(target)
  return (
    <Suspense fallback={<DashboardListPageSkeleton />}>
      <DashboardListPage />
    </Suspense>
  )
}
