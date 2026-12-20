"use client"

import * as React from "react"
import Link from "next/link"
import { useRouter } from "next/navigation"
import { Database, Search } from "lucide-react"

import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { useAuth } from "@/features/auth/auth-provider"
import { GREETING, HERO, HomeFrame } from "./home-frame"
import { greeting } from "./home-ui"
import { useHomeBackground } from "./use-home-background"

export const CATALOG_SEARCH_LABEL = "Search the Data Explorer"

/**
 * Home when the `assistant` module is switched off (`ADM-5` decision 5,
 * `ADM-5-AC12`): the Data Explorer / catalog search takes the chat
 * composer's place. No Copilot provider or hook is mounted here, so the
 * page sends no AI request at all. The search writes the catalog's own
 * `search` URL parameter, the same one the command palette's "See all
 * results" uses.
 */
export function HomeFallback() {
  const router = useRouter()
  const { user, hasPermission } = useAuth()
  const [background] = useHomeBackground()
  const [query, setQuery] = React.useState("")
  const displayName = user?.name?.trim()
  const canCatalog = hasPermission("catalog:read")

  const submit = (event: React.FormEvent) => {
    event.preventDefault()
    const term = query.trim()
    router.push(term ? `/catalog?search=${encodeURIComponent(term)}` : "/catalog")
  }

  return (
    <HomeFrame background={background}>
      <section aria-label="Data Explorer" className={HERO}>
        <h1 className={GREETING}>
          {greeting()}
          {displayName ? `, ${displayName}` : ""}
        </h1>
        <p className="mt-2 text-center text-sm text-muted-foreground">
          AI Copilot is switched off on this installation. Search the Data Explorer instead.
        </p>
        <form role="search" onSubmit={submit} className="mx-auto mt-6 flex max-w-[560px] items-center gap-2">
          <div className="relative min-w-0 flex-1">
            <Search
              aria-hidden
              className="pointer-events-none absolute top-1/2 left-3 size-4 -translate-y-1/2 text-muted-foreground"
            />
            <Input
              type="search"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              aria-label={CATALOG_SEARCH_LABEL}
              placeholder="Search tables, columns, tags, descriptions or owners"
              className="h-11 pl-9"
              autoComplete="off"
            />
          </div>
          <Button type="submit" className="h-11">
            Search
          </Button>
        </form>
        {canCatalog ? (
          <div className="mt-4 flex justify-center">
            <Link
              href="/catalog"
              className="inline-flex items-center gap-1.5 text-sm font-medium text-primary underline-offset-4 hover:underline"
            >
              <Database aria-hidden className="size-4" />
              Browse the catalog
            </Link>
          </div>
        ) : null}
      </section>
    </HomeFrame>
  )
}
