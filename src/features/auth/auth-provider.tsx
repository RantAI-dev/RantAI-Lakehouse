"use client";

import * as React from "react";
import { usePathname, useRouter } from "next/navigation";
import * as authClient from "@/services/clients/auth";
import type { AuthUser } from "@/services/clients/auth";
import type { ModuleKey } from "@/services/contracts/auth";
import { clearActiveTenantId, readActiveTenantId, writeActiveTenantId } from "@/services/http";
import { isModuleDisabledIn } from "@/lib/modules";
// The sidebar's remembered Dashboards row holds a title, so it is scoped to
// the signed-in person here, next to the tenant key (PR #541 review
// SHOULD-FIX 1). A browser-storage concern of the session, not a dashboard
// read, so it is imported from its module rather than through `@/services`.
import { forgetRow, setRowOwner } from "@/features/dashboards/dashboards-row";
import { forgetAllRuns } from "@/features/queries/studio-run-store";

/**
 * Route prefixes reachable without a session. Kept in sync with
 * `AppFrame`'s own chrome-bypass check (`app-frame.tsx`) and with what the
 * Rust backend treats as public (`GET /health`, `GET
 * /api/public/dashboard/{token}`, `POST /api/embed/data`) — see
 * `rust/crates/lakehouse-api/src/routes/mod.rs`'s public route table.
 *
 * `/login` is public by construction (that's the page that establishes a
 * session). `/public` and `/embed` back the two product surfaces meant to
 * be shared with people who never sign in (Metabase-style public dashboard
 * links and embeds) — gating them would silently break that feature.
 *
 * `/render` is the PDF print view (`BI-1`): the Gotenberg container that makes
 * the PDF has no session, so the page reads its data with a render token in
 * the address (`POST /api/render/data`) and renders without the console chrome.
 */
const PUBLIC_PREFIXES = ["/login", "/public", "/embed", "/render"];

export function isPublicPath(pathname: string): boolean {
  return PUBLIC_PREFIXES.some((p) => pathname === p || pathname.startsWith(`${p}/`));
}

/**
 * Surfaces that read with their own share/embed/render token and never have a
 * console session: `/public`, `/embed` and `/render`. Unlike `/login`, they do
 * not probe `GET /api/auth/me` — an anonymous viewer would only fill the host
 * page's console with 401s (`BI-81`, QA `LH-BI-26-02`), and the embed already
 * loads its data through the token-only public route.
 */
const TOKEN_ONLY_PREFIXES = ["/public", "/embed", "/render"];

export function isTokenOnlyPath(pathname: string): boolean {
  return TOKEN_ONLY_PREFIXES.some((p) => pathname === p || pathname.startsWith(`${p}/`));
}

/**
 * The write permissions the assistant's write tools are gated on (AI-49,
 * derived from `routes/ai/registry.rs`'s non-Read `ToolSpec`s). A role that
 * holds none of them is read-only through the assistant, even when it holds
 * `assistant:use`: Build mode would only ever offer refusals. Read-only
 * permissions that some write tools happen to use (`query:read` for
 * `save_query`, `dashboard:read` for a report subscription) are deliberately
 * not here — a role with only those stays in Ask.
 */
export const ASSISTANT_WRITE_PERMISSIONS = [
  "dashboard:write",
  "metric:write",
  "pipeline:write",
  "alert:write",
  "connector:manage",
  "workload:cancel",
  "policy:write",
  "governance:write",
] as const

/**
 * Whether the signed-in person may use Build mode through the assistant:
 * `assistant:use` and at least one write permission the assistant's write
 * tools need. The server still filters every tool by permission and refuses
 * at the dispatch gate; this keeps the console from offering a Build switch
 * whose every write would be refused (AI-49, QA `LH-BLD-1-11`).
 */
export function canBuildAssistant(hasPermission: (permission: string) => boolean): boolean {
  return (
    hasPermission("assistant:use") &&
    ASSISTANT_WRITE_PERMISSIONS.some((permission) => hasPermission(permission))
  )
}

/**
 * Where a session with a password rotation pending is sent (`ADM-20`,
 * QA LH-ADM-11-03). The page is the console's own change-password form, which
 * renders the forced variant (no current-password field) for such a session;
 * it is the same screen the sign-in page shows inline after a login that
 * answers `mustChangePassword`.
 */
