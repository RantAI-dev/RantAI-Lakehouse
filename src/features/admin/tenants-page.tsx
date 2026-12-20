"use client"

import * as React from "react"
import Link from "next/link"
import { PlusIcon } from "lucide-react"
import { DataTable } from "@/components/data-table/data-table"
import { DataTableAdvancedToolbar } from "@/components/data-table/data-table-advanced-toolbar"
import { DataTableSearch } from "@/components/data-table/data-table-search"
import { DetailDrawer } from "@/components/patterns/detail-drawer"
import { MetadataList } from "@/components/patterns/metadata-list"
import { PageHeader } from "@/components/patterns/page-header"
import { ErrorState, LoadingSkeleton } from "@/components/patterns/page-states"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { useAuth } from "@/features/auth/auth-provider"
import { useDataTable } from "@/hooks/use-data-table"
import { filterDataClientSide } from "@/lib/data-table"
import { useTableUrlState } from "@/hooks/use-table-url-state"
import { useService, useServiceAction } from "@/hooks/use-service"
import {
  formatBytes,
  formatCompactNumber,
  formatNumber,
  formatPercent,
} from "@/lib/format"
import { identityService } from "@/services"
import type { Tenant, User } from "@/services/contracts/identity"
import { getTenantColumns } from "./tenants-columns"

