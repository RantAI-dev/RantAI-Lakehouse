import type { Metadata } from "next";
import { headers } from "next/headers";
import { geist, geistMono } from "@rantai/design-system/fonts/fonts";
import { ConsoleThemeProvider } from "@/components/app-shell/console-theme-provider";
import { Toaster } from "@rantai/design-system/ui/sonner";
import { TooltipProvider } from "@/components/ui/tooltip";
import { AppFrame } from "@/components/app-shell/app-frame";
import { TableProviders } from "@/components/app-shell/table-providers";
import { AuthProvider } from "@/features/auth/auth-provider";
import { ReactGrabDev } from "@/components/app-shell/react-grab-dev";
import { NONCE_HEADER } from "@/lib/csp";
import { HOME_BACKGROUND_SCRIPT } from "@/lib/home-background";
import { EMBED_TRANSPARENT_CLASS, EMBED_TRANSPARENT_HEADER } from "@/lib/embed-look";
import {
  readWorkspaceBranding,
  workspaceIconLinks,
  workspaceMetadata,
} from "@/lib/workspace-metadata";
import { dashboardFontVariables } from "./fonts";
import "./globals.css";

/**
 * `SEC-47`: every route renders per request.
 *
 * The console's `Content-Security-Policy` carries a fresh nonce for each
 * request (`src/proxy.ts`, `src/lib/csp.ts`), and Next applies that nonce to
 * its own inline bootstrap and chunks only while it renders a page for a
 * request. A page prerendered at build time has no nonce in its scripts, and
 * with `script-src 'strict-dynamic'` a browser refuses every one of them, so
 * the console would not hydrate at all. Reading the nonce below already makes
 * a route request-rendered; this export states the requirement itself, so
 * moving the theme provider does not quietly turn pages static again. It is
 * the price of a nonce policy: no static shell, no CDN page cache.
 */
export const dynamic = "force-dynamic";

/**
 * The tab title and the tab icon belong to the workspace (`ADM-2`, plan
 * decisions 3 and 4): the root layout reads the public branding answer and
 * shows the administrator's own name and icon, and the product's own when
 * none is set.
 *
 * The name is read once per request and shared with the layout body through
 * React's `cache`, so the page's `<head>` and its metadata cost one request.
 */
export async function generateMetadata(): Promise<Metadata> {
  return workspaceMetadata(await readWorkspaceBranding());
}

/**
 * App-wide root layout.
 *
 * Wires up the global providers in this exact order (outer → inner):
 * `ConsoleThemeProvider` (light/dark via next-themes, from the Rantai Design System) →
 * `TooltipProvider` (shadcn tooltips) → `TableProviders` (nuqs URL state +
 * React Query cache for the Advanced Data Table; outside `AuthProvider` so
 * `logout` can clear the cache through `QueryClientContext`, `WEB-22`) →
 * `AuthProvider` (session + route guard) → `SidebarProvider` (collapsible
 * sidebar context). Inside, every page gets the `AppSidebar` on the left and
 * the `AppNavbar` on top, with the routed page rendered inside the
 * `<div className="flex-1 p-4">{children}</div>` container.
 *
 * Fonts (Geist + Geist Mono) and semantic color tokens come from the shared
 * design system so the app matches the RantAI Lakehouse visual identity.
 *
 * Note: This is a server component — keep the body free of client-only state.
 * Theme class (`dark` / light) is applied by next-themes on `<html>`.
 */
export default async function RootLayout({
  children,
}: Readonly<{
  children: React.ReactNode;
}>) {
  // `SEC-47`: Next applies the request's nonce to its own scripts on its own;
  // `next-themes` renders one inline script of its own (the theme class before
  // first paint) and only a nonce passed here lets the browser run it. Without
  // it the page paints light and only switches after hydration.
  const nonce = (await headers()).get(NONCE_HEADER) ?? undefined;
  // `PR #648 review 1`: the proxy marks a transparent embed on the request, so
  // `html` (and `body`, in `globals.css`) is cleared in this server render
  // rather than after hydration, and the frame is transparent from first paint.
  const embedTransparent = (await headers()).get(EMBED_TRANSPARENT_HEADER) === "1";
  const iconLinks = workspaceIconLinks(await readWorkspaceBranding());
  return (
    <html
      lang="en"
      suppressHydrationWarning
      className={`${geist.variable} ${geistMono.variable} ${dashboardFontVariables} font-sans antialiased${embedTransparent ? ` ${EMBED_TRANSPARENT_CLASS}` : ""}`}
    >
      <head>
        <meta name="theme-color" content="#050A30" />
        {/* The favicon is the workspace's own when one is set, else the product's
            files: one per browser colour scheme, light = navy logo, dark = white logo. */}
        {iconLinks.map((link) => (
          <link
            key={`${link.rel}:${link.href}`}
            rel={link.rel}
            href={link.href}
            type={link.type}
            media={link.media}
          />
        ))}
        {/* WEB-17 T5: Home's Background choice is known before the first
            paint, so its loading look shows the band's colour only when
            there will be art (`HOME_BACKGROUND_SCRIPT`, a constant). */}
        <script nonce={nonce} dangerouslySetInnerHTML={{ __html: HOME_BACKGROUND_SCRIPT }} />
      </head>
      {/* Browser extensions (Grammarly, ColorZilla, password managers) put
          their own attributes on <body> before React hydrates; in dev that
          showed as a permanent "1 Issue". This only covers <body>'s own
          attributes, never a mismatch inside it. */}
      <body suppressHydrationWarning>
        <ConsoleThemeProvider nonce={nonce}>
          {/* Micro-interaction audit 2026-11-14 (emil): the first tooltip waits a beat so a
              pointer passing over a toolbar does not flash labels; once one is open, the
              next opens at once (Base UI's `timeout`, 400 ms) with no animation. */}
          <TooltipProvider delay={350}>
            <TableProviders>
              <AuthProvider>
                <AppFrame>{children}</AppFrame>
              </AuthProvider>
            </TableProviders>
            {/* Umpan balik aksi mutasi (simpan/hapus/test) — dipanggil lewat
                `notify` di `@/lib/notify`, bukan `toast()` langsung, supaya
                pesan error ServiceError diterjemahkan seragam. */}
            <Toaster position="bottom-right" richColors closeButton />
            {/* Dev-only: hover an element + ⌘C to copy its source location
                for a coding agent. Compiles away in production builds. */}
            <ReactGrabDev />
          </TooltipProvider>
        </ConsoleThemeProvider>
      </body>
    </html>
  );
}
