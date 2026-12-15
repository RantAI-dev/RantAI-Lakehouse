"use client"

import * as React from "react"
import { createPortal } from "react-dom"
import Link from "next/link"
import { usePathname, useRouter } from "next/navigation"
import { ChevronDown, ChevronRight, FileText } from "lucide-react"
import { BrandPicture } from "@/components/brand-picture"
import { useAuth } from "@/features/auth/auth-provider"
import { useBranding, type BrandingView } from "@/hooks/use-branding"
import { useDeploymentSettings } from "@/hooks/use-deployment-settings"
import { rememberTableHref } from "@/hooks/use-table-memory"
import {
  Sidebar,
  SidebarContent,
  SidebarFooter,
  SidebarGroup,
  SidebarHeader,
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
  SidebarMenuSub,
  SidebarMenuSubItem,
  SidebarRail,
  SIDEBAR_FADE,
  SIDEBAR_MOTION,
  useSidebar,
} from "@/components/ui/sidebar"
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "@/components/ui/tooltip"
import { useDashboardsRow } from "@/features/dashboards/dashboards-row"
import { useSidebarGroups } from "@/hooks/use-sidebar-groups"
import { PRODUCT_LOGO_DARK, PRODUCT_LOGO_LIGHT } from "@/lib/product-branding"
import { cn } from "@/lib/utils"
import {
  NAV_GROUPS,
  activeNavHref,
  canOpen,
  filterNavSectionsForInstallMode,
  type NavGroup,
  type NavItem,
} from "./nav-config"
import {
  ACCOUNT_AVATAR_CLASS,
  ACCOUNT_CARD_CLASS,
  SIDEBAR_CLASS,
  SIDEBAR_CONTENT_CLASS,
  SIDEBAR_FOOTER_CLASS,
  SIDEBAR_GROUP_CLASS,
  SIDEBAR_MENU_CLASS,
  SIDEBAR_SUB_CLASS,
  SIDEBAR_VIEW_PANE_CLASS,
  initialsOf,
  navRowClass,
} from "./sidebar-classes"
import { SidebarChats } from "./sidebar-chats"
import { UserMenu } from "./user-menu"

/** The conversation page, where the sidebar lists the chats instead of the menu (`WEB-18`). */
export const CONVERSATION_PATH = "/copilot"

function BrandLogo({ branding }: { branding: BrandingView }) {
  // Logo follows the theme: navy for a light sidebar, white for a dark one.
  // The workspace's own logos come from `GET /api/branding`; the product's
  // own files stand in for the ones it did not set.
  return (
    // A 32 px slot (the rail's icon column) holds the 24 px mark, centred in it (BI-61, owner QA
    // 2026-11-14); the pictures are the workspace's own (`ADM-2`), each kept inside a 28 x 24 box.
    <div className="grid size-8 shrink-0 place-items-center" aria-hidden>
      <BrandPicture
        src={branding.logoSrc}
        alt={branding.name}
        fallbackSrc={PRODUCT_LOGO_LIGHT}
        className="h-6 w-7 object-contain dark:hidden"
      />
      <BrandPicture
        src={branding.logoDarkSrc}
        alt={branding.name}
        fallbackSrc={PRODUCT_LOGO_DARK}
        className="hidden h-6 w-7 object-contain dark:block"
      />
    </div>
  )
}

/**
 * The sidebar's header: the logo and the product's name. Nothing in it
 * depends on who is signed in, so the loading shell (`AppShellSkeleton`)
 * draws this same component while the session is checked, and the header
 * does not change at all when the real sidebar mounts.
 */
