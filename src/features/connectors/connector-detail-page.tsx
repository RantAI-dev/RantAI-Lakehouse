"use client"

import { useCallback, useRef, useState } from "react"
import Link from "next/link"
import { usePathname, useRouter, useSearchParams } from "next/navigation"
import {
  CircleCheckIcon,
  CircleXIcon,
  DatabaseIcon,
  GitCompareArrowsIcon,
  InfoIcon,
  LayoutGridIcon,
  PlugZapIcon,
  RadioIcon,
  type LucideIcon,
} from "lucide-react"
import { keepStripInView, LineTabsList, type LineTab } from "@/components/patterns/line-tabs"
import { MetadataList, type MetadataItem } from "@/components/patterns/metadata-list"
import { EntityHeader } from "@/components/patterns/page-header"
import { ErrorState, LoadingSkeleton } from "@/components/patterns/page-states"
import { HealthBadge, Pill } from "@/components/patterns/status-badge"
import { Button } from "@/components/ui/button"
import { Tabs, TabsContent } from "@/components/ui/tabs"
import { useService, useServiceAction } from "@/hooks/use-service"
import { SECRET_MANAGER_LABEL, type SecretManager } from "@/lib/connectors/secret-reference"
import {
  isConnectorSwitchedOff,
  SWITCHED_OFF_LABEL,
  SWITCHED_OFF_RUN_REASON,
  SWITCHED_OFF_TITLE,
} from "@/lib/connectors/switched-off"
import { runConnectionTest } from "@/lib/connectors/run-connection-test"
import { TEST_OUTCOME_TOAST, testOutcome, type TestOutcome } from "@/lib/connectors/test-result"
import { formatDateTime, formatRelativeTime } from "@/lib/format"
import { notifyError, notifyFailure, notifyInfo, notifySuccess } from "@/lib/notify"
import { cn } from "@/lib/utils"
import { connectorService } from "@/services"
import type { ConnectorDetail, ConnectorRun, ConnectorTestResult } from "@/services/contracts/connectors"
import { ConnectorChangeCapturePanel } from "./connector-change-capture-panel"
import { ConnectorDeleteDialog } from "./connector-delete-dialog"
import { ReplicationSlotHealth } from "@/features/governance/replication-slot-health"
import { ConnectorIngestPanel } from "./connector-ingest-panel"
import { ConnectorOAuthPanel, oauthSignIn } from "./connector-oauth-panel"
import { ConnectorOverview } from "./connector-overview"
import { ConnectorProbeHistoryPanel } from "./connector-probe-history-panel"
import { ConnectorSchemaChangesPanel, replacedTableNames } from "./connector-schema-changes-panel"
import { ConnectorSetupChecks } from "./connector-setup-checks"
import { RUN_COUNT_LATE_NOTE, useRunCountWait } from "./use-run-count-wait"
import { DIRECTION_LABEL } from "./connectors-columns"
import { usesNoCredential } from "./connector-form-parts"

type ConnectorTab = "overview" | "ingest" | "capture" | "schema" | "tests"

/**
 * The tabs, in order. `?tab=` names any but the first. "Change capture" is only for a connector that captures
 * changes (`SRC-4` decision S4-g); `parseTab` and the strip leave it out for every other.
 */
const TABS: { value: ConnectorTab; label: string; icon: LucideIcon }[] = [
  { value: "overview", label: "Overview", icon: LayoutGridIcon },
  { value: "ingest", label: "Ingest", icon: DatabaseIcon },
  { value: "capture", label: "Change capture", icon: RadioIcon },
  { value: "schema", label: "Schema changes", icon: GitCompareArrowsIcon },
  { value: "tests", label: "Connection tests", icon: PlugZapIcon },
]

function parseTab(raw: string | null): ConnectorTab {
  return TABS.find((t) => t.value === raw)?.value ?? "overview"
}

