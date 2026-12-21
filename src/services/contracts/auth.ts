/**
 * Auth contracts — wire shapes shared between `services/clients/auth.ts`
 * and the features that consume it. The `auth.ts` client is the outlier
 * that still holds its login/logout types inline (those are imported
 * directly by `AuthProvider` and the login pages, not through the
 * service registry); only read-only shapes that travel to features via
 * `authService` belong here.
 *
 * Mirrors `lakehouse_store::sessions::SessionRow` in
 * `rust/crates/lakehouse-store/src/sessions.rs` — the `#[serde(rename_all
 * = "camelCase")]` on the Rust struct produces `{ id, userId, userName,
 * createdAt, expiresAt, createdIp, userAgent }` on the wire. Both times are
 * RFC 3339 in UTC with milliseconds (`ADM-14` D11), which every browser's
 * `Date` parses. `userAgent` is the browser at sign-in (`ADM-14` D9) and
 * `null` for a session older than that change. `createdIp` is the normalized
 * client address recorded at sign-in when the trusted proxy named one
 * (`ADM-29`), and `null` only for an older session or a genuinely unknown
 * source, where the page says "Not recorded" rather than showing a wrong one.
 *
 * `current` is additive (`QA LH-ADM-19-02`, ADM-22): the route marks the one
 * row the caller's own cookie belongs to (`routes::auth::SessionView`), so
 * the Sessions tab can say "This session" instead of letting an admin revoke
 * their own browser by mistake. It is a boolean by session id — no token and
 * no token hash is ever on the wire.
 */
/**
 * The modules an operator may switch off for the whole installation
 * (`ADM-5` decision 2, D14): the twelve canonical keys, widened with
 * `string` so a key a newer API sends is never silently discarded.
 * Core surfaces — Home, Data Explorer/catalog, Sources, Administration,
 * Monitoring health and audit — have no key and cannot be switched off.
 */
export type ModuleKey =
  | "assistant"
  | "dashboards"
  | "reports"
  | "embed"
  | "query_studio"
  | "pipelines"
  | "uploads"
  | "governance"
  | "lineage"
  | "alerts"
  | "gold_exports"
  | "intelligence"
  | string;

/**
 * `GET /api/auth/me` (`routes/auth.rs::MeResponse`, `ADM-5` D14). The two
 * disabled lists are empty when nothing is switched off; they are optional
 * here so an older API answer or an existing fixture still reads as
 * "nothing disabled" rather than breaking the session check.
 */
export type AuthMe = {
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
  /** Canonical keys of the modules switched off for this installation (`ADM-5` D14). */
  disabledModules?: ModuleKey[];
  /** Exact `connector_type.name` values switched off for this installation (`ADM-5` D12/D14). */
  disabledConnectorTypes?: string[];
};

export type Session = {
  id: string;
  userId: string;
  userName: string;
  createdAt: string;
  expiresAt: string;
  createdIp: string | null;
  userAgent: string | null;
  current: boolean;
};
/**
 * `POST /api/auth/logout` (`routes/auth.rs`): where the browser should also
 * be sent, so the identity provider's own session ends with this
 * deployment's. `null` when the deployment has no post-logout address or
 * the provider publishes no logout endpoint — then the sign-out ends this
 * deployment's session only.
 */
export type LogoutResult = {
  providerLogoutUrl: string | null;
};
/**
 * `GET /api/auth/password-rules` (`ADM-11` D4): the lengths the server
 * actually enforces, so the invite form states them instead of a guess.
 */
export type PasswordRulesResponse = {
  minLength: number;
  maxLength: number;
};
