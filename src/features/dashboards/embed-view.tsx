"use client";

import type { ReportingContext } from "@/lib/time-grain";
import * as React from "react";
import { useTheme } from "next-themes";
import { cn } from "@/lib/utils";
import { dashboardLook } from "@/lib/dashboard-look";
import { SurfaceThemeProvider } from "@/components/ui/surface-theme";
import { DashboardGrid, type GridItem } from "./dashboard-grid";
import { ReportingProvider } from "./reporting-context";
import { TileBody } from "./tile-body";
import type { MapLoader } from "./echarts-maps";
import { OwnFiltersMarker, ownFilters } from "./filters/own-filters-marker";
import type { ChartRenderSpec } from "@/lib/dashboard-specs";
import { selectedTab } from "@/lib/dashboard-tabs";
import type { BoardTab, LayoutMap, PhoneTile } from "@/services";
import { TabBar } from "./tab-bar";
import type { TileFailure } from "@/services/contracts/dashboards";
import { EMBED_UNAVAILABLE, embedRefusalMessage } from "./embed-refusal";
import { MODULE_DISABLED_MESSAGE } from "@/lib/modules";
import { PasswordGate, TICKET_HEADER, openPublic, readTicket } from "./public-link-access";
import { DEFAULT_EMBED_LOOK, EMBED_TRANSPARENT_CLASS, themeFor, type EmbedLook } from "@/lib/embed-look";
import { EmbedFilterBar, type EmbedFilter, type ViewerFilter } from "./embed-filter-bar";
import { fetchFrameOrigins, useEmbedHeight } from "./use-embed-height";
import { useBranding } from "@/hooks/use-branding";

/** BI-19 part A: the same words as the public page, for a link that does not work. */
const LINK_GONE = "This link does not work";

/**
 * Our name in an embed (`BI-26` decision 4, slice 2 D1). It shows in both
 * frames unless the address says `logo=none`; a public link is linked, a
 * signed token has no address to link to, so it stays plain text as in the
 * single-chart frame. The name is the workspace's own (`ADM-2`), and the
 * product's own name stands in for a workspace that set none.
 */
function EmbedName({ look, linkBase, name }: { look: EmbedLook; linkBase: string; name: string }) {
  // `adm-121`: the name is empty until the branding answers; a lone "↗"
  // beside no name is a fragment, so nothing shows until it is known.
  if (!look.showName || !name) return null;
  return linkBase ? (
    <a href={linkBase} target="_blank" rel="noopener noreferrer"
       className="text-[10px] font-medium text-muted-foreground hover:text-foreground">{name} ↗</a>
  ) : (
    <span className="text-[10px] font-medium text-muted-foreground">{name}</span>
  );
}

type Cell = { columns: string[]; rows: Record<string, unknown>[] } | TileFailure;
type Payload = {
  board: { id: string; name: string; theme?: string; font?: string };
  layout: LayoutMap;
  /** BI-18 part C: only when the board has them. */
  tabs?: BoardTab[];
  phoneLayout?: PhoneTile[];
  charts: (ChartRenderSpec & { text?: string; caption?: string })[];
  results: Record<string, Cell>;
  /** BI-26: the one chart a chart token reads (the page draws it filling the frame). */
  onlyChart?: string;
  /** BI-26: the filters a viewer may change, for a signed embed. */
  embedFilters?: EmbedFilter[];
  /** The zone and first weekday the buckets were cut with (BI-9), and the formatting settings (BI-17). */
  reporting?: ReportingContext;
};

/**
 * The EMBED view — designed to sit inside an <iframe> on another site/app
 * (Metabase-public-embed style). No header/footer/chrome. Two modes:
 *  - the whole dashboard (grid) — default
 *  - a single chart when `chartId` is given (?chart=<id>) — fills the iframe.
 * Read-only, data from Gold marts. Transparent background so it blends into the host.
 */