/**
 * How the credential is held, in words (`SRC-12` decision 10). An
 * environment variable is read when the API and the orchestrator start, so
 * the page says a restart is needed after changing one.
 */
function credentialFact(source: ConnectorDetail["credentialSource"]): string {
  switch (source) {
    case "managed":
      return "Stored by lakehouse, encrypted"
    case "env":
      return "Environment variable on the server (a restart is needed after a change)"
    case "file":
      return "File on the server"
    case "reference":
      return "Reference to a secret in the secret manager (read at every use, never copied)"
    default:
      return "Provisioned on the server"
  }
}

/**
 * What the connector's credential fact can say (`SRC-41` D15, QA
 * `LH-SRC-6-39`): `none` when the connection reads no credential at all
 * (Kafka with auth `none` is created with `source: "managed"` and no value, so
 * `credentialSource` alone read "Stored by lakehouse, encrypted" while the
 * review step said "No credential is stored"), `unknown` while the ingest spec
 * is still loading (a dash, not a claim it may have to take back), and
 * `stored` otherwise — a read that failed included, which keeps today's fact. `signed_out`
 * (`SRC-50`): an OAuth connector whose sign-in status says no token is stored.
 */
type CredentialState = "none" | "unknown" | "stored" | "signed_out"

/**
 * The row of facts under the title, the asset page's `MetadataList` with the
 * connector's own: who it belongs to, how its credential is held and when it
 * was last tested. The type (the description) and the environment (a pill by
 * the name) are already in the header and are not repeated here (reviewer
 * SHOULD-FIX R1).
 */
function connectorFacts(
  c: ConnectorDetail,
  secretManager: SecretManager | null,
  credential: CredentialState
): MetadataItem[] {
  return [
    { label: "Tenant", value: c.tenant || "Unassigned" },
    { label: "Residency", value: c.residency || "—" },
    { label: "Owner", value: c.owner || "—" },
    {
      label: "Credential",
      value:
        credential === "none"
          ? "None: this connection authenticates with none"
          : credential === "unknown"
            ? "—"
            : credential === "signed_out"
              ? "Not signed in: no token is stored"
              : credentialFact(c.credentialSource),
    },
    // `SRC-12` part B: which secret manager this installation reads from, when
    // the operator set one up.
    ...(secretManager ? [{ label: "Secret manager", value: SECRET_MANAGER_LABEL[secretManager] }] : []),
    {
      label: "Last test",
      value:
        c.lastTestAt === null ? (
          "Never tested"
        ) : (
          <span title={formatDateTime(c.lastTestAt)}>{formatRelativeTime(c.lastTestAt)}</span>
        ),
    },
  ]
}

/** How the notice under the header looks and what it calls each outcome. */
const NOTICE: Record<TestOutcome, { label: string; icon: LucideIcon; box: string; accent: string }> = {
  passed: {
    label: "Connection test passed",
    icon: CircleCheckIcon,
    box: "border-emerald-500/30 bg-emerald-500/5",
    accent: "text-emerald-600 dark:text-emerald-400",
  },
  failed: {
    label: "Connection test failed",
    icon: CircleXIcon,
    box: "border-destructive/30 bg-destructive/5",
    accent: "text-destructive",
  },
  unsupported: {
    label: "Not testable",
    icon: InfoIcon,
    box: "border-border bg-muted/30",
    accent: "text-muted-foreground",
  },
}

/**
 * What the last "Test connection" said, as a small bordered notice in the
 * tone of its outcome: the label (so the colour is never the only cue), then
 * the probe's message and, when one was measured, its latency.
 */
