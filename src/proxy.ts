import { NextResponse } from "next/server"
import type { NextRequest } from "next/server"
import {
  ASK_TIMEOUT_MS,
  CSP_HEADER,
  NONCE_HEADER,
  contentSecurityPolicy,
  contentSiteReader,
  newNonce,
} from "@/lib/csp"
import { embedFrame, type EmbedPageToken } from "@/lib/embed-frame"
import { EMBED_TRANSPARENT_HEADER, parseEmbedLook } from "@/lib/embed-look"

/**
 * The console's `Content-Security-Policy` for every page (`SEC-47`), and the
 * embed pages' `frame-ancestors` (`SEC-12`).
 *
 * One policy per request, built by `src/lib/csp.ts` with a fresh nonce: Next
 * reads the nonce back from the request-side header this sets and puts it on
 * its own inline scripts, and `'strict-dynamic'` lets those scripts load the
 * page's chunks. That only happens while a page is rendered per request, so
 * `src/app/layout.tsx` forces dynamic rendering for every route; a page
 * prerendered at build time would carry scripts without a nonce and a browser
 * would refuse all of them.
 *
 * `BI-1`: the PDF print view (`/render/*`) gets the same policy (its
 * `frame-ancestors` is `'none'`, no content site: the Gotenberg container
 * sends no cookie) plus the headers in `renderHeaders`.
 *
 * The sites `img-src` and `frame-src` allow are `BI-16` part B's content
 * sites, so a redirect from an allowed site to anywhere else is refused by
 * the browser:
 *
 * - A console page asks `GET /api/settings/reporting` with the request's own
 *   cookie (the list is one per deployment, but reading it needs a session),
 *   reuses the answer for a minute, and gets no extra site from a failure.
 * - An embed page asks `POST /api/embed/frame` instead, as it already does
 *   for `frame-ancestors`, and gets that board's content sites with it: an
 *   embed visitor has no session, and the whole deployment list is not
 *   theirs to learn (`PR #199 review M SHOULD-FIX BI-16 1`).
 *
 * Both calls fail closed: an unreachable, slow or refusing API, a refused
 * token, or an answer of the wrong shape means `frame-ancestors 'none'` and
 * no site beyond the page's own origin.
 *
 * Neither call is `apiFetch` (`PR #105 review SHOULD-FIX 2`): that is the
 * browser-side choke point — it attaches `X-Tenant` from `localStorage` and
 * turns a `401` into a redirect to `/login` — and neither exists here, where
 * the proxy runs on the server before any page code. The `/api` rewrite in
 * `next.config.ts` applies to a browser navigation, not to a server-side
 * fetch, so this asks `RUST_API_URL` directly (read at run time).
 *
 * `WEB-22` (QA `LH-WEB-15-05`): a protected page requested with no
 * `lh_session` cookie is redirected to `/login?next=<path>` here, before
 * Next renders the layout, instead of letting the browser discover the
 * missing session from `/api/auth/me`'s 401 after the console frame has
 * flashed. A request that carries the cookie passes through even when the
 * session is dead: the API's 401 and the client's session check own that
 * case. The public, share, embed and print surfaces, `/health`, the API and
 * Next rewrites, Next assets and the files in `public/` are never redirected.
 */

/**
 * `WEB-22` / QA `LH-WEB-15-05`: the browser session cookie. Mirrors
 * `SESSION_COOKIE_NAME` in `rust/crates/lakehouse-api/src/auth.rs`;
 * `routes/auth.rs` sets it and clears it with `Max-Age=0`.
 */
const SESSION_COOKIE_NAME = "lh_session"

/**
 * Paths that work without a console session and must never be redirected to
 * `/login` (`WEB-22`, QA `LH-WEB-15-05`).
 *
 * - `/login`: establishes the session.
 * - `/public`, `/embed`, `/render`: token-only surfaces shared outside the
 *   console, mirroring `PUBLIC_PREFIXES` in
 *   `src/features/auth/auth-provider.tsx` (`BI-1`, `SEC-12`).
 * - `/health`: kept out of the redirect as `WEB-22` requires; an anonymous
 *   visit still reaches the client's session guard.
 * - `/api`, `/_next`: the Rust service rewrite and Next's own assets.
 *
 * A prefix matches only itself and its subpaths, so lookalikes such as
 * `/login-help` or `/apiary` stay protected.
 */