export function EmbedView({
  token, jwt, chartId, look = DEFAULT_EMBED_LOOK,
}: {
  token?: string; jwt?: string; chartId?: string;
  /** The look the embed address asked for (`BI-26` plan D6). */
  look?: EmbedLook;
}) {
  const { resolvedTheme } = useTheme();
  const appDark = resolvedTheme === "dark";
  // The workspace's own name (`ADM-2`); the product's own name stands in
  // for a workspace that set none.
  const branding = useBranding();
  const [data, setData] = React.useState<Payload | null>(null);
  // BI-17 part A (D13): the dashboard's own theme and font apply in an embed too.
  // BI-26 (D6): `theme=light|dark` in the address lays over the board's own theme.
  const board = data?.board ? { ...data.board, theme: themeFor(data.board.theme, look) } : data?.board;
  const boardLook = dashboardLook(board, appDark, data?.reporting?.fonts);
  const dark = boardLook.dark;
  const [tabId, setTabId] = React.useState<string | null>(null);
  const [state, setState] = React.useState<"loading" | "ok" | "notfound" | "password" | "error">("loading");
  const [attempt, setAttempt] = React.useState(0);
  // BI-26 (D4): what the viewer chose for the editable filters; null until they choose.
  const [viewerFilters, setViewerFilters] = React.useState<ViewerFilter[] | null>(null);
  // BI-26 (D7): the sites that may frame this page, the only ones told its height.
  const [frameOrigins, setFrameOrigins] = React.useState<string[]>([]);
  const measured = React.useRef<HTMLDivElement | null>(null);
  // SEC-12: what a refused signed token reads. The public link keeps the
  // plain line.
  const [refusal, setRefusal] = React.useState(EMBED_UNAVAILABLE);
  // PR #246 review BLOCKER 1: an uploaded map's boundary is read through the
  // embed's own token (the signed JWT, or the public link's token), the way
  // the board's data is — never through `apiFetch`, whose 401 would send
  // this anonymous viewer to the login page.
  // BI-19 part A: a public link with a password sends its ticket with the
  // map, the same way it sends it with the board's data.
  const loadMap = React.useCallback<MapLoader>(
    (id) => jwt
      ? fetch(`/api/embed/maps/${encodeURIComponent(id)}/geojson`, {
          method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ jwt }), cache: "no-store",
        })
      : (() => {
          const ticket = token ? readTicket(token) : null;
          return fetch(`/api/public/dashboard/${encodeURIComponent(token ?? "")}/maps/${encodeURIComponent(id)}/geojson`, {
            cache: "no-store",
            headers: ticket ? { [TICKET_HEADER]: ticket } : undefined,
          });
        })(),
    [token, jwt],
  );

  // Data source: a public token (GET, read-only) OR a signed JWT embed (POST,
  // server-side locked filters). Public link: /embed/dashboard/<token>.
  const linkBase = token ? `/public/dashboard/${token}` : "";

  React.useEffect(() => {
    let alive = true;
    (async () => {
      try {
        if (!jwt) {
          // BI-19 part A: a public link may need a password (a ticket from the
          // unlock route). Deliberately NOT `apiFetch`, as below.
          const result = await openPublic<Payload>(token ?? "");
          if (!alive) return;
          if (result.kind === "switched_off") { setRefusal(MODULE_DISABLED_MESSAGE); setState("notfound"); return; }
          if (result.kind === "gone") { setRefusal(LINK_GONE); setState("notfound"); return; }
          if (result.kind === "password") { setState("password"); return; }
          if (result.kind === "error") { setState("error"); return; }
          setData(result.data);
          setState("ok");
          return;
        }
        // Deliberately NOT `apiFetch`: embed views are unauthenticated
        // by design (a signed JWT, never a session), so a
        // 401/403/404 is "not found" for the viewer, not a login prompt.
        const res = await fetch(`/api/embed/data`, {
          method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify(viewerFilters ? { jwt, filters: viewerFilters } : { jwt }), cache: "no-store",
        });
        if (!alive) return;
        if (res.status === 404 || res.status === 403 || res.status === 401) {
          setRefusal(embedRefusalMessage(res.status, await res.json().catch(() => null)));
          setState("notfound");
          return;
        }
        if (res.status === 503) {
          setRefusal(embedRefusalMessage(res.status, await res.json().catch(() => null)));
          setState("error");
          return;
        }
        if (!res.ok) { setState("error"); return; }
        setData(await res.json());
        setState("ok");
      } catch { if (alive) setState("error"); }
    })();
    return () => { alive = false; };
  }, [token, jwt, attempt, viewerFilters]);

  React.useEffect(() => {
    let alive = true;
    void fetchFrameOrigins(jwt ? { jwt } : { token: token ?? "" }).then((o) => { if (alive) setFrameOrigins(o); });
    return () => { alive = false; };
  }, [token, jwt]);
  // The whole dashboard reports its content height; a single chart fills the
  // frame it is given, so it has no height of its own to report.
  // BI-26 review fix (SHOULD-FIX) R5: only once the payload has arrived, so the
  // loading skeleton's height is never posted as the dashboard's, and never for
  // a single chart (whether the token is a chart token is known only from the payload).
  useEmbedHeight(measured, frameOrigins, state === "ok" && data !== null && !(chartId ?? data.onlyChart));

  // BI-64 (`BI-26-AC2`): what paints behind the tiles is the root layout's
  // `body { @apply bg-background }` (design-system `globals.css`), outside this
  // component, so clearing the wrapper's own background was not enough: the
  // frame stayed opaque. `globals.css` clears `html` and `body` for this class.
  // PR #648 review 1: the proxy marks the request and the root layout puts the
  // class on `<html>` in the server render, so nothing opaque shows before
  // hydration; this effect keeps it right in a client-only render (the tests).
  React.useEffect(() => {
    if (!look.transparent) return;
    const root = document.documentElement;
    root.classList.add(EMBED_TRANSPARENT_CLASS);
    return () => root.classList.remove(EMBED_TRANSPARENT_CLASS);
  }, [look.transparent]);

  if (state === "password") {
    return <PasswordGate token={token ?? ""} onOpen={() => { setState("loading"); setAttempt((n) => n + 1); }} />;
  }
  if (state === "notfound" || state === "error") {
    // PR #648 review 2: with `embed-transparent` the page behind is the host's,
    // so the refusal keeps a surface of its own instead of floating on it.
    return (
      <div className="grid h-screen place-content-center px-4">
        <div className="max-w-sm rounded-xl border border-border bg-card px-6 py-5 text-center text-sm text-card-foreground">{refusal}</div>
      </div>
    );
  }

  const charts = data?.charts ?? [];
  const tab = selectedTab(data?.tabs ?? [], tabId);

  // ── Mode: a single chart fills the iframe ──────────────────────────────────
  const single = chartId ?? data?.onlyChart;
  if (single) {
    const spec = charts.find((c) => c.id === single);
    if (state === "ok" && !spec) {
      return <div className="grid h-screen place-content-center text-sm text-muted-foreground">Chart not found.</div>;
    }
    return (
      <ReportingProvider reporting={data?.reporting}>
      <SurfaceThemeProvider themeClass={boardLook.surfaceThemeClass}>
      <div className={cn("flex h-screen flex-col overflow-hidden bg-transparent p-2", boardLook.className, look.transparent && "!bg-transparent")} style={boardLook.style}>
        <div className={cn("flex h-full flex-col overflow-hidden rounded-xl border border-border", look.transparent ? "bg-transparent" : "bg-card")}>
          <div className="flex items-center gap-2 border-b border-border px-3 py-1.5">
            <p className="min-w-0 flex-1 truncate text-sm font-semibold">{spec?.title ?? "…"}</p>
            {/* BI-26 (D6, decision 4): `logo=none` hides our name. */}
            <EmbedName look={look} linkBase={linkBase} name={branding.name} />
          </div>
          <div className="min-h-0 flex-1 p-2">
            {spec ? <TileBody spec={spec} cell={data?.results[spec.id]} dark={dark} loading={state === "loading"} loadMap={loadMap} /> : null}
          </div>
        </div>
      </div>
      </SurfaceThemeProvider>
      </ReportingProvider>
    );
  }

  // ── Mode: the whole dashboard ──────────────────────────────────────────────
  const items: GridItem[] = charts.map((spec) => ({
    id: spec.id,
    kind: spec.kind,
    title: spec.title,
    badge: <span className="rounded bg-muted px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground">{spec.kind}</span>,
    // BI-6: the chart's own filters, listed (the viewer cannot change them).
    hint: ownFilters(spec) ? <OwnFiltersMarker filters={ownFilters(spec) ?? []} /> : null,
    body: <TileBody spec={spec} cell={data?.results[spec.id]} dark={dark} loading={state === "loading"} loadMap={loadMap} />,
  }));

  return (
    <ReportingProvider reporting={data?.reporting}>
    <SurfaceThemeProvider themeClass={boardLook.surfaceThemeClass}>
    <div className={cn("min-h-screen w-full min-w-0", boardLook.className, look.transparent ? "!bg-transparent" : "bg-background")} style={boardLook.style}>
      {/* BI-64: the padding is inside the measured root, so the posted height is the
          content's whole height and the frame does not scroll by the padding. */}
      <div ref={measured} className="p-2">
      {jwt && data?.embedFilters?.length ? (
        <EmbedFilterBar jwt={jwt} filters={data.embedFilters} onChange={setViewerFilters} />
      ) : null}
      {/* One column on phones like the console; the canvas measures its own
          width and stacks under 640 px (`BI-81`, QA `LH-BI-26-02`). */}
      {state === "loading" ? (
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
          {[0, 1, 2, 3].map((i) => <div key={i} className="h-40 animate-pulse rounded-xl bg-muted/50" />)}
        </div>
      ) : items.length === 0 ? (
        <div className="grid h-40 place-content-center text-sm text-muted-foreground">No charts.</div>
      ) : (
        <>
          <TabBar tabs={data?.tabs ?? []} selected={tab} onSelect={setTabId} />
          <DashboardGrid items={items} layout={data?.layout ?? {}} editable={false} onLayoutChange={() => {}}
            tabs={data?.tabs} tab={tab} phone={data?.phoneLayout} foldKey={data?.board.id} />
        </>
      )}
      {/* BI-26 slice 2 D1: the footer is inside the measured root, so the height
          message includes it. */}
      <footer className="mt-2 flex justify-end border-t border-border pt-1.5">
        <EmbedName look={look} linkBase={linkBase} name={branding.name} />
      </footer>
      </div>
    </div>
    </SurfaceThemeProvider>
    </ReportingProvider>
  );
}
