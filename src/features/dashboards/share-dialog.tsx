"use client";

import * as React from "react";
import { Check, Copy, KeyRound, Share2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Dialog, DialogClose, DialogContent, DialogFooter, DialogHeader, DialogTitle,
} from "@/components/ui/dialog";
import { Switch } from "@/components/ui/switch";
import { apiFetch } from "@/services/http";
// BI-19 part A review fix (SHOULD-FIX) R4: features import `@/services` only.
import { dashboardService, type EmbedInfo } from "@/services";
import { copyText as copyToClipboard } from "@/lib/copy-text";
import { readableErrorMessage } from "@/lib/notify-message";
import { PublicLinkPanel } from "./public-link-panel";
import { PeoplePanel } from "./people-panel";
import { AllowedSitesEditor, WithdrawTokens } from "./embed-access-panel";
import { Input } from "@/components/ui/input";
import { sampleTokenExpired, sampleTokenExpiry, tokenRules } from "./share-embed";
import { EmbedSettingsPanel } from "./embed-settings-panel";

async function putBoard(body: Record<string, unknown>): Promise<Record<string, unknown>> {
  const res = await apiFetch("/api/dashboard/boards", {
    method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  const data = (await res.json().catch(() => ({}))) as Record<string, unknown>;
  if (!res.ok) {
    const raw = typeof data.error === "string" ? data.error : `Request failed (${res.status}).`;
    throw new Error(readableErrorMessage(raw));
  }
  return data;
}

// SEC-12: until the first answer arrives the dialog offers no sample token or
// withdrawal it cannot back. Whether "not configured" is shown is decided by
// `infoState`, not by these placeholder values.
const EMPTY_INFO: EmbedInfo = {
  enabled: false, supported: false, maxLifetimeSeconds: 86_400, revokedBefore: null, allowedOrigins: [],
};

/** `null` when the state could not be loaded (not the same as "not configured"). */
async function fetchEmbedInfo(board: string, chart?: string): Promise<EmbedInfo | null> {
  try {
    return await dashboardService.getEmbedInfo(board, undefined, chart);
  } catch {
    return null;
  }
}

type EmbedTarget = "dashboard" | "chart";
type SampleToken = { token: string; expiresAt: number | null; selection: string };
type SampleState = "idle" | "loading" | "ready" | "failed";

/** Public link, iframe embed and signed embedding for one user dashboard. */
export function ShareDialog({
  board, dashName, open, onOpenChange, canWrite = true, embedDisabled = false,
}: {
  readonly board: string;
  readonly dashName: string;
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
  /** Whether the caller may save filter modes; the server checks it too (`dashboard:write`). */
  readonly canWrite?: boolean;
  /** `ADM-5 Opus review fix (S3)`: hide and do not read public-link/embed controls when `embed` is off. */
  readonly embedDisabled?: boolean;
}) {
  const [info, setInfo] = React.useState<EmbedInfo>(EMPTY_INFO);
  const [infoState, setInfoState] = React.useState<"loading" | "ready" | "failed">("loading");
  const [target, setTarget] = React.useState<EmbedTarget>("dashboard");
  const [chart, setChart] = React.useState("");
  const selection = target === "chart" ? `chart:${chart}` : "dashboard";
  const [sample, setSample] = React.useState<SampleToken | null>(null);
  const [sampleState, setSampleState] = React.useState<SampleState>("idle");
  const [sampleNonce, setSampleNonce] = React.useState(0);
  const [now, setNow] = React.useState(() => Date.now());
  const infoLoaded = React.useRef(false);
  const embedEnabled = info.enabled;
  const [busy, setBusy] = React.useState(false);
  const [embedError, setEmbedError] = React.useState<string | null>(null);
  const [copied, setCopied] = React.useState<string | false>(false);
  const [copyFailed, setCopyFailed] = React.useState(false);

  // Reset the selection and the loaded state whenever the dialog closes or
  // changes board, so the next open starts on the dashboard and never flashes
  // the previous board's sample token.
  React.useEffect(() => {
    infoLoaded.current = false;
    setTarget("dashboard");
    setChart("");
    setSample(null);
    setSampleState("idle");
    setInfo(EMPTY_INFO);
    setInfoState("loading");
  }, [board, open]);

  React.useEffect(() => {
    if (!open || embedDisabled) return;
    const chooseChart = target === "chart";
    const chartId = chooseChart ? chart : "";
    const noChartYet = chooseChart && !chartId;
    let cancelled = false;
    setCopied(false);
    setEmbedError(null);
    setSample(null);
    setSampleState(noChartYet ? "idle" : "loading");
    void (async () => {
      // `BI-81`: the sample token names the selected resource (the dashboard,
      // or the chosen chart) and changes with the selection. When One chart is
      // chosen but no chart is picked yet, refresh the board settings with no
      // chart but do not offer the dashboard token as the sample.
      const loaded = await fetchEmbedInfo(board, noChartYet ? undefined : chartId || undefined);
      if (cancelled) return;
      if (!loaded) {
        if (!infoLoaded.current) {
          setInfo(EMPTY_INFO);
          setInfoState("failed");
        }
        setSample(null);
        setSampleState("failed");
        return;
      }
      infoLoaded.current = true;
      setInfo(loaded);
      setInfoState("ready");
      if (noChartYet) { setSample(null); setSampleState("idle"); return; }
      if (loaded.sampleToken) {
        setSample({ token: loaded.sampleToken, expiresAt: sampleTokenExpiry(loaded.sampleToken), selection });
        setSampleState("ready");
        setNow(Date.now());
      } else {
        setSample(null);
        setSampleState("idle");
      }
    })();
    return () => { cancelled = true; };
  }, [open, embedDisabled, board, target, chart, sampleNonce, selection]);

  // Tick at the sample token's `exp` so an expired token stops being offered
  // as valid even while the dialog stays open.
  React.useEffect(() => {
    const expiresAt = sample?.expiresAt ?? null;
    if (expiresAt === null) return;
    const left = expiresAt - Date.now();
    if (left <= 0) { setNow(Date.now()); return; }
    const timer = setTimeout(() => setNow(Date.now()), Math.min(left + 50, 2_147_000_000));
    return () => clearTimeout(timer);
  }, [sample?.expiresAt, sample?.token]);

  async function setEmbed(enable: boolean) {
    setBusy(true);
    setEmbedError(null);
    try {
      await putBoard({ id: board, embed: enable });
      // Re-read the state and mint a fresh sample for the current selection.
      setSampleNonce((n) => n + 1);
    } catch (err) {
      setEmbedError(err instanceof Error ? err.message : "Could not update signed embedding.");
    } finally { setBusy(false); }
  }

  async function copyText(text: string, key: string) {
    if (!text) return;
    // `copyToClipboard` works on an http origin too; "Copied" only on success.
    const ok = await copyToClipboard(text);
    setCopyFailed(!ok);
    setCopied(ok ? key : false);
    setTimeout(() => { setCopied(false); setCopyFailed(false); }, ok ? 1800 : 4000);
  }

  const origin = typeof window !== "undefined" ? window.location.origin : "";
  const chooseChartFirst = target === "chart" && !chart;
  // A token minted for another selection is never shown as current, even on
  // the render before the selection effect clears it.
  const shownSample = sample !== null && sample.selection === selection ? sample : null;
  const samplePending = sampleState === "loading" || (sample !== null && shownSample === null);
  const sampleExpired = shownSample !== null && sampleTokenExpired(shownSample.expiresAt, now);
  const sampleValid = sampleState === "ready" && shownSample !== null && !sampleExpired;
  const signedPreviewUrl = sampleValid && shownSample ? `${origin}/embed/signed/${shownSample.token}` : "";
  const notConfigured = infoState === "ready" && !info.supported && (!info.reason || info.reason === "embedding is not configured");
  const unsupportedReason = infoState === "ready" && !info.supported && !notConfigured ? info.reason : undefined;
  // The panel's preview and snippet must never use a stale/expired token.
  const panelInfo = React.useMemo<EmbedInfo>(
    () => ({ ...info, sampleToken: sampleValid && shownSample ? shownSample.token : undefined }),
    [info, shownSample, sampleValid],
  );

  const copyLabel = (k: string, label: string) => (
    <>
      {copied === k ? <Check className="size-4 text-emerald-500" /> : <Copy className="size-4" />}
      {copied === k ? "Copied" : label}
    </>
  );

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[85vh] overflow-y-auto overflow-x-hidden sm:max-w-md">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2"><Share2 className="size-4" /> Share “{dashName}”</DialogTitle>
        </DialogHeader>
        <div className="space-y-3">
          <PeoplePanel kind="board" id={board} />
          {!embedDisabled ? (
            <>
          <PublicLinkPanel board={board} />

          <div className="space-y-2 rounded-lg border border-border bg-muted/20 p-3">
            <div className="flex items-start gap-3">
              <KeyRound className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
              <div className="min-w-0 flex-1">
                <p className="text-sm font-medium">Signed embedding</p>
                <p className="text-xs text-muted-foreground">Your app signs a token per viewer, with locked filters.</p>
              </div>
              <Switch checked={embedEnabled} disabled={busy || notConfigured || (Boolean(unsupportedReason) && !embedEnabled)}
                onCheckedChange={(v) => void setEmbed(v)} aria-label="Signed embedding" />
            </div>

            {infoState === "failed" ? (
              <p role="alert" className="text-[11px] text-destructive">The signed-embedding state could not be loaded. Close and reopen this dialog to try again.</p>
            ) : null}
            {embedError ? (
              <p role="alert" className="text-[11px] text-destructive">{embedError}</p>
            ) : null}
            {notConfigured ? (
              <p role="status" className="text-[11px] text-amber-600 dark:text-amber-400">
                Signed embedding is not configured on this server (<code className="rounded bg-muted px-1 font-mono">EMBED_SECRET</code> is not set).
              </p>
            ) : null}
            {unsupportedReason ? (
              <p role="status" className="text-[11px] text-amber-600 dark:text-amber-400">
                {unsupportedReason}
              </p>
            ) : null}

            {embedEnabled && info.supported ? (
              <div className="space-y-2 pt-1">
                <p className="text-[11px] text-muted-foreground">{tokenRules(info.maxLifetimeSeconds)}</p>

                <div className="space-y-1">
                  <div className="flex items-center justify-between gap-2">
                    <p className="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                      {sampleExpired ? "Sample token (expired)" : "Sample token (valid 1 hour)"}
                    </p>
                    {chooseChartFirst ? null : (
                      <Button size="sm" variant="ghost" disabled={samplePending}
                        onClick={() => setSampleNonce((n) => n + 1)}>Regenerate</Button>
                    )}
                  </div>
                  {chooseChartFirst ? (
                    <p className="text-[11px] text-muted-foreground">Choose a chart to create the sample token.</p>
                  ) : sampleState === "failed" && !samplePending ? (
                    <p role="alert" className="text-[11px] text-destructive">Could not create a sample token. Try again.</p>
                  ) : samplePending ? (
                    <p role="status" className="text-[11px] text-muted-foreground">Creating a sample token…</p>
                  ) : shownSample ? (
                  <>
                  <div className="flex items-center gap-2">
                    <Input readOnly value={shownSample.token} aria-label="Sample token"
                      aria-invalid={sampleExpired || undefined}
                      className="truncate font-mono text-[11px]" onFocus={(e) => e.currentTarget.select()} />
                    <Button size="sm" variant="outline" disabled={!sampleValid}
                      onClick={() => { if (sampleValid && shownSample) void copyText(shownSample.token, "token"); }}>
                      {copyLabel("token", "Copy token")}
                    </Button>
                    {signedPreviewUrl ? (
                      <a href={signedPreviewUrl} target="_blank" rel="noopener noreferrer" className="shrink-0 text-xs font-medium text-primary hover:underline">Preview ↗</a>
                    ) : null}
                  </div>
                  {sampleExpired ? (
                    <p role="status" className="text-[11px] text-amber-600 dark:text-amber-400">
                      This sample token has expired. Regenerate it before copying or previewing.
                    </p>
                  ) : null}
                  </>
                  ) : (
                    <p className="text-[11px] text-muted-foreground">No sample token to preview.</p>
                  )}
                </div>

                <EmbedSettingsPanel board={board} info={panelInfo} origin={origin} canWrite={canWrite} onInfo={setInfo}
                  target={target} chart={chart} onTargetChange={setTarget} onChartChange={setChart} />
              </div>
            ) : null}

            {/* SEC-90 Opus R1 review fix (SHOULD-FIX 3): keep token withdrawal available
                for any manager when embedding is already enabled, even if publisher
                coverage withholds the sample token (still hidden when not configured). */}
            {embedEnabled && infoState === "ready" && !notConfigured ? (
              <div className="pt-1">
                <WithdrawTokens board={board} revokedBefore={info.revokedBefore}
                  onRevokedAll={(at) => setInfo((cur) => ({ ...cur, revokedBefore: at }))} />
              </div>
            ) : null}
          </div>

          {/* SEC-111: a manager whose own live view is narrower than Dashboard Viewer
              cannot publish or widen a signed embed; the server refuses the origin edit
              as well, and the dialog does not offer it. */}
          {!unsupportedReason ? (
            <AllowedSitesEditor board={board} saved={info.allowedOrigins}
              onSaved={(origins) => setInfo((cur) => ({ ...cur, allowedOrigins: origins }))} />
          ) : null}
            </>
          ) : null}
        </div>
        {copyFailed ? <p role="alert" className="text-xs text-destructive">Could not copy — select the text and copy it</p> : null}
        <DialogFooter>
          <DialogClose render={<Button variant="ghost" size="sm" />}>Close</DialogClose>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
