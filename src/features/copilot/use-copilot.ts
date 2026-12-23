"use client";

import * as React from "react";
import { usePathname } from "next/navigation";
import type { ToolStep } from "./tool-step";
import { ALL_CAP_KEYS, toolsFromCaps } from "./capabilities";
import { derivePageContext, suggestionsFor, type PageContext } from "./page-context";
import { notifyDashboardsChanged } from "@/features/dashboards/dashboard-events";
import { notifyPipelinesChanged } from "@/features/pipelines/pipeline-events";
import { changedABoard, takeNewBoardChanges } from "./board-change";
import { takeNewPipelineChanges } from "./pipeline-change";
import { readNdjson } from "@/lib/ndjson";
import { notifyError, notifySuccess } from "@/lib/notify";
import { useOptionalAuth } from "@/features/auth/auth-provider";
import { agentService, chatSessionService, chatTermService } from "@/services";
import { isServiceError } from "@/services/errors";
import { apiFetch } from "@/services/http";
import { answerAsk, type AskAnswer } from "./answer-ask";
import { approvalErrorOf, approvalStateOf } from "./approval-state";

export type Mode = "ask" | "build";
export type DockPosition = "bottom" | "right";
/**
 * One table the person pointed the chat at with `@` (`AI-26`). `name` is the
 * picked table's display name, kept in the browser only so the sent bubble
 * can pill the token; it is never part of the chat request body.
 */
export type TableMention = { kind: "table"; key: string; name?: string };
export type Msg = {
  /** Stable React key; older saved sessions get one when loaded. */
  id?: string;
  role: "user" | "assistant";
  content: string;
  /** The user stopped this answer before it arrived. */
  stopped?: boolean;
  tools?: ToolStep[];
  buildRunId?: string;
  chartCreated?: boolean;
  /** The steps the request still has, sent back after the draft is confirmed (`AI-15`). */
  nextStep?: string;
  /**
   * A synthetic continuation message the console sends back to the model
   * (`AI-15`): kept in the conversation and sent as history, never shown as
   * the person's bubble (`AI-50` QA retest).
   */
  internal?: boolean;
  /** Wall time from send to answer, measured in this browser. */
  elapsedMs?: number;
  /** When the message was sent or the answer arrived (ISO). Older saved messages have none. */
  at?: string;
  /** The tables this user message picked with `@` (`AI-26`); the bubble pills their tokens. */
  mentions?: TableMention[];
  /** The model's reasoning for this answer (`reasoning` stream events), never part of `content`. */
  reasoning?: string;
  /** How long the model reasoned, from its first reasoning piece to its first answer text or the end. */
  reasoningMs?: number;
  /**
   * This browser just streamed this answer, so the reveal finishes from what
   * was on screen (`AI-24` D5). Never saved: a conversation reopened later
   * shows its answers whole.
   */
  streamed?: boolean;
};
export type SessionMeta = {
  id: string;
  title: string;
  mode: string;
  updatedAt?: string;
  chartCreated?: boolean;
  /** Last message's content, truncated server-side; still markdown. */
  preview?: string;
};

/** What Copilot is doing while an answer is on its way. */
export type ChatProgress = {
  /** `verifying`: the server is having the model re-check figures its draft could not back with a tool result. */
  phase: "thinking" | "tool" | "verifying";
  tool?: string;
  startedAt: number;
  /** Tools already started in this answer, oldest first (the current one last). */
  steps?: string[];
};

function newMsgId(): string {
  return typeof crypto !== "undefined" && "randomUUID" in crypto
    ? crypto.randomUUID()
    : `m_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 8)}`;
}

/**
 * The message a failed chat request should show, from its JSON error body.
 * When the server logged the provider's error it says under which reference
 * (`errorId`, SEC-11); the user can quote it to an administrator.
 */
export function chatErrorText(body: unknown): string {
  const b = (body ?? {}) as { error?: string; detail?: string; hint?: string; errorId?: string };
  const text = b.detail ?? b.error ?? "AI Copilot couldn't answer. Try again.";
  return b.errorId ? `${text} Reference: ${b.errorId}` : text;
}

type ChatResult = {
  answer?: string;
  toolTrace?: ToolStep[];
  buildRunId?: string;
  chartCreated?: boolean;
  /** The steps the request still has, sent back after the draft is confirmed (`AI-15`). */
  nextStep?: string;
};

/** What an answer with no text and no tool steps is shown as. */
export const NO_ANSWER_TEXT = "AI Copilot didn't return an answer.";

/** How many recent sessions the header history menus list. */
export const RECENT_SESSIONS = 20;

/** Whether the recent sessions were read: Home tells "no chats yet" from "could not load" (`WEB-17` T5). */
export type SessionsRead = "loading" | "ok" | "error";

/**
 * The line a stopped answer is sent to the model as (`BI-41` D3). An answer
 * stopped mid-way is saved as an assistant message with empty content and
 * `stopped: true`; the request used to drop every empty message, so the
 * model saw the stopped question as an unanswered user turn directly before
 * the new one and answered both. The saved message is unchanged, so a
 * session saved before this line is sent the same way.
 */
export const STOPPED_ANSWER_TEXT = "(The person stopped this answer before it finished.)";

/**
 * The messages a chat request sends (`BI-41` D3): every message with content,
 * and a stopped answer as [`STOPPED_ANSWER_TEXT`]. Other empty messages are
 * still dropped: they carry nothing the model can use.
 */