export const PASSWORD_CHANGE_PATH = "/account/change-password";

export type AuthStatus = "loading" | "authenticated" | "unauthenticated";

// The active-tenant key and its read/write helpers live in `@/services/http`,
// next to `apiFetch`, which reads them to set `X-Tenant`. Re-exported here so
// existing importers of this module keep working without a second
// definition that could drift from the reader.
export {
  ACTIVE_TENANT_STORAGE_KEY,
  clearActiveTenantId,
  readActiveTenantId,
  writeActiveTenantId,
} from "@/services/http";

/**
 * Which tenant the signed-in person acts as (`ADM-15`, #483 review, D4): the
 * stored one when it is still theirs, otherwise the first they belong to,
 * otherwise none.
 *
 * One function decides, used by `load()` and by the context value, so
 * `activeTenantId` can never name a tenant the person is not in — the server
 * answers `404` for such a header (`tenant_scope.rs`). Writing the first
 * tenant when nothing (or a stale value) is stored goes one step past "ignore
 * it": with nothing stored the console shows `me.tenants[0]` and sends no
 * header, while the server takes the first of `principal.tenant_ids`, and the
 * two lists are not in the same order.
 */
export function resolveActiveTenant(
  stored: string | null,
  tenants: readonly { id: string }[]
): string | null {
  if (stored !== null && tenants.some((t) => t.id === stored)) return stored;
  return tenants[0]?.id ?? null;
}

type AuthContextValue = {
  user: AuthUser | null;
  status: AuthStatus;
  /** True once `roles`/`permissions` are known to be authoritative (i.e. not mid-initial-load). */
  hasPermission: (permission: string) => boolean;
  hasRole: (role: string) => boolean;
  refresh: () => Promise<void>;
  logout: () => Promise<void>;
  /**
   * The tenant the caller is currently acting as — the one they last picked
   * through the navbar's `TenantSwitcher` (persisted in `localStorage` as
   * `lh_active_tenant`) when it is still theirs, otherwise the first tenant
   * they belong to, otherwise `null` (`ADM-15`, #483 review).
   *
   * Always one of the signed-in person's own tenants, or `null`: [`load`]
   * corrects the stored value against `GET /api/auth/me` before the tree
   * renders, and [`resolveActiveTenant`] is what both read through.
   */
  activeTenantId: string | null;
  /**
   * Persist `id` as the active tenant and update the in-memory value so
   * the next render of every `useAuth()` consumer reflects the choice.
   * The navbar's `TenantSwitcher` wires `onSwitch` to this AND to a
   * `router.refresh()` (see `app-navbar.tsx`) — every tenant-scoped
   * list route reads `X-Tenant` at request time, so a
   * client-side re-filter would be dishonest (it would still be showing
   * data fetched under the OLD tenant's scope until the next real
   * request), which is why we force a server refetch instead.
   */
  setActiveTenant: (id: string) => void;
  /**
   * `ADM-5` D14: the modules the installation's operator switched off in
   * `.env`, read from `GET /api/auth/me` on every page load. `[]` when
   * nothing is off, while loading, and for an older API that omits the lists.
   */
  disabledModules: ModuleKey[];
  /** `ADM-5` D12/D14: the connector type names switched off for the installation (`[]` when none). */
  disabledConnectorTypes: string[];
  /** Whether `module` is switched off for this installation, including the dashboards→reports/embed rule (D6). */
  isModuleDisabled: (module: ModuleKey) => boolean;
};

const EMPTY_DISABLED_MODULES: ModuleKey[] = [];
const EMPTY_DISABLED_CONNECTOR_TYPES: string[] = [];

const AuthContext = React.createContext<AuthContextValue | null>(null);

/**
 * Mirrors `PermissionSet::has` (`rust/crates/lakehouse-auth/src/
 * permissions.rs`): a granted token is `"resource:action"`, and either half
 * may be a `"*"` wildcard (a Platform Admin's set is the single token
 * `"*:*"`). A plain string-equality check against `user.permissions` would
 * make every gate here silently always-hidden for that role, since
 * `"identity:write" !== "*:*"` — this reimplements the same
 * wildcard-aware match the backend's `AuthenticatedPrincipal` extractor
 * uses to decide 403s, so the UI's "hide it" and the server's "reject it"
 * agree on the same principal.
 */