const NON_SESSION_PREFIXES = [
  "/login",
  "/public",
  "/embed",
  "/render",
  "/health",
  "/api",
  "/_next",
] as const

/**
 * Extensions of static files Next serves from `public/` (logos, `/geo/*.geojson`,
 * `site.webmanifest`) and its own asset pipeline. They carry no session and
 * must never redirect to `/login`: the sign-in page's own logo and background
 * are among them.
 */
const STATIC_ASSET_EXTENSIONS: ReadonlySet<string> = new Set([
  ".avif",
  ".css",
  ".gif",
  ".geojson",
  ".ico",
  ".jpeg",
  ".jpg",
  ".js",
  ".json",
  ".map",
  ".mjs",
  ".mp4",
  ".otf",
  ".png",
  ".svg",
  ".ttf",
  ".txt",
  ".wasm",
  ".webm",
  ".webmanifest",
  ".webp",
  ".woff",
  ".woff2",
  ".xml",
])

function underPrefix(pathname: string, prefix: string): boolean {
  return pathname === prefix || pathname.startsWith(`${prefix}/`)
}

/** Whether `pathname` names a static file rather than a console page (`WEB-22`). */
export function isStaticAssetPath(pathname: string): boolean {
  const slash = pathname.lastIndexOf("/")
  const file = pathname.slice(slash + 1)
  const dot = file.lastIndexOf(".")
  return dot > 0 && STATIC_ASSET_EXTENSIONS.has(file.slice(dot).toLowerCase())
}

/** Whether `pathname` works without a session and must not redirect to `/login` (`WEB-22`). */
export function isNonSessionPath(pathname: string): boolean {
  if (pathname === "/favicon.ico") return true
  return (
    NON_SESSION_PREFIXES.some((prefix) => underPrefix(pathname, prefix)) ||
    isStaticAssetPath(pathname)
  )
}

/** The API this console serves; the same target `next.config.ts` rewrites `/api` to. */
function apiBase(): string {
  return process.env.RUST_API_URL ?? "http://localhost:8080"
}

/** `POST /api/embed/frame`: the page's allowed framing sites and content sites. */
async function askFrame(token: EmbedPageToken): Promise<unknown> {
  const res = await fetch(`${apiBase()}/api/embed/frame`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ [token.kind]: token.value }),
    cache: "no-store",
    signal: AbortSignal.timeout(ASK_TIMEOUT_MS),
  })
  return res.ok ? await res.json() : null
}

/**
 * `GET /api/settings/reporting` with the visitor's cookie. `contentSiteReader`
 * owns the timeout, the one-minute cache and the fail-closed answer; an
 * anonymous request has no cookie, gets `401` and no extra site.
 */
const readContentSites = contentSiteReader((cookie, signal) =>
  fetch(`${apiBase()}/api/settings/reporting`, {
    headers: cookie === "" ? undefined : { cookie },
    cache: "no-store",
    signal,
  }),
)

/** Whether `pathname` is (or is under) the PDF print view (`BI-1`). */
function isRenderPath(pathname: string): boolean {
  return pathname === "/render" || pathname.startsWith("/render/")
}

/** Whether `pathname` is (or is under) the embed pages, which get the board's own list. */
function isEmbedPath(pathname: string): boolean {
  return pathname === "/embed" || pathname.startsWith("/embed/")
}

/**
 * `BI-1`: the PDF print view (`/render/dashboard/<token>`) is opened by the
 * Gotenberg container with a 2-minute token in the address. It must not be
 * framed, cached, indexed, or leak the token in a `Referer`; the headers say
 * so. Nothing here asks the API: the page itself posts the token to
 * `POST /api/render/data`.
 */
export function renderHeaders(): Record<string, string> {
  return {
    "Cache-Control": "no-store",
    "Referrer-Policy": "no-referrer",
    "X-Robots-Tag": "noindex",
  }
}

