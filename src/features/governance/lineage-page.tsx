"use client"

import { SuggestInput } from "@/components/patterns/suggest-input"
import * as React from "react"
import { PageHeader } from "@/components/patterns/page-header"
import { DataTable } from "@/components/data-table/data-table"
import { DataTableAdvancedToolbar } from "@/components/data-table/data-table-advanced-toolbar"
import { DataTableSearch } from "@/components/data-table/data-table-search"
import { FlowCanvas } from "@/components/patterns/flow-canvas"
import { EmptyState, ErrorState, LoadingSkeleton } from "@/components/patterns/page-states"
import { SectionCard } from "@/components/patterns/section-card"
import { useSearchParams } from "next/navigation"
import { useDataTable } from "@/hooks/use-data-table"
import { useService } from "@/hooks/use-service"
import { useTableUrlState } from "@/hooks/use-table-url-state"
import { filterDataClientSide } from "@/lib/data-table"
import { assetService, governanceService } from "@/services"
import type { LineageGraph } from "@/services/contracts/governance"
import { MappingList } from "@/features/catalog/column-lineage"
import { flowOrderNodes } from "./lineage-graph"
import { getLineageColumns } from "./lineage-columns"
import { UsedBy } from "./used-by"

function ConnectionsTable({ graph }: { readonly graph: LineageGraph }) {
  const tableUrlState = useTableUrlState()
  const columns = React.useMemo(
    () => getLineageColumns({ nodes: graph.nodes }),
    [graph.nodes]
  )

  const nodeMap = React.useMemo(
    () => new Map(graph.nodes.map((n) => [n.id, n.label])),
    [graph.nodes]
  )

  const filteredData = React.useMemo(() => {
    return filterDataClientSide(graph.edges, {
      search: tableUrlState.search,
      searchFields: [
        (r) => nodeMap.get(r.from) ?? r.from,
        (r) => nodeMap.get(r.to) ?? r.to,
        (r) => r.kind,
      ],
      filters: tableUrlState.filters,
      joinOperator: tableUrlState.joinOperator,
    })
  }, [
    graph.edges,
    nodeMap,
    tableUrlState.search,
    tableUrlState.filters,
    tableUrlState.joinOperator,
  ])

  const { table } = useDataTable({
    data: filteredData,
    columns,
    enableAdvancedFilter: true,
    paginationMode: "infinite",
    manualPagination: false,
    manualSorting: false,
    manualFiltering: true,
    persistKey: "/governance/lineage",
    initialState: {
      columnPinning: { right: ["actions"] },
    },
  })

  return (
    <div className="flex flex-col gap-4">
      <DataTableAdvancedToolbar table={table}>
        <DataTableSearch placeholder="Search source, target, kind…" />
      </DataTableAdvancedToolbar>
      <DataTable table={table} />
    </div>
  )
}

/** The table key a "Used by" list can be asked for (`serving.orders`, `table:serving.orders`); empty for a chart, metric, connector or dataset focus. */
export function usedByTable(focus: string): string {
  const key = focus.startsWith("table:") ? focus.slice("table:".length) : focus
  return /^[A-Za-z0-9_]+\.[A-Za-z0-9_]+$/.test(key) ? key : ""
}

export function LineagePage() {
  // An asset page links here with `?focus=<asset id>`; with no focus the
  // page starts empty and offers the catalog's datasets to pick from,
  // rather than a hardcoded dataset.
  const searchParams = useSearchParams()
  const [focus, setFocus] = React.useState(searchParams.get("focus") ?? "")
  const state = useService((s) => governanceService.getLineage(focus, s), [focus])
  const assets = useService((s) => assetService.listAssets({}, s), [])
  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        title="Lineage"
        description="What feeds a dataset or table and what it feeds: connector ingest, catalog registry, authored pipelines, views and Gold exports. Every connection comes from a platform record."
      />
      <SuggestInput
        value={focus}
        onValueChange={setFocus}
        className="max-w-sm"
        aria-label="Dataset or table"
        placeholder="Dataset slug or table, e.g. serving.<table>"
        suggestions={assets.status === "success" ? assets.data.map((a) => ({ value: a.id, label: a.name })) : []}
      />
      {state.status === "success" && state.data.supported && state.data.nodes.length === 0 ? (
        <EmptyState title="No lineage to show" description={state.data.note} />
      ) : null}
      {state.status === "loading" ? <LoadingSkeleton /> : null}
      {state.status === "error" ? <ErrorState error={state.error} onRetry={state.reload} /> : null}
      {state.status === "success" && !state.data.supported ? (
        // The build has no lineage capture. Show the API's own reason
        // rather than an empty graph canvas next to it — an empty canvas
        // would read as "this dataset has no lineage" instead of "lineage
        // capture is not implemented".
        <EmptyState title="Lineage not available" description={state.data.reason} />
      ) : null}
      {state.status === "success" && state.data.supported && state.data.nodes.length > 0 ? (
        <>
          <SectionCard title="Graph">
            {/* `DATA-84`: sources/upload → bronze → silver → gold → focus/chart,
                following the recorded edges instead of the API's id order. */}
            <FlowCanvas
              nodes={flowOrderNodes(state.data).map((n) => ({
                id: n.id,
                label: n.label,
                kind: n.kind,
              }))}
            />
          </SectionCard>
          <SectionCard
            title="Connections"
            description="Table alternative to the graph: every edge with its connection kind."
          >
            <ConnectionsTable graph={state.data} />
          </SectionCard>
          {/* BI-14 (plan D5): the charts under a table; a chart, SQL source or metric focus is drawn by the graph above. */}
          {usedByTable(focus) ? <UsedBy table={usedByTable(focus)} size="default" /> : null}
          {state.data.columnMappings.length > 0 ? (
            <SectionCard title="Column mappings">
              <MappingList mappings={state.data.columnMappings} />
            </SectionCard>
          ) : null}
          {state.data.coverage?.length ? (
            <SectionCard title="What this graph covers">
              <ul className="list-disc space-y-1 pl-5 text-sm text-muted-foreground">
                {state.data.coverage.map((c) => (
                  <li key={c}>{c}</li>
                ))}
              </ul>
            </SectionCard>
          ) : null}
        </>
      ) : null}
    </div>
  )
}

