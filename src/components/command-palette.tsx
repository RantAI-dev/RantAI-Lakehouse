"use client";

import * as React from "react";
import { Command } from "cmdk";
import { useRouter } from "next/navigation";
import { usePathname } from "next/navigation";
import { useTheme } from "next-themes";
import {
  Search, Bot, BarChart3, LayoutGrid, Plus, Download, Moon, Sun, Clock, Database, Star,
} from "lucide-react";
import { NAV_GROUPS, pageTitleFor, visibleNavGroups } from "@/components/app-shell/nav-config";
import { useAuth } from "@/features/auth/auth-provider";
import { isModuleDisabledIn, moduleForPath } from "@/lib/modules";
import { useBranding } from "@/hooks/use-branding";
import { CertificationBadge } from "@/components/patterns/status-badge";
import { assetService, dashboardService } from "@/services";
import { isServiceError } from "@/services/errors";
import type { Asset } from "@/services/contracts/assets";
import type { ShortcutItem } from "@/services/contracts/dashboards";
import { itemHref } from "@/lib/dashboard-organise";
import {
  ASSET_VALUE_PREFIX,
  PALETTE_ASSET_RESULT_LIMIT,
  PALETTE_SEARCH_MAX_CHARS,
  capPaletteAssetResults,
  makePaletteFilter,
  paletteAssetLines,
} from "@/lib/palette-search";

/** Debounce, in ms, before a typed search term reaches `assetService`
 * (WS2 §13). */
const CATALOG_SEARCH_DEBOUNCE_MS = 250;

/** The "See all results" row's `value`. `cmdk` reorders rows by its fuzzy
 * score of each row's `value` against the typed text, so a value holding the
 * typed words (or any letter a word could be a subsequence of) outranked the
 * asset rows and put the row first. This one holds no letter or digit, so it
 * scores zero for any typed word and, with equal scores keeping their order,
 * stays after the assets (DATA-11 review SHOULD-FIX 6). */
const SEE_ALL_VALUE = "\u2192";

const assetItemValue = (a: Asset) => `${ASSET_VALUE_PREFIX}${a.id} ${a.name}`;

const OPEN_EVENT = "rantai:open-command";
/** Call from anywhere (e.g. the navbar search box) to open the palette. */
export function openCommandPalette() {
  window.dispatchEvent(new Event(OPEN_EVENT));
}

/** What the box says when a search did not return assets. Upstream error text
 * never reaches the user (principle 4): only a `403` and a `supported: false`
 * answer (thrown with status `200` by `loadCatalog`) have their own line. */
function failureLine(err: unknown): string {
  if (isServiceError(err)) {
    if (err.code === "permission_denied") return "You do not have access to the catalog";
    if (err.status === 200) return err.message;
  }
  return "Catalog search is unavailable";
}

type Recent = { href: string; title: string };
const RECENT_KEY = "rantai-recent-pages";

/** WEB-26/ADM-2: Recent pages belong to one signed-in account, not the browser. */
function recentKey(userId: string): string {
  return `${RECENT_KEY}:${userId}`;
}

function readRecents(userId: string | null): Recent[] {
  if (!userId) return [];
  try {
    // Drop the old unscoped list so a previous person's pages cannot survive.
    localStorage.removeItem(RECENT_KEY);
    const parsed = JSON.parse(localStorage.getItem(recentKey(userId)) || "[]");
    return Array.isArray(parsed) ? parsed : [];
  } catch { return []; }
}

/**
 * Command Palette (⌘K) — Linear/Vercel-style navigation & quick actions.
 * Type to jump to any page, run an action (open Copilot, build a chart,
 * export YAML, change theme), or open a recent page. A modern console
 * pattern for a large menu: real navigation happens here, keeping the
 * sidebar compact.
 */