export function chatHistory(messages: Msg[]): { role: Msg["role"]; content: string }[] {
  return messages.flatMap((m) => {
    if (m.role === "assistant" && m.stopped) {
      return [{ role: m.role, content: STOPPED_ANSWER_TEXT }];
    }
    const content = withSettledSteps(m);
    return content ? [{ role: m.role, content }] : [];
  });
}

/**
 * The message's text with one line per tool step the person settled
 * (`AI-21` follow-up). The model reads only the chat text, so a confirmed
 * save that is not written down here looks like a draft still waiting for
 * confirmation, and "undo that" finds nothing to undo. A step still waiting
 * for confirmation adds nothing: it is still a draft. A message with no
 * settled step is returned as it is.
 */
function withSettledSteps(m: Msg): string {
  const lines = (m.tools ?? []).flatMap((step) => {
    const saved = savedItem(step);
    if (saved !== null) return [`Saved: ${saved}`];
    const result = (step.result ?? {}) as { cancelled?: unknown };
    if (step.ok === false && result.cancelled === true) return [`Cancelled by the person: ${step.tool}`];
    return [];
  });
  if (lines.length === 0) return m.content;
  return [m.content, ...lines].filter(Boolean).join("\n");
}

/**
 * The text a continuation is sent as (`AI-15`): the objects the person
 * confirmed and that were saved, then the step the request still has.
 * The model reads only the text of the chat, so the saved objects have
 * to be named in it — without them it drafts them again.
 *
 * One item per confirmed step that succeeded, in the order of the steps:
 * `<tool> <id> "<title>"`. The id is `result.id`, or `result.field.id`
 * for a calculated field; the title is `result.title`, else
 * `result.name`, else `result.field.name`. A part the result does not
 * carry is left out, so the item is the tool name alone when there is
 * neither an id nor a title.
 */
export function continuationText(messages: Msg[], index: number, nextStep: string): string {
  const items = (messages[index]?.tools ?? [])
    .map((step) => savedItem(step))
    .filter((item): item is string => item !== null);
  return `Confirmed and saved: ${items.join("; ")}. Do not draft these again. Continue: ${nextStep}`;
}

/**
 * The item that names one saved object, or null when the step is not one:
 * a step that failed, one the person never confirmed, or one that still
 * waits for the person to confirm it has saved nothing.
 */
function savedItem(step: ToolStep): string | null {
  if (step.ok !== true) return null;
  if (step.confirmed !== true) return null;
  const result = (step.result ?? {}) as {
    id?: unknown;
    title?: unknown;
    name?: unknown;
    field?: unknown;
    needs_confirmation?: unknown;
  };
  if (result.needs_confirmation) return null;
  const field = (result.field ?? {}) as { id?: unknown; name?: unknown };
  const id = textOf(result.id) ?? textOf(field.id);
  const title = savedTitle(result);
  return `${step.tool}${id ? ` ${id}` : ""}${title ? ` "${title}"` : ""}`;
}

/**
 * The title a saved result carries: `title`, else `name`, else
 * `field.name`, or null when it carries none. Shared by the continuation
 * text and the status line under a reply.
 */
export function savedTitle(result: unknown): string | null {
  const r = (result ?? {}) as { title?: unknown; name?: unknown; field?: unknown };
  const field = (r.field ?? {}) as { name?: unknown };
  return textOf(r.title) ?? textOf(r.name) ?? textOf(field.name);
}

/** The text a result carries, or null when it carries none. */
function textOf(value: unknown): string | null {
  return typeof value === "string" && value.trim() ? value.trim() : null;
}

/**
 * How many continuation messages may follow one message the person typed
 * (`AI-15`). The cap keeps a request that never finishes from looping.
 */
export const MAX_CONTINUATIONS = 3;

/**
 * The AI Copilot brain, SHARED (via context) by the global chat dock, the
 * /copilot page, AND the history list in the sidebar. Manages the
 * conversation (Ask/Build mode, send, the tool loop) AND history
 * (save/load sessions from console.chat_session). One instance means every
 * view stays consistent.
 */
/**
 * The messages as the server stores them. `streamed` is this browser's
 * marker for the answer it just watched arrive (`AI-24` D5); `undefined` is
 * left out of the JSON, so a reopened conversation shows its answers whole.
 */
function savedMessages(msgs: Msg[]): Msg[] {
  // AI-28 / LH-AI-18-09: `approvalState` is read from the run on open,
  // never stored, so a later open reads the run again instead of showing
  // a state that has since changed.
  return msgs.map((m) => ({
    ...m,
    streamed: undefined,
    tools: m.tools?.map((s) => {
      const copy = { ...s };
      delete copy.approvalState;
      delete copy.approvalError;
      return copy;
    }),
  }));
}

/**
 * AI-28 review R2: tag a reopened approval step by the ids stored in the
 * conversation — the run id, or an approval id the run carries — never by the
 * position the step had when the chat was loaded. A message can be sent or
 * removed while the lookups are in flight, so an index would point at the
 * wrong step. The caller applies this inside a `setMessages` updater so it
 * runs against the latest state, not a snapshot taken at load time.
 */