function TestNotice({ result }: { result: ConnectorTestResult }) {
  const outcome = testOutcome(result)
  const { label, icon: Icon, box, accent } = NOTICE[outcome]
  const latency = outcome !== "unsupported" && result.latencyMs !== null ? ` · ${result.latencyMs} ms` : ""
  return (
    <div className="flex flex-col gap-2">
      <div role="status" className={cn("flex items-start gap-2 rounded-lg border px-3 py-2", box)}>
        <Icon className={cn("mt-0.5 size-4 shrink-0", accent)} aria-hidden />
        <p className="min-w-0 text-sm">
          <span className={cn("font-medium", accent)}>{label}</span>
          <span className="ml-2 break-words text-foreground">
            {result.message}
            {latency}
          </span>
        </p>
      </div>
      {result.setupChecks && result.setupChecks.length > 0 ? <ConnectorSetupChecks checks={result.setupChecks} /> : null}
    </div>
  )
}

/**
 * The toast follows what the test found, not that the request went through:
 * `POST .../test` answers 200 for a probe that failed and for a type this
 * build cannot dial, so `withNotify` (which announces success for any answer)
 * is not used here.
 */
function announceTest(result: ConnectorTestResult) {
  const outcome = testOutcome(result)
  const title = TEST_OUTCOME_TOAST[outcome]
  if (outcome === "passed") notifySuccess(title)
  else if (outcome === "failed") notifyFailure(title)
  else notifyInfo(title)
}

/** The way back, in the same place on every state of the page. */
function SourcesLink() {
  return (
    <div className="flex items-center gap-2 text-xs text-muted-foreground">
      <Link href="/connectors" className="hover:underline">
        Sources
      </Link>
    </div>
  )
}

/**
 * One connector, at `/connectors/<id>`: what the Sources list used to open in
 * a side sheet, now an address of its own (plan
 * `docs/superpowers/plans/2026-10-05-connector-detail-page.md`, T1). The
 * header carries the status and the actions, with a row of facts under it
 * (plan section 10, U1-U2, U6); below that, one tab each for the overview, what
 * the connector ingests (kept mounted, so tables picked but not yet saved
 * survive a look at another tab), its schema changes (kept mounted too: the
 * Ingest tab marks the tables that wait) and its connection tests. The open tab lives
 * in `?tab=`, so a refresh or a shared link lands on it. The Ingest tab carries
 * the number of saved tables, and Connection tests a red `1` while the latest
 * test failed.
 */
