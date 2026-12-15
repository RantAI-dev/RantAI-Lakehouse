import type { LogoutResult, PasswordRulesResponse, Session } from "../contracts/auth";
import { apiFetch } from "../http";
import { ServiceError } from "../errors";

/**
 * Auth client — wraps `/api/auth/*` (Task 3.2 backend, Task 3.3 frontend).
 * The login/logout/me/change-password methods are NOT a `services/index.ts`
 * domain (no mock counterpart makes sense for authentication), so they are
 * imported directly by `AuthProvider` and the login/change-password pages
 * rather than registered in the swap table.
 *
 * `providers` IS registered — the SSO admin page reads it via
 * `authService.providers`, and the page has no other way to ask "is OIDC
 * configured on this deployment" (`routes/auth.rs:731`). `passwordRules`
 * is registered too (`WEB-7`): the Invite user page states the lengths the
 * server enforces. Those two are the read-only, page-shaped auth methods the
 * rest of the service registry follows.
 */

/** Mirrors `MeResponse` from `rust/crates/lakehouse-api/src/routes/auth.rs`. */
export type AuthUser = {
  id: string;
  name: string;
  email: string | null;
  roles: string[];
  permissions: string[];
  /**
   * True while the session still owes a password change: it was minted from a
   * temporary credential (an invite, or an administrator's reset) and the API
   * refuses every other route until the rotation completes
   * (`auth_gate`'s `must_change_password` rule).
   *
   * QA LH-ADM-11-03 (ADM-20): the console reads this before it mounts a page,
   * so the person is sent to the password screen rather than meeting a
   * "password rotation required" 403 on every page they open.
   */
  mustChangePassword: boolean;
  // Slim {id, name, slug} view of every tenant the caller belongs to —
  // matches `lakehouse_store::identity::TenantSummary` exactly, so a
  // tenant-switcher can render a label without a second round trip.
  // Empty for a service principal or when the follow-up read fails.
  tenants: { id: string; name: string; slug: string }[];
};

/** Mirrors `LoginResponse`. */
export type LoginResult = {
  id: string;
  name: string;
  mustChangePassword: boolean;
};

async function parse<T>(res: Response, fallback: string): Promise<T> {
  const json = await res.json().catch(() => null);
  if (!res.ok) {
    if (res.status === 401) {
      // Same message regardless of *why* — non-enumeration mirrors the
      // backend's own guarantee (see `routes/auth.rs`'s module doc
      // comment): never reveal "no such email" vs "wrong password".
      throw new ServiceError("permission_denied", json?.error ?? "Invalid username/email or password.");
    }
    if (res.status === 400 || res.status === 422) {
      throw new ServiceError("invalid_request", json?.error ?? fallback);
    }
    throw new ServiceError("unavailable", json?.error ?? fallback);
  }
  return json as T;
}

export async function login(identifier: string, password: string): Promise<LoginResult> {
  const res = await apiFetch("/api/auth/login", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ identifier, password }),
  });
  if (res.status === 429) {
    const json = await res.json().catch(() => null);
    const retryAfterRaw = res.headers.get("Retry-After");
    const retryAfterSecs = retryAfterRaw ? parseInt(retryAfterRaw, 10) || undefined : undefined;
    const message = json?.error ?? "Too many sign-in attempts.";
    throw new ServiceError("too_many_requests", message, 429, retryAfterSecs);
  }
  return parse<LoginResult>(res, "Login failed.");
}

export async function logout(): Promise<LogoutResult | null> {
  // Best-effort: even if this fails (network blip, already-expired
  // session) the caller clears local state and navigates to /login anyway.
  // The answer names the provider's own logout address, so the provider's
  // session ends with this deployment's — without it, the provider still
  // holds the session it created for this browser and the next sign-in is
  // answered from it.
  const res = await apiFetch("/api/auth/logout", { method: "POST" }).catch(() => null);
  if (!res || !res.ok) return null;
  const body = (await res.json().catch(() => null)) as LogoutResult | null;
  return body?.providerLogoutUrl ? body : null;
}

export async function me(signal?: AbortSignal): Promise<AuthUser> {
  const res = await apiFetch("/api/auth/me", { signal });
  return parse<AuthUser>(res, "Failed to load session.");
}

export async function changePassword(input: {
  oldPassword?: string;
  newPassword: string;
}): Promise<void> {
  const res = await apiFetch("/api/auth/change-password", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(input),
  });
  await parse<unknown>(res, "Failed to change password.");
}

/**
 * Mirrors `ProvidersResponse` from `routes/auth.rs:706-711` — the
 * `camelCase` rename is enforced by the Rust struct's
 * `#[serde(rename_all = "camelCase")]`, so the wire shape is
 * `{ oidc: boolean; providerName: string | null }`. `providerName` is
 * `null` when `oidc` is `false` (the route never sets one without the
 * other), so consumers can treat `oidc === false` as the not-configured
 * signal and ignore `providerName` in that branch.
 */
export type ProvidersResponse = {
  oidc: boolean;
  providerName: string | null;
};

/**
 * `GET /api/auth/providers`. The OIDC runtime flag
 * is read off the API process's in-memory `AuthState`/`Config`, so the
 * SSO admin page can never drift from the
 * backend's real state the way a build-time flag could.
 */
export async function providers(signal?: AbortSignal): Promise<ProvidersResponse> {
  const res = await apiFetch("/api/auth/providers", { signal });
  return parse<ProvidersResponse>(res, "Failed to load SSO providers.");
}

/**
 * `GET /api/auth/sessions`. The route is the
 * ownership-aware listing: a caller without `identity:sessions:manage`
 * gets only their own live browser sessions; an admin gets all of them
 * (see `routes/auth.rs::sessions` and `lakehouse_store::sessions::list_
 * sessions_for_caller`). Wire shape is `SessionRow`'s
 * `camelCase` serialization — see `services/contracts/auth.ts`.
 */
export async function listSessions(signal?: AbortSignal): Promise<Session[]> {
  const res = await apiFetch("/api/auth/sessions", { signal });
  return parse<Session[]>(res, "Failed to load sessions.");
}

/**
 * `DELETE /api/auth/sessions/{id}`. The route is
 * 404-uniform for foreign ids, missing ids, and already-revoked ids
 * (non-enumeration); from the client's point of view
 * a 404 on revoke means "nothing to refresh, the row is gone or was
 * never yours," which we surface by letting `apiFetch`'s 404 drive the
 * `errorFor` mapping below.
 */
export async function deleteSession(id: string, signal?: AbortSignal): Promise<void> {
  const res = await apiFetch(`/api/auth/sessions/${encodeURIComponent(id)}`, {
    method: "DELETE",
    signal,
  });
  if (!res.ok) {
    const json = await res.json().catch(() => null);
    if (res.status === 404) {
      throw new ServiceError("not_found", json?.error ?? "Session not found.");
    }
    throw new ServiceError("unavailable", json?.error ?? "Failed to revoke session.");
  }
}

/**
 * `GET /api/auth/password-rules` (ADM-11 D4).
 */
export async function passwordRules(signal?: AbortSignal): Promise<PasswordRulesResponse> {
  const res = await apiFetch("/api/auth/password-rules", { signal });
  return parse<PasswordRulesResponse>(res, "Failed to load password rules.");
}
