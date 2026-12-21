"use client";

import * as React from "react";
import { AnimatePresence, motion, useReducedMotion } from "motion/react";
import { ArrowUp, SlidersHorizontal, Square } from "lucide-react";
import { Checkbox } from "@/components/ui/checkbox";
import { Popover, PopoverAnchor, PopoverContent, PopoverDescription, PopoverHeader, PopoverTitle, PopoverTrigger } from "@/components/ui/popover";
import { Textarea } from "@/components/ui/textarea";
import { useSlidingIndicator } from "@/hooks/use-sliding-indicator";
import { useService } from "@/hooks/use-service";
import { useOptionalAuth } from "@/features/auth/auth-provider";
import { cn } from "@/lib/utils";
import { assetService, type Asset } from "@/services";
import { useCopilotSelect, type Mode, type TableMention } from "./use-copilot";
import { capsForMode } from "./capabilities";

/** The chat body takes only five mentions; the composer stops at the same cap. */
export const MAX_TABLE_MENTIONS = 5;

export type ChosenTable = { name: string; key: string };

/** The `@` being edited: where it starts in the text, and what follows it up to the caret. */
type MentionQuery = { anchor: number; query: string };

/**
 * The token is plain textarea text, not a rich-text node: the bubble renders
 * `m.content` verbatim, so the picked name is what the reader sees after send.
 */
const mentionToken = (name: string) => `@${name}`;

/**
 * The one place that sets the composer's text metrics (`AI-26`). The
 * native textarea and the highlight overlay behind it both take these
 * classes, so the overlay's pill cannot drift from the textarea's glyphs.
 * `line-height: normal` matches what the textarea already computes; it only
 * pins the value the overlay's mirror needs to be identical.
 */
export const COMPOSER_TEXT_CLASSES = "px-2 py-1.5 text-base md:text-sm [line-height:normal]";

/**
 * The pill background on a picked token (`AI-26`). No horizontal padding or
 * margin: the span must not shift a glyph from where the textarea draws it.
 * The text colour stays the ordinary foreground; the tint carries the chip.
 * The 30% tint and the inset ring carry the chip edge in both modes; a
 * border or padding would shift glyphs, and the textarea text stays opaque
 * (IME composition), so the tint and ring do the work.
 */
export const MENTION_PILL_CLASSES = "rounded bg-primary/30 ring-1 ring-inset ring-primary/40";

/** One run of `text`: a picked token (`mention`) or plain words (`!mention`). */
export type MentionSegment = { text: string; mention: boolean };

/**
 * Splits `text` into picked-token and plain segments (`AI-26`). Only the
 * display names the person actually picked pill; an `@word` that was never
 * picked, or a token typed by hand, stays plain. Longest token first, so a
 * shorter name never shadows a longer one.
 */
export function splitMentionTokens(text: string, names: string[]): MentionSegment[] {
  const tokens = [...new Set(names.filter(Boolean))].map(mentionToken).sort((a, b) => b.length - a.length);
  if (!tokens.length || !text) return text ? [{ text, mention: false }] : [];
  const segments: MentionSegment[] = [];
  let plain = "";
  let i = 0;
  while (i < text.length) {
    const token = tokens.find((t) => text.startsWith(t, i));
    if (token) {
      if (plain) {
        segments.push({ text: plain, mention: false });
        plain = "";
      }
      segments.push({ text: token, mention: true });
      i += token.length;
    } else {
      plain += text[i];
      i += 1;
    }
  }
  if (plain) segments.push({ text: plain, mention: false });
  return segments;
}

/** A picked `@` token as a pill: in the composer overlay and the sent bubble. */
export function MentionPill({ children, className }: { children: React.ReactNode; className?: string }) {
  return <span data-mention-pill className={cn(MENTION_PILL_CLASSES, className)}>{children}</span>;
}