export function CommandPalette() {
  const [open, setOpen] = React.useState(false);
  const [recents, setRecents] = React.useState<Recent[]>([]);
  const [search, setSearch] = React.useState("");
  const [assetResults, setAssetResults] = React.useState<Asset[]>([]);
  // How many tables matched in all (`DATA-41` D3, `DATA-54`). 0 when there is
  // no term, on a failed search and without `catalog:read`: there is nothing
  // more to say then.
  const [assetTotal, setAssetTotal] = React.useState(0);
  // A failed search is said out loud (principle 2); an empty list would
  // read as "nothing matches".
  // The line to show for it: a refusal, a `supported: false` reason, or the
  // outage text (DATA-11 review SHOULD-FIX 4). Null when the search worked.
  const [searchFailed, setSearchFailed] = React.useState<string | null>(null);
  // BI-18 part C, part 2: dashboards and charts by name for a typed term; the
  // caller's favourites and recent dashboards when nothing is typed.
  const [dashHits, setDashHits] = React.useState<ShortcutItem[]>([]);
  const [dashFavourites, setDashFavourites] = React.useState<ShortcutItem[]>([]);
  const [dashRecent, setDashRecent] = React.useState<ShortcutItem[]>([]);
  // QA `LH-DATA-11-15` F2 (`DATA-54`): the line to show when the dashboard
  // search answered with a failure; null when it answered. A refusal of the
  // text is not an outage.
  const [dashFailed, setDashFailed] = React.useState<string | null>(null);
  // BI-18 part C review fix (SHOULD-FIX) R12: the two server searches are
  // answering. "No results." is only said once both have answered and every
  // group, local and server, is empty; until then it says "Searching…".
  const [assetsPending, setAssetsPending] = React.useState(false);
  const [dashPending, setDashPending] = React.useState(false);
  const router = useRouter();
  const pathname = usePathname();
  const { resolvedTheme, setTheme } = useTheme();
  // ADM-13 review round 1, S5: useAuth() with no fail-open path
  const { hasPermission, user, disabledModules, isModuleDisabled } = useAuth();
  const userId = user?.id ?? null;
  // `ADM-5` D14: switched-off modules disappear from the palette's page list,
  // its quick actions and its recent pages; their server searches are not sent.
  const assistantDisabled = isModuleDisabled("assistant");
  const dashboardsDisabled = isModuleDisabled("dashboards");
  // ADM-2 decision 13, as the navbar does: a page no menu item names is
  // recorded under the workspace's name, not the product's.
  const branding = useBranding();

  const groups = React.useMemo(() => {
    return visibleNavGroups(NAV_GROUPS, { disabledModules, hasPermission });
  }, [hasPermission, disabledModules]);

  const visibleRecents = React.useMemo(
    () => recents.filter((r) => !isModuleDisabledIn(disabledModules, moduleForPath(r.href))),
    [recents, disabledModules]
  );

  // Server-side catalog search behind the "Catalog assets" group (WS2 §13).
  // Debounced 250ms and abortable on every keystroke so a slow
  // response for an earlier term can never clobber a later one's result —
  // `cancelled` guards state updates from a request whose signal already
  // aborted or whose debounce timer never fired. A failed request shows
  // "Catalog search is unavailable", not a spinner that never resolves and
  // not an empty list (DATA-11 T2).
  // ADM-13 review round 1, S5: do not send search without catalog:read.
  React.useEffect(() => {
    const term = search.trim();
    if (!term || !hasPermission("catalog:read")) {
      setAssetResults([]);
      setAssetTotal(0);
      setSearchFailed(null);
      setAssetsPending(false);
      return;
    }
    setAssetsPending(true);
    let cancelled = false;
    const controller = new AbortController();
    const timer = setTimeout(() => {
      assetService
        // `DATA-41` D3: the server is asked for what the box shows, so a
        // catalog of ten thousand tables is not sent to throw all but
        // eight away. `capPaletteAssetResults` stays as the second guard.
        .searchAssets(term, PALETTE_ASSET_RESULT_LIMIT, controller.signal)
        .then(({ assets, total }) => {
          if (cancelled) return;
          setSearchFailed(null);
          setAssetResults(capPaletteAssetResults(assets));
          setAssetTotal(total);
          setAssetsPending(false);
        })
        .catch((err: unknown) => {
          if (cancelled) return;
          setAssetResults([]);
          setAssetTotal(0);
          setSearchFailed(failureLine(err));
          setAssetsPending(false);
        });
    }, CATALOG_SEARCH_DEBOUNCE_MS);
    return () => {
      cancelled = true;
      clearTimeout(timer);
      controller.abort();
    };
  }, [search, hasPermission]);

  // Dashboards and charts, by name (BI-18 part C, part 2). The server decides
  // who may see what, so a private draft or a deleted item is never in the
  // answer; a caller without `dashboard:read` gets a refusal and sees no group.
  // Debounced like the catalog search, and abortable for the same reason.
  // ADM-13 review round 1, S5: do not send search without dashboard:read.
  React.useEffect(() => {
    if (!open) return;
    const term = search.trim();
    if (!hasPermission("dashboard:read") || dashboardsDisabled) {
      setDashHits([]);
      setDashFavourites([]);
      setDashRecent([]);
      setDashPending(false);
      setDashFailed(null);
      return;
    }
    let cancelled = false;
    const controller = new AbortController();
    setDashPending(Boolean(term));
    const timer = setTimeout(() => {
      const work = term
        ? dashboardService.searchItems(term, controller.signal).then((hits) => ({ hits, favourites: [] as ShortcutItem[], recent: [] as ShortcutItem[] }))
        : dashboardService.shortcuts(controller.signal).then((s) => ({ hits: [] as ShortcutItem[], ...s }));
      work
        .then((found) => {
          if (cancelled) return;
          setDashFailed(null);
          setDashHits(found.hits.slice(0, 8));
          setDashFavourites(found.favourites.slice(0, 5));
          // A favourite is not listed again under Recent (as on the dashboard list).
          const starred = new Set(found.favourites.map((f) => `${f.kind}:${f.id}`));
          setDashRecent(found.recent.filter((r) => !starred.has(`${r.kind}:${r.id}`)).slice(0, 5));
          setDashPending(false);
        })
        .catch((err: unknown) => {
          if (cancelled) return;
          setDashHits([]);
          setDashFavourites([]);
          setDashRecent([]);
          setDashFailed(
            isServiceError(err)
              ? err.code === "permission_denied"
                ? null
                : err.code === "invalid_request"
                  ? `Shorten the search: dashboards and charts are searched with at most ${PALETTE_SEARCH_MAX_CHARS} characters.`
                  : "Dashboard search is unavailable"
              : "Dashboard search is unavailable"
          );
          setDashPending(false);
        });
    }, CATALOG_SEARCH_DEBOUNCE_MS);
    return () => {
      cancelled = true;
      clearTimeout(timer);
      controller.abort();
    };
  }, [open, search, hasPermission, dashboardsDisabled]);

  // Open via ⌘K / Ctrl+K, and via an event from the navbar search box.
  React.useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setOpen((o) => !o);
      }
    };
    const onOpen = () => setOpen(true);
    document.addEventListener("keydown", onKey);
    window.addEventListener(OPEN_EVENT, onOpen);
    return () => {
      document.removeEventListener("keydown", onKey);
      window.removeEventListener(OPEN_EVENT, onOpen);
    };
  }, []);

  React.useEffect(() => {
    if (open) setRecents(readRecents(userId));
    else setSearch("");
  }, [open, userId]);

  // Record visited pages (for the Recent list).
  React.useEffect(() => {
    // The name is empty until the branding answers; a title recorded now
    // would be the empty fallback and stay in the list. No account yet means
    // no place to record it.
    if (branding.loading || !userId) return;
    // A switched-off page is never a recent page to return to (`ADM-5` D14).
    if (isModuleDisabledIn(disabledModules, moduleForPath(pathname))) return;
    const title = pageTitleFor(pathname, branding.name);
    const href = pathname;
    try {
      const prev = readRecents(userId).filter((r) => r.href !== href);
      const next = [{ href, title }, ...prev].slice(0, 6);
      localStorage.setItem(recentKey(userId), JSON.stringify(next));
    } catch { /* ignore */ }
  }, [pathname, branding.loading, branding.name, userId, disabledModules]);

  // QA LH-DATA-11-06: one score for every asset row keeps the server's order.
  const paletteFilter = React.useMemo(
    () => makePaletteFilter(assetResults.map((a) => assetItemValue(a))),
    [assetResults],
  );

  const go = (href: string) => { setOpen(false); router.push(href); };
  const run = (fn: () => void) => { setOpen(false); fn(); };

  return (
    <Command.Dialog
      open={open}
      onOpenChange={setOpen}
      label="Command Palette"
      filter={paletteFilter}
      contentClassName="fixed left-1/2 top-[18%] z-[100] w-[min(92vw,560px)] -translate-x-1/2 overflow-hidden rounded-xl border border-border bg-popover shadow-2xl"
      overlayClassName="fixed inset-0 z-[99] bg-black/40 backdrop-blur-sm"
    >
      <div className="flex items-center gap-2 border-b border-border px-3">
        <Search className="size-4 shrink-0 text-muted-foreground" />
        <Command.Input
          autoFocus
          placeholder="Search pages, actions, dashboards or catalog assets…"
          className="h-11 w-full bg-transparent text-sm outline-none placeholder:text-muted-foreground"
          value={search}
          onValueChange={setSearch}
          maxLength={PALETTE_SEARCH_MAX_CHARS}
        />
        <kbd className="hidden rounded border border-border px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground sm:block">esc</kbd>
      </div>

      <Command.List className="max-h-[54vh] overflow-y-auto p-1.5">
        {/* Not while the server has results: they are force-mounted, so
            cmdk's own count would say "No results." under them. */}
        {search.trim() && (assetsPending || dashPending) ? (
          <div className="px-3 py-2 text-sm text-muted-foreground">Searching…</div>
        ) : null}
        {assetResults.length === 0 && dashHits.length === 0 && !assetsPending && !dashPending ? (
          <Command.Empty className="px-3 py-6 text-center text-sm text-muted-foreground">
            No results.
          </Command.Empty>
        ) : null}
        {searchFailed ? (
          <div role="alert" className="px-3 py-2 text-sm text-muted-foreground">
            {searchFailed}
          </div>
        ) : null}
        {dashFailed && search.trim() ? (
          <div role="alert" className="px-3 py-2 text-sm text-muted-foreground">
            {dashFailed}
          </div>
        ) : null}

        {/* Dashboards and charts by name. forceMount: the server already
            decided these match, so cmdk's own filter must not hide them. */}
        {dashHits.length ? (
          <Command.Group forceMount heading="Dashboards and charts" className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1 [&_[cmdk-group-heading]]:text-[11px] [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:uppercase [&_[cmdk-group-heading]]:tracking-wide [&_[cmdk-group-heading]]:text-muted-foreground">
            {dashHits.map((h) => (
              <PaletteItem
                key={`${h.kind}:${h.id}`}
                forceMount
                icon={h.kind === "board" ? LayoutGrid : BarChart3}
                label={h.name}
                detail={h.kind === "chart" && h.boardName ? `on ${h.boardName}` : null}
                value={`dashitem ${h.kind} ${h.id} ${h.name}`}
                onSelect={() => go(itemHref(h))}
              />
            ))}
          </Command.Group>
        ) : null}
        {!search.trim() && dashFavourites.length ? (
          <Command.Group heading="Favourites" className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1 [&_[cmdk-group-heading]]:text-[11px] [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:uppercase [&_[cmdk-group-heading]]:tracking-wide [&_[cmdk-group-heading]]:text-muted-foreground">
            {dashFavourites.map((h) => (
              <PaletteItem key={`${h.kind}:${h.id}`} icon={Star} label={h.name} detail={h.kind === "chart" && h.boardName ? `on ${h.boardName}` : null} value={`favourite ${h.kind} ${h.id} ${h.name}`} onSelect={() => go(itemHref(h))} />
            ))}
          </Command.Group>
        ) : null}
        {!search.trim() && dashRecent.length ? (
          <Command.Group heading="Recent dashboards" className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1 [&_[cmdk-group-heading]]:text-[11px] [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:uppercase [&_[cmdk-group-heading]]:tracking-wide [&_[cmdk-group-heading]]:text-muted-foreground">
            {dashRecent.map((h) => (
              <PaletteItem key={`${h.kind}:${h.id}`} icon={Clock} label={h.name} detail={h.kind === "chart" && h.boardName ? `on ${h.boardName}` : null} value={`recent dashboard ${h.kind} ${h.id} ${h.name}`} onSelect={() => go(itemHref(h))} />
            ))}
          </Command.Group>
        ) : null}

        {/* Quick actions */}
        <Command.Group heading="Quick actions" className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1 [&_[cmdk-group-heading]]:text-[11px] [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:uppercase [&_[cmdk-group-heading]]:tracking-wide [&_[cmdk-group-heading]]:text-muted-foreground">
          {(hasPermission("assistant:use") || hasPermission("assistant:ask")) && !assistantDisabled && (
            <PaletteItem icon={Bot} label="Ask / build via AI Copilot" value="ai copilot chat ask build" onSelect={() => go("/")} />
          )}
          {hasPermission("dashboard:read") && !dashboardsDisabled && (
            <PaletteItem icon={BarChart3} label="Open Dashboards" value="dashboards visualization chart" onSelect={() => go("/dashboards")} />
          )}
          {hasPermission("dashboard:write") && !dashboardsDisabled && (
            <PaletteItem icon={Plus} label="Add a chart to a dashboard" value="new chart add tile dashboard" onSelect={() => go("/dashboards")} />
          )}
          {hasPermission("dashboard:read") && !dashboardsDisabled && (
            <PaletteItem icon={LayoutGrid} label="Browse all dashboards" value="dashboards list manage browse rename share" onSelect={() => go("/dashboards/browse")} />
          )}
          {hasPermission("dashboard:read") && !dashboardsDisabled && (
            <PaletteItem icon={Download} label="Export dashboard (YAML)" value="export yaml dashboard" onSelect={() => run(() => window.open("/api/dashboard/export", "_blank"))} />
          )}
          <PaletteItem
            icon={resolvedTheme === "dark" ? Sun : Moon}
            label={`Change theme (${resolvedTheme === "dark" ? "light" : "dark"})`}
            value="theme dark light"
            onSelect={() => run(() => setTheme(resolvedTheme === "dark" ? "light" : "dark"))}
          />
        </Command.Group>

        {/* Recent */}
        {visibleRecents.length ? (
          <Command.Group heading="Recent" className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1 [&_[cmdk-group-heading]]:text-[11px] [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:uppercase [&_[cmdk-group-heading]]:tracking-wide [&_[cmdk-group-heading]]:text-muted-foreground">
            {visibleRecents.map((r) => (
              <PaletteItem key={r.href} icon={Clock} label={r.title} value={`recent ${r.title} ${r.href}`} onSelect={() => go(r.href)} />
            ))}
          </Command.Group>
        ) : null}

        {/* Catalog assets — server-side search, WS2 §13. forceMount: the
            server already decided these match (by description, tag or
            column, which are not in the item's value), so cmdk's own
            filter must not hide them (DATA-11 F6). */}
        {assetResults.length ? (
          <Command.Group forceMount heading="Catalog assets" className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1 [&_[cmdk-group-heading]]:text-[11px] [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:uppercase [&_[cmdk-group-heading]]:tracking-wide [&_[cmdk-group-heading]]:text-muted-foreground">
            {assetResults.map((a) => {
              // QA `LH-DATA-11-01` F1 (`DATA-54`): the result names the table
              // by its physical name under the friendly name.
              const lines = paletteAssetLines(a);
              return (
                <PaletteItem
                  key={a.id}
                  forceMount
                  icon={Database}
                  label={a.name}
                  badge={<CertificationBadge certification={a.certification} />}
                  path={lines.path}
                  detail={lines.reason}
                  value={assetItemValue(a)}
                  onSelect={() => go(`/data/assets/${a.id}`)}
                />
              );
            })}
            {/* QA `LH-DATA-11-02` (`DATA-54`): the box shows eight tables; when
                more matched, it says so rather than looking complete. */}
            {assetTotal > assetResults.length ? (
              <div className="px-2.5 py-1.5 text-xs text-muted-foreground">
                Showing {assetResults.length} of {assetTotal}: refine the search
              </div>
            ) : null}
            <PaletteItem
              forceMount
              icon={Search}
              label="See all results"
              value={SEE_ALL_VALUE}
              onSelect={() => go(`/catalog?search=${encodeURIComponent(search.trim())}`)}
            />
          </Command.Group>
        ) : null}

        {/* All pages, per section */}
        {groups.map((g) => (
          <Command.Group
            key={g.label}
            heading={g.label}
            className="[&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:py-1 [&_[cmdk-group-heading]]:text-[11px] [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:uppercase [&_[cmdk-group-heading]]:tracking-wide [&_[cmdk-group-heading]]:text-muted-foreground"
          >
            {g.items.map((it) => (
              <PaletteItem key={it.href} icon={it.icon} label={it.title} value={`${g.label} ${it.title} ${it.href}`} onSelect={() => go(it.href)} />
            ))}
          </Command.Group>
        ))}
      </Command.List>
    </Command.Dialog>
  );
}

function PaletteItem({
  icon: Icon, label, badge, path, detail, value, forceMount, onSelect,
}: {
  icon: React.ComponentType<{ className?: string }>;
  label: string;
  /** Shown after the label (a certified / deprecated mark). */
  badge?: React.ReactNode;
  /** The table's physical name, in monospace, before the reason. */
  path?: string | null;
  /** A second, smaller line under the label. */
  detail?: string | null;
  value: string;
  forceMount?: boolean;
  onSelect: () => void;
}) {
  return (
    <Command.Item
      value={value}
      forceMount={forceMount}
      onSelect={onSelect}
      className="flex cursor-pointer items-center gap-2.5 rounded-md px-2.5 py-2 text-sm text-foreground data-[selected=true]:bg-accent data-[selected=true]:text-accent-foreground"
    >
      <Icon className="size-4 shrink-0 text-muted-foreground" />
      <span className="min-w-0 flex-1">
        <span className="flex items-center gap-1.5">
          <span className="truncate">{label}</span>
          {badge}
        </span>
        {path || detail ? (
          <span className="block truncate text-xs text-muted-foreground">
            {path ? <span className="font-mono">{path}</span> : null}
            {path && detail ? " · " : null}
            {detail ? <span>{detail}</span> : null}
          </span>
        ) : null}
      </span>
    </Command.Item>
  );
}