function tagApprovalStep(
  messages: Msg[],
  run: {
    id: string;
    status: string;
    approvals?: { id: string }[];
    steps?: { label: string; detail?: string }[];
  },
): Msg[] {
  const approvalIds = new Set(run.approvals?.map((a) => a.id) ?? []);
  const steps = run.steps ?? [];
  const last = steps[steps.length - 1];
  const state = approvalStateOf(run.status, last?.label);
  const error = approvalErrorOf(last?.label, last?.detail);
  let changed = false;
  const next = messages.map((msg) => {
    if (!msg.tools) return msg;
    let touched = false;
    const tools = msg.tools.map((step) => {
      const result = step.result as { approval_id?: unknown; run_id?: unknown } | null | undefined;
      const matches =
        (typeof result?.run_id === "string" && result.run_id === run.id) ||
        (typeof result?.approval_id === "string" && approvalIds.has(result.approval_id));
      if (!matches || (step.approvalState === state && step.approvalError === error)) return step;
      touched = true;
      return { ...step, approvalState: state, approvalError: error };
    });
    if (!touched) return msg;
    changed = true;
    return { ...msg, tools };
  });
  return changed ? next : messages;
}

/** A copy of `messages` with one tool step swapped out; `null` if it no longer exists. */
function replaceToolStep(
  messages: Msg[],
  messageIndex: number,
  stepIndex: number,
  change: (msg: Msg, step: ToolStep) => { step: ToolStep; chartCreated: boolean },
): Msg[] | null {
  const msg = messages[messageIndex];
  const step = msg?.tools?.[stepIndex];
  if (!msg?.tools || !step) return null;
  const next = change(msg, step);
  const tools = msg.tools.slice();
  tools[stepIndex] = next.step;
  const copy = messages.slice();
  copy[messageIndex] = { ...msg, tools, chartCreated: next.chartCreated };
  return copy;
}

/**
 * Whether every step of the message at `index` is dealt with: none waits
 * for a Confirm any more, and none failed or was cancelled (`AI-15`). A
 * request whose step was refused stops there, so nothing follows it.
 */
function stepsSettled(messages: Msg[], index: number): boolean {
  const steps = messages[index]?.tools ?? [];
  if (steps.length === 0) return false;
  return steps.every((step) => {
    if (step.ok === false) return false;
    const result = (step.result ?? {}) as { needs_confirmation?: unknown; cancelled?: unknown };
    if (result.cancelled) return false;
    if (result.needs_confirmation) return false;
    return true;
  });
}

/** The localStorage key the chosen mode is saved under (AI-21 follow-up). */
const MODE_STORAGE_KEY = "copilot-mode";

/**
 * The mode the person chose last, or "ask" when none is saved, the saved
 * value is not a mode, or storage is blocked. The server still decides what
 * an Ask-only person may do, whatever this returns.
 */
function readSavedMode(): Mode {
  try {
    return window.localStorage.getItem(MODE_STORAGE_KEY) === "build" ? "build" : "ask";
  } catch {
    return "ask";
  }
}

