"use client"

import * as React from "react"
import { ConfirmActionDialog } from "@/components/patterns/confirm-action-dialog"
import { DataTable, type ColumnDef } from "@/components/patterns/data-table"
import { ErrorState, LoadingSkeleton } from "@/components/patterns/page-states"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { useService, useServiceAction } from "@/hooks/use-service"
import { formatDateTime, formatRelativeTime, formatTimeUntil, isPast } from "@/lib/format"
import { authService } from "@/services"
import type { Session } from "@/services/contracts/auth"

/**
 * The Sessions tab of Users (`WEB-3` S3-D7; it was the `/admin/sessions`
 * page, which now redirects to `/admin/users?tab=sessions`). Reads `GET /api/auth/sessions` and revokes with
 * `DELETE /api/auth/sessions/{id}`. The page deliberately does not gate on
 * `identity:sessions:manage`: the ownership split lives server-side, so
 * any authenticated caller can render their own sessions — the revoke
 * button only succeeds for the caller's own sessions (or for any
 * session, with admin), and the route's uniform 404 behavior for both a
 * missing id and a foreign id prevents the UI from being an enumeration
 * oracle.
 *
 * `QA LH-ADM-19-02` (ADM-22): two things keep a person from ending the wrong
 * browser by accident. The row the current request belongs to says "This
 * session" (the API's additive `current`), and Revoke opens a confirmation
 * naming the person and the browser instead of acting on one click — the
 * session is gone at once and there is no undo.
 */

/** The browser a session names, or the honest absence `ADM-14` D9 records. */
function deviceOf(session: Session): string {
  return session.userAgent ?? "a browser it did not record"
}

export function SessionsPanel() {
  const state = useService((signal) => authService.listSessions(signal), [])
  const revoke = useServiceAction<[string], void>(
    (signal, id) => authService.deleteSession(id, signal),
  )
  // The row the confirmation is about; `null` while the dialog is closed.
  const [pending, setPending] = React.useState<Session | null>(null)

  async function confirmRevoke() {
    if (pending === null) return
    // `useServiceAction.run` resolves to `T | null`: `null` on a caught
    // error (other than an abort), the resolved value otherwise. `void`
    // for the happy path means "null only on failure".
    const ok = await revoke.run(pending.id)
    if (ok !== null) {
      setPending(null)
      state.reload()
    }
  }

  const columns: ColumnDef<Session>[] = [
    {
      key: "user",
      header: "User",
      render: (r) => (
        <span className="flex min-w-0 items-center gap-2">
          <span className="truncate">{r.userName}</span>
          {r.current ? (
            // The session doing the reading: marked so an admin does not
            // revoke their own browser believing it is someone else's.
            <Badge variant="secondary" title="The session you are using now">
              This session
            </Badge>
          ) : null}
        </span>
      ),
    },
    {
      key: "created",
      header: "Created",
      render: (r) => formatRelativeTime(r.createdAt),
    },
    {
      key: "expires",
      header: "Expires",
      // QA LH-SEC-5-01 (ADM-14 D12): the time it expires and the time left.
      // "Expires" read "just now" for every session before this, because a
      // relative age has no answer for a future time.
      render: (r) => (
        <span className="flex flex-col">
          <span>{formatDateTime(r.expiresAt)}</span>
          <span className="text-xs text-muted-foreground">
            {isPast(r.expiresAt) ? "expired" : formatTimeUntil(r.expiresAt)}
          </span>
        </span>
      ),
    },
    // ADM-14 D10 (QA LH-SEC-5-01): "Not recorded" for the address the API
    // has no trusted source for. `SEC-82` may change this; the page must not
    // show a wrong address in the meantime.
    { key: "ip", header: "IP", render: (r) => r.createdIp ?? "Not recorded" },
    {
      key: "ua",
      header: "User agent",
      render: (r) =>
        r.userAgent ? (
          <span className="block max-w-md truncate" title={r.userAgent}>
            {r.userAgent}
          </span>
        ) : (
          "Not recorded"
        ),
    },
    {
      key: "actions",
      header: "",
      render: (r) => (
        <Button
          size="sm"
          variant="destructive"
          // QA LH-ADM-19-02 (ADM-22): ask first, naming the row.
          onClick={() => setPending(r)}
          disabled={revoke.status === "pending"}
        >
          Revoke
        </Button>
      ),
    },
  ]

  return (
    <div className="flex flex-col gap-4">
      <p className="text-sm text-muted-foreground">
        Active browser sessions across this workspace.
      </p>
      {state.status === "loading" ? <LoadingSkeleton /> : null}
      {state.status === "error" ? (
        <ErrorState error={state.error} onRetry={state.reload} />
      ) : null}
      {state.status === "success" ? (
        <DataTable
          columns={columns}
          rows={state.data}
          rowKey={(r) => r.id}
        />
      ) : null}
      <ConfirmActionDialog
        open={pending !== null}
        onOpenChange={(next) => {
          if (!next) setPending(null)
        }}
        title="Revoke this session?"
        description={
          pending === null
            ? ""
            : `The session for ${pending.userName} on ${deviceOf(pending)} ends now, and that browser has to sign in again. This cannot be undone.`
        }
        impact={
          pending?.current
            ? "This is the session you are using now. Revoking it signs you out of this browser."
            : undefined
        }
        confirmLabel="Revoke session"
        destructive
        confirming={revoke.status === "pending"}
        onConfirm={() => void confirmRevoke()}
      >
        {revoke.error !== null ? (
          <p role="alert" className="text-sm text-destructive">
            {revoke.error.message}
          </p>
        ) : null}
      </ConfirmActionDialog>
    </div>
  )
}