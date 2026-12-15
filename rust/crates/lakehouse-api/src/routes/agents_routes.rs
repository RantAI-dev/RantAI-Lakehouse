//! The `agents` sub-router, extracted from `routes/agents.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::state::AppState;
use axum::Router;

/// The `/api/agents/*` sub-router (Task 2.9), split out for the same
/// `clippy::too_many_lines` reason as [`pipelines_router`].
pub(crate) fn routes() -> Router<AppState> {
    // Employee, tools, run and approval doors are one block; retired workflows are absent by design.
    Router::new()
        // WEB-4: the workflows routes, employee creation and the
        // suspend/resume/revoke lifecycle, and the runs LIST were retired.
        // No assistant tool, console page, CLI or script calls them. They
        // are absent from `POLICY_TABLE` too, so they answer 404 — pinned
        // by `tests/route_auth.rs`'s `web4_retired_paths_are_not_registered`.
        //
        // Four employee routes remain, all with live consumers (the fourth
        // is SEC-68's `PUT /employees/{id}/read-roles`, noted below) — not
        // console leftovers: `GET /employees` is read at code-load by
        // Dagster's schedule factory
        // (`dagster/dispar_orchestrate/agent_runs.py`), `GET /employees/{id}`
        // names the employee on the retained run-detail page, and `POST
        // /employees/{id}/run` is the scheduled/manual trigger that same
        // Dagster job calls. `GET /runs/{id}` stays because an approval
        // creates a real `agent_run` and its page shows the trace.
        .route(
            "/api/agents/employees",
            axum::routing::get(super::agents::list_employees),
        )
        .route(
            "/api/agents/employees/{id}",
            axum::routing::get(super::agents::get_employee),
        )
        // SEC-68: set an employee's explicit table-access role grant. A
        // dedicated live route on the employee store/read path — no
        // dependency on the retired workflows/suspend/resume/revoke routes.
        .route(
            "/api/agents/employees/{id}/read-roles",
            axum::routing::put(super::agents::set_employee_read_roles),
        )
        // SEC-76: set the organisation a digital employee works in. A
        // scheduled run refuses an agent with none (409), so this is how an
        // operator makes that agent run.
        .route(
            "/api/agents/employees/{id}/tenant",
            axum::routing::put(super::agents::set_employee_tenant),
        )
        .route(
            "/api/agents/employees/{id}/run",
            axum::routing::post(super::agents::run_employee),
        )
        // WS7 item G4: POST /api/agents/tools ("register a tool" against
        // the unread agent_tool table) is removed — GET now reflects the
        // real ai_registry::TOOLS registry, see routes::agents's module
        // doc comment.
        .route(
            "/api/agents/tools",
            axum::routing::get(super::agents::list_tools),
        )
        .route(
            "/api/agents/runs/{id}",
            axum::routing::get(super::agents::get_run),
        )
        .route(
            "/api/agents/approvals",
            axum::routing::get(super::agents::list_approvals),
        )
        .route(
            "/api/agents/approvals/{id}/decide",
            axum::routing::post(super::agents::decide_approval),
        )
}
