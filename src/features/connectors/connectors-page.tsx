"use client"

import { useCallback, useMemo, useState } from "react"
import Link from "next/link"
import { usePathname, useRouter, useSearchParams } from "next/navigation"
import { PlusIcon, UploadIcon } from "lucide-react"
import { DataTable } from "@/components/data-table/data-table"
import { DataTableAdvancedToolbar } from "@/components/data-table/data-table-advanced-toolbar"
import { DataTableSearch } from "@/components/data-table/data-table-search"
import { PageHeader } from "@/components/patterns/page-header"
import {
  EmptyState,
  ErrorState,
  LoadingSkeleton,
} from "@/components/patterns/page-states"
import { Button } from "@/components/ui/button"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { useDataTable } from "@/hooks/use-data-table"
import { useService } from "@/hooks/use-service"
import { useTableUrlState } from "@/hooks/use-table-url-state"
import { filterDataClientSide } from "@/lib/data-table"
import { connectorService } from "@/services"
import { getConnectorColumns } from "./connectors-columns"
import { UploadsPanel } from "./uploads-panel"

/**
 * The "Connectors" tab: the list. A connector opens on its own page,
 * `/connectors/<id>`, from its name, the row menu, or a press anywhere on its
 * row (plan `docs/superpowers/plans/2026-10-05-connector-detail-page.md`).
 */
function ConnectorsTab({ disabledConnectorTypes = [] }: { disabledConnectorTypes?: readonly string[] }) {
  const router = useRouter()
  const state = useService((s) => connectorService.listConnectors(s), [])

  // `ADM-5` D14: the list's "Switched off" badge follows both the API flag
  // and the session's switched-off type names.
  const columns = useMemo(() => getConnectorColumns(disabledConnectorTypes), [disabledConnectorTypes])

  const tableUrlState = useTableUrlState()
  const filteredData = useMemo(
    () =>
      filterDataClientSide(state.data ?? [], {
        search: tableUrlState.search,
        searchFields: [
          (c) => c.name,
          (c) => c.type,
          (c) => c.tenant,
          (c) => c.environment,
        ],
        filters: tableUrlState.filters,
        joinOperator: tableUrlState.joinOperator,
      }),
    [state.data, tableUrlState.search, tableUrlState.filters, tableUrlState.joinOperator]
  )

  const { table } = useDataTable({
    data: filteredData,
    columns,
    enableAdvancedFilter: true,
    paginationMode: "infinite",
    manualPagination: false,
    manualSorting: false,
    manualFiltering: true,
    persistKey: "/connectors",
    initialState: {
      columnPinning: { right: ["actions"] },
    },
    getRowId: (row) => row.id,
  })

  return (
    <div className="flex flex-col gap-4">
      {state.status === "loading" ? <LoadingSkeleton /> : null}
      {state.status === "error" ? (
        <ErrorState error={state.error} onRetry={state.reload} />
      ) : null}
      {state.status === "success" && (state.data?.length ?? 0) === 0 ? (
        <EmptyState
          title="No connectors"
          description="Add a source or sink to start ingesting and delivering data."
          action={
            <Button size="sm" render={<Link href="/connectors/create" />}>
              New Connector
            </Button>
          }
        />
      ) : null}
      {state.status === "success" && (state.data?.length ?? 0) > 0 ? (
        <div className="space-y-4">
          <DataTableAdvancedToolbar table={table} onRefresh={state.reload}>
            <DataTableSearch
              placeholder="Search connectors..."
            />
          </DataTableAdvancedToolbar>
          <div className="rounded-md border">
            <DataTable
              table={table}
              onRowClick={(connector) => router.push(`/connectors/${connector.id}`)}
            />
          </div>
        </div>
      ) : null}
    </div>
  )
}

type SourcesTab = "connectors" | "uploads"

/**
 * Sources: the connectors, and the files uploaded into raw tables. The open
 * tab lives in `?tab=uploads` (the connectors tab is the bare address), so a
 * refresh or a shared link lands on it. Plan T11, feature page
 * `docs/core/features/upload-file.md`.
 */
export function ConnectorsPage({
  disabledConnectorTypes = [],
  uploadsDisabled = false,
}: {
  /** `ADM-5` D14: the switched-off connector types, passed from the route's auth context. */
  disabledConnectorTypes?: readonly string[]
  /** `ADM-5` D14: the `uploads` module is switched off — no Upload file button or Uploaded files tab. */
  uploadsDisabled?: boolean
} = {}) {
  const pathname = usePathname()
  const searchParams = useSearchParams()
  // `ADM-5` D14: a direct `?tab=uploads` falls back to the core Connectors
  // tab while the uploads module is switched off; `/connectors/upload` is
  // gated by its own layout.
  const urlTab: SourcesTab =
    !uploadsDisabled && searchParams.get("tab") === "uploads" ? "uploads" : "connectors"
  const [tab, setTab] = useState<SourcesTab>(urlTab)
  // A link to the other tab of this same page changes only the URL: the
  // page stays mounted, so the URL's tab is taken over here, during render.
  const [seenUrlTab, setSeenUrlTab] = useState(urlTab)
  if (urlTab !== seenUrlTab) {
    setSeenUrlTab(urlTab)
    setTab(urlTab)
  }

  const selectTab = useCallback(
    (next: SourcesTab) => {
      setTab(next)
      const params = new URLSearchParams(searchParams.toString())
      if (next === "connectors") params.delete("tab")
      else params.set("tab", next)
      const query = params.toString()
      // The History API rather than the router: no server round trip.
      window.history.replaceState(null, "", query ? `${pathname}?${query}` : pathname)
    },
    [pathname, searchParams]
  )

  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        title="Connectors"
        // SRC-6 F7: the old text promised SaaS and federation, which no
        // connector type here delivers; list only what the picker offers.
        // SRC-3 slice 7 review SHOULD-FIX 16: eight business apps are supported now.
        description="Databases, change capture, object storage, files, REST APIs, message topics and business apps. Data enters the platform here before processing."
        actions={
          <>
            {!uploadsDisabled ? (
              <Button variant="outline" size="sm" render={<Link href="/connectors/upload" />}>
                <UploadIcon data-icon="inline-start" />
                Upload file
              </Button>
            ) : null}
            <Button size="sm" render={<Link href="/connectors/create" />}>
              <PlusIcon data-icon="inline-start" />
              New Connector
            </Button>
          </>
        }
      />
      <Tabs value={tab} onValueChange={(v) => selectTab(v as SourcesTab)} className="gap-4">
        <TabsList>
          <TabsTrigger value="connectors">Connectors</TabsTrigger>
          {!uploadsDisabled ? <TabsTrigger value="uploads">Uploaded files</TabsTrigger> : null}
        </TabsList>
        <TabsContent value="connectors">
          <ConnectorsTab disabledConnectorTypes={disabledConnectorTypes} />
        </TabsContent>
        <TabsContent value="uploads">
          {/* `ADM-5` D14: the tab and this content are omitted when `uploads`
              is switched off (`uploadsDisabled`), and `/connectors/upload` is
              gated by its own layout. */}
          <UploadsPanel />
        </TabsContent>
      </Tabs>
    </div>
  )
}
