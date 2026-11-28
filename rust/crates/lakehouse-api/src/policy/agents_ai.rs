//! Compile-time entries for the `agents_ai` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const AGENTS_AI_ENTRIES: [(&str, &str, Policy); 14] = [
    // ── Agent / AI: assistant access (`ADM-13` D5). Any caller holding
    //    `assistant:use` (full assistant, as before) or `assistant:ask`
    //    (Ask-mode read-only assistant) passes the auth gate. Tool permissions
    //    and mode enforcement are judged inside the handlers. ─────────
    ("POST", "/api/ai/chat",             Policy::RequiresAnyPermission(&["assistant:use", "assistant:ask"])),
    ("POST", "/api/ai/tool",             Policy::RequiresAnyPermission(&["assistant:use", "assistant:ask"])),
    ("GET",    "/api/ai/sessions",       Policy::RequiresAnyPermission(&["assistant:use", "assistant:ask"])),
    ("POST",   "/api/ai/sessions",       Policy::RequiresAnyPermission(&["assistant:use", "assistant:ask"])),
    ("PATCH",  "/api/ai/sessions",       Policy::RequiresAnyPermission(&["assistant:use", "assistant:ask"])),
    ("DELETE", "/api/ai/sessions",       Policy::RequiresAnyPermission(&["assistant:use", "assistant:ask"])),
    ("GET",  "/api/ai/build-status",     Policy::RequiresAnyPermission(&["assistant:use", "assistant:ask"])),
    // The caller's own remembered words for the chat (`routes::ai::terms`):
    // keyed by the principal like Copilot sessions, gated by assistant permissions.
    ("GET",    "/api/ai/terms",          Policy::RequiresAnyPermission(&["assistant:use", "assistant:ask"])),
    ("PUT",    "/api/ai/terms",          Policy::RequiresAnyPermission(&["assistant:use", "assistant:ask"])),
    ("DELETE", "/api/ai/terms",          Policy::RequiresAnyPermission(&["assistant:use", "assistant:ask"])),

    // WS5 item F1: navbar bell — same `RequiresAuth` floor as every other
    // authenticated-but-not-permission-scoped read in this table (e.g.
    // `/api/overview`, `/api/ai/build-status` immediately above); every
    // principal sees their own deployment's open alerts/pending approvals,
    // not a permission-scoped subset.
    ("GET",  "/api/notifications",       Policy::RequiresAuth),

    // The caller's own Home layout (`routes::home`): per-user display
    // preference, keyed by the principal like Copilot sessions, so the
    // `RequiresAuth` floor is the whole policy. A caller can only ever
    // reach their own row.
    ("GET",    "/api/home/layout",       Policy::RequiresAuth),
    ("PUT",    "/api/home/layout",       Policy::RequiresAuth),
    ("DELETE", "/api/home/layout",       Policy::RequiresAuth),
];