export function TenantsPage() {
  const { hasPermission } = useAuth()
  const canWrite = hasPermission("identity:write")
  const state = useService((s) => identityService.listTenants(s), [])
  // ADM-30 / QA LH-EXTRA-06: the Add member picker offers active console
  // users not already in the tenant, so it reads the identity directory
  // beside the tenant list (both routes need identity:read).
  const usersState = useService((s) => identityService.listUsers(s), [])
  const [selected, setSelected] = React.useState<Tenant | null>(null)
  // ADM-30 / QA LH-EXTRA-06: the tenant an Add member dialog is for, the
  // users added during this dialog (so the picker stops offering them),
  // and which user's Add button is in flight.
  const [addMemberTarget, setAddMemberTarget] = React.useState<Tenant | null>(null)
  const [addedMemberIds, setAddedMemberIds] = React.useState<string[]>([])
  const [addedMemberNames, setAddedMemberNames] = React.useState<string[]>([])
  const [addingUserId, setAddingUserId] = React.useState<string | null>(null)
  const addMember = useServiceAction((signal, userId: string, tenantId: string) =>
    identityService.addUserToTenant(userId, tenantId, signal)
  )
  const resetAddMember = addMember.reset

  const openAddMember = React.useCallback(
    (tenant: Tenant) => {
      resetAddMember()
      setAddedMemberIds([])
      setAddedMemberNames([])
      setAddMemberTarget(tenant)
    },
    [resetAddMember]
  )

  const closeAddMember = React.useCallback(() => {
    resetAddMember()
    setAddMemberTarget(null)
    setAddedMemberIds([])
    setAddedMemberNames([])
  }, [resetAddMember])

  const columns = React.useMemo(
    () =>
      getTenantColumns({
        onSelect: setSelected,
        onAddMember: openAddMember,
        canWrite,
      }),
    [canWrite, openAddMember]
  )

  // ADM-30 / QA LH-EXTRA-06: only an ACTIVE console user not already in
  // the tenant can be added. `User.tenants` carries names, the same key
  // the directory and the tenant list share.
  const addableMembers = React.useMemo<User[]>(() => {
    if (usersState.status !== "success" || addMemberTarget === null) return []
    const added = new Set(addedMemberIds)
    return usersState.data.filter(
      (user) =>
        user.status === "active" &&
        !added.has(user.id) &&
        !user.tenants.includes(addMemberTarget.name)
    )
  }, [usersState, addedMemberIds, addMemberTarget])

  async function handleAddMember(user: User) {
    if (addMemberTarget === null) return
    setAddingUserId(user.id)
    const result = await addMember.run(user.id, addMemberTarget.id)
    setAddingUserId(null)
    if (!result) return
    setAddedMemberIds((ids) => [...ids, user.id])
    setAddedMemberNames((names) => [...names, user.name])
    // The tenant row's derived user count and the picker both refresh.
    state.reload()
    usersState.reload()
  }

  const tableUrlState = useTableUrlState()
  const filteredData = React.useMemo(
    () =>
      filterDataClientSide(state.data ?? [], {
        search: tableUrlState.search,
        searchFields: [
          (r) => r.name,
          (r) => r.slug,
          (r) => r.plan,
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
    persistKey: "/admin/tenants",
    initialState: {
      columnPinning: { right: ["actions"] },
    },
    getRowId: (row) => row.id,
  })

  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        title="Tenants"
        description="Tenant identity, residency, quotas, agents, and storage posture."
        actions={
          <Button
            size="sm"
            render={<Link href="/admin/tenants/new" />}
            disabled={!canWrite}
            title={canWrite ? undefined : "You don't have permission to create tenants."}
          >
            <PlusIcon data-icon="inline-start" />
            Create Tenant
          </Button>
        }
      />
      {state.status === "loading" ? <LoadingSkeleton /> : null}
      {state.status === "error" ? (
        <ErrorState error={state.error} onRetry={state.reload} />
      ) : null}
      {state.status === "success" ? (
        <div className="space-y-4">
          <DataTableAdvancedToolbar table={table} onRefresh={state.reload}>
            <DataTableSearch
              placeholder="Search name, slug, plan..."
            />
          </DataTableAdvancedToolbar>
          <div className="rounded-md border">
            <DataTable table={table} />
          </div>
        </div>
      ) : null}
      <DetailDrawer
        open={selected !== null}
        onOpenChange={(open) => {
          if (!open) setSelected(null)
        }}
        title={selected?.name ?? ""}
        description={selected?.slug}
      >
        {selected ? (
          <MetadataList
            items={[
              { label: "Plan", value: selected.plan },
              { label: "Residency", value: selected.residency },
              { label: "Users", value: formatNumber(selected.users) },
              { label: "Agents", value: formatNumber(selected.agents) },
              { label: "Storage", value: formatBytes(selected.storageBytes) },
              {
                label: "Compute used",
                value: formatCompactNumber(selected.usedCompute),
              },
              {
                label: "Compute quota",
                value: formatCompactNumber(selected.quotaCompute),
              },
              {
                label: "Utilization",
                value:
                  selected.quotaCompute > 0
                    ? formatPercent(selected.usedCompute / selected.quotaCompute)
                    : "—",
              },
            ]}
          />
        ) : null}
      </DetailDrawer>
      {/* ADM-30 / QA LH-EXTRA-06: the Tenants page's row menu had no way
          to add an existing active user to a tenant; this is the dialog
          behind Add member. Same reporting shape as the Users page's Add
          to tenant dialog: pending, the API's refusal in place, and the
          users added during this visit no longer offered. */}
      <Dialog
        open={addMemberTarget !== null}
        onOpenChange={(open) => {
          if (!open) closeAddMember()
        }}
      >
        <DialogContent className="sm:max-w-md">
          <DialogHeader>
            <DialogTitle>Add member</DialogTitle>
            <DialogDescription>
              Add an active user to {addMemberTarget?.name ?? "this tenant"}.
            </DialogDescription>
          </DialogHeader>
          {usersState.status === "loading" ? (
            <p className="text-sm text-muted-foreground">Loading users…</p>
          ) : null}
          {usersState.status === "error" ? (
            <p role="alert" className="text-sm text-destructive">
              {usersState.error.message}
            </p>
          ) : null}
          {addMember.status === "error" ? (
            <p role="alert" className="text-sm text-destructive">
              {addMember.error?.message ?? "Could not add the member to the tenant."}
            </p>
          ) : null}
          {addedMemberNames.length > 0 ? (
            <p role="status" className="text-sm text-muted-foreground">
              Added {addedMemberNames.join(", ")}.
            </p>
          ) : null}
          {usersState.status === "success" && addableMembers.length === 0 ? (
            <p className="text-sm text-muted-foreground">
              No active users are left to add to this tenant.
            </p>
          ) : null}
          <ul className="grid max-h-64 gap-1 overflow-y-auto">
            {addableMembers.map((user) => (
              <li
                key={user.id}
                className="flex items-center justify-between gap-2 rounded-md border border-border px-2 py-1.5 text-sm"
              >
                <span className="min-w-0 flex-1">
                  <span className="block truncate font-medium">{user.name}</span>
                  <span className="block truncate text-xs text-muted-foreground">
                    {user.email ?? user.username}
                  </span>
                </span>
                <Button
                  type="button"
                  size="xs"
                  variant="outline"
                  aria-label={`Add ${user.name}`}
                  disabled={addMember.status === "pending"}
                  onClick={() => {
                    void handleAddMember(user)
                  }}
                >
                  {addingUserId === user.id && addMember.status === "pending"
                    ? "Adding…"
                    : "Add"}
                </Button>
              </li>
            ))}
          </ul>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={closeAddMember}>
              Close
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}