export function SidebarBrand() {
  // `--app-navbar-h`, so the header is exactly as tall as the navbar (`app-navbar.tsx` reads the
  // same variable) and their bottom borders meet in one straight line across the screen. The
  // header used to take its height from its content (padding and the logo row), 69 px, 5 px lower
  // than the navbar, and the break showed right where the sidebar meets the content.
  // The workspace's own name and logo (`ADM-2`); the product's own stand in for whatever it did
  // not set. The loading shell draws this too: the route is public, so it needs no session.
  const branding = useBranding()
  return (
    // The logo sits 8 px in, centred on the 48 px rail, in both states; the name fades.
    <SidebarHeader className="flex h-(--app-navbar-h) shrink-0 flex-col justify-center border-b border-sidebar-border px-2 py-0">
      <div className="flex min-w-0 items-center justify-start gap-2">
        <BrandLogo branding={branding} />
        <div className={cn("grid min-w-0 flex-1 gap-0.5 whitespace-nowrap leading-none", SIDEBAR_FADE)}>
          <span className="truncate text-sm font-semibold tracking-[-0.084px] text-sidebar-foreground">{branding.name}</span>
        </div>
      </div>
    </SidebarHeader>
  )
}

type FlyoutState = { label: string; top: number; left: number } | null

/**
 * Primary sidebar — a list of SECTIONs, two modes:
 *
 *  · EXPANDED: clicking a section header OPENS/CLOSES that section in
 *    place; its sub-pages nest below it. Several sections may be open at
 *    once, the choice is remembered (`useSidebarGroups`), and a section
 *    containing the active page is always open.
 *  · COLLAPSED (icons): clicking a section icon opens a FLYOUT of
 *    sub-pages to the right, since there is no room to show them in place.
 *
 * A 1-item group always links directly — nothing to open.
 */