function useCopilotState(
  canBuild: boolean,
  hasPermission: (permission: string) => boolean,
) {
  // `ADM-5` D13: the allowlist a turn carries omits capabilities whose module
  // the installation switched off (the server refuses them too).
  const auth = useOptionalAuth();
  const disabledModules = auth?.disabledModules;
  const [mode, setModeState] = React.useState<Mode>("ask");
  /**
   * Switches the mode for this session only and does not save it. Programmatic
   * callers use it (Home's prompt, the dashboard's Ask AI button), so they do
   * not overwrite the person's saved choice (AI-21 follow-up). A person who
   * cannot build stays in Ask (decision 3).
   */
  const setMode = React.useCallback((next: Mode) => {
    setModeState(next === "build" && !canBuild ? "ask" : next);
  }, [canBuild]);
  /**
   * The mode the person picks with their own toggle. It is saved, so the next
   * start opens in it (AI-21 follow-up).
   */
  const chooseMode = React.useCallback((next: Mode) => {
    const allowed: Mode = next === "build" && !canBuild ? "ask" : next;
    setMode(allowed);
    try { window.localStorage.setItem(MODE_STORAGE_KEY, allowed); } catch { /* ignore */ }
  }, [canBuild, setMode]);
  const [messages, setMessages] = React.useState<Msg[]>([]);
  // Confirm/Cancel resolve after an `await`; they read the latest list from
  // here so the copy they persist is the same one they render.
  const messagesRef = React.useRef(messages);
  // R29: the results that already reloaded the open board, by message and step.
  const notifiedRef = React.useRef(new Set<string>());
  /**
   * How many continuation messages followed the last message the person
   * typed (`AI-15`). A typed message starts a new chain; a continuation
   * belongs to the chain it continues.
   */
  const continuationsRef = React.useRef(0);
  messagesRef.current = messages;
  const [busy, setBusy] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);
  /** A line about the last picked answer (not remembered); any later send, new chat or opened chat clears it. */
  const [askNotice, setAskNotice] = React.useState<string | null>(null);
  const [sessionId, setSessionId] = React.useState<string | null>(null);
  // AI-28 / LH-AI-18-09: the run lookups started by `loadSession` resolve
  // later; this says which conversation is still open when they do.
  const sessionIdRef = React.useRef(sessionId);
  sessionIdRef.current = sessionId;
  /**
   * The open conversation's title, from the server — not from `sessions`,
   * which holds only the newest 20 (`AI-24` D2). A conversation reopened
   * from History is usually older than those, and still shows its title.
   */
  const [sessionTitle, setSessionTitle] = React.useState<string | null>(null);
  const [sessions, setSessions] = React.useState<SessionMeta[]>([]);
  const [sessionsRead, setSessionsRead] = React.useState<SessionsRead>("loading");
  const [confirmingKey, setConfirmingKey] = React.useState<string | null>(null);
  const [enabledCaps, setEnabledCaps] = React.useState<Set<string>>(() => new Set(ALL_CAP_KEYS));
  const pathname = usePathname();
  const [pageOverride, setPageOverride] = React.useState<PageContext | null>(null);
  const basePageContext = pageOverride ?? derivePageContext(pathname);
  // AI-49: never offer a build suggestion the role cannot carry out. The
  // page's system text is unaffected; only the suggestion chips are filtered.
  const pageContext = React.useMemo<PageContext>(
    () => ({
      ...basePageContext,
      suggest: {
        ask: suggestionsFor(basePageContext, "ask", canBuild, hasPermission),
        build: suggestionsFor(basePageContext, "build", canBuild, hasPermission),
      },
    }),
    [basePageContext, canBuild, hasPermission],
  );
  const pageContextRef = React.useRef(pageContext);
  pageContextRef.current = pageContext;
  const setPageContext = React.useCallback((ctx: PageContext | null) => setPageOverride(ctx), []);

  const [dockPosition, setDockPositionState] = React.useState<DockPosition>("bottom");
  const [expanded, setExpandedState] = React.useState(false);
  const [sidebarWidth, setSidebarWidthState] = React.useState(420);

  React.useEffect(() => {
    if (typeof window === "undefined") return;
    setModeState(canBuild ? readSavedMode() : "ask");
    try {
      const savedPos = window.localStorage.getItem("copilot-dock-pos");
      if (savedPos === "right" || savedPos === "bottom") setDockPositionState(savedPos);

      const savedExp = window.localStorage.getItem("copilot-dock-exp");
      if (savedExp === "1") setExpandedState(true);
      else if (savedExp === "0") setExpandedState(false);

      const savedWidth = Number.parseInt(window.localStorage.getItem("copilot-sidebar-width") || "420", 10);
      if (!Number.isNaN(savedWidth) && savedWidth >= 300 && savedWidth <= 900) {
        setSidebarWidthState(savedWidth);
      }
    } catch { /* ignore */ }
  }, [canBuild]);

  const setDockPosition = React.useCallback((pos: DockPosition) => {
    setDockPositionState(pos);
    try { window.localStorage.setItem("copilot-dock-pos", pos); } catch { /* ignore */ }
  }, []);

  const setExpanded = React.useCallback((exp: boolean | ((prev: boolean) => boolean)) => {
    setExpandedState((prev) => {
      const next = typeof exp === "function" ? exp(prev) : exp;
      try { window.localStorage.setItem("copilot-dock-exp", next ? "1" : "0"); } catch { /* ignore */ }
      return next;
    });
  }, []);

  const setSidebarWidth = React.useCallback((width: number | ((prev: number) => number)) => {
    setSidebarWidthState((prev) => {
      const next = typeof width === "function" ? width(prev) : width;
      const clamped = Math.max(300, Math.min(850, next));
      try { window.localStorage.setItem("copilot-sidebar-width", String(clamped)); } catch { /* ignore */ }
      return clamped;
    });
  }, []);

  const toggleCap = React.useCallback((key: string) => {
    setEnabledCaps((prev) => {
      const n = new Set(prev);
      if (n.has(key)) n.delete(key); else n.add(key);
      return n;
    });
  }, []);

  const refreshSessions = React.useCallback(async () => {
    try {
      const page = await chatSessionService.list({ limit: RECENT_SESSIONS });
      if (Array.isArray(page.sessions)) setSessions(page.sessions);
      setSessionsRead("ok");
    } catch {
      // The menu keeps what it had; a list that was never read says so.
      setSessionsRead((r) => (r === "ok" ? r : "error"));
    }
  }, []);

  React.useEffect(() => { void refreshSessions(); }, [refreshSessions]);

  const persist = React.useCallback(async (msgs: Msg[], m: Mode, id: string | null) => {
    try {
      const saved = await chatSessionService.save({ id: id ?? undefined, mode: m, messages: savedMessages(msgs) });
      if (saved.id) setSessionId(saved.id);
      if (saved.title) setSessionTitle(saved.title);
      void refreshSessions();
    } catch { /* the next message saves the conversation again */ }
  }, [refreshSessions]);

  // Every tool that changes something is gated per call on the server
  // (`needs_confirmation` / approval), so messages are sent as typed; the
  // old ask-before-every-Build-message dialog only added a second prompt.
  const abortRef = React.useRef<AbortController | null>(null);
  // A request abandoned by New chat / switching conversation: its late
  // result must not land in whatever is open now.
  const discardedRef = React.useRef<AbortController | null>(null);
  const discardInFlight = React.useCallback(() => {
    discardedRef.current = abortRef.current;
    abortRef.current?.abort();
  }, []);
  const [progress, setProgress] = React.useState<ChatProgress | null>(null);
  /**
   * Answer text streamed so far in the current model round (`delta`
   * events). A new round (`status`/`tool`) starts it over: text before a
   * tool call is only preamble. The `done` body, checked against tool
   * results on the server, replaces it.
   */
  const [draft, setDraft] = React.useState("");
  /** The model's reasoning so far in this answer, across rounds. */
  const [liveReasoning, setLiveReasoning] = React.useState("");

  /**
   * Sends `text` after `history` (default: the current conversation) and
   * streams Copilot's progress until the answer arrives.
   *
   * `options.mode` asks in that mode for this one message and leaves the
   * conversation's own mode as it is (`BI-62` D8: the report editor's
   * drafts are always Ask, whatever the panel is set to).
   */
  const send = React.useCallback(async (text: string, history?: Msg[], options?: { continuation?: boolean; mode?: Mode; mentions?: TableMention[] }) => {
    const q = text.trim();
    if (!q || busy) return;
    // A typed message starts a new chain; a continuation belongs to the
    // chain of the message the person typed (`AI-15`).
    continuationsRef.current = options?.continuation ? continuationsRef.current + 1 : 0;
    setError(null);
    setAskNotice(null);
    const next: Msg[] = [
      ...(history ?? messagesRef.current),
      {
        id: newMsgId(), role: "user", content: q, at: new Date().toISOString(),
        // AI-50: the continuation is model context, not a bubble the person typed.
        ...(options?.continuation ? { internal: true } : {}),
        // The picks ride along so the bubble can pill their tokens (`AI-26`);
        // the request below sends only `{ kind, key }`, as before.
        ...(options?.mentions?.length ? { mentions: options.mentions } : {}),
      },
    ];
    setMessages(next);
    setBusy(true);
    const startedAt = Date.now();
    setProgress({ phase: "thinking", startedAt });
    let reasoning = "";
    let reasoningStart: number | null = null;
    let reasoningEnd: number | null = null;
    const controller = new AbortController();
    abortRef.current = controller;
    try {
      const res = await apiFetch("/api/ai/chat", {
        method: "POST", headers: { "Content-Type": "application/json" },
        signal: controller.signal,
        body: JSON.stringify({
          mode: options?.mode ?? mode,
          stream: true,
          tools: toolsFromCaps(enabledCaps, options?.mode ?? mode, disabledModules),
          context: pageContextRef.current?.system,
          view: pageContextRef.current?.view,
          messages: chatHistory(next),
          // AI-26: an older request with no picks carries no field at all.
          // The display name is browser-only (`AI-26`), so the wire keeps
          // exactly `{ kind, key }` for every pick.
          ...(options?.mentions?.length
            ? { mentions: options.mentions.map(({ kind, key }) => ({ kind, key })) }
            : {}),
        }),
      });
      if (!res.ok) throw new Error(chatErrorText(await res.json().catch(() => null)));

      let result: ChatResult | null = null;
      for await (const raw of readNdjson(res)) {
        const event = raw as { type?: string; tool?: string; body?: unknown };
        if (event.type === "delta") {
          const piece = (raw as { text?: unknown }).text;
          if (typeof piece === "string") {
            if (reasoningStart !== null && reasoningEnd === null) reasoningEnd = Date.now();
            setDraft((d) => d + piece);
          }
        } else if (event.type === "reasoning") {
          const piece = (raw as { text?: unknown }).text;
          if (typeof piece === "string") {
            reasoningStart ??= Date.now();
            reasoningEnd = null;
            reasoning += piece;
            setLiveReasoning(reasoning);
          }
        } else if (event.type === "status") {
          setDraft("");
          const phase = (raw as { phase?: unknown }).phase === "verifying" ? "verifying" : "thinking";
          setProgress((p) => ({ phase, startedAt: p?.startedAt ?? Date.now(), steps: p?.steps }));
        } else if (event.type === "tool") {
          setDraft("");
          setProgress((p) => ({
            phase: "tool",
            tool: event.tool,
            startedAt: p?.startedAt ?? Date.now(),
            steps: event.tool ? [...(p?.steps ?? []), event.tool] : p?.steps,
          }));
        } else if (event.type === "done") {
          result = event.body as ChatResult;
        } else if (event.type === "error") {
          throw new Error(chatErrorText(event.body));
        }
      }
      if (!result) throw new Error("AI Copilot's answer was cut off. Try again.");

      const chartCreated = Boolean(
        result.chartCreated &&
          result.toolTrace?.some(
            (t) => t.tool === "create_chart" && t.ok && Boolean((t.result as { created?: boolean } | undefined)?.created),
          ),
      );
      const tools = result.toolTrace ?? [];
      const assistantId = newMsgId();
      const full: Msg[] = [
        ...next,
        {
          id: assistantId,
          role: "assistant",
          content: result.answer || (tools.length ? "" : NO_ANSWER_TEXT),
          tools,
          buildRunId: result.buildRunId,
          chartCreated,
          ...(result.nextStep ? { nextStep: result.nextStep } : {}),
          elapsedMs: Date.now() - startedAt,
          at: new Date().toISOString(),
          streamed: true,
          ...(reasoning.trim()
            ? { reasoning: reasoning.trim(), reasoningMs: (reasoningEnd ?? Date.now()) - (reasoningStart ?? startedAt) }
            : {}),
        },
      ];
      setMessages(full);
      // R23: any tool of this turn that changed a board reloads the open page.
      // R29: once per confirmed board-changing result, never per trace update.
      if (takeNewBoardChanges(assistantId, tools, notifiedRef.current) || chartCreated) {
        notifyDashboardsChanged();
      }
      // BLD-27 (LH-BLD-2-07): refresh open pipeline pages (e.g. Freshness card)
      // when Copilot mutates a pipeline in this turn.
      if (takeNewPipelineChanges(assistantId, tools, notifiedRef.current)) {
        notifyPipelinesChanged();
      }
      void persist(full, mode, sessionId);
    } catch (e) {
      if (discardedRef.current === controller) return;
      if (controller.signal.aborted) {
        const stopped: Msg[] = [...next, { id: newMsgId(), role: "assistant", content: "", stopped: true }];
        setMessages(stopped);
        void persist(stopped, mode, sessionId);
      } else {
        setError(e instanceof Error ? e.message : String(e));
      }
    } finally {
      abortRef.current = null;
      setBusy(false);
      setProgress(null);
      setDraft("");
      setLiveReasoning("");
    }
  }, [busy, mode, sessionId, persist, enabledCaps, disabledModules]);

  /**
   * The user picked an option of a question the chat asked: remember it,
   * then send it. `send` clears `askNotice`, so the "not remembered" line is
   * set after `answerAsk` has started the send.
   */
  const answerAskOption = React.useCallback(async (answer: AskAnswer) => {
    if (busy) return;
    const remembered = await answerAsk({ saveTerm: chatTermService.saveTerm, send }, answer);
    if (!remembered) setAskNotice("Your answer was sent, but it was not remembered for next time.");
  }, [busy, send]);

  /** Stop waiting for the answer in flight; the server stops before its next step. */
  const stop = React.useCallback(() => abortRef.current?.abort(), []);

  /** Replace the user message at `index` with `text` and ask again from there (later messages are dropped). */
  const editAndResend = React.useCallback((index: number, text: string) => {
    void send(text, messagesRef.current.slice(0, index));
  }, [send]);

  /** Remove one message from the conversation and save it. */
  const deleteMessage = React.useCallback((index: number) => {
    const left = messagesRef.current.filter((_, i) => i !== index);
    setMessages(left);
    void persist(left, mode, sessionId);
  }, [persist, mode, sessionId]);

  const clearError = React.useCallback(() => setError(null), []);

  /** Send the last question again, dropping the failed or stopped attempt. */
  const retry = React.useCallback(() => {
    const msgs = messagesRef.current;
    let last = msgs.length - 1;
    while (last >= 0 && msgs[last].role !== "user") last--;
    if (last < 0) return;
    void send(msgs[last].content, msgs.slice(0, last));
  }, [send]);

  /** Confirm/Cancel a `needs_confirmation` tool step (T0.4). */
  const confirmTool = React.useCallback(async (messageIndex: number, stepIndex: number) => {
    const step = messages[messageIndex]?.tools?.[stepIndex];
    if (!step) return;
    const pending = step.result as { tool?: string; args?: Record<string, unknown> } | undefined;
    const toolName = pending?.tool ?? step.tool;
    const key = `${messageIndex}:${stepIndex}`;
    setConfirmingKey(key);
    try {
      const rawArgs = { ...((pending?.args ?? step.args) as Record<string, unknown>) };
      if (!rawArgs.title && (rawArgs.caption || rawArgs.name || rawArgs.text)) {
        rawArgs.title = String(rawArgs.caption || rawArgs.name || rawArgs.text);
      }
      const res = await apiFetch("/api/ai/tool", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          tool: toolName,
          args: { ...rawArgs, confirmed: true },
          mode,
          sessionId: sessionId ?? undefined,
        }),
      });
      const json = await res.json();
      const toolOk = res.ok && json.outcome !== "failed" && json.outcome !== "refused";
      const created = Boolean(toolOk && (json.result?.created || json.created || toolName === "create_chart"));
      if (!toolOk || json.result?.error || json.error) {
        setError(String(json.result?.error || json.error || "Failed to execute tool"));
      }
      const updated = replaceToolStep(messagesRef.current, messageIndex, stepIndex, (msg, step) => ({
        step: { ...step, ok: toolOk, result: json.result ?? json, confirmed: toolOk },
        chartCreated: Boolean(msg.chartCreated || created),
      }));
      if (updated) {
        setMessages(updated);
        void persist(updated, mode, sessionId);
      }
      if (created || (toolOk && !json.result?.error && !json.error && takeNewBoardChanges(key, [{ tool: toolName, ok: true, result: json.result ?? json }], notifiedRef.current))) {
        notifyDashboardsChanged();
      }
      if (toolOk && !json.result?.error && !json.error && takeNewPipelineChanges(key, [{ tool: toolName, ok: true, result: json.result ?? json }], notifiedRef.current)) {
        notifyPipelinesChanged();
      }
      // The request had steps left: the model wrote them down, and the
      // console sends them back once the draft is confirmed (`AI-15`).
      // The step is read from `updated`, which is built from the newest
      // messages, so it is the message the person confirmed and not a
      // render older than the one the click came from.
      const nextStep = updated?.[messageIndex]?.nextStep;
      if (
        updated &&
        nextStep &&
        toolOk &&
        stepsSettled(updated, messageIndex) &&
        continuationsRef.current < MAX_CONTINUATIONS
      ) {
        void send(continuationText(updated, messageIndex, nextStep), updated, { continuation: true });
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setConfirmingKey((k) => (k === key ? null : k));
    }
  }, [messages, mode, sessionId, persist, send]);

  const cancelTool = React.useCallback((messageIndex: number, stepIndex: number) => {
    const updated = replaceToolStep(messagesRef.current, messageIndex, stepIndex, (_msg, step) => ({
      step: { ...step, ok: false, result: { cancelled: true } },
      chartCreated: false,
    }));
    if (updated) {
      setMessages(updated);
      void persist(updated, mode, sessionId);
    }
  }, [mode, sessionId, persist]);

  /**
   * Marks a pending tool step done without re-running it — the draft was
   * saved another way (the chart builder). Persisted like Confirm/Cancel.
   */
  const completeToolStep = React.useCallback(
    (messageIndex: number, stepIndex: number, result: Record<string, unknown>) => {
      const updated = replaceToolStep(messagesRef.current, messageIndex, stepIndex, (_msg, step) => ({
        step: { ...step, ok: true, result, confirmed: true },
        chartCreated: true,
      }));
      if (updated) {
        setMessages(updated);
        void persist(updated, mode, sessionId);
      }
      notifyDashboardsChanged();
    },
    [mode, sessionId, persist],
  );

  const newChat = React.useCallback(() => {
    discardInFlight();
    setMessages([]); setSessionId(null); setSessionTitle(null); setError(null); setAskNotice(null);
  }, [discardInFlight]);

  const loadSession = React.useCallback(async (id: string) => {
    discardInFlight();
    setError(null);
    setAskNotice(null);
    try {
      const session = await chatSessionService.get(id);
      const loaded = ((session.messages ?? []) as Msg[]).map((m) =>
        m.id ? m : { ...m, id: newMsgId() }
      );
      setMessages(loaded);
      // A conversation's own mode is not the person's saved choice, so it does not overwrite the saved one.
      if (session.mode === "build" || session.mode === "ask") setModeState(session.mode);
      setSessionId(session.id);
      setSessionTitle(session.title);

      // AI-28 / LH-AI-18-09: a saved step holds the approval request, not
      // its outcome. Read each run again on open (at most 20) and show
      // what happened; the state is never persisted back into the chat.
      const approvalRunIds: string[] = [];
      loaded.forEach((m) => {
        m.tools?.forEach((step) => {
          const result = step.result as
            | { needs_approval?: unknown; run_id?: unknown }
            | null
            | undefined;
          if (
            result?.needs_approval === true &&
            typeof result.run_id === "string" &&
            approvalRunIds.length < 20
          ) {
            approvalRunIds.push(result.run_id);
          }
        });
      });
      if (approvalRunIds.length > 0) {
        void Promise.allSettled(approvalRunIds.map((runId) => agentService.getRun(runId))).then(
          (results) => {
            // Another conversation (or a new chat) was opened meanwhile.
            if (sessionIdRef.current !== session.id) return;
            // AI-28 review R2: resolve against the latest state. A concrete
            // `setMessages` built from a ref captured at load time would
            // overwrite a message sent or removed while the lookups ran.
            setMessages((prev) => {
              let next = prev;
              results.forEach((r) => {
                // A failed lookup leaves the step as it was stored.
                if (r.status !== "fulfilled") return;
                next = tagApprovalStep(next, r.value);
              });
              return next;
            });
          }
        );
      }
    } catch (e) {
      // AI-24 D3: a plain sentence, never the API's own text (its 404 body
      // says "sesi tidak ditemukan", which is not something to show).
      setError(
        isServiceError(e) && e.code === "not_found"
          ? "This conversation could not be found. It may have been deleted."
          : "This conversation could not be loaded. Try again.",
      );
    }
  }, [discardInFlight]);

  const removeSession = React.useCallback(async (id: string): Promise<boolean> => {
    try {
      await chatSessionService.remove(id);
    } catch (e) {
      notifyError("Couldn't delete conversation", e);
      return false;
    }
    if (id === sessionId) newChat();
    notifySuccess("Conversation deleted");
    void refreshSessions();
    return true;
  }, [sessionId, newChat, refreshSessions]);

  const renameSession = React.useCallback(async (id: string, title: string): Promise<boolean> => {
    try {
      const renamed = await chatSessionService.rename(id, title);
      // AI-24 D2: renaming the open conversation changes what the title bar
      // shows, whether or not it is among the recent 20 the menu lists.
      if (id === sessionId) setSessionTitle(renamed.title);
    } catch (e) {
      notifyError("Couldn't rename conversation", e);
      return false;
    }
    notifySuccess("Conversation renamed");
    void refreshSessions();
    return true;
  }, [sessionId, refreshSessions]);

  // AI-24 D6: what the answer is writing changes on every delta, and only
  // the message list and its status pill show it. It gets its own memoized
  // value, so a piece of text does not re-render every `useCopilot()`
  // consumer (the navbar, the dock, the sidebar, a dashboard with charts —
  // BI-32's moving label was this).
  const stream = React.useMemo(
    () => ({ draft, liveReasoning, progress }),
    [draft, liveReasoning, progress],
  );

  const main = React.useMemo(
    () => ({
      sessionTitle,
      canBuild,
      mode, setMode, chooseMode, messages, busy, error, askNotice, sessionId, sessions, sessionsRead,
      enabledCaps, toggleCap, pageContext, setPageContext,
      send, newChat, loadSession, removeSession, renameSession, refreshSessions,
      stop, retry, editAndResend, deleteMessage, clearError, answerAskOption,
      confirmTool, cancelTool, completeToolStep, confirmingKey,
      dockPosition, setDockPosition, expanded, setExpanded,
      sidebarWidth, setSidebarWidth,
    }),
    [
      sessionTitle, canBuild, mode, messages, busy, error, askNotice, sessionId, sessions, sessionsRead,
      enabledCaps, toggleCap, pageContext, setPageContext,
      send, newChat, loadSession, removeSession, renameSession, refreshSessions,
      stop, retry, editAndResend, deleteMessage, clearError, answerAskOption,
      confirmTool, cancelTool, completeToolStep, confirmingKey,
      dockPosition, setDockPosition, expanded, setExpanded,
      sidebarWidth, setSidebarWidth, setMode, chooseMode,
    ],
  );

  return { main, stream };
}

