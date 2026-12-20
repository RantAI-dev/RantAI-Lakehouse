"use client"

import * as React from "react"
import Link from "next/link"
import { PlusIcon } from "lucide-react"

import { DataTable } from "@/components/data-table/data-table"
import { DataTableAdvancedToolbar } from "@/components/data-table/data-table-advanced-toolbar"
import { DataTableSearch } from "@/components/data-table/data-table-search"
import { ConfirmActionDialog } from "@/components/patterns/confirm-action-dialog"
import { DetailDrawer } from "@/components/patterns/detail-drawer"
import { MetadataList } from "@/components/patterns/metadata-list"
import { PageHeader } from "@/components/patterns/page-header"
import { ErrorState, LoadingSkeleton } from "@/components/patterns/page-states"
import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { useAuth } from "@/features/auth/auth-provider"
import { useDataTable } from "@/hooks/use-data-table"
import { useService, useServiceAction } from "@/hooks/use-service"
import { useTableUrlState } from "@/hooks/use-table-url-state"
import { useUrlTab } from "@/hooks/use-url-tab"
import { copyTextWithToast } from "@/lib/copy-text"
import { filterDataClientSide } from "@/lib/data-table"
import { formatRelativeTime } from "@/lib/format"
import { identityService } from "@/services"
import type { Role, Tenant, User } from "@/services"
import { takeInvitePassword } from "./invite-password"
import { SessionsPanel } from "./sessions-page"
import { getUserColumns, PillList, RolePillList, UserStatusPill } from "./user-columns"

const USERS_TABS = ["people", "sessions"] as const
type UsersTab = (typeof USERS_TABS)[number]

/**
 * Users, in two tabs (`WEB-3` S3-D7): People (the users, their roles,
 * tenants and status) and Sessions (the browser sessions signed in, which
 * was its own page). The open tab is in `?tab=`; People is the bare address.
 */