export function AppSidebar() {
  const router = useRouter()
  const pathname = usePathname()
  const activeHref = activeNavHref(pathname)
  const { state, isMobile, setOpenMobile } = useSidebar()
  const iconMode = state === "collapsed"
  const dashboardsRow = useDashboardsRow()
  const { user, hasPermission, logout } = useAuth()

  // `BI-44`: the deployment route is `settings:write`-gated, so only a
  // holder of that permission asks for it. Everyone else — and a request
  // still in flight — gets the unchanged menu; a 403 on every page load
  // for a non-admin role is not an acceptable way to learn the mode
  // (`WEB-11` / `ADM-13`). The pure filter does the hiding once answered.
  const deployment = useDeploymentSettings(hasPermission("settings:write"))
  const groups = React.useMemo(() => {
    return filterNavSectionsForInstallMode(NAV_GROUPS, deployment?.installMode)
      .map((g) => ({
        ...g,
        items: g.items.filter((it) => canOpen(it.href, hasPermission)),
      }))
      .filter((g) => g.items.length > 0)
  }, [hasPermission, deployment?.installMode])
  const activeGroup = groups.find((g) => g.items.some((it) => it.href === activeHref))
  const defaultOpenLabels = React.useMemo(
    () => groups.filter((g) => g.defaultOpen).map((g) => g.label),
    [groups]
  )
  const { isOpen: isGroupOpen, toggle: toggleGroup } = useSidebarGroups({
    activeLabel: activeGroup?.label,
    defaultOpenLabels,
  })
  // WEB-18: on a conversation the sidebar lists the chats instead of the menu. "Back to menu"
  // brings the menu back for this visit only: any navigation (another page, the browser's Back)
  // resets it, so the next conversation opens on its chats again.
  const hasAssistant = hasPermission("assistant:use") || hasPermission("assistant:ask")
  const onConversation = pathname === CONVERSATION_PATH && hasAssistant
  // Owner QA 2026-11-14: Home's split row opens the list on any page, so the view is the route's
  // default (the list on a conversation, the menu elsewhere) unless the person chose one for this
  // visit; any pathname change drops the choice.
  const [chatsChoice, setChatsChoice] = React.useState<boolean | null>(null)
  React.useEffect(() => setChatsChoice(null), [pathname])
  const showChats = hasAssistant && (chatsChoice ?? onConversation)

  // The slide between the two views. The chat view mounts the first time it is wanted, off to the
  // right, and only then moves in, so the browser has a place to move it from; after that it stays
  // mounted, out of view and inert, and the two views just trade places.
  const [chatsMounted, setChatsMounted] = React.useState(showChats)
  const [chatsIn, setChatsIn] = React.useState(showChats)
  const chatsPaneRef = React.useRef<HTMLDivElement>(null)
  const contentRef = React.useRef<HTMLDivElement>(null)
  // The view that gets the focus once it is in: the control that leads back to the other one.
  const focusOnArrival = React.useRef<"chats" | "menu" | null>(null)
  React.useEffect(() => {
    if (showChats && !chatsMounted) {
      setChatsMounted(true)
      return
    }
    if (showChats === chatsIn) return
    // Lay the pane out at its starting place before it moves (a fresh pane has no "from" yet).
    void chatsPaneRef.current?.offsetWidth
    setChatsIn(showChats)
  }, [showChats, chatsMounted, chatsIn])
  React.useEffect(() => {
    const target = focusOnArrival.current
    if (!target) return
    focusOnArrival.current = null
    contentRef.current?.querySelector<HTMLElement>(`[data-view-focus="${target}"]`)?.focus({ preventScroll: true })
  }, [chatsIn])
  const backToMenu = () => {
    focusOnArrival.current = "menu"
    setChatsChoice(false)
  }
  const openChats = () => {
    focusOnArrival.current = "chats"
    setChatsChoice(true)
  }
  const [flyout, setFlyout] = React.useState<FlyoutState>(null)
  const flyoutRef = React.useRef<HTMLDivElement>(null)
  const [mounted, setMounted] = React.useState(false)
  React.useEffect(() => setMounted(true), [])

  const handleNavClick = React.useCallback(
    (e: React.MouseEvent<HTMLAnchorElement>, href: string) => {
      setFlyout(null)
      // QA LH-WEB-13-01 (WEB-20) finding 4: below 768 px the menu is a sheet
      // over the page, so a chosen page stayed behind it. Picking a row closes
      // it, as the chat list's own rows already do (`sidebar-chats.tsx`).
      if (isMobile) setOpenMobile(false)
      const target = rememberTableHref(href)
      if (target !== href) {
        e.preventDefault()
        router.push(target)
      }
    },
    [router, isMobile, setOpenMobile]
  )
  React.useEffect(() => setFlyout(null), [pathname])
  React.useEffect(() => { if (!iconMode) setFlyout(null) }, [iconMode])

  React.useEffect(() => {
    if (!flyout) return
    const onDown = (e: MouseEvent) => {
      const t = e.target as Node
      if (flyoutRef.current?.contains(t)) return
      if ((t as HTMLElement)?.closest?.("[data-section-trigger]")) return
      setFlyout(null)
    }
    const onKey = (e: KeyboardEvent) => { if (e.key === "Escape") setFlyout(null) }
    document.addEventListener("mousedown", onDown)
    document.addEventListener("keydown", onKey)
    return () => {
      document.removeEventListener("mousedown", onDown)
      document.removeEventListener("keydown", onKey)
    }
  }, [flyout])

  const openFlyout = (label: string, el: HTMLElement) => {
    if (flyout?.label === label) return setFlyout(null)
    const r = el.getBoundingClientRect()
    setFlyout({ label, top: r.top, left: r.right + 8 })
  }

  const menuBtnClass = navRowClass

  /**
   * Satu baris halaman.
   *
   * `showIcon` mati di sub-menu: ikon section sudah ada di header tepat di
   * atasnya, dan `SidebarMenuSub` menandai kedalaman dengan garis kiri —
   * ikon per item hanya mengulang keduanya. Flyout mode ikon tetap
   * memakainya, karena panel itu melayang lepas dari sidebar dan headernya
   * cuma label teks kecil, jadi tanpa ikon isinya kehilangan jangkar.
   */
  const linkRow = (item: NavItem, active: boolean, showIcon = true) => {
    const Icon = item.icon
    return (
      <Link
        href={item.href}
        onClick={(e) => handleNavClick(e, item.href)}
        className={cn(
          "flex items-center gap-2 rounded-md px-2 py-1.5 text-sm transition-colors duration-150 ease-ui",
          active
            ? "bg-sidebar-accent font-medium text-sidebar-accent-foreground"
            : "text-sidebar-foreground/70 hover:bg-sidebar-accent/60 hover:text-sidebar-accent-foreground",
        )}
      >
        {showIcon ? <Icon className="size-4 shrink-0" /> : null}
        <span className="truncate">{item.title}</span>
      </Link>
    )
  }

  const renderEntry = (group: NavGroup) => {
    const single = group.items.length === 1
    const first = group.items[0]
    const Icon = group.icon ?? first.icon
    // A group declared with one page shows that page's title, which is the
    // more descriptive of the two.
    // Only the Dashboards row is named after what it opens: the last dashboard or report
    // opened (its own memory, cleared by Browse). Nothing remembered keeps "Dashboards".
    const remembered = first.href === "/dashboards" ? dashboardsRow : null
    const label = remembered?.name ?? (single ? first.title : group.label)
    const labelHref = remembered
      ? remembered.kind === "report"
        ? `/dashboards/reports/${encodeURIComponent(remembered.id)}`
        : `/dashboards/${encodeURIComponent(remembered.id)}`
      : first.href === "/dashboards"
        ? (first.action?.href ?? first.href)
        : first.href
    // The icon follows the kind. BI-61 T11 review: a dashboard keeps the row's own chart icon
    // (the Browse part beside it already uses the grid); a report gets the document icon.
    const RowIcon = remembered?.kind === "report" ? FileText : Icon
    const active = group.items.some((it) => it.href === activeHref)

    // One page, or icon mode with one page: nothing to expand.
    if (single) {
      return (
        <SidebarMenuItem key={group.label} className={first.action ? "flex items-stretch" : undefined}>
          {(() => {
            // A split row (shadcn's button group): the label part and, at the right end, a square
            // part that is the whole touch target for a second destination, one thin separator
            // between them. Each part lights up on its own; the active route lights only its own part.
            const action = first.action
            const href = action?.href
            const actionActive = !!action && (href ? pathname === href || pathname.startsWith(`${href}/`) : onConversation)
            const labelActive = active && !actionActive
            const actionClass = cn(
              "grid size-8 shrink-0 place-items-center rounded-r-md outline-hidden ring-sidebar-ring transition-colors duration-150 focus-visible:ring-2 group-data-[collapsible=icon]:hidden [&>svg]:size-3.5",
              actionActive
                ? "bg-sidebar-accent text-sidebar-accent-foreground"
                : "text-sidebar-foreground/70 hover:bg-sidebar-accent/60 hover:text-sidebar-accent-foreground",
            )
            return (
              <>
                <SidebarMenuButton
                  isActive={labelActive}
                  tooltip={label}
                  aria-label={remembered ? `${remembered.kind === "report" ? "Report" : "Dashboard"}: ${remembered.name}` : undefined}
                  className={cn(
                    menuBtnClass(labelActive),
                    action && "min-w-0 flex-1 rounded-r-none group-data-[collapsible=icon]:flex-none group-data-[collapsible=icon]:rounded-md",
                  )}
                  render={
                    <Link href={labelHref} onClick={(e) => handleNavClick(e, labelHref)}>
                      <RowIcon className="size-4 shrink-0" />
                      <span className={cn("truncate leading-5", SIDEBAR_FADE)}>{label}</span>
                    </Link>
                  }
                />
                {action ? (
                  // The app's tooltips open at once: the root `TooltipProvider` has delay 0, and in
                  // base-ui a provider's zero wins over a `delay` set on the trigger. This sits on
                  // a navigation row the pointer crosses all the time, so it gets its own provider
                  // and waits for the pointer to rest. Hidden with the rail's collapse: Browse stays
                  // reachable from the page itself.
                  <TooltipProvider delay={500}>
                    <span aria-hidden className="my-2 w-px shrink-0 bg-sidebar-border group-data-[collapsible=icon]:hidden" />
                    <Tooltip>
                      <TooltipTrigger
                        render={
                          href ? (
                            <Link
                              href={href}
                              aria-label={action.title}
                              aria-current={actionActive ? "page" : undefined}
                              onClick={(e) => handleNavClick(e, href)}
                              className={actionClass}
                            />
                          ) : (
                            <button
                              type="button"
                              aria-label={action.title}
                              aria-current={actionActive ? "page" : undefined}
                              data-view-focus="menu"
                              onClick={openChats}
                              className={actionClass}
                            />
                          )
                        }
                      >
                        <action.icon />
                      </TooltipTrigger>
                      <TooltipContent side="right">{action.title}</TooltipContent>
                    </Tooltip>
                  </TooltipProvider>
                ) : null}
              </>
            )
          })()}
        </SidebarMenuItem>
      )
    }

    // Several pages. Expanded, the header opens and closes the section in
    // place instead of navigating (it used to link to the first page, so
    // looking at what a section held cost a page load). Collapsed, the same
    // row opens a FLYOUT of its pages, as there is no room to show them. One
    // element in both states, so the row does not swap as the sidebar moves:
    // its box narrows, its label fades and its pages fold away with it.
    const expanded = !iconMode && isGroupOpen(group.label)
    const flyoutOpen = iconMode && flyout?.label === group.label
    const lit = iconMode ? active || flyoutOpen : active && !expanded
    return (
      <SidebarMenuItem key={group.label}>
        <SidebarMenuButton
          isActive={lit}
          className={menuBtnClass(lit)}
          render={
            <button
              type="button"
              data-section-trigger
              title={iconMode ? label : undefined}
              aria-expanded={iconMode ? flyoutOpen : expanded}
              onClick={(e) => (iconMode ? openFlyout(group.label, e.currentTarget) : toggleGroup(group.label))}
            >
              <Icon className="size-4 shrink-0" />
              <span className={cn("flex-1 truncate text-left leading-5", SIDEBAR_FADE)}>
                {label}
              </span>
              <ChevronRight
                className={cn(
                  // Micro-interaction audit 2026-11-14: `rotate-90` sets `rotate`, not `transform`, in
                  // Tailwind v4, so the chevron used to snap; it now turns with the section's fold.
                  "size-3.5 shrink-0 text-sidebar-foreground/50 transition-[rotate,opacity] duration-200 ease-ui",
                  expanded && "rotate-90",
                  "group-data-[collapsible=icon]:opacity-0",
                )}
                aria-hidden
              />
            </button>
          }
        />
        {/* The pages fold (0fr) and unfold (1fr) in the sidebar's time; folded they are inert,
            so they take no focus. */}
        <div
          className={cn("grid transition-[grid-template-rows]", SIDEBAR_MOTION, expanded ? "grid-rows-[1fr]" : "grid-rows-[0fr]")}
          inert={!expanded}
        >
          <div className="min-h-0 overflow-hidden">
            <SidebarMenuSub className={SIDEBAR_SUB_CLASS}>
              {group.items.map((item) => (
                <SidebarMenuSubItem key={item.href}>
                  {linkRow(item, item.href === activeHref, false)}
                </SidebarMenuSubItem>
              ))}
            </SidebarMenuSub>
          </div>
        </div>
      </SidebarMenuItem>
    )
  }

  const openGroup = groups.find((g) => g.label === flyout?.label)

  const menuEntries = groups.map(renderEntry)

  return (
    <Sidebar data-print-hide collapsible="icon" side="left" className={SIDEBAR_CLASS}>
      <SidebarBrand />

      <SidebarContent ref={contentRef} className={cn(SIDEBAR_CONTENT_CLASS, "relative overflow-hidden")}>
        {/* WEB-18 (owner 2026-11-14): on a conversation the chat list takes the menu's place,
            as in a chat app, so the history is beside the chat it belongs to instead of on a
            page of its own. The account card and the logo row stay. */}
        {/* The two views sit side by side and slide together (`SIDEBAR_VIEW_PANE_CLASS`): the
            menu leaves to the left as the chats come in from the right, so the sidebar is never
            empty mid-move, and its width does not change. The one out of view is inert. */}
        <div
          className={cn(
            SIDEBAR_VIEW_PANE_CLASS,
            "no-scrollbar overflow-y-auto group-data-[collapsible=icon]:overflow-hidden",
            chatsIn && "-translate-x-full",
          )}
          inert={chatsIn}
          data-sidebar-view="menu"
        >
          <SidebarGroup className={SIDEBAR_GROUP_CLASS}>
            <SidebarMenu className={SIDEBAR_MENU_CLASS}>
              {menuEntries}
            </SidebarMenu>
          </SidebarGroup>
        </div>
        {chatsMounted ? (
          <div
            ref={chatsPaneRef}
            className={cn(SIDEBAR_VIEW_PANE_CLASS, !chatsIn && "translate-x-full")}
            inert={!chatsIn}
            data-sidebar-view="chats"
          >
            <SidebarChats shown={chatsIn} onBack={backToMenu} />
          </div>
        ) : null}
      </SidebarContent>

      {/* Flyout (icon mode only) */}
      {mounted && flyout && openGroup
        ? createPortal(
            <div
              ref={flyoutRef}
              style={{ position: "fixed", top: Math.min(flyout.top, window.innerHeight - 40 - openGroup.items.length * 34), left: flyout.left }}
              // Micro-interaction audit 2026-11-14: the flyout grows out of the rail it belongs to, like the menus.
              className="z-[60] w-56 origin-left rounded-xl border border-sidebar-border bg-sidebar p-1.5 shadow-2xl transition-[opacity,scale] duration-150 ease-ui starting:scale-[0.97] starting:opacity-0"
            >
              <p className="px-2 py-1 text-[11px] font-medium uppercase tracking-wide text-sidebar-foreground/60">{openGroup.label}</p>
              {openGroup.items.map((item) => (
                <React.Fragment key={item.href}>{linkRow(item, item.href === activeHref)}</React.Fragment>
              ))}
            </div>,
            document.body,
          )
        : null}

      <SidebarFooter className={SIDEBAR_FOOTER_CLASS}>
        <SidebarMenu>
          <SidebarMenuItem>
            {/* BI-61 review round 1, SHOULD-FIX 7 (owner decision 2026-11-14): the card is the
                account menu's one trigger. It looked clickable and did nothing; the navbar's
                profile button that held the menu is gone. Collapsed, the avatar alone opens it. */}
            <UserMenu
              userName={user?.name}
              userEmail={user?.email}
              roles={user?.roles}
              onLogout={logout}
              side={state === "collapsed" ? "right" : "top"}
              align={state === "collapsed" ? "end" : "start"}
              trigger={
                <SidebarMenuButton
                  tooltip={user?.name ?? "Signed in"}
                  aria-label={`Account menu, ${user?.name ?? "signed in"}`}
                  className={cn(ACCOUNT_CARD_CLASS, "hover:bg-sidebar-accent data-[popup-open]:bg-sidebar-accent")}
                />
              }
            >
              <div className={ACCOUNT_AVATAR_CLASS} aria-hidden>{initialsOf(user?.name)}</div>
              {/* Avatar, name, chevron; the email and role are in the menu's header. */}
              <span className={cn("min-w-0 flex-1 truncate whitespace-nowrap text-left text-sm font-medium text-sidebar-foreground", SIDEBAR_FADE)}>
                {user?.name ?? "Signed in"}
              </span>
              <ChevronDown className={cn("ml-auto size-4 shrink-0 text-sidebar-foreground/60", SIDEBAR_FADE)} aria-hidden />
            </UserMenu>
          </SidebarMenuItem>
        </SidebarMenu>
      </SidebarFooter>
      <SidebarRail />
    </Sidebar>
  )
}