export async function proxy(request: NextRequest) {
  const nonce = newNonce()
  const development = process.env.NODE_ENV === "development"
  const { pathname } = request.nextUrl

  // `WEB-22` / QA `LH-WEB-15-05`: no session cookie, protected page. Redirect
  // to the sign-in page with the original path and query before Next renders
  // the layout; otherwise the browser sees the app frame until `/api/auth/me`
  // answers 401. A present cookie (even a dead one) falls through to the 401
  // path, where the client shows no frame until the session is known.
  if (!request.cookies.has(SESSION_COOKIE_NAME) && !isNonSessionPath(pathname)) {
    const next = `${pathname}${request.nextUrl.search}`
    const loginUrl = new URL("/login", request.url)
    loginUrl.searchParams.set("next", next)
    // The redirect is still a console response: keep the same fail-closed
    // policy and security headers as a rendered page (`SEC-112`). The login
    // page builds its own nonce policy when the browser follows it.
    const redirect = NextResponse.redirect(loginUrl, 307)
    redirect.headers.set(CSP_HEADER, contentSecurityPolicy({ nonce, development }))
    redirect.headers.set("X-Content-Type-Options", "nosniff")
    redirect.headers.set("Referrer-Policy", "strict-origin-when-cross-origin")
    return redirect
  }

  let policy: string
  let embedTransparent = false
  if (isRenderPath(pathname)) {
    // `BI-1`: the print view is opened by Gotenberg with a 2-minute token in the
    // address and no session, so there is no content-site list to read (the
    // call would only be a `401`). Same builder as every page, so SEC-47's
    // script, connect and frame rules apply; `frame-ancestors` stays `'none'`.
    policy = contentSecurityPolicy({ nonce, development })
  } else if (isEmbedPath(pathname)) {
    const frame = await embedFrame(pathname, askFrame)
    policy = contentSecurityPolicy({
      nonce,
      development,
      contentSites: frame.contentSites,
      frameAncestors: frame.origins,
    })
    // `PR #648 review 1`: an embed that asks for a transparent background must
    // be transparent from the first paint, not from hydration. The root layout
    // sees this request header and puts `embed-transparent` on `<html>`; the
    // look is read by the same function the embed pages use.
    embedTransparent = parseEmbedLook({
      background: request.nextUrl.searchParams.get("background") ?? undefined,
    }).transparent
  } else {
    policy = contentSecurityPolicy({
      nonce,
      development,
      contentSites: await readContentSites(request.headers.get("cookie") ?? ""),
    })
  }

  const requestHeaders = new Headers(request.headers)
  // The guide's request-side copy: Next parses the nonce from the policy
  // header, and app code can read it from `x-nonce` for a `<Script>` of its
  // own (the console renders none today).
  requestHeaders.set(NONCE_HEADER, nonce)
  requestHeaders.set(CSP_HEADER, policy)
  // Read back by `src/app/layout.tsx` on `<html>` (`PR #648 review 1`).
  if (embedTransparent) requestHeaders.set(EMBED_TRANSPARENT_HEADER, "1")
  const response = NextResponse.next({ request: { headers: requestHeaders } })
  response.headers.set(CSP_HEADER, policy)
  // `SEC-112` (QA `LH-WEB-15-04`): every console page response declares its
  // content types (no MIME sniffing) and keeps cross-origin referrers to the
  // origin only. The PDF print view overrides Referrer-Policy to
  // `no-referrer` below because its address carries a render token.
  response.headers.set("X-Content-Type-Options", "nosniff")
  response.headers.set("Referrer-Policy", "strict-origin-when-cross-origin")
  if (isRenderPath(pathname)) {
    for (const [name, value] of Object.entries(renderHeaders())) response.headers.set(name, value)
  }
  return response
}

/*
 * Every page, not the API's own answers (`/api` is the Rust service), not
 * Next's compiled assets, and not a prefetch — a prefetch is a payload, never
 * a document, and asking the settings API for one would double the calls per
 * navigation (Next's CSP guide recommends the same filter).
 */
export const config = {
  matcher: [
    {
      source: "/((?!api|_next/static|_next/image|favicon.ico).*)",
      missing: [
        { type: "header", key: "next-router-prefetch" },
        { type: "header", key: "purpose", value: "prefetch" },
      ],
    },
  ],
}
