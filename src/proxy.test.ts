import { describe, expect, it } from "bun:test"
import { NextRequest } from "next/server"
import nextConfig from "../next.config"
import { config, proxy, renderHeaders } from "./proxy"

/**
 * A request with cookies, set through `NextRequest.cookies` rather than the
 * constructor's `headers` option: the happy-dom preload in tests replaces
 * `Request`, so the constructor drops a plain `headers` object there.
 */
function requestWith(url: string, cookies: Record<string, string> = {}): NextRequest {
  const request = new NextRequest(url)
  for (const [name, value] of Object.entries(cookies)) request.cookies.set(name, value)
  return request
}

describe("the PDF print view's headers (BI-1, plan D4)", () => {
  it("matches /render and /embed through SEC-47's every-page matcher", () => {
    const source = (config.matcher[0] as { source: string }).source
    const re = new RegExp(`^${source}$`)
    expect(re.test("/render/dashboard/a.b.c")).toBe(true)
    expect(re.test("/render/chart/a.b.c")).toBe(true)
    expect(re.test("/embed/dashboard/x")).toBe(true)
    expect(re.test("/api/render/data")).toBe(false)
  })

  it("forbids framing, caching, indexing and a referrer for /render/dashboard/<token>", async () => {
    const response = await proxy(new NextRequest("http://console.test:3000/render/dashboard/a.b.c"))
    for (const [name, value] of Object.entries(renderHeaders())) {
      expect(response.headers.get(name)).toBe(value)
    }
    // SEC-47's full policy now covers the print view; it still forbids framing
    // and still lets the page post its token to its own origin.
    const csp = response.headers.get("content-security-policy") ?? ""
    expect(csp).toContain("frame-ancestors 'none'")
    expect(csp).toContain("connect-src 'self'")
    expect(csp).toContain("script-src 'self' 'nonce-")
    expect(response.headers.get("cache-control")).toBe("no-store")
    expect(response.headers.get("referrer-policy")).toBe("no-referrer")
    expect(response.headers.get("x-robots-tag")).toBe("noindex")
  })

  // PR #648 review 1: the frame must be transparent from the first paint, so
  // the layout is told on the request, not after hydration.
  it("marks a transparent embed on the request the root layout renders <html> from", async () => {
    const originalFetch = global.fetch
    global.fetch = (async () =>
      new Response(JSON.stringify({ origins: [], contentSites: [] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      })) as unknown as typeof fetch
    try {
      const transparent = await proxy(
        new NextRequest("http://console.test:3000/embed/dashboard/t?background=transparent"),
      )
      // Next carries request-header overrides to the page render as
      // `x-middleware-request-<name>`; that is the header `layout.tsx` reads.
      expect(transparent.headers.get("x-middleware-request-x-embed-transparent")).toBe("1")

      const opaque = await proxy(new NextRequest("http://console.test:3000/embed/signed/a.b.c"))
      expect(opaque.headers.get("x-middleware-request-x-embed-transparent")).toBeNull()

      // A console page has a session cookie (`WEB-22`); without one the proxy
      // redirects before this path runs.
      const consolePage = await proxy(
        requestWith("http://console.test:3000/dashboards?background=transparent", {
          lh_session: "test-session",
        }),
      )
      expect(consolePage.headers.get("x-middleware-request-x-embed-transparent")).toBeNull()
    } finally {
      global.fetch = originalFetch
    }
  })

  // BI-19 part D (plan D13): the chart image's view runs under the same
  // policy as the PDF view; the PNG path loosens nothing.
  it("gives /render/chart/<token> the same policy and headers as the PDF view", async () => {
    const pdf = await proxy(new NextRequest("http://console.test:3000/render/dashboard/a.b.c"))
    const image = await proxy(new NextRequest("http://console.test:3000/render/chart/a.b.c"))
    const strip = (csp: string | null) => (csp ?? "").replace(/'nonce-[^']+'/g, "'nonce-X'")
    expect(strip(image.headers.get("content-security-policy"))).toBe(
      strip(pdf.headers.get("content-security-policy")),
    )
    expect(image.headers.get("content-security-policy")).toContain("frame-ancestors 'none'")
    for (const [name, value] of Object.entries(renderHeaders())) {
      expect(image.headers.get(name)).toBe(value)
    }
  })
})

// QA LH-WEB-15-04 (SEC-112): Next must not advertise itself, and every
// console page response carries nosniff and a same-origin referrer policy
// beside its CSP.
describe("console security headers (SEC-112)", () => {
  it("turns off Next's x-powered-by header", () => {
    expect(nextConfig.poweredByHeader).toBe(false)
  })

  it("sets nosniff and strict-origin-when-cross-origin on /login and /", async () => {
    const originalFetch = global.fetch
    global.fetch = (async () =>
      new Response(JSON.stringify({ contentSites: [] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      })) as unknown as typeof fetch
    try {
      for (const path of ["/login", "/"]) {
        // `/` is protected and now redirects without a cookie (`WEB-22`); give
        // it a session cookie so this still checks the rendered page response.
        const cookies: Record<string, string> = path === "/" ? { lh_session: "test-session" } : {}
        const response = await proxy(requestWith(`http://console.test:3000${path}`, cookies))
        expect(response.status).toBe(200)
        expect(response.headers.get("x-content-type-options")).toBe("nosniff")
        expect(response.headers.get("referrer-policy")).toBe("strict-origin-when-cross-origin")
        const csp = response.headers.get("content-security-policy") ?? ""
        expect(csp).toContain("frame-ancestors 'none'")
      }
    } finally {
      global.fetch = originalFetch
    }
  })

  it("sets nosniff on embedded pages while keeping the embed frame policy", async () => {
    const originalFetch = global.fetch
    global.fetch = (async () =>
      new Response(JSON.stringify({ origins: [], contentSites: [] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      })) as unknown as typeof fetch
    try {
      const response = await proxy(
        new NextRequest("http://console.test:3000/embed/dashboard/x"),
      )
      expect(response.headers.get("x-content-type-options")).toBe("nosniff")
      expect(response.headers.get("referrer-policy")).toBe("strict-origin-when-cross-origin")
      // The embed page keeps its own frame policy (with no allowed sites the
      // builder answers `frame-ancestors 'self'`), plus the CSP it always had.
      expect(response.headers.get("content-security-policy")).toContain("frame-ancestors")
    } finally {
      global.fetch = originalFetch
    }
  })

  it("keeps no-referrer and adds nosniff on the PDF print view", async () => {
    const response = await proxy(new NextRequest("http://console.test:3000/render/dashboard/a.b.c"))
    expect(response.headers.get("x-content-type-options")).toBe("nosniff")
    expect(response.headers.get("referrer-policy")).toBe("no-referrer")
  })

  it("keeps the /api rewrite out of the page middleware", () => {
    const source = (config.matcher[0] as { source: string }).source
    const re = new RegExp(`^${source}$`)
    expect(re.test("/api/auth/me")).toBe(false)
  })
})

// `WEB-22` / QA `LH-WEB-15-05`: a protected page with no `lh_session` cookie
// is redirected by the proxy to `/login?next=...` before anything renders. A
// present cookie (even a dead one) passes through to the 401 path; public,
// embed, print, health, API, Next and static routes are never redirected.
describe("session-cookie redirect (WEB-22)", () => {
  function stubApi() {
    const originalFetch = global.fetch
    global.fetch = (async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes("/api/embed/frame")) {
        return new Response(JSON.stringify({ origins: [], contentSites: [] }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        })
      }
      return new Response(JSON.stringify({ contentSites: [] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      })
    }) as unknown as typeof fetch
    return () => {
      global.fetch = originalFetch
    }
  }

  it("redirects protected pages without the session cookie and keeps the query string", async () => {
    const originalFetch = global.fetch
    let calls = 0
    global.fetch = (async () => {
      calls += 1
      throw new Error("a redirect must not ask the API")
    }) as unknown as typeof fetch
    try {
      for (const [path, expected] of [
        ["/dashboards/default", "/dashboards/default"],
        ["/catalog", "/catalog"],
        ["/admin/settings?section=email", "/admin/settings?section=email"],
      ] as const) {
        const response = await proxy(new NextRequest(`http://console.test:3000${path}`))
        expect(response.status).toBe(307)
        const location = new URL(response.headers.get("location") ?? "")
        expect(location.pathname).toBe("/login")
        expect(location.searchParams.get("next")).toBe(expected)
        // The redirect is a console response too (`SEC-112`).
        expect(response.headers.get("content-security-policy")).toContain("frame-ancestors 'none'")
        expect(response.headers.get("x-content-type-options")).toBe("nosniff")
        expect(response.headers.get("referrer-policy")).toBe("strict-origin-when-cross-origin")
      }
      expect(calls).toBe(0)
    } finally {
      global.fetch = originalFetch
    }
  })

  it("redirects another cookie name and lookalike public prefixes", async () => {
    const originalFetch = global.fetch
    global.fetch = (async () => {
      throw new Error("a redirect must not ask the API")
    }) as unknown as typeof fetch
    try {
      const otherCookie = await proxy(
        requestWith("http://console.test:3000/dashboards/default", { other: "1" }),
      )
      expect(otherCookie.status).toBe(307)
      expect(new URL(otherCookie.headers.get("location") ?? "").searchParams.get("next")).toBe(
        "/dashboards/default",
      )

      for (const path of ["/login-help", "/apiary", "/healthz"]) {
        const response = await proxy(new NextRequest(`http://console.test:3000${path}`))
        expect(response.status).toBe(307)
        expect(new URL(response.headers.get("location") ?? "").searchParams.get("next")).toBe(path)
      }
    } finally {
      global.fetch = originalFetch
    }
  })

  it("does not redirect public, embed, print, health, API, Next or static routes without a cookie", async () => {
    const restoreFetch = stubApi()
    try {
      for (const path of [
        "/login",
        "/public/dashboard/tok",
        "/embed/dashboard/tok",
        "/embed/signed/a.b.c",
        "/render/dashboard/a.b.c",
        "/render/chart/a.b.c",
        "/render/report/a.b.c",
        "/health",
        "/api/auth/me",
        "/api/health",
        "/favicon.ico",
        "/_next/static/chunks/app.js",
        "/logo-light.svg",
        "/site.webmanifest",
        "/geo/world.geojson",
      ]) {
        const response = await proxy(new NextRequest(`http://console.test:3000${path}`))
        expect(response.status).not.toBe(307)
        expect(response.headers.get("location")).toBeNull()
      }
    } finally {
      restoreFetch()
    }
  })

  it("passes a protected page through when lh_session is present, even when it is dead", async () => {
    const restoreFetch = stubApi()
    try {
      for (const path of ["/dashboards/default", "/catalog", "/admin/settings?section=email"]) {
        const response = await proxy(
          requestWith(`http://console.test:3000${path}`, {
            lh_session: "stale-dead-token",
          }),
        )
        expect(response.status).toBe(200)
        expect(response.headers.get("location")).toBeNull()
        expect(response.headers.get("content-security-policy")).toContain("frame-ancestors 'none'")
        expect(response.headers.get("x-content-type-options")).toBe("nosniff")
        expect(response.headers.get("referrer-policy")).toBe("strict-origin-when-cross-origin")
      }
    } finally {
      restoreFetch()
    }
  })
})