/** The "Tools" menu — pick the (menu-facing) CAPABILITIES the agent may use. */
export function ToolsMenu({
  mode, enabledCaps, toggleCap,
}: {
  mode: Mode;
  enabledCaps: Set<string>;
  toggleCap: (key: string) => void;
}) {
  // `ADM-5` D13: a switched-off module's group is not offered in the Tools menu.
  const disabledModules = useOptionalAuth()?.disabledModules ?? [];
  const avail = capsForMode(mode, disabledModules);
  const onCount = avail.filter((c) => enabledCaps.has(c.key)).length;
  const limited = onCount < avail.length;

  return (
    <Popover>
      <PopoverTrigger asChild>
        <button
          type="button"
          title="Choose what AI Copilot can use"
          className={cn(
            "flex items-center gap-1.5 rounded-lg px-2 py-1 text-xs transition-[background-color,color,scale] duration-150 ease-ui hover:text-foreground active:scale-[0.97] data-[state=open]:bg-muted data-[state=open]:text-foreground",
            limited ? "text-amber-700 dark:text-amber-400" : "text-muted-foreground",
          )}
        >
          <SlidersHorizontal className="size-3.5" />
          Tools
          {limited ? <span className="tabular-nums">{onCount}/{avail.length}</span> : null}
        </button>
      </PopoverTrigger>
      <PopoverContent side="top" align="start" className="w-80 gap-2 p-2">
        <PopoverHeader className="px-1.5 pt-1">
          <PopoverTitle>What AI Copilot can use</PopoverTitle>
          <PopoverDescription className="text-xs">
            {mode === "build"
              ? "Turn one off to keep AI Copilot away from it in this chat. Anything that changes data still asks you first."
              : "Ask mode only reads. Turn one off to keep AI Copilot from looking there."}
          </PopoverDescription>
        </PopoverHeader>
        <div className="flex flex-col">
          {avail.map((c) => {
            const Icon = c.icon;
            const id = `cap-${c.key}`;
            return (
              <label
                key={c.key}
                htmlFor={id}
                className="flex cursor-pointer items-center gap-2.5 rounded-md px-1.5 py-2 hover:bg-muted"
              >
                <Icon className="size-4 shrink-0 text-muted-foreground" />
                <span className="min-w-0 flex-1">
                  <span className="block text-sm font-medium text-foreground">{c.label}</span>
                  <span className="block truncate text-[11px] text-muted-foreground">{c.desc}</span>
                </span>
                <Checkbox id={id} checked={enabledCaps.has(c.key)} onCheckedChange={() => toggleCap(c.key)} />
              </label>
            );
          })}
        </div>
      </PopoverContent>
    </Popover>
  );
}

/**
 * The Ask/Build switch. Shared by the composer and Home's prompt so both
 * drive the same `useCopilot` mode.
 */
export function ModeToggle({ mode, setMode, chooseMode, canBuild = true }: {
  mode: Mode;
  setMode: (m: Mode) => void;
  /** The person's own pick, saved for the next start (AI-21 follow-up). Without it the pick is not saved. */
  chooseMode?: (m: Mode) => void;
  /**
   * Whether Build is available to this role at all. The server already forces
   * Ask for a principal without `assistant:use` (`CopilotProvider`'s own
   * `canBuild`); the switch shows the same fact instead of offering a side
   * that can only refuse (QA `LH-ADM-13-05`, SEC-95).
   */
  canBuild?: boolean;
}) {
  // Micro-interaction audit 2026-11-14 (emil): the raised fill is one pill that slides between Ask and
  // Build, so the switch reads as a switch; each side gives a little under the press.
  const { listRef, indicatorRef } = useSlidingIndicator<HTMLDivElement>(mode, { box: true });
  return (
    <div ref={listRef} className="relative isolate inline-flex rounded-lg bg-muted/60 p-0.5" role="group" aria-label="AI Copilot mode">
      <span ref={indicatorRef} aria-hidden data-slot="mode-pill"
        className="pointer-events-none absolute top-0 left-0 -z-10 rounded-md bg-background shadow-xs data-ready:transition-[transform,width,height] data-ready:duration-[220ms] data-ready:ease-move" />
      {(["ask", "build"] as Mode[]).map((m) => {
        const buildUnavailable = m === "build" && !canBuild;
        return (
          <button
            key={m}
            type="button"
            aria-pressed={mode === m}
            disabled={buildUnavailable}
            title={
              buildUnavailable
                ? "Build isn't available for your role; the assistant stays in Ask"
                : m === "ask"
                  ? "Ask: answers questions, changes nothing"
                  : "Build: can create and change things, asking you first"
            }
            onClick={() => (chooseMode ?? setMode)(m)}
            data-indicator-item
            data-indicator-active={mode === m || undefined}
            className={cn(
              "rounded-md px-2.5 py-1 text-xs font-medium transition-[color,scale] duration-200 ease-ui active:scale-[0.97]",
              // Neutral, not `text-primary`: primary is too dark to read on the
              // dark theme, where the selected mode all but disappeared.
              mode === m ? "text-foreground" : "text-muted-foreground hover:text-foreground",
              buildUnavailable && "cursor-not-allowed opacity-40",
            )}
          >
            {m === "ask" ? "Ask" : "Build"}
          </button>
        );
      })}
    </div>
  );
}

