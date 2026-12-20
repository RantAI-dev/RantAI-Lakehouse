"use client"

import { Skeleton } from "@/components/ui/skeleton"
import { cn } from "@/lib/utils"
import { NAV_ROW_CLASS, SIDEBAR_MENU_CLASS } from "./sidebar-classes"

/** Title bars' widths, in the order the rows take them: varied, like real titles, and fixed so the skeleton never shifts. */
const SKELETON_TITLES = ["78%", "62%", "85%", "54%", "70%", "66%", "80%", "58%"]

/**
 * The chat list while it loads: a day's label and title rows, the shape the
 * list lands in on a conversation (`/copilot`).
 */
export function ChatListSkeleton({ rows = SKELETON_TITLES.length }: { readonly rows?: number }) {
  return (
    <div aria-hidden className="pt-1">
      <div className="flex h-5 items-center px-2 pb-1">
        <Skeleton className="h-2.5 w-12" />
      </div>
      <div className={SIDEBAR_MENU_CLASS}>
        {SKELETON_TITLES.slice(0, rows).map((w, i) => (
          <div key={i} className={cn(NAV_ROW_CLASS, "flex items-center")}>
            <Skeleton className="h-3" style={{ width: w }} />
          </div>
        ))}
      </div>
    </div>
  )
}
