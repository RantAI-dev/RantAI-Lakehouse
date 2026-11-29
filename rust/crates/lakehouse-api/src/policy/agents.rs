//! Compile-time entries for the `agents` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const AGENTS_ENTRIES: [(&str, &str, Policy); 9] = [
    // ── Agents (digital employees / tools / runs): no seeded resource for
    //    most of this domain — auth only. `approvals` maps to the seeded
    //    Approver permission `agent:approve`. WEB-4 retired the workflows,
    //    employee-create, employee lifecycle (suspend/resume/revoke) and
    //    runs-LIST routes: no assistant tool, console page, CLI or script
    //    calls them, so their entries were removed with the routes and the
    //    paths now answer 404. `agent:manage` stays a real permission — the
    //    headless-run handler still uses it for a manual trigger, and SEC-68
    //    gates `PUT /employees/{id}/read-roles` on it at the policy layer. ──
    // `GET /employees` feeds Dagster's code-load schedule factory and
    // `GET /employees/{id}` names the employee on the retained run-detail
    // page; both are live consumers (see `routes::agents_router`).
    ("GET",  "/api/agents/employees",                Policy::RequiresAuth),
    ("GET",  "/api/agents/employees/{id}",           Policy::RequiresAuth),
    // SEC-68: assigning an agent's explicit read grant is an agent:manage
    // action, with the handler's own no-escalation check on top (a caller
    // without *:*/identity:write may only grant roles it holds itself).
    ("PUT",  "/api/agents/employees/{id}/read-roles", Policy::RequiresPermission("agent:manage")),
    // SEC-76: the organisation an agent works in is an agent:manage action
    // too. The handler adds the membership check: a caller must belong to
    // the organisation it sets, or be unrestricted (`*:*`).
    ("PUT",  "/api/agents/employees/{id}/tenant", Policy::RequiresPermission("agent:manage")),
    // `/employees/{id}/run` (T3.2, copilot-operations-handover plan): same
    // "floor" shape as `/api/alerts/run`/`/api/gold/export/{mart}` —
    // `RequiresAuth` here, PLUS `routes::agents::check_employee_run_auth`'s
    // own stricter guard inside the handler (a matching `x-run-token`
    // against `AGENT_RUN_TOKEN`, OR an authenticated principal holding
    // `agent:manage` — unlike gold/alerts, the no-token fallback is a
    // PERMISSION check, not a service-identity check, because a human
    // clicking "Run now" is a legitimate caller here, not only a
    // scheduler). ────────────────────────────────────────────────────────
    ("POST", "/api/agents/employees/{id}/run",       Policy::RequiresAuth),
    // POST /api/agents/tools removed (WS7 item G4): the real tool
    // registry (ai_registry::TOOLS) has no "register" concept.
    ("GET",  "/api/agents/tools",                    Policy::RequiresAuth),
    // SEC-66: the retained run-detail read is read-only but was open to any
    // signed-in user. `agent:read` now gates it; `agent:approve` and
    // `agent:manage` holders are deliberately NOT widened here — the two
    // are decision/lifecycle powers, not a licence to read every run.
    // WEB-4 retired the runs-LIST route (`GET /api/agents/runs`), so only
    // the detail route remains in this table.
    ("GET",  "/api/agents/runs/{id}",                Policy::RequiresPermission("agent:read")),
    ("GET",  "/api/agents/approvals",                Policy::RequiresPermission("agent:approve")),
    ("POST", "/api/agents/approvals/{id}/decide",    Policy::RequiresPermission("agent:approve")),
];