type CopilotValue = ReturnType<typeof useCopilotState>["main"];

/** The part of the Copilot that changes while an answer streams (AI-24 D6). */
export type CopilotStreamValue = ReturnType<typeof useCopilotState>["stream"];

const CopilotContext = React.createContext<CopilotValue | null>(null);
const CopilotStreamContext = React.createContext<CopilotStreamValue | null>(null);

/**
 * BI-32 review: the same value as a store, so a page can read one derived
 * piece of it (`useCopilotSelect`) and re-render only when that piece
 * changes, not on every new message or step.
 */
type CopilotStore = { value: CopilotValue; listeners: Set<() => void>; set: (v: CopilotValue) => void };
function makeStore(value: CopilotValue): CopilotStore {
  const store: CopilotStore = {
    value, listeners: new Set(),
    set: (v) => { store.value = v; store.listeners.forEach((l) => l()); },
  };
  return store;
}
const CopilotStoreContext = React.createContext<CopilotStore | null>(null);

/** Used outside the auth-aware shell (tests, public surfaces): every permission is allowed. */
const ALLOW_ALL_PERMISSIONS = () => true;

/**
 * A single provider — wraps the app so dock/page/sidebar share one conversation.
 * `canBuild` is whether the person may use Build mode (`assistant:use` and a
 * write permission, see `canBuildAssistant`); `hasPermission` filters page
 * suggestions by the permissions they need. Without `hasPermission`, every
 * permission is treated as granted (tests and surfaces outside the shell).
 */