export function UsersPage() {
  const [tab, setTab] = useUrlTab("tab", USERS_TABS)
  const { hasPermission, user: principal } = useAuth()
  const canWrite = hasPermission("identity:write")
  const state = useService((s) => identityService.listUsers(s), [])
  // ADM-4 D7: the role editor needs the roles that exist, and the tenant
  // remover needs the tenant ids behind the tenant NAMES a user carries.
  const rolesState = useService((s) => identityService.listRoles(s), [])
  const tenantsState = useService((s) => identityService.listTenants(s), [])
  const [selected, setSelected] = React.useState<User | null>(null)
  const [editTarget, setEditTarget] = React.useState<User | null>(null)
  const [editUsername, setEditUsername] = React.useState("")
  const [editEmail, setEditEmail] = React.useState("")
  // ADM-3 D1/D6, WEB-7 D3: the temporary password the server generated,
  // shown in the dialog below exactly ONCE. The invite form is its own page
  // now; it hands the password over in memory (`invite-password.ts`), never
  // through the URL or web storage.
  const [revealedPassword, setRevealedPassword] = React.useState<string | null>(null)
  const [revealedMustChange, setRevealedMustChange] = React.useState(true)
  // ADM-4 D7: the user whose roles are being edited, and the role names
  // the editor currently has ticked.
  const [rolesTarget, setRolesTarget] = React.useState<User | null>(null)
  const [roleSelection, setRoleSelection] = React.useState<string[]>([])
  // ADM-4 D7: the user a tenant is being taken away from.
  const [tenantTarget, setTenantTarget] = React.useState<User | null>(null)
  // ADM-30 / QA LH-EXTRA-06: the tenant chosen in that dialog, confirmed
  // in a second dialog naming the user and the tenant before the DELETE.
  const [removeTenantChoice, setRemoveTenantChoice] = React.useState<Tenant | null>(null)
  // ADM-23 / QA LH-EXTRA-06: the user a tenant is being given to, the
  // tenant names added in this dialog (so the picker stops offering them),
  // and which tenant's Add button is in flight.
  const [addTenantTarget, setAddTenantTarget] = React.useState<User | null>(null)
  const [addedTenantNames, setAddedTenantNames] = React.useState<string[]>([])
  const [addingTenantId, setAddingTenantId] = React.useState<string | null>(null)
  // ADM-4 D7: the user whose status is being switched, and the dialog
  // that asks for confirmation first.
  const [statusTarget, setStatusTarget] = React.useState<User | null>(null)
  const tableUrlState = useTableUrlState()

  // WEB-7 D3: the invite page leaves the generated password here. Reading
  // it in an effect (not during render) keeps the one-shot read out of the
  // render pass; the store itself clears it as it is taken.
  //
  // WEB-7 S1 review round 1, S1: the read waits for the principal and asks
  // for THAT id, so a password left by a signed-out administrator is
  // cleared here (and not shown) instead of reaching whoever signs in next
  // in this tab.
  const authUserId = principal?.id ?? null
  React.useEffect(() => {
    if (!authUserId) return
    const pending = takeInvitePassword(authUserId)
    if (!pending) return
    setRevealedMustChange(pending.mustChangePassword)
    setRevealedPassword(pending.password)
  }, [authUserId])

  const reset = useServiceAction(
    (signal, id: string) => identityService.resetPassword(id, signal)
  )

  // ADM-4 D1: replace the user's local role set.
  const setRolesAction = useServiceAction(
    (signal, id: string, roleNames: string[]) =>
      identityService.setUserRoles(id, roleNames, signal)
  )

  // ADM-4 D2: take a user out of a tenant.
  const removeTenant = useServiceAction(
    (signal, id: string, tenantId: string) =>
      identityService.removeUserFromTenant(id, tenantId, signal)
  )

  // ADM-23 / QA LH-EXTRA-06: give a user a tenant — the PUT the invite
  // form uses at creation, now reachable for an account that already
  // exists (the bootstrap admin could previously never get one).
  const addTenant = useServiceAction((signal, id: string, tenantId: string) =>
    identityService.addUserToTenant(id, tenantId, signal)
  )

  // ADM-4 D3: switch a user off, and back on again.
  const setStatus = useServiceAction((signal, id: string, active: boolean) =>
    active ? identityService.reactivateUser(id, signal) : identityService.deactivateUser(id, signal)
  )

  const updateIdentity = useServiceAction(
    (signal, id: string, input: Parameters<typeof identityService.updateUser>[1]) =>
      identityService.updateUser(id, input, signal)
  )

  // QA LH-ADM-11-04 (ADM-20) TEMUAN 1: the dialog shows the server's refusal
  // (a 409 naming the taken username or email) and stays open, so the admin
  // fixes it there. Opening the dialog clears the last attempt's refusal;
  // so does typing, below (a stale sentence about a value no longer in the
  // field reads as a refusal of the new one).
  const resetUpdateIdentity = updateIdentity.reset
  React.useEffect(() => {
    if (editTarget !== null) resetUpdateIdentity()
  }, [editTarget, resetUpdateIdentity])

  // `state.reload` is stable (it is a `useCallback` inside `useService`),
  // so it can be a dependency without re-creating the callbacks below on
  // every render.
  const reloadUsers = state.reload

  const handleResetPassword = React.useCallback(
    async (user: User) => {
      // `useServiceAction.run` resolves to `null` on any thrown error (the
      // service layer classifies upstream failures into ServiceError; see
      // use-service.ts:99-105). A failed reset MUST NOT open the dialog —
      // the `if (result)` guard is the single source of truth for "the
      // reset actually returned a password".
      const result = await reset.run(user.id)
      if (!result) return
      setRevealedPassword(result.temporaryPassword)
    },
    [reset]
  )

  const openRoleEditor = React.useCallback((user: User) => {
    setRolesTarget(user)
    setRoleSelection([...user.roles])
  }, [])

  // ADM-23 / QA LH-EXTRA-06: open a fresh picker every time — the names
  // added in a previous visit are not "pending" in this one.
  const openAddTenant = React.useCallback((user: User) => {
    setAddedTenantNames([])
    setAddTenantTarget(user)
  }, [])

  const columns = React.useMemo(
    () =>
      getUserColumns({
        onSelect: setSelected,
        canWrite,
        onResetPassword: (user) => void handleResetPassword(user),
        onEditRoles: openRoleEditor,
        onAddToTenant: openAddTenant,
        onRemoveFromTenant: (user) => {
          // ADM-30 / QA LH-EXTRA-06: a fresh dialog starts with no chosen
          // tenant and no stale refusal from the previous removal.
          removeTenant.reset()
          setRemoveTenantChoice(null)
          setTenantTarget(user)
        },
        onToggleStatus: (user) => setStatusTarget(user),
        onEditIdentity: (user) => {
          setEditTarget(user)
          setEditUsername(user.username)
          setEditEmail(user.email ?? "")
        },
      }),
    [canWrite, handleResetPassword, openRoleEditor, openAddTenant, removeTenant]
  )

  const filteredData = React.useMemo(() => {
    if (state.status !== "success" || !state.data) return []
    return filterDataClientSide(state.data, {
      search: tableUrlState.search,
      searchFields: [
        (u) => u.name,
        (u) => u.username,
        (u) => u.email ?? "",
        (u) => u.roles.join(" "),
        (u) => (u.ssoRoles ?? []).join(" "),
        (u) => u.tenants.join(" "),
      ],
      filters: tableUrlState.filters,
      joinOperator: tableUrlState.joinOperator,
    })
  }, [
    state.status,
    state.data,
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
    persistKey: "/admin/users",
    initialState: {
      columnPinning: { right: ["actions"] },
    },
  })

  async function handleSaveIdentity() {
    if (!editTarget) return
    const result = await updateIdentity.run(editTarget.id, {
      username: editUsername.trim() || undefined,
      email: editEmail.trim() || null,
    })
    if (result) {
      setEditTarget(null)
      reloadUsers()
    }
  }

  async function handleSaveRoles() {
    if (!rolesTarget) return
    // A failed save leaves the dialog open with the selection intact, so
    // the admin can try again without re-picking every role.
    const result = await setRolesAction.run(rolesTarget.id, roleSelection)
    if (!result) return
    setRolesTarget(null)
    reloadUsers()
  }

  async function handleRemoveFromTenant(user: User, tenant: Tenant) {
    const result = await removeTenant.run(user.id, tenant.id)
    if (!result) return
    setRemoveTenantChoice(null)
    setTenantTarget(null)
    reloadUsers()
  }

  // ADM-23 / QA LH-EXTRA-06: an added tenant stays in the dialog's own
  // list so the picker no longer offers it, and the users list reloads so
  // the row's tenant pills and the removal dialog see it too.
  async function handleAddToTenant(tenant: Tenant) {
    if (!addTenantTarget) return
    setAddingTenantId(tenant.id)
    const result = await addTenant.run(addTenantTarget.id, tenant.id)
    setAddingTenantId(null)
    if (!result) return
    setAddedTenantNames((names) => [...names, tenant.name])
    reloadUsers()
  }

  async function handleToggleStatus() {
    if (!statusTarget) return
    const active = statusTarget.status !== "active"
    const result = await setStatus.run(statusTarget.id, active)
    if (!result) return
    setStatusTarget(null)
    reloadUsers()
  }

  const availableRoles: Role[] = rolesState.status === "success" ? rolesState.data : []
  const knownTenants: Tenant[] = tenantsState.status === "success" ? tenantsState.data : []

  // ADM-23 / QA LH-EXTRA-06: `PUT …/tenants/{tenant_id}` refuses a tenant
  // the caller is not a member of (404, the same answer an unknown tenant
  // gets); only a `*:*` holder may use any. The picker therefore offers
  // exactly the tenants the route would accept, instead of every tenant the
  // Tenants page lists and a refusal the admin cannot act on. Membership
  // comes from `GET /api/auth/me`, which names the caller's own tenants.
  const manageableTenants = React.useMemo(() => {
    const unrestricted = hasPermission("*:*")
    const mine = new Set((principal?.tenants ?? []).map((tenant) => tenant.id))
    return knownTenants.filter((tenant) => unrestricted || mine.has(tenant.id))
  }, [hasPermission, knownTenants, principal])

  // ADM-23 / QA LH-EXTRA-06: the tenants worth offering — not one the user
  // already carries, and not one added earlier in this same dialog.
  const addableTenants = React.useMemo(() => {
    const held = new Set([...(addTenantTarget?.tenants ?? []), ...addedTenantNames])
    return manageableTenants.filter((tenant) => !held.has(tenant.name))
  }, [manageableTenants, addTenantTarget, addedTenantNames])

  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        title="Users"
        description="People, their roles and tenants, and the browser sessions signed in."
        actions={
          // Inviting belongs to People; the Sessions tab has nothing to add.
          // WEB-7 D2: the form is its own page at /admin/users/invite.
          tab === "people" ? (
            <Button
              size="sm"
              render={<Link href="/admin/users/invite" />}
              disabled={!canWrite}
              title={canWrite ? undefined : "You don't have permission to invite users."}
            >
              <PlusIcon data-icon="inline-start" />
              Invite User
            </Button>
          ) : null
        }
      />

      <Tabs value={tab} onValueChange={(v) => setTab(v as UsersTab)} className="gap-4">
        <TabsList>
          <TabsTrigger value="people">People</TabsTrigger>
          <TabsTrigger value="sessions">Sessions</TabsTrigger>
        </TabsList>
        <TabsContent value="people" className="flex flex-col gap-4">
          {state.status === "loading" ? <LoadingSkeleton /> : null}
          {state.status === "error" ? (
            <ErrorState error={state.error} onRetry={state.reload} />
          ) : null}
          {state.status === "success" ? (
            <DataTable table={table}>
              <DataTableAdvancedToolbar table={table}>
                <DataTableSearch placeholder="Search name, email, roles, tenants…" />
              </DataTableAdvancedToolbar>
            </DataTable>
          ) : null}
        </TabsContent>
        <TabsContent value="sessions">
          <SessionsPanel />
        </TabsContent>
      </Tabs>

      <DetailDrawer
        open={selected !== null}
        onOpenChange={(open) => {
          if (!open) setSelected(null)
        }}
        title={selected?.name ?? ""}
        description={selected?.email ?? selected?.username}
      >
        {selected ? (
          <MetadataList
            items={[
              { label: "Email", value: selected.email },
              {
                label: "Status",
                value: <UserStatusPill status={selected.status} />,
              },
              {
                label: "Roles",
                value: (
                  <RolePillList
                    roles={selected.roles}
                    ssoRoles={selected.ssoRoles}
                    note={
                      selected.ssoRoles && selected.ssoRoles.length > 0
                        ? "Roles marked via SSO come from the identity provider and cannot be edited here."
                        : undefined
                    }
                  />
                ),
              },
              {
                label: "Tenants",
                value: <PillList values={selected.tenants} />,
              },
              {
                label: "Last activity",
                value:
                  selected.lastActivity === null
                    ? "Not recorded"
                    : formatRelativeTime(selected.lastActivity),
              },
            ]}
          />
        ) : null}
      </DetailDrawer>
      {/* ADM-3 D1/D6: the temporary password, shown exactly once. */}
      <Dialog
        open={revealedPassword !== null}
        onOpenChange={(open) => {
          if (!open) setRevealedPassword(null)
        }}
      >
        <DialogContent className="sm:max-w-md">
          <DialogHeader>
            <DialogTitle>Temporary password</DialogTitle>
            <DialogDescription>
              {revealedMustChange
                ? "Shown once. The user must change it at first sign-in."
                : "Shown once."}
            </DialogDescription>
          </DialogHeader>
          <code
            data-testid="revealed-password"
            className="block break-all rounded bg-muted p-2 text-xs"
          >
            {revealedPassword}
          </code>
          <div className="flex justify-end">
            <Button
              variant="outline"
              size="sm"
              onClick={() => {
                if (revealedPassword === null) return
                // The dialog lives inside `role=dialog`, which the textarea
                // fallback already targets -- over plain http this is the
                // only copy path there is (`UX-6`).
                void copyTextWithToast(revealedPassword)
              }}
            >
              Copy
            </Button>
          </div>
        </DialogContent>
      </Dialog>

      {/* ADM-4 D1/D7: the role editor. The ticked roles ARE the user's
          whole local role set — a role left unticked is a role the user
          no longer holds. */}
      <Dialog
        open={rolesTarget !== null}
        onOpenChange={(open) => {
          if (!open) setRolesTarget(null)
        }}
      >
        <DialogContent className="sm:max-w-md">
          <DialogHeader>
            <DialogTitle>Edit roles</DialogTitle>
            <DialogDescription>
              The roles {rolesTarget?.name ?? "this user"} holds. A role left
              unticked is a role the user no longer holds.
            </DialogDescription>
          </DialogHeader>
          {/* SEC-93 / QA LH-ADM-12-01: an SSO-mapped role is resolved from
              the provider's claims on every sign-in, so it is shown here
              but never offered as a checkbox that could remove it. */}
          {rolesTarget?.ssoRoles && rolesTarget.ssoRoles.length > 0 ? (
            <p className="text-xs text-muted-foreground">
              Also granted via SSO (read-only):{" "}
              {rolesTarget.ssoRoles.join(", ")}
            </p>
          ) : null}
          <div className="max-h-64 overflow-y-auto">
            {rolesState.status === "loading" ? (
              <p className="text-sm text-muted-foreground">Loading roles…</p>
            ) : null}
            {rolesState.status === "success" && availableRoles.length === 0 ? (
              <p className="text-sm text-muted-foreground">No roles are defined yet.</p>
            ) : null}
            <ul className="grid gap-1">
              {availableRoles.map((role) => (
                <li
                  key={role.id}
                  className="flex items-center gap-2 rounded-md border border-border px-2 py-1.5 text-sm"
                >
                  <Checkbox
                    checked={roleSelection.includes(role.name)}
                    aria-label={role.name}
                    onCheckedChange={(checked) =>
                      setRoleSelection((current) =>
                        checked === true
                          ? [...current, role.name]
                          : current.filter((name) => name !== role.name)
                      )
                    }
                  />
                  <span className="min-w-0 flex-1 truncate">{role.name}</span>
                </li>
              ))}
            </ul>
          </div>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => setRolesTarget(null)}>
              Cancel
            </Button>
            <Button
              type="button"
              disabled={setRolesAction.status === "pending"}
              onClick={() => void handleSaveRoles()}
            >
              {setRolesAction.status === "pending" ? "Saving…" : "Save roles"}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* ADM-4 D2/D7, ADM-30: taking a user out of a tenant. The user's
          tenant NAMES are what the directory shows, so the id behind each
          one is looked up in the tenant list. Choosing one opens the
          confirmation dialog below — nothing is deleted from this list. */}
      <Dialog
        open={tenantTarget !== null && removeTenantChoice === null}
        onOpenChange={(open) => {
          if (!open) {
            setTenantTarget(null)
            setRemoveTenantChoice(null)
            removeTenant.reset()
          }
        }}
      >
        <DialogContent className="sm:max-w-md">
          <DialogHeader>
            <DialogTitle>Remove from tenant</DialogTitle>
            <DialogDescription>
              Choose the tenant {tenantTarget?.name ?? "this user"} should leave.
            </DialogDescription>
          </DialogHeader>
          <ul className="grid gap-1">
            {(tenantTarget?.tenants ?? []).map((tenantName) => {
              const tenant = knownTenants.find((candidate) => candidate.name === tenantName)
              return (
                <li
                  key={tenantName}
                  className="flex items-center justify-between gap-2 rounded-md border border-border px-2 py-1.5 text-sm"
                >
                  <span className="min-w-0 flex-1 truncate">{tenantName}</span>
                  <Button
                    type="button"
                    size="xs"
                    variant="outline"
                    aria-label={`Remove from ${tenantName}`}
                    disabled={!tenant || removeTenant.status === "pending"}
                    onClick={() => {
                      if (!tenant || !tenantTarget) return
                      removeTenant.reset()
                      setRemoveTenantChoice(tenant)
                    }}
                  >
                    Remove
                  </Button>
                </li>
              )
            })}
          </ul>
        </DialogContent>
      </Dialog>

      {/* ADM-30 / QA LH-EXTRA-06: taking a user out of a tenant asks for
          confirmation first, naming the user and the tenant. A failed
          removal (including the API's last-tenant refusal) keeps the
          dialog open with the server's own sentence. */}
      <ConfirmActionDialog
        open={removeTenantChoice !== null && tenantTarget !== null}
        onOpenChange={(open) => {
          if (!open) {
            setRemoveTenantChoice(null)
            removeTenant.reset()
          }
        }}
        title="Remove from tenant?"
        description={
          removeTenantChoice && tenantTarget
            ? `${tenantTarget.name} will be removed from ${removeTenantChoice.name}.`
            : ""
        }
        impact="They lose access to this tenant's data and dashboards. Their account and other tenants stay."
        confirmLabel="Remove from tenant"
        destructive
        confirming={removeTenant.status === "pending"}
        onConfirm={() => {
          if (!tenantTarget || !removeTenantChoice) return
          void handleRemoveFromTenant(tenantTarget, removeTenantChoice)
        }}
      >
        {removeTenant.status === "error" ? (
          <p role="alert" className="text-sm text-destructive">
            {removeTenant.error?.message ?? "Could not remove the user from the tenant."}
          </p>
        ) : null}
      </ConfirmActionDialog>

      {/* ADM-23 / QA LH-EXTRA-06: giving a user a tenant. Same shape as the
          removal dialog above — tenant NAMES on the left, an action per
          row — because the directory only knows names, and the id behind
          each one is looked up in the tenant list. The picker is narrowed
          to the tenants the PUT route would accept (`manageableTenants`),
          and the dialog reports pending, failure and success in place so
          the admin never loses the list they were working in. */}
      <Dialog
        open={addTenantTarget !== null}
        onOpenChange={(open) => {
          if (!open) {
            setAddTenantTarget(null)
            setAddedTenantNames([])
          }
        }}
      >
        <DialogContent className="sm:max-w-md">
          <DialogHeader>
            <DialogTitle>Add to tenant</DialogTitle>
            <DialogDescription>
              A tenant {addTenantTarget?.name ?? "this user"} should join.
            </DialogDescription>
          </DialogHeader>
          {tenantsState.status === "loading" ? (
            <p className="text-sm text-muted-foreground">Loading tenants…</p>
          ) : null}
          {tenantsState.status === "error" ? (
            <p role="alert" className="text-sm text-destructive">
              {tenantsState.error.message}
            </p>
          ) : null}
          {addTenant.status === "error" ? (
            <p role="alert" className="text-sm text-destructive">
              {addTenant.error?.message ?? "Could not add the user to the tenant."}
            </p>
          ) : null}
          {addedTenantNames.length > 0 ? (
            <p role="status" className="text-sm text-muted-foreground">
              Added to {addedTenantNames.join(", ")}.
            </p>
          ) : null}
          {tenantsState.status === "success" && addableTenants.length === 0 ? (
            <p className="text-sm text-muted-foreground">
              {addTenantTarget !== null && addTenantTarget.tenants.length === 0
                ? "This user is in no tenant, and there is no tenant you may add them to."
                : "This user is already in every tenant you may manage."}
            </p>
          ) : null}
          <ul className="grid gap-1">
            {addableTenants.map((tenant) => (
              <li
                key={tenant.id}
                className="flex items-center justify-between gap-2 rounded-md border border-border px-2 py-1.5 text-sm"
              >
                <span className="min-w-0 flex-1 truncate">{tenant.name}</span>
                <Button
                  type="button"
                  size="xs"
                  variant="outline"
                  aria-label={`Add to ${tenant.name}`}
                  disabled={addTenant.status === "pending"}
                  onClick={() => {
                    void handleAddToTenant(tenant)
                  }}
                >
                  {addingTenantId === tenant.id && addTenant.status === "pending"
                    ? "Adding…"
                    : "Add"}
                </Button>
              </li>
            ))}
          </ul>
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => {
                setAddTenantTarget(null)
              }}
            >
              Close
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* ADM-4 D3/D7: switching a user off ends every session they hold,
          so the console asks first. */}
      <ConfirmActionDialog
        open={statusTarget !== null}
        onOpenChange={(open) => {
          if (!open) setStatusTarget(null)
        }}
        title={
          statusTarget?.status === "active" ? "Deactivate this user?" : "Reactivate this user?"
        }
        description={
          statusTarget?.status === "active"
            ? `${statusTarget?.name ?? "This user"} will not be able to sign in.`
            : `${statusTarget?.name ?? "This user"} will be able to sign in again.`
        }
        impact={
          statusTarget?.status === "active"
            ? "Every session they hold ends now. Their data, dashboards and audit history stay."
            : undefined
        }
        confirmLabel={statusTarget?.status === "active" ? "Deactivate" : "Reactivate"}
        destructive={statusTarget?.status === "active"}
        confirming={setStatus.status === "pending"}
        onConfirm={() => void handleToggleStatus()}
      />

      {/* ADM-11 D8: Edit username and email */}
      <Dialog
        open={editTarget !== null}
        onOpenChange={(open) => {
          if (!open) setEditTarget(null)
        }}
      >
        <DialogContent className="sm:max-w-md">
          <DialogHeader>
            <DialogTitle>Edit username and email</DialogTitle>
            <DialogDescription>
              Update username and email for {editTarget?.name ?? "user"}.
            </DialogDescription>
          </DialogHeader>
          <div className="space-y-3 py-2">
            <div className="space-y-1.5">
              <Label htmlFor="edit-username">Username</Label>
              <Input
                id="edit-username"
                value={editUsername}
                onChange={(e) => {
                  setEditUsername(e.target.value)
                  if (updateIdentity.status === "error") updateIdentity.reset()
                }}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="edit-email">Email</Label>
              <Input
                id="edit-email"
                type="email"
                value={editEmail}
                onChange={(e) => {
                  setEditEmail(e.target.value)
                  if (updateIdentity.status === "error") updateIdentity.reset()
                }}
                placeholder="Empty clears email"
              />
            </div>
            {/* QA LH-ADM-11-04 (ADM-20) TEMUAN 1: a refused save is explained
                in the dialog ("Username already in use" / "Email already in
                use"), the same answer the invite form gives, instead of a
                dialog that stays open with nothing said. */}
            {updateIdentity.status === "error" ? (
              <p
                id="edit-identity-error"
                role="alert"
                className="rounded-lg bg-destructive/10 px-3.5 py-2.5 text-sm text-destructive"
              >
                {updateIdentity.error.message}
              </p>
            ) : null}
          </div>
          <DialogFooter>
            <Button variant="outline" size="sm" onClick={() => setEditTarget(null)}>
              Cancel
            </Button>
            <Button
              size="sm"
              disabled={!editUsername.trim() || updateIdentity.status === "pending"}
              onClick={handleSaveIdentity}
            >
              Save
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}