export function ConnectorDetailPage({
  connectorId: id,
  disabledConnectorTypes = [],
}: {
  connectorId: string
  /** `ADM-5` D14: the installation's switched-off connector type names, passed by the route. */
  disabledConnectorTypes?: readonly string[]
}) {
  const router = useRouter()
  const pathname = usePathname()
  const searchParams = useSearchParams()
  // `keepDataOnReload`: a test reloads the detail to pick up the new health,
  // and on a whole page a skeleton in its place would also unmount the Ingest
  // tab and drop the table picks it is there to keep.
  const state = useService((s) => connectorService.getConnector(id, s), [id], {
    keepDataOnReload: true,
  })
  // `SRC-46` D2: read the detail again after a run ends, until the run is counted (see the hook).
  const { onRunEnded, lateNote } = useRunCountWait(state.data, state.reload)
  // `SRC-75` D5: the Schema changes tab reads its list again when a run ends, the same signal that reloads the
  // connector, so a change the run found is listed beside the pause it caused.
  const [runEndedKey, setRunEndedKey] = useState(0)
  const handleRunEnded = useCallback(
    (run: ConnectorRun) => {
      onRunEnded(run)
      setRunEndedKey((k) => k + 1)
    },
    [onRunEnded]
  )
  const [deleteOpen, setDeleteOpen] = useState(false)
  const urlTab = parseTab(searchParams.get("tab"))
  const [tab, setTab] = useState<ConnectorTab>(urlTab)
  // A link to another `?tab=` of this same page changes only the URL: the
  // page stays mounted, so the URL's tab is taken over here, during render.
  const [seenUrlTab, setSeenUrlTab] = useState(urlTab)
  if (urlTab !== seenUrlTab) {
    setSeenUrlTab(urlTab)
    setTab(urlTab)
  }
  const testAction = useServiceAction(async (signal, connectorId: string) => {
    try {
      const result = await runConnectionTest(connectorService, connectorId, signal)
      // A cancelled request is not an answer; announce nothing for it.
      if (!signal.aborted) announceTest(result)
      return result
    } catch (err) {
      // The request itself failed (not a probe that failed): the shared
      // translation of the error, as `withNotify` would give it.
      notifyError(TEST_OUTCOME_TOAST.failed, err)
      throw err
    }
  })
  const [historyKey, setHistoryKey] = useState(0)
  // The latest test, for the red count on the Connection tests tab. Reloaded
  // after a test of this page; `keepDataOnReload` so the count does not blink
  // out while it is asked again.
  // What this installation offers for a credential. A failed read only means
  // the "Secret manager" fact is left out; nothing else on the page needs it.
  const credentialSettings = useService((s) => connectorService.getCredentialSettings(s), [])
  // Only a connector that signs in with OAuth shows the Sign in panel
  // (`SRC-12` part C); its ingest spec says which one that is.
  const ingestSpec = useService((s) => connectorService.getIngestSpec(id, s), [id])
  const oauth = ingestSpec.status === "success" ? oauthSignIn(ingestSpec.data) : null
  // `SRC-50`: what the Sign in panel's own status call says, passed up instead of asked twice.
  // `null` until it answers, so the header keeps today's display meanwhile.
  const [oauthSignedIn, setOauthSignedIn] = useState<boolean | null>(null)
  const signedOut = oauth !== null && oauthSignedIn === false
  // A connector that captures changes shows the Change capture tab (`SRC-4` S4-g) and, on
  // its Overview tab, its own Postgres replication slot (`WEB-3` S2-D3). Both read this one
  // predicate so a connector cannot show one and not the other (rule 4); the spec may say
  // "cdc" in either field, and the API sets the two together. Decided by the spec the page
  // already loads, so a connector that does not capture changes asks for nothing more.
  const capturesChanges =
    ingestSpec.status === "success" &&
    (ingestSpec.data.adapter === "cdc" || ingestSpec.data.ingestMode === "cdc")
  // A link to the Change capture tab for any other connector lands on the overview once
  // the spec has said so.
  const shownTab: ConnectorTab =
    tab === "capture" && ingestSpec.status === "success" && !capturesChanges ? "overview" : tab
  const latestProbe = useService((s) => connectorService.listProbeHistory(id, 1, s), [id], {
    keepDataOnReload: true,
  })
  // How many tables the Ingest tab's panel reports as saved. The panel is
  // mounted from the start (`keepMounted`) and already reads the spec, so the
  // count costs no request of its own.
  const [savedTables, setSavedTables] = useState<number | null>(null)
  // Which tables wait for a schema decision (`SRC-8`), from the one list the
  // Schema changes tab reads; the Ingest tab marks them without a request of
  // its own, and the tab carries how many there are.
  const [waiting, setWaiting] = useState<{ tables: ReadonlySet<string>; groups: number }>({
    tables: new Set(),
    groups: 0,
  })
  const onWaiting = useCallback((tables: Set<string>, groups: number) => setWaiting({ tables, groups }), [])
  const tabsRootRef = useRef<HTMLDivElement>(null)

  const selectTab = useCallback(
    (next: ConnectorTab) => {
      setTab(next)
      const params = new URLSearchParams(searchParams.toString())
      if (next === "overview") params.delete("tab")
      else params.set("tab", next)
      const query = params.toString()
      // The History API rather than the router: Next keeps
      // `useSearchParams` in step with it, and a tab switch needs no
      // server round trip.
      window.history.replaceState(null, "", query ? `${pathname}?${query}` : pathname)
      keepStripInView(tabsRootRef.current)
    },
    [pathname, searchParams]
  )

  if (state.status === "loading") {
    return (
      <div className="flex flex-col gap-4">
        <SourcesLink />
        <LoadingSkeleton rows={4} />
      </div>
    )
  }
  if (state.status === "error") {
    // A connector that does not exist, or belongs to another tenant, is the
    // API's own sentence in the shared error state; the link keeps it from
    // being a dead end.
    return (
      <div className="flex flex-col gap-4">
        <SourcesLink />
        <ErrorState error={state.error} onRetry={state.reload} />
      </div>
    )
  }
  const c = state.data
  // `ADM-5` D12 / `ADM-5-AC8`: an existing connector of a switched-off type
  // stays readable and listed, marked here, and cannot be run.
  const switchedOff = isConnectorSwitchedOff(c, disabledConnectorTypes)
  const pausedPill = c.pausedReason ? <Pill tone="warning">Paused: {c.pausedReason}</Pill> : null
  const inUse = c.dependentPipelines.length
  const latest = latestProbe.data?.results[0]
  // A count only where there is something to say: the saved tables once the
  // panel has reported them, and a failing latest test. Never a placeholder.
  const counts: Record<ConnectorTab, LineTab["count"]> = {
    overview: null,
    ingest: savedTables === null ? null : { count: savedTables },
    capture: null,
    schema: waiting.groups > 0 ? { count: waiting.groups, tone: "warning" } : null,
    tests: latest && !latest.ok ? { count: 1, tone: "danger" } : null,
  }
  const stripTabs: LineTab[] = TABS.filter((t) => t.value !== "capture" || capturesChanges).map((t) => ({
    ...t,
    count: counts[t.value],
  }))

  return (
    <div className="flex flex-col gap-3">
      <EntityHeader
        className="pb-3"
        eyebrow={
          <Link href="/connectors" className="hover:underline">
            Sources
          </Link>
        }
        title={c.name}
        titleAccessory={
          <>
            {/* `ADM-5` D12 / `ADM-5-AC8`: an existing connector of a switched-off
                type stays listed and readable, marked "Switched off". */}
            {switchedOff ? (
              <Pill tone="warning" title={SWITCHED_OFF_TITLE}>
                {SWITCHED_OFF_LABEL}
              </Pill>
            ) : null}
            {/* `SRC-75` D7 (QA `LH-SRC-3-09` finding 6): while paused, the pause takes the health badge's place.
                The stored health describes the last runs and is shown again after resume. */}
            {signedOut ? <Pill tone="warning">Not signed in</Pill> : (pausedPill ?? <HealthBadge health={c.health} />)}
            <Pill tone="neutral">{DIRECTION_LABEL[c.direction]}</Pill>
            {signedOut ? pausedPill : null}
            {c.environment ? <Pill tone="neutral">{c.environment}</Pill> : null}
          </>
        }
        description={c.type}
        actions={
          <>
            <Button
              size="sm"
              variant="outline"
              disabled={testAction.status === "pending"}
              onClick={async () => {
                await testAction.run(id)
                state.reload()
                latestProbe.reload()
                setHistoryKey((k) => k + 1)
              }}
            >
              {testAction.status === "pending" ? "Testing…" : "Test connection"}
            </Button>
            <Button size="sm" variant="outline" render={<Link href={`/connectors/${id}/edit`} />}>
              Edit
            </Button>
            <Button size="sm" render={<Link href={`/pipelines/create?connectorId=${id}`} />}>
              Create pipeline
            </Button>
            {c.auditEventId ? (
              <Button
                size="sm"
                variant="ghost"
                render={<Link href={`/audit?event=${c.auditEventId}`} />}
              >
                Audit
              </Button>
            ) : null}
            <Button
              size="sm"
              variant="ghost"
              className="text-destructive hover:text-destructive"
              disabled={inUse > 0}
              title={
                inUse > 0
                  ? `Used by ${inUse} pipeline${inUse === 1 ? "" : "s"} (see Used by); those must be deleted or moved first`
                  : undefined
              }
              onClick={() => setDeleteOpen(true)}
            >
              Delete
            </Button>
          </>
        }
      />
      <MetadataList
        density="compact"
        columns={3}
        items={connectorFacts(
          c,
          credentialSettings.status === "success" ? credentialSettings.data.secretManager : null,
          // The spec says whether the connection reads a credential; until it
          // has answered, the fact makes no claim (D15).
          ingestSpec.status === "loading"
            ? "unknown"
            : ingestSpec.status === "success" &&
                usesNoCredential(ingestSpec.data.adapter ?? null, ingestSpec.data.dial)
              ? "none"
              : signedOut
                ? "signed_out"
                : "stored"
        )}
      />
      <ConnectorDeleteDialog
        connector={c}
        dependents={c.dependentPipelines}
        open={deleteOpen}
        onOpenChange={setDeleteOpen}
        onDeleted={() => router.push("/connectors")}
        oauth={oauth}
      />
      {oauth ? <ConnectorOAuthPanel connectorId={id} onChanged={state.reload} onSignedIn={setOauthSignedIn} /> : null}
      {testAction.data ? <TestNotice result={testAction.data} /> : null}
      <div ref={tabsRootRef}>
        <Tabs value={shownTab} onValueChange={(v) => selectTab(v as ConnectorTab)} className="gap-3">
          <LineTabsList tabs={stripTabs} active={shownTab} />
          <TabsContent value="overview">
            {/* Remounted on every visit (and after a test), so it never
                shows a schedule or a run from before a change elsewhere. */}
            <div className="flex flex-col gap-3">
              <ConnectorOverview key={historyKey} detail={c} onOpenTab={selectTab} />
              {capturesChanges ? (
                <ReplicationSlotHealth
                  connectorId={id}
                  title="Replication slot"
                  description="This connector's Postgres replication slot as last checked (every 15 minutes). A disconnected slot is critical whatever its size: it keeps WAL on the source database."
                  emptyLine="No replication-slot reading for this connector yet. The check runs every 15 minutes once the connector is streaming."
                  refreshKey={historyKey}
                />
              ) : null}
            </div>
          </TabsContent>
          <TabsContent value="ingest" keepMounted>
            {/* SRC-49 (4): from the 3-minute mark the badge is late for a known reason. */}
            {lateNote ? (
              <p role="status" className="mb-3 text-sm text-muted-foreground">
                {RUN_COUNT_LATE_NOTE}
              </p>
            ) : null}
            <ConnectorIngestPanel
              connectorId={id}
              connectorName={c.name}
              layout="page"
              onTableCount={setSavedTables}
              pausedReason={c.pausedReason}
              waitingTables={waiting.tables}
              onResumed={state.reload}
              onPaused={state.reload}
              onRunEnded={handleRunEnded}
              signInReason={signedOut ? "Sign in on the connector page before running." : null}
              switchedOffReason={switchedOff ? SWITCHED_OFF_RUN_REASON : null}
            />
          </TabsContent>
          {capturesChanges ? (
            <TabsContent value="capture">
              <ConnectorChangeCapturePanel connectorId={id} pausedReason={c.pausedReason} onChanged={state.reload} />
            </TabsContent>
          ) : null}
          <TabsContent value="schema" keepMounted>
            <ConnectorSchemaChangesPanel
              connectorId={id}
              connectorType={c.type}
              policy={c.schemaChangePolicy}
              pausedReason={c.pausedReason}
              runEndedKey={runEndedKey}
              replacedTables={ingestSpec.status === "success" ? replacedTableNames(ingestSpec.data.sourceObjects) : undefined}
              onChanged={state.reload}
              onWaiting={onWaiting}
            />
          </TabsContent>
          <TabsContent value="tests">
            <ConnectorProbeHistoryPanel connectorId={id} refreshKey={historyKey} />
          </TabsContent>
        </Tabs>
      </div>
    </div>
  )
}