export function CopilotProvider({
  children,
  canBuild = true,
  hasPermission = ALLOW_ALL_PERMISSIONS,
}: {
  children: React.ReactNode;
  canBuild?: boolean;
  hasPermission?: (permission: string) => boolean;
}) {
  const { main, stream } = useCopilotState(canBuild, hasPermission);
  const [store] = React.useState<CopilotStore>(() => makeStore(main));
  React.useLayoutEffect(() => {
    store.set(main);
  }, [main, store]);
  return React.createElement(
    CopilotStoreContext.Provider,
    { value: store },
    React.createElement(
      CopilotContext.Provider,
      { value: main },
      React.createElement(CopilotStreamContext.Provider, { value: stream }, children),
    ),
  );
}

const NOOP_COPILOT: CopilotValue = {
  sessionTitle: "",
  mode: "ask",
  setMode: () => {},
  chooseMode: () => {},
  canBuild: true,
  messages: [],
  busy: false,
  error: null,
  askNotice: null,
  sessionId: null,
  sessions: [],
  sessionsRead: "ok",
  enabledCaps: new Set<string>(),
  toggleCap: () => {},
  pageContext: derivePageContext("/"),
  setPageContext: () => {},
  send: async () => {},
  newChat: () => {},
  loadSession: async () => {},
  removeSession: async () => false,
  renameSession: async () => false,
  refreshSessions: async () => {},
  stop: () => {},
  retry: () => {},
  editAndResend: () => {},
  deleteMessage: () => {},
  clearError: () => {},
  answerAskOption: async () => {},
  confirmTool: async () => {},
  cancelTool: () => {},
  completeToolStep: () => {},
  confirmingKey: null,
  dockPosition: "bottom",
  setDockPosition: () => {},
  expanded: false,
  setExpanded: () => {},
  sidebarWidth: 380,
  setSidebarWidth: () => {},
};

