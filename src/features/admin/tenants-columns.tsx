"use client"

import type { ColumnDef } from "@tanstack/react-table"
import { MoreHorizontal, UserPlus } from "lucide-react"

import { DataTableColumnHeader } from "@/components/data-table/data-table-column-header"
import { Button } from "@/components/ui/button"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import {
  formatBytes,
  formatCompactNumber,
  formatNumber,
  formatPercent,
} from "@/lib/format"
import { copyTextWithToast } from "@/lib/copy-text"
import type { Tenant } from "@/services/contracts/identity"

function computeQuota(r: Tenant): string {
  const used = formatCompactNumber(r.usedCompute)
  const quota = formatCompactNumber(r.quotaCompute)
  const utilization =
    r.quotaCompute > 0 ? formatPercent(r.usedCompute / r.quotaCompute) : "—"
  return `${used} / ${quota} (${utilization})`
}

export function getTenantColumns({
  onSelect,
  onAddMember,
  canWrite = false,
}: {
  onSelect: (tenant: Tenant) => void
  /**
   * ADM-30 / QA `LH-EXTRA-06`: add an active console user to this
   * tenant through `PUT /api/identity/users/{id}/tenants/{tenant_id}`.
   * Omitted when the row menu should not offer it; disabled when the
   * caller may not write.
   */
  onAddMember?: (tenant: Tenant) => void
  /** Whether the caller holds `identity:write`; disabled otherwise. */
  canWrite?: boolean
}): ColumnDef<Tenant>[] {
  return [
    {
      accessorKey: "name",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Tenant" />
      ),
      cell: ({ row }) => {
        const r = row.original
        return (
          <div>
            <button
              type="button"
              onClick={() => onSelect(r)}
              className="text-left font-medium hover:underline focus:outline-none"
            >
              {r.name}
            </button>
            <p className="font-mono text-xs text-muted-foreground">{r.slug}</p>
          </div>
        )
      },
      enableColumnFilter: true,
      meta: {
        label: "Tenant",
        variant: "text",
      },
    },
    {
      accessorKey: "plan",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Plan" />
      ),
      cell: ({ row }) => <span>{row.original.plan}</span>,
      enableColumnFilter: true,
      meta: {
        label: "Plan",
        variant: "text",
      },
    },
    {
      accessorKey: "residency",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Residency" />
      ),
      cell: ({ row }) => <span>{row.original.residency}</span>,
      enableColumnFilter: true,
      meta: {
        label: "Residency",
        variant: "text",
      },
    },
    {
      accessorKey: "users",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Users" />
      ),
      cell: ({ row }) => <span>{formatNumber(row.original.users)}</span>,
      enableColumnFilter: true,
      meta: {
        label: "Users",
        variant: "number",
      },
    },
    {
      accessorKey: "agents",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Agents" />
      ),
      cell: ({ row }) => <span>{formatNumber(row.original.agents)}</span>,
      enableColumnFilter: true,
      meta: {
        label: "Agents",
        variant: "number",
      },
    },
    {
      accessorKey: "storageBytes",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Storage" />
      ),
      cell: ({ row }) => <span>{formatBytes(row.original.storageBytes)}</span>,
      enableColumnFilter: true,
      meta: {
        label: "Storage",
        variant: "number",
      },
    },
    {
      id: "compute",
      header: ({ column }) => (
        <DataTableColumnHeader column={column} label="Compute quota" />
      ),
      cell: ({ row }) => <span>{computeQuota(row.original)}</span>,
      meta: {
        label: "Compute quota",
        variant: "text",
      },
    },
    {
      id: "actions",
      header: () => <span className="sr-only">Actions</span>,
      cell: ({ row }) => {
        const item = row.original

        return (
          <div className="flex items-center justify-end">
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button
                  variant="ghost"
                  size="icon"
                  className="size-8 p-0"
                  aria-label="Tenant actions"
                >
                  <MoreHorizontal className="size-4" />
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end" className="w-44">
                <DropdownMenuLabel>Tenant</DropdownMenuLabel>
                <DropdownMenuItem onClick={() => onSelect(item)}>
                  View details
                </DropdownMenuItem>
                <DropdownMenuItem
                  onClick={() => {
                    void copyTextWithToast(item.slug)
                  }}
                >
                  Copy tenant slug
                </DropdownMenuItem>
                {/* ADM-30 / QA LH-EXTRA-06: the row menu gained the one
                    action the Tenants page did not have — adding an
                    existing active user to this tenant. */}
                {onAddMember ? (
                  <>
                    <DropdownMenuSeparator />
                    <DropdownMenuItem
                      disabled={!canWrite}
                      onClick={() => {
                        onAddMember(item)
                      }}
                    >
                      <UserPlus className="size-4" />
                      <span>Add member</span>
                    </DropdownMenuItem>
                  </>
                ) : null}
              </DropdownMenuContent>
            </DropdownMenu>
          </div>
        )
      },
      enableSorting: false,
      enableHiding: false,
      size: 40,
    },
  ]
}