/** What a page can do to the composer from outside: put text in it (`WEB-17` "Ask why"). */
export type ChatComposerHandle = {
  /** Replace the text, focus the box with the caret at the end; nothing is sent. */
  fill: (text: string) => void;
};

/**
 * The chat composer — input + Ask/Build toggle + Tools menu + send. A "bar"
 * style like Google Cloud Assist / RantAI-Agents. Used by the global chat
 * dock and /copilot.
 */
export function ChatComposer({
  ref, mode, setMode, chooseMode, onSend, onStop, busy, placeholder, autoFocus, rows = 2,
  enabledCaps, toggleCap, onFocus, glass, compact, solid, examples, footer, value, onValueChange,
  mentions: mentionsProp, onMentionsChange, canBuild: canBuildProp,
}: {
  ref?: React.Ref<ChatComposerHandle>;
  mode: Mode;
  setMode: (m: Mode) => void;
  /** The toggle's pick, saved for the next start (AI-21 follow-up). */
  chooseMode?: (m: Mode) => void;
  /**
   * Override for the role's Build access. Defaults to the Copilot value's own
   * `canBuild` (see [`ModeToggle`]); a caller outside a provider, or a test,
   * can set it directly.
   */
  canBuild?: boolean;
  onSend: (text: string, mentions?: TableMention[]) => void;
  /** Stop the answer in flight; the send button becomes Stop while busy. */
  onStop?: () => void;
  busy: boolean;
  placeholder?: string;
  autoFocus?: boolean;
  rows?: number;
  enabledCaps?: Set<string>;
  toggleCap?: (key: string) => void;
  onFocus?: () => void;
  /** Liquid-glass surface (frosted, blurred) — for the floating dock. */
  glass?: boolean;
  /** Compact single-line pill (collapsed dock, Google-style). */
  compact?: boolean;
  /**
   * Opaque surface with a plain border — the full /copilot page, where the
   * composer sits straight on the tinted page background and the default
   * translucent fill would not stand out from it.
   */
  solid?: boolean;
  /**
   * Example prompts shown in place of the static placeholder, one at a
   * time, cross-fading every few seconds while the box is empty. Tab
   * takes the one on screen into the box. Under `prefers-reduced-motion`
   * the first one stays put.
   */
  examples?: string[];
  /**
   * One line under the toolbar, inside the box, edge to edge: Home's
   * context strip (what Ask can read, what Build may change). Full style only.
   */
  footer?: React.ReactNode;
  /**
   * The draft, when the caller owns it. The floating dock swaps the
   * collapsed pill and the open composer (two mounts of this component), and
   * a draft kept here would be lost at every open and close.
   */
  value?: string;
  onValueChange?: (text: string) => void;
  /**
   * Picked tables, when the caller owns them. The dock swaps the pill and
   * the open box (two mounts of this component) and only the draft was
   * lifted, so a picked inline token survived a collapse while its mention
   * did not. The mentions must live beside the draft or a collapse/re-open
   * drops a picked mention. Same local fallback as the draft for callers
   * that do not swap mounts (the /copilot page).
   */
  mentions?: ChosenTable[];
  onMentionsChange?: React.Dispatch<React.SetStateAction<ChosenTable[]>>;
}) {
  // QA `LH-ADM-13-05` (SEC-95): the switch offers Build only when the role
  // has it. Read as its own derived value so the composer does not re-render
  // on every message (BI-32); outside a provider the no-op value says yes.
  const canBuildFromRole = useCopilotSelect((c) => c.canBuild);
  const canBuild = canBuildProp ?? canBuildFromRole;
  const [ownInput, setOwnInput] = React.useState("");
  const input = value ?? ownInput;
  const setInput = onValueChange ?? setOwnInput;
  const [ownMentions, setOwnMentions] = React.useState<ChosenTable[]>([]);
  const mentions = mentionsProp ?? ownMentions;
  const setMentions = onMentionsChange ?? setOwnMentions;
  const [mention, setMention] = React.useState<MentionQuery | null>(null);
  const [active, setActive] = React.useState(0);
  // An Esc-dismissed `@` must not reopen the list on the very next keystroke.
  const dismissed = React.useRef<number | null>(null);
  const area = React.useRef<HTMLTextAreaElement>(null);
  const overlayRef = React.useRef<HTMLDivElement>(null);
  const viewRef = React.useRef({ top: 0, left: 0 });
  // The overlay mirrors the textarea's scroll (`AI-26`): the pill must stay
  // on its token when a long draft scrolls. Synced on scroll, on text change
  // and on resize, so the two never drift.
  const applyOverlayScroll = () => {
    const overlay = overlayRef.current;
    if (!overlay) return;
    overlay.scrollTop = viewRef.current.top;
    overlay.scrollLeft = viewRef.current.left;
  };
  const syncOverlayScroll = (e: React.UIEvent<HTMLTextAreaElement>) => {
    viewRef.current = { top: e.currentTarget.scrollTop, left: e.currentTarget.scrollLeft };
    applyOverlayScroll();
  };
  React.useEffect(() => { applyOverlayScroll(); }, [input, mentions]);
  React.useEffect(() => {
    window.addEventListener("resize", applyOverlayScroll);
    return () => window.removeEventListener("resize", applyOverlayScroll);
  }, []);
  const term = mention?.query.trim() ?? "";
  // Only a search with a term goes out: the tenant refusal `supported: false`
  // is honest for a term and swallowed for a plain list (AI-26 decision 1).
  const search = useService(
    (signal) => term ? assetService.searchAssets(term, 10, signal) : Promise.resolve({ assets: [] as Asset[], total: 0 }),
    [term],
  );
  const tables = (search.status === "success" ? search.data.assets : [])
    .filter((a) => (a.type === "table" || a.type === "iceberg-table") && (a.layer === "silver" || a.layer === "gold"));
  const activeIndex = tables.length ? Math.min(active, tables.length - 1) : -1;
  // The first match is highlighted by default (AI-26), so Enter or Tab picks
  // it. Every query change resets the highlight to the first match; an empty
  // list still leaves `activeIndex` at -1, so Enter sends the raw text.
  React.useEffect(() => { setActive(0); }, [term]);
  const atLimit = mentions.length >= MAX_TABLE_MENTIONS;
  const putCaret = (pos: number) => {
    requestAnimationFrame(() => {
      const el = area.current;
      if (!el) return;
      el.focus({ preventScroll: true });
      el.setSelectionRange(pos, pos);
    });
  };
  const closePicker = () => {
    if (mention) dismissed.current = mention.anchor;
    setMention(null);
    setActive(-1);
  };
  // Micro-interaction audit 2026-11-14 (emil; WEB-17 "Ask why"): text put in from elsewhere arrives with
  // a short cue, the box's edge lighting up and easing back, so the eye goes to it before Enter.
  const [filled, setFilled] = React.useState(0);
  React.useEffect(() => {
    if (!filled) return;
    const t = window.setTimeout(() => setFilled(0), 650);
    return () => window.clearTimeout(t);
  }, [filled]);
  const reduce = useReducedMotion() ?? false;
  React.useImperativeHandle(ref, () => ({
    fill: (text: string) => {
      setInput(text);
      // Text put in from outside can drop a token, so the mention goes with it.
      setMentions((prev) => prev.filter((m) => text.includes(mentionToken(m.name))));
      setMention(null);
      dismissed.current = null;
      setFilled((n) => n + 1);
      const el = area.current;
      if (!el) return;
      // Micro-interaction audit 2026-11-14: a box scrolled out of sight is brought back with a glide
      // (at once under reduced motion) instead of the jump `focus()` makes on its own.
      el.focus({ preventScroll: true });
      const box = el.getBoundingClientRect();
      if (box.top < 0 || box.bottom > window.innerHeight) {
        el.scrollIntoView?.({ block: "center", behavior: reduce ? "auto" : "smooth" });
      }
      // After React has put the text in, so the caret lands after it.
      requestAnimationFrame(() => el.setSelectionRange(text.length, text.length));
    },
  }), [reduce, setInput, setMentions]);
  const [exampleIndex, setExampleIndex] = React.useState(0);
  const cycling = Boolean(examples?.length) && !input;
  React.useEffect(() => {
    if (!cycling || reduce || (examples?.length ?? 0) < 2) return;
    const t = window.setInterval(() => setExampleIndex((i) => i + 1), 3500);
    return () => window.clearInterval(t);
  }, [cycling, reduce, examples?.length]);
  const example = examples?.length ? examples[exampleIndex % examples.length] : undefined;
  const submit = () => {
    const t = input.trim();
    if (!t || busy) return;
    // The display name goes along so the sent bubble can pill the token
    // (`AI-26`); `send` keeps it out of the request body.
    onSend(t, mentions.map((m) => ({ kind: "table" as const, key: m.key, name: m.name })));
    setInput("");
    setMentions([]);
    setMention(null);
    setActive(-1);
    dismissed.current = null;
  };

  /**
   * The `@` to caret is the filter and, on a pick, the span the token replaces.
   * A session already open can hold spaces in a name; without one, the `@` is
   * the last one in the whitespace-free run before the caret (so pasting works).
   */
  const handleChange = (next: string, caret: number) => {
    setInput(next);
    setMentions((prev) => prev.filter((m) => next.includes(mentionToken(m.name))));
    if (dismissed.current !== null && next[dismissed.current] !== "@") dismissed.current = null;
    setMention((prev) => {
      if (prev && prev.anchor < next.length && next[prev.anchor] === "@" && caret > prev.anchor
          && !/[\r\n]/.test(next.slice(prev.anchor + 1, caret))) {
        return { anchor: prev.anchor, query: next.slice(prev.anchor + 1, caret) };
      }
      // The last `@` before the caret may be followed by a display name with
      // spaces, so do not stop at whitespace. A token already picked is not a
      // new query, even when the caret sits just after it.
      const at = next.slice(0, caret).lastIndexOf("@");
      const isToken = mentions.some((m) => {
        const token = mentionToken(m.name);
        return next.startsWith(token, at) && caret >= at + token.length;
      });
      if (at >= 0 && !isToken && at !== dismissed.current && !/[\r\n]/.test(next.slice(at + 1, caret))) {
        return { anchor: at, query: next.slice(at + 1, caret) };
      }
      return null;
    });
  };

  const pick = (asset: Asset) => {
    if (atLimit || !mention) return;
    const key = asset.tableKey ?? asset.id;
    const token = mentionToken(asset.name);
    const caret = mention.anchor + 1 + mention.query.length;
    const before = input.slice(0, mention.anchor);
    setInput(`${before}${token} ${input.slice(caret)}`);
    setMentions((prev) => prev.some((m) => m.key === key) ? prev : [...prev, { name: asset.name, key }]);
    setMention(null);
    setActive(-1);
    dismissed.current = null;
    putCaret(before.length + token.length + 1);
  };

  const handleBackspace = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    const el = e.currentTarget;
    const caret = el.selectionStart ?? 0;
    if (caret !== (el.selectionEnd ?? caret)) return;
    const before = input.slice(0, caret);
    // Longest first: `@Table 1` must not shadow `@Table 10`.
    const token = mentions
      .map((m) => mentionToken(m.name))
      .filter((t) => before === t || before.endsWith(`${t} `))
      .sort((a, b) => b.length - a.length)[0];
    if (!token) return;
    e.preventDefault();
    const start = before.length - token.length - (before.endsWith(`${token} `) ? 1 : 0);
    setInput(input.slice(0, start) + input.slice(caret));
    setMentions((prev) => prev.filter((m) => mentionToken(m.name) !== token));
    setMention(null);
    dismissed.current = null;
    putCaret(start);
  };

  const handleKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (mention) {
      if (e.key === "Escape") {
        // Stop here: a bare Escape would fold the dock as well (AI-26).
        e.preventDefault();
        e.stopPropagation();
        closePicker();
        return;
      }
      if (e.key === "ArrowDown") { e.preventDefault(); setActive((i) => Math.min(i + 1, tables.length - 1)); return; }
      if (e.key === "ArrowUp") { e.preventDefault(); setActive((i) => Math.max(i - 1, -1)); return; }
      if (e.key === "Enter" || e.key === "Tab") {
        const chosen = activeIndex >= 0 ? tables[activeIndex] : undefined;
        if (chosen) { e.preventDefault(); pick(chosen); return; }
        // With no match nothing is highlighted: Tab stays put (without this
        // the Tab below would refill the box with the example prompt, losing
        // the query) and Enter falls through and sends the raw query.
        if (e.key === "Tab") { e.preventDefault(); return; }
      }
    }
    if (e.key === "Backspace") handleBackspace(e);
    if (e.defaultPrevented) return;
    if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); submit(); }
    // Tab takes the example on screen, so it can be sent or edited.
    if (e.key === "Tab" && !e.shiftKey && cycling && example) { e.preventDefault(); setInput(example); }
  };

  const glassCls = glass
    ? "border-white/15 bg-background/55 shadow-[0_8px_32px_rgba(0,0,0,0.22)] backdrop-blur-2xl supports-[backdrop-filter]:bg-background/45 ring-1 ring-inset ring-white/10 dark:border-white/10 dark:ring-white/5"
    : "border-border/60 bg-muted/30 shadow-sm";

  // COMPACT — single-line pill (input + send). Focus/typing expands via onFocus.
  if (compact) {
    return (
      // `data-slot` lets the dock animate this surface itself: an opacity or
      // clip on a wrapper would cut the glass's backdrop blur off.
      <div data-slot="chat-composer" className={cn("flex items-center gap-2 rounded-full border py-2 pl-4 pr-2", glassCls)}>
        {/* UX-4 (decision 4): back to the pre-#568 pill: no visible "Message" label, no
            tooltip, no hidden requirement text. The input names itself and keeps
            `aria-required` (decision 3). */}
        <input
          id="copilot-compact-message"
          aria-required
          aria-label="Message AI Copilot"
          value={input}
          onChange={(e) => {
            const next = e.target.value;
            setInput(next);
            // The pill writes the draft directly (open() reopens the dock); a
            // mention whose token leaves the text goes with it (F1).
            setMentions((prev) => prev.filter((m) => next.includes(mentionToken(m.name))));
          }}
          onFocus={onFocus}
          onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); submit(); } }}
          placeholder={placeholder ?? "Ask anything about your lakehouse…"}
          className="min-w-0 flex-1 bg-transparent text-sm outline-none placeholder:text-muted-foreground"
        />
        {busy && onStop ? (
          <button
            type="button" onClick={onStop} aria-label="Stop" title="Stop"
            className="grid size-7 shrink-0 place-items-center rounded-full bg-foreground text-background hover:bg-foreground/85"
          >
            <Square className="size-3 fill-current" />
          </button>
        ) : (
          <button
            type="button" onClick={submit} disabled={busy || !input.trim()} aria-label="Send"
            className={cn("grid size-7 shrink-0 place-items-center rounded-full transition-colors",
              busy || !input.trim() ? "text-muted-foreground" : "bg-primary text-primary-foreground hover:bg-primary/85")}
          >
            <ArrowUp className="size-4" />
          </button>
        )}
      </div>
    );
  }

  const body = (
    <>
      {/* UX-4 (decision 4): back to the pre-#568 composer — no visible
          "Message AI Copilot" label and no "* Required" line. The textarea
          names itself and keeps `aria-required` (decision 3). The wrapper
          stays `relative`: the animated example below is absolutely
          positioned and needs a positioned ancestor. */}
      <div className="relative">
        {mentions.length ? (
          // AI-26: the highlight overlay behind the textarea. It mirrors the
          // text with each picked token pill-less except for the pill
          // background, so the textarea's own glyphs stay on top and the pill
          // sits exactly under its token. `aria-hidden`: it duplicates the
          // textarea's text. The example overlay below only shows on an empty
          // box, so the two never share the screen.
          <div
            aria-hidden
            data-mention-overlay
            ref={overlayRef}
            className={cn(
              "pointer-events-none absolute inset-0 overflow-hidden whitespace-pre-wrap break-words text-transparent",
              COMPOSER_TEXT_CLASSES,
            )}
          >
            {splitMentionTokens(input, mentions.map((m) => m.name)).map((seg, i) => (
              seg.mention
                ? <MentionPill key={i}>{seg.text}</MentionPill>
                : <React.Fragment key={i}>{seg.text}</React.Fragment>
            ))}
          </div>
        ) : null}
        <Textarea
          id="copilot-message"
          aria-required
          aria-label="Message AI Copilot"
          value={input}
          onChange={(e) => handleChange(e.target.value, e.currentTarget.selectionStart ?? e.target.value.length)}
          onFocus={onFocus}
          onKeyDown={handleKeyDown}
          onScroll={syncOverlayScroll}
          aria-activedescendant={activeIndex >= 0 ? `mention-option-${activeIndex}` : undefined}
          rows={rows}
          autoFocus={autoFocus}
          // AI-26: a textarea cannot turn spellcheck off for a range, so it
          // goes off for the whole box while a picked token is in it — the
          // token text is a table name, not misspelled words. It returns when
          // the last mention goes.
          spellCheck={mentions.length > 0 ? false : true}
          // With examples the placeholder is the animated overlay below: a
          // native placeholder cannot cross-fade.
          placeholder={example ? "" : placeholder ?? "Ask anything about your lakehouse data…"}
          className={cn(COMPOSER_TEXT_CLASSES, "relative resize-none border-0 bg-transparent shadow-none focus-visible:ring-0 dark:bg-transparent")}
        />
        {cycling && example ? (
          <div aria-hidden className="pointer-events-none absolute inset-x-2 top-1.5 flex items-baseline gap-2 text-base text-muted-foreground md:text-sm">
            <AnimatePresence mode="wait" initial={false}>
              <motion.span
                key={example}
                initial={reduce ? false : { opacity: 0, y: 6 }}
                // Micro-interaction audit 2026-11-14: the console's ease-out, and the old example leaves faster than the new one comes.
                animate={{ opacity: 1, y: 0, transition: { duration: 0.25, ease: [0.23, 1, 0.32, 1] } }}
                exit={reduce ? undefined : { opacity: 0, y: -6, transition: { duration: 0.15, ease: [0.23, 1, 0.32, 1] } }}
                className="min-w-0 truncate"
              >
                {example}
              </motion.span>
            </AnimatePresence>
            <kbd className="hidden shrink-0 rounded border border-border px-1 font-mono text-[10px] sm:inline">Tab</kbd>
          </div>
        ) : null}
      </div>
      <div className="flex items-center gap-1.5 px-1 pb-0.5">
        <ModeToggle mode={mode} setMode={setMode} chooseMode={chooseMode} canBuild={canBuild} />

        {enabledCaps && toggleCap ? (
          <ToolsMenu mode={mode} enabledCaps={enabledCaps} toggleCap={toggleCap} />
        ) : null}

        {busy && onStop ? (
          <button
            type="button"
            onClick={onStop}
            aria-label="Stop"
            title="Stop"
            className={cn(
              "grid size-8 place-items-center rounded-lg bg-foreground text-background transition-[background-color,scale] duration-150 ease-ui hover:bg-foreground/85 active:scale-95",
              "ml-auto",
            )}
          >
            <Square className="size-3.5 fill-current" />
          </button>
        ) : (
          <button
            type="button"
            onClick={submit}
            disabled={busy || !input.trim()}
            aria-label="Send"
            className={cn(
              "grid size-8 place-items-center rounded-lg transition-[background-color,color,scale] duration-150 ease-ui enabled:active:scale-95",
              "ml-auto",
              busy || !input.trim() ? "bg-muted text-muted-foreground" : "bg-primary text-primary-foreground hover:bg-primary/85",
            )}
          >
            <ArrowUp className="size-4" />
          </button>
        )}
      </div>
      {footer ? <div className="-mx-1.5 -mb-1.5 mt-1.5 overflow-hidden rounded-b-[15px]">{footer}</div> : null}
    </>
  );

  return (
    <Popover open={mention !== null} onOpenChange={(open) => { if (!open) closePicker(); }}>
      {/* The anchor is the composer itself: the list is portalled above it, so
          opening the picker never grows the box or moves the card over it. */}
      <PopoverAnchor asChild>
        {/* Owner QA 2026-11-15: `transition-all` also tweened size and radius
            whenever the box changed shape; only the focus colours fade now. */}
        <div data-slot="chat-composer" data-filled={filled ? "" : undefined} className={cn(
          "rounded-2xl border p-1.5 transition-[border-color,background-color,box-shadow] duration-200 ease-ui",
          "data-filled:border-primary/50 data-filled:ring-3 data-filled:ring-primary/15",
          solid
            ? "border-border bg-background shadow-xs focus-within:border-foreground/25"
            : glass ? `${glassCls} focus-within:bg-background/60` : `${glassCls} focus-within:border-foreground/20 focus-within:bg-muted/40 focus-within:shadow-md`,
        )}>
          {body}
        </div>
      </PopoverAnchor>
      <PopoverContent
        side="top"
        align="start"
        sideOffset={8}
        // Typing in the textarea drives the filter, so focus must stay there.
        onOpenAutoFocus={(e) => e.preventDefault()}
        onCloseAutoFocus={(e) => e.preventDefault()}
        onEscapeKeyDown={(e) => { e.preventDefault(); closePicker(); }}
        className="w-72 max-w-[calc(100vw-2rem)] gap-1 p-1"
      >
        <div
          role="listbox"
          id="mention-listbox"
          aria-label="Tables to mention"
          className="max-h-56 overflow-y-auto"
        >
          {!atLimit && term ? tables.map((a, i) => (
            <button
              key={a.id}
              type="button"
              role="option"
              id={`mention-option-${i}`}
              aria-selected={i === activeIndex}
              aria-label={`Mention ${a.name}`}
              onMouseEnter={() => setActive(i)}
              onClick={() => pick(a)}
              className={cn(
                "flex w-full items-center justify-between gap-2 rounded-md px-1.5 py-1 text-left text-sm",
                i === activeIndex ? "bg-muted" : "hover:bg-muted",
              )}
            >
              <span className="min-w-0 truncate">{a.name}</span>
              <span className="min-w-0 truncate font-mono text-[11px] text-muted-foreground">{a.tableKey ?? a.id}</span>
            </button>
          )) : null}
          {!atLimit && !term ? <p className="px-1.5 py-1 text-xs text-muted-foreground">Type to search tables…</p> : null}
        </div>
        {search.status === "loading" ? <p className="px-1 text-xs text-muted-foreground">Searching the catalog…</p> : null}
        {search.status === "error" ? (
          <p role="alert" className="px-1 text-xs text-amber-700 dark:text-amber-400">
            {search.error.status === 200
              ? `Catalog search is unavailable: ${search.error.message}`
              : "The catalog could not be searched. Try again."}
          </p>
        ) : null}
        {term && search.status === "success" && !tables.length ? (
          <p className="px-1 text-xs text-muted-foreground">No tables matched “{term}”.</p>
        ) : null}
        {/* Kept verbatim from the old picker: a sixth `@` opens no list, only this line. */}
        {atLimit ? <p className="px-1 text-xs text-muted-foreground">A message can mention at most five tables.</p> : null}
      </PopoverContent>
    </Popover>
  );
}