const NOOP_STREAM: CopilotStreamValue = {
  draft: "",
  liveReasoning: "",
  progress: null,
};

/**
 * Access the shared Copilot brain.
 *
 * When rendered outside `CopilotProvider` (such as in `AppFrame` for users
 * who lack assistant permissions like `assistant:use` or `assistant:ask`),
 * this returns a no-op fallback (`NOOP_COPILOT`) instead of throwing.
 * This keeps pages and components that report their context or offer optional
 * assistant hooks (such as dashboard pages) working seamlessly for users
 * without assistant access (ADM-13 review round 1, S6).
 */
export function useCopilot(): CopilotValue {
  const ctx = React.useContext(CopilotContext);
  return ctx ?? NOOP_COPILOT;
}

const NOOP_STORE: CopilotStore = makeStore(NOOP_COPILOT);

/**
 * BI-32 review: read a derived part of the Copilot without subscribing to all
 * of it. The component re-renders only when `select` returns a different
 * value (`Object.is`), so return a primitive or a stable function; streaming,
 * new messages and tool steps that leave it alone do not reach the caller.
 */
export function useCopilotSelect<T>(select: (c: CopilotValue) => T): T {
  const store = React.useContext(CopilotStoreContext) ?? NOOP_STORE;
  return React.useSyncExternalStore(
    (cb) => {
      store.listeners.add(cb);
      return () => { store.listeners.delete(cb); };
    },
    () => select(store.value),
    () => select(store.value),
  );
}

/**
 * The answer text, reasoning and progress being written right now. Read by
 * the message list and its status pill only (AI-24 D6): every other
 * consumer takes `useCopilot()`, whose value does not change per piece.
 */
export function useCopilotStream(): CopilotStreamValue {
  const ctx = React.useContext(CopilotStreamContext);
  return ctx ?? NOOP_STREAM;
}

/** A stream value for a test or a story that renders the message list alone. */
export function CopilotStreamProvider({
  value,
  children,
}: {
  value: CopilotStreamValue;
  children: React.ReactNode;
}) {
  return React.createElement(CopilotStreamContext.Provider, { value }, children);
}