function permissionGrants(granted: string, requested: string): boolean {
  const g = granted.split(":");
  const r = requested.split(":");
  if (g.length !== 2 || r.length !== 2) return granted === requested;
  const [gResource, gAction] = g;
  const [rResource, rAction] = r;
  return (gResource === "*" || gResource === rResource) && (gAction === "*" || gAction === rAction);
}

/**
 * Loads `GET /api/auth/me` once on mount and exposes the current principal
 * to the whole tree. Also owns route protection: any non-public path
 * rendered while `status === "unauthenticated"` bounces to
 * `/login?next=<path>` (see the effect below) — this is a client-side
 * redirect, so `AppFrame` additionally withholds the authenticated chrome
 * while `status` is `"loading"`/`"unauthenticated"` to avoid a flash of
 * console UI before the redirect lands (see `app-frame.tsx`).
 */
export function AuthProvider({ children }: { children: React.ReactNode }) {
  const pathname = usePathname() ?? "/";
  const router = useRouter();
  const [user, setUser] = React.useState<AuthUser | null>(null);
  const [status, setStatus] = React.useState<AuthStatus>("loading");
  // The locally-persisted active tenant id, as the last session check resolved
  // it (`ADM-15`): `null` until `load()` answers, because nothing may be read
  // or trusted before the session says whose it is. Written by `load()` when
  // the stored value is corrected, by `setActiveTenant` when the navbar picks
  // a tenant, and by `logout` when the key is cleared.
  const [storedActiveTenantId, setStoredActiveTenantId] = React.useState<string | null>(null);

  const load = React.useCallback(async () => {
    try {
      const me = await authClient.me();
      // ADM-15 (#483 review, D4): after the session answers, the stored tenant
      // is one of this person's, or absent — another person's left-over value
      // is replaced by their first tenant before anything renders. The storage
      // write comes first: `apiFetch` reads storage on every call, and pages
      // render the moment `status` flips.
      const stored = readActiveTenantId();
      const resolved = resolveActiveTenant(stored, me.tenants);
      if (resolved === null) clearActiveTenantId();
      else if (resolved !== stored) writeActiveTenantId(resolved);
      setStoredActiveTenantId(resolved);
      // PR #541 review SHOULD-FIX 1: the remembered Dashboards row is this
      // person's only; another person's left-over entry is removed before the
      // sidebar renders.
      setRowOwner(me.id);
      setUser(me);
      setStatus("authenticated");
    } catch {
      // D5: a failed session check (no session, or the network) changes
      // nothing in storage — the person's own choice survives their next
      // sign-in, and the next person's session check corrects it anyway.
      // The same for the remembered Dashboards row: kept, but shown to nobody
      // until a session names its owner (PR #541 review SHOULD-FIX 1).
      setRowOwner(null);
      setUser(null);
      setStatus("unauthenticated");
    }
  }, []);

  const tokenOnlyPath = isTokenOnlyPath(pathname);
  React.useEffect(() => {
    // Token-only surfaces (`/embed/*`, `/public/*`, `/render/*`) have no
    // session to check; skip the `/api/auth/me` probe so an anonymous embed
    // does not log three 401s in the host console (`BI-81`, QA `LH-BI-26-02`).
    if (tokenOnlyPath) {
      setUser(null);
      setStatus("unauthenticated");
      return;
    }
    // Ordinary route changes inside the console must not re-probe the
    // session on every navigation; only entering or leaving a token-only
    // surface changes whether the one load applies.
    void load();
  }, [load, tokenOnlyPath]);

  // Redirect-to-login for protected paths. Skipped entirely on public
  // paths so `/public/dashboard/*` and `/embed/*` stay reachable logged
  // out — see `PUBLIC_PREFIXES` above.
  React.useEffect(() => {
    if (status !== "unauthenticated") return;
    if (isPublicPath(pathname)) return;
    const next = pathname === "/" ? "" : `?next=${encodeURIComponent(pathname)}`;
    router.replace(`/login${next}`);
  }, [status, pathname, router]);

  // QA LH-ADM-11-03 (ADM-20): a session minted from a temporary credential
  // reaches only the page that changes it. Every other page's requests are
  // refused by the API with "password rotation required", which the page then
  // shows as a permission problem ("Ask a workspace admin") — the one thing
  // the person can fix themselves is a password change, so send them there.
  // `/login` is public and decides the same way in its own effect.
  const rotationPending = user?.mustChangePassword === true;
  React.useEffect(() => {
    if (status !== "authenticated" || !rotationPending) return;
    if (pathname === PASSWORD_CHANGE_PATH || isPublicPath(pathname)) return;
    router.replace(PASSWORD_CHANGE_PATH);
  }, [status, rotationPending, pathname, router]);

  const logout = React.useCallback(async () => {
    // ADM-15 (#483 review, D5): the key goes before the request, so it is gone
    // even when that request never returns — otherwise the next person to sign
    // in on this browser would start in this person's tenant.
    clearActiveTenantId();
    // PR #541 review SHOULD-FIX 1: the remembered Dashboards row names the
    // last dashboard or report this person opened; it goes with them, for the
    // same reason and at the same moment.
    forgetRow();
    setRowOwner(null);
    // QS-18 (d): the Studio's results can hold governed rows and are kept in
    // memory for the session only; they go at the same moment.
    forgetAllRuns();
    const result = await authClient.logout();
    setStoredActiveTenantId(null);
    setUser(null);
    setStatus("unauthenticated");
    // The identity provider keeps its own session for this browser: without
    // ending it there, the next sign-in is answered from it and lands on the
    // account that signed in last, with no choice offered. The server names
    // the provider's logout address when it has one; the browser goes there
    // too, and the provider sends it back to the sign-in page.
    if (result?.providerLogoutUrl) {
      window.location.assign(result.providerLogoutUrl);
      return;
    }
    router.push("/login");
  }, [router]);

  const setActiveTenant = React.useCallback(
    (id: string) => {
      // ADM-15 (#483 review, D7): a tenant the person is not in is not a
      // choice. The switcher lists only their own, so this is a guard.
      if (!user?.tenants.some((t) => t.id === id)) return;
      writeActiveTenantId(id);
      setStoredActiveTenantId(id);
    },
    [user]
  );

  // `ADM-5` D14: older API answers and fixtures omit the disabled lists;
  // treating an absent list as empty keeps every existing session and test
  // working with nothing switched off.
  const disabledModules = user?.disabledModules ?? EMPTY_DISABLED_MODULES;
  const disabledConnectorTypes = user?.disabledConnectorTypes ?? EMPTY_DISABLED_CONNECTOR_TYPES;

  const value = React.useMemo<AuthContextValue>(
    () => ({
      user,
      status,
      hasPermission: (permission) => (user?.permissions ?? []).some((g) => permissionGrants(g, permission)),
      hasRole: (role) => user?.roles.includes(role) ?? false,
      refresh: load,
      logout,
      // One rule for "which tenant": the stored choice when it is still theirs,
      // else their first, else none — and `null` until the session answered,
      // so no page can act on a value the person's membership has not
      // confirmed (`ADM-15`, #483 review).
      activeTenantId: user ? resolveActiveTenant(storedActiveTenantId, user.tenants) : null,
      setActiveTenant,
      disabledModules,
      disabledConnectorTypes,
      isModuleDisabled: (module) => isModuleDisabledIn(disabledModules, module),
    }),
    [user, status, load, logout, storedActiveTenantId, setActiveTenant, disabledModules, disabledConnectorTypes]
  );

  return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
}

/** Read the current principal / auth status. Must be used under `AuthProvider` (mounted in the root layout). */
export function useAuth(): AuthContextValue {
  const ctx = React.useContext(AuthContext);
  if (!ctx) throw new Error("useAuth must be used within AuthProvider");
  return ctx;
}

/**
 * The auth context when present, `null` otherwise. Used by the Copilot Tools
 * menu and similar leaf widgets that existing unit tests render without the
 * provider: outside the shell there is no installation switch to apply, so
 * the caller sees every capability as on.
 */
export function useOptionalAuth(): AuthContextValue | null {
  return React.useContext(AuthContext);
}
