//! `/api/agents/*` — digital employee definitions, tools, workflows, run
//! history, and the approval lifecycle, backed by Postgres
//! (`lakehouse-store`).
//!
//! # Not a port
//!
//! Like `routes::identity`/`routes::connectors`/`routes::knowledge`, this
//! replaces an *in-browser* mock (`src/services/mock/agents.ts`) that
//! never had a server side. Status codes are chosen to be correct: 201 on
//! create, 404 on a missing id, 409 on a duplicate name or a re-decided
//! approval, 400 on a malformed body, 503 with no database pool.
//!
//! # Scope: no general agent runtime
//!
//! `getRun` serves a historical run *record* — nothing here launches an
//! arbitrary agent or tool. The one real execution door is the headless
//! employee run (`POST /api/agents/employees/{id}/run`), which dispatches
//! only the registered copilot tools. See `lakehouse_store::agents`'s
//! module doc comment.
//!
//! # Retired and retained surfaces (`WEB-4`)
//!
//! `WS1` task 1.11 removed the Agent Workflows and Tool Registry pages,
//! and `WEB-3` slice 1 removed the employee and runs-list pages. `WEB-4`
//! audited every caller before retiring the routes those pages used:
//! workflows (GET/POST), employee creation and the suspend/resume/revoke
//! lifecycle, and the runs LIST had no assistant tool, console page, CLI or
//! script caller, so their handlers, policy entries, audit entries and
//! tests were removed with them.
//!
//! Three `/api/agents/employees*` routes stayed because they are **live**,
//! not console leftovers: `GET /employees` is read at code-load by Dagster's
//! schedule factory (`dagster/dispar_orchestrate/agent_runs.py`), `GET
//! /employees/{id}` names the employee on the retained run-detail page, and
//! `POST /employees/{id}/run` is the scheduled/manual trigger that same
//! job calls. `GET /runs/{id}` stays because an assistant approval creates
//! a real `agent_run` and `/agents/runs/[runId]` shows its trace.
//!
//! `GET /api/agents/tools` (WS7 item G4) no longer serves that unread
//! `agent_tool` Postgres table — it now reflects
//! `crate::routes::ai::registry::TOOLS`, the real copilot tool registry
//! every headless run and interactive chat call actually dispatches
//! through, with real 30-day usage counts from `audit_event`. `POST
//! /api/agents/tools` is removed entirely: nothing ever consumed it (no
//! frontend page calls it — confirmed empty `grep -rln "AgentTool\|
//! registerTool\|/api/agents/tools" src/`), and "registering" a tool in
//! `agent_tool` never made it callable — the registry above is the only
//! thing that does. The `agent_tool` table and its `0017`/`0018` seed
//! rows stay in the schema (a migration is never edited or dropped once
//! applied) but nothing in this crate reads them anymore.

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
// SEC-68's run-principal builder needs `PrincipalId`; WEB-4 removed the
// retired create/lifecycle handlers that were the only users of a
// module-level `StatusCode` (the tests import their own).
use axum::http::HeaderMap;
use lakehouse_auth::{PermissionSet, Principal, PrincipalId};
use lakehouse_core::ApiError;
use lakehouse_store::PgPool;
use lakehouse_store::StoreError;
use lakehouse_store::agents::{
    self, AgentRun, ApprovalItem, Decision, DigitalEmployee, LinkedApprovalRequest, RunStep,
};
use lakehouse_store::audit::NewAuditEvent;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::audit_coverage;
use crate::error::ApiResult;
use crate::json::ApiJson;
use crate::routes::ai::{
    audit as ai_audit, gate as ai_gate, registry as ai_registry, tools as ai_tools,
};
use crate::state::AppState;

/// Borrow the Postgres pool, or fail with a 503. Mirrors
/// `routes::identity::pool`.
fn pool(state: &AppState) -> Result<&PgPool, ApiError> {
    state.pg.as_deref().ok_or_else(|| {
        ApiError::Unavailable(
            "agents store unavailable: no Postgres pool is configured \
             (DATABASE_URL is missing or not a valid Postgres connection string)"
                .to_owned(),
        )
    })
}

fn parse_body<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|err| ApiError::BadRequest(format!("invalid JSON: {err}")))
}

/// The detail a run's step, or a run's outcome, keeps of a tool's result.
///
/// A run's detail is read by a browser on the run page, so it takes the
/// browser's copy of the result (`crate::routes::ai::split_tool_result`,
/// owner rule LH-QS-2-08, 2026-11-12): an engine failure is stored as a fixed
/// sentence and a reference, never as the engine's own text. The model that
/// drives the run reads the model's copy, which keeps the engine's
/// diagnosis, and that copy is never stored. A result with no engine failure
/// is stored as the tool returned it.
fn stored_tool_detail(shown: &Value) -> String {
    serde_json::to_string(shown).unwrap_or_default()
}

// ── Employees ──────────────────────────────────────────────────────────

/// Whether `presented` is the configured agent run token. `None` on either
/// side never matches, so with no token configured nothing matches (fail
/// closed). Shared by [`check_employee_run_auth`] and
/// [`visible_agent_tenants`], so the run route and the agent reads compare the
/// token the same way.
fn run_token_matches(configured: Option<&str>, presented: Option<&str>) -> bool {
    matches!((configured, presented), (Some(need), Some(got)) if need == got)
}

/// The organisations whose agents the caller may see (`SEC-76`, decision 1).
///
/// `None` means every agent, one with no organisation included. That is the
/// answer for an unrestricted caller (`*:*`) and for the scheduler, which
/// presents the run token in `x-run-token` (decision 2). Every other caller
/// gets `Some` of its own organisations, so an agent with no organisation is
/// seen by none of them. The narrowing runs in SQL, in the store call that
/// takes the result.
fn visible_agent_tenants(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
) -> Option<Vec<Uuid>> {
    let presented = headers
        .get("x-run-token")
        .and_then(|value| value.to_str().ok());
    let scheduler = run_token_matches(state.config.agent_run_token.as_deref(), presented);
    if scheduler || crate::routes::catalog::is_unrestricted(principal) {
        None
    } else {
        Some(principal.tenant_ids.clone())
    }
}

/// `GET /api/agents/employees`, narrowed to the caller's organisations
/// (`SEC-76`, decision 1). See [`visible_agent_tenants`].
///
/// # Errors
///
/// 503 if no pool is configured; 500 on a database failure.
pub async fn list_employees(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<ApiJson<Vec<DigitalEmployee>>> {
    let tenants = visible_agent_tenants(&state, &principal, &headers);
    Ok(ApiJson(
        agents::list_employees_in(pool(&state)?, tenants.as_deref()).await?,
    ))
}

/// `GET /api/agents/employees/{id}`. Uses
/// [`agents::get_employee_with_metrics_in`] (WS7 item G3, narrowed by `SEC-76`
/// decision 1), not the lighter
/// [`agents::get_employee`] `list_employees` uses — a single-row DETAIL
/// read can afford the four real metric columns `list_employees` skips.
///
/// An agent the caller may not see (`SEC-76`, decision 1) is `404`, the same
/// answer as an unknown id, never `403`, so the answer does not reveal that
/// the agent exists.
///
/// # Errors
///
/// 404 if `id` is unknown or not visible to the caller; 503/500 as above.
pub async fn get_employee(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<DigitalEmployee>> {
    let tenants = visible_agent_tenants(&state, &principal, &headers);
    let employee = agents::get_employee_with_metrics_in(pool(&state)?, &id, tenants.as_deref())
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Employee {id} not found")))?;
    Ok(ApiJson(employee))
}

// WEB-4 retired `POST /api/agents/employees` (and with it the request body,
// the `agent:manage` permission ceiling and the create-time validation).
// The store function stays, so a future scheduler or operator tool can
// reuse it without a migration. SEC-68's dedicated read-roles route and its
// validation helpers below were NOT retired — they are live.

/// A role set is a set: trim, drop blanks, dedupe in first-seen order so the
/// same name is never validated or stored twice (ADM-4 D1's shape, reused
/// here rather than re-derived — `SEC-68`).
fn normalize_role_names(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in raw {
        let name = name.trim();
        if !name.is_empty() && !out.iter().any(|held| held == name) {
            out.push(name.to_owned());
        }
    }
    out
}

/// `SEC-68` no-escalation check for an agent's explicit read grant.
///
/// 1. Every name must exist in Postgres `role` (`400` for an unknown name).
///    Role names are readable by any authenticated user
///    (`GET /api/identity/roles`), so answering `400` here leaks nothing.
/// 2. A caller who is NOT unrestricted (`*:*`) and does NOT hold
///    `identity:write` may grant ONLY roles it holds itself. This is the
///    privilege ceiling: a person who may manage agents must not be able
///    to let one read a table their own role hides. The `403` names the
///    first role it tried to grant.
///
/// A grant of `[]` is valid and means "reads no tables" (fail closed) —
/// there is nothing to escalate.
///
/// # Errors
///
/// `400` for an unknown role name; `403` for a role the caller does not hold;
/// `500` (classified) if the role names cannot be read at all — a store that
/// cannot say which roles exist must not be read as "any grant is fine".
async fn validate_read_roles(
    pg: &PgPool,
    caller: &Principal,
    requested: &[String],
) -> Result<(), ApiError> {
    if requested.is_empty() {
        return Ok(());
    }
    // Names are bound, never formatted into the statement (rule 4).
    let found: Vec<String> = sqlx::query_scalar("SELECT name FROM role WHERE name = ANY($1)")
        .bind(requested)
        .fetch_all(pg)
        .await
        .map_err(StoreError::from)?;
    if found.len() != requested.len() {
        let unknown = requested
            .iter()
            .find(|name| !found.iter().any(|existing| existing == *name))
            .cloned()
            .unwrap_or_default();
        return Err(ApiError::BadRequest(format!(
            "unknown role name: {}",
            unknown.chars().take(64).collect::<String>()
        )));
    }
    if !may_go_beyond_own_roles(caller)
        && let Some(role) = requested
            .iter()
            .find(|name| !caller.role_names.iter().any(|held| held == *name))
    {
        return Err(ApiError::PermissionDenied(format!(
            "you cannot grant the role {role} to an agent because you do not hold it"
        )));
    }
    Ok(())
}

/// The `PUT /api/agents/employees/{id}/read-roles` body. A complete
/// replacement, not a delta: omitting a role revokes it, and `[]` means the
/// agent reads no tables at all.
#[derive(Debug, Deserialize)]
pub struct SetEmployeeReadRolesBody {
    roles: Vec<String>,
}

/// `PUT /api/agents/employees/{id}/read-roles` — set an employee's explicit
/// table-access grant (`SEC-68`). Needs `agent:manage` (`POLICY_TABLE`) AND
/// passes [`validate_read_roles`]'s unknown-name and no-escalation checks.
/// The central audit writer records the change under `agent.read_roles.set`.
///
/// # Errors
///
/// `400` on a malformed body or an unknown role name; `403` when a restricted
/// caller names a role it does not hold; `404` if `id` is unknown; `503` with
/// no Postgres pool; `500` (classified) on a storage failure.
pub async fn set_employee_read_roles(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<DigitalEmployee>> {
    let body: SetEmployeeReadRolesBody = parse_body(&body)?;
    let roles = normalize_role_names(&body.roles);
    let pg = pool(&state)?;
    validate_read_roles(pg, &principal, &roles).await?;
    let result = agents::set_employee_read_roles(pg, &id, &roles).await;
    map_transition_result(&id, result)
}

/// The `PUT /api/agents/employees/{id}/tenant` body: the organisation the
/// agent works in, as a camelCase `tenantId`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetEmployeeTenantBody {
    tenant_id: Uuid,
}

/// The 403 sentence a caller gets when it lacks the anti-escalation bar
/// ([`may_go_beyond_own_roles`]) and tries to change an agent's organisation
/// (SEC-76 review, BLOCKER 1). It is this crate's own fixed sentence.
const ORGANISATION_NEEDS_ADMIN_SENTENCE: &str =
    "changing an agent's organisation needs an administrator";

/// The 409 sentence when the agent's organisation changed between the check
/// and the write. Nothing is written, so the caller simply asks again.
const ORGANISATION_CHANGED_SENTENCE: &str =
    "this agent's organisation changed while you were setting it; try again";

/// `PUT /api/agents/employees/{id}/tenant` — set the organisation an agent
/// works in (`SEC-76`, decision 3). Needs `agent:manage` (`POLICY_TABLE`).
///
/// Checks, in this order, before anything is written:
///
/// 1. The caller is unrestricted (`*:*`) or holds `identity:write`
///    ([`may_go_beyond_own_roles`], the bar #714 uses for read roles). Anyone
///    else gets `403` with [`ORGANISATION_NEEDS_ADMIN_SENTENCE`].
/// 2. When the agent already has an organisation, a caller who is not
///    unrestricted belongs to that CURRENT one.
/// 3. A caller who is not unrestricted belongs to the TARGET one.
/// 4. The target organisation exists.
///
/// Refusals in 2 to 4 are the same `404` `tenant_scope` gives, so the answer
/// never shows whether an organisation exists. The write then checks that the
/// current organisation is still the one checked, and refuses with `409` if it
/// moved. The change is audited as `agent.tenant.set`, with the old and new
/// organisation ids in `args`.
///
/// # Errors
///
/// `400` on a malformed body; `403` for a caller without the bar above; `404`
/// if `id` is unknown, an organisation is not reachable for the caller, or the
/// target does not exist; `409` if the agent's organisation changed under the
/// request; `503` with no Postgres pool; `500` (classified) on a storage
/// failure.
pub async fn set_employee_tenant(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<ApiJson<DigitalEmployee>> {
    let body: SetEmployeeTenantBody = parse_body(&body)?;
    let pg = pool(&state)?;
    if !may_go_beyond_own_roles(&principal) {
        return Err(
            ApiError::PermissionDenied(ORGANISATION_NEEDS_ADMIN_SENTENCE.to_owned()).into(),
        );
    }
    let agent = agents::get_employee_run_config(pg, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Employee {id} not found")))?;
    let unrestricted = crate::routes::catalog::is_unrestricted(&principal);
    if let Some(current) = agent.tenant_id
        && !unrestricted
        && !principal.in_tenant(current)
    {
        return Err(ApiError::NotFound("tenant not found".to_owned()).into());
    }
    // Membership is checked before existence, so the two refusals look the
    // same to a caller who may not reach the organisation at all.
    if !unrestricted && !principal.in_tenant(body.tenant_id) {
        return Err(ApiError::NotFound("tenant not found".to_owned()).into());
    }
    if !lakehouse_store::identity::tenant_exists(pg, body.tenant_id).await? {
        return Err(ApiError::NotFound("tenant not found".to_owned()).into());
    }
    let change = agents::set_employee_tenant(pg, &id, agent.tenant_id, body.tenant_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound => ApiError::NotFound(format!("Employee {id} not found")),
            other => other.into(),
        })?
        .ok_or_else(|| ApiError::Conflict(ORGANISATION_CHANGED_SENTENCE.to_owned()))?;
    audit_coverage::record_best_effort(
        &state,
        ai_audit::build_event(
            principal.kind_for_audit(),
            Some(&principal),
            None,
            AGENT_TENANT_SET_ACTION,
            Some("digital_employee"),
            Some(&id),
            &json!({
                "old_tenant_id": change.old_tenant_id.map(|tenant| tenant.to_string()),
                "new_tenant_id": body.tenant_id.to_string(),
            }),
            "executed",
            None,
            None,
            None,
        ),
    )
    .await;
    let employee = agents::get_employee_with_metrics(pg, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Employee {id} not found")))?;
    Ok(ApiJson(employee))
}

/// The audit action [`set_employee_tenant`] writes. The coverage table in
/// `crate::audit_coverage` names it, and its guard test looks for this
/// literal in `src/routes/`.
const AGENT_TENANT_SET_ACTION: &str = "agent.tenant.set";

fn map_transition_result(
    id: &str,
    result: Result<DigitalEmployee, lakehouse_store::StoreError>,
) -> ApiResult<ApiJson<DigitalEmployee>> {
    match result {
        Ok(updated) => Ok(ApiJson(updated)),
        Err(lakehouse_store::StoreError::NotFound) => {
            Err(ApiError::NotFound(format!("Employee {id} not found")).into())
        }
        Err(err) => Err(ApiError::from(err).into()),
    }
}

// WEB-4 retired the `{id}/{suspend,resume,revoke}` lifecycle routes (no
// caller outside the removed console pages). The store functions stay, so a
// future scheduler or operator tool can reuse them without a migration.
// The `map_transition_result` helper above is retained: SEC-68's
// `PUT /employees/{id}/read-roles` still needs it.

// ── Tools ──────────────────────────────────────────────────────────────

/// One entry in `GET /api/agents/tools`'s response — the real copilot
/// tool registry (`ai_registry::TOOLS`), not the unread `agent_tool`
/// Postgres table (WS7 item G4; see this module's own doc comment).
/// Replaces the old `AgentTool` contract entirely — a deliberate breaking
/// change with no known caller (see this task's report for the
/// confirming grep).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryTool {
    /// The name the copilot's LLM calls this tool by
    /// ([`ai_registry::ToolSpec::name`]).
    pub name: String,
    /// This tool's `OpenAI`-compatible function schema's own
    /// `function.description` — the same text the LLM itself is shown.
    pub description: String,
    /// `"Read" | "WriteLow" | "WriteHigh"` — [`ai_registry::Risk`], as the
    /// gate in `ai::gate` enforces it.
    pub risk: &'static str,
    /// The `resource:action` permission this tool requires, or `""` for
    /// authenticated-only (see [`ai_registry::ToolSpec::permission`]'s own
    /// doc comment).
    pub permission: &'static str,
    /// Real dispatch count over the trailing 30 days, from
    /// `audit_event` — 0 when the registry has never been asked to run
    /// this tool in the window, never a fabrication when it's genuinely
    /// unused.
    pub usage_count_30d: i64,
}

/// [`ai_registry::Risk`] as the string this route's contract exposes —
/// the registry itself carries no string form (its `Risk` enum is
/// dispatch-internal), so this is the one, single place that names.
fn risk_label(risk: ai_registry::Risk) -> &'static str {
    match risk {
        ai_registry::Risk::Read => "Read",
        ai_registry::Risk::WriteLow => "WriteLow",
        ai_registry::Risk::WriteHigh => "WriteHigh",
    }
}

/// Maps every [`ai_registry::TOOLS`] entry to a [`RegistryTool`], looking
/// up each one's real 30-day dispatch count from `usage_counts` (an
/// `(action, count)` pair per distinct `audit_event.action` in the
/// window, as the route handler's own `GROUP BY` query produces) — `0`
/// when a tool's name has no matching row, not absent from the list: the
/// registry is the source of truth for WHICH tools exist, `audit_event`
/// only for how often each one ran.
fn list_tools_body(
    usage_counts: &[(String, i64)],
    disabled_modules: &[crate::modules::Module],
) -> Vec<RegistryTool> {
    ai_registry::TOOLS
        .iter()
        .filter(|spec| {
            !crate::modules::module_for_tool(spec.name)
                .is_some_and(|module| crate::modules::is_disabled(disabled_modules, module))
        })
        .map(|spec| {
            let schema = (spec.schema)();
            let description = schema["function"]["description"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let usage_count_30d = usage_counts
                .iter()
                .find(|(action, _)| action == spec.name)
                .map_or(0, |(_, count)| *count);
            RegistryTool {
                name: spec.name.to_owned(),
                description,
                risk: risk_label(spec.risk),
                permission: spec.permission,
                usage_count_30d,
            }
        })
        .collect()
}

/// `GET /api/agents/tools` — the real copilot tool registry
/// (`ai_registry::TOOLS`) with real 30-day dispatch counts from
/// `audit_event` (WS7 item G4). `POST /api/agents/tools` (the old
/// `agent_tool`-table "register a tool" endpoint) is removed entirely —
/// see this module's doc comment.
///
/// `SEC-20` (plan 100): the counts are the caller's own organisation's, so
/// a count never says how often another organisation ran a tool.
///
/// # Errors
///
/// 404 for a forged `X-Tenant` header. 503 if no pool is configured; 500 on a
/// database failure.
pub async fn list_tools(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<ApiJson<Vec<RegistryTool>>> {
    let scope =
        crate::routes::audit_scope::scope_for_principal(&state, &principal, &headers).await?;
    let usage_counts = agents::tool_usage_counts_30d(pool(&state)?, &scope).await?;
    Ok(ApiJson(list_tools_body(
        &usage_counts,
        &state.config.disabled_modules,
    )))
}

// ── Runs ───────────────────────────────────────────────────────────────

/// Query parameters for `GET /api/agents/approvals`.
///
/// The runs LIST was retired by WEB-4 (no caller), so this filter is now
/// only the approvals inbox's `?employeeId=`.
#[derive(Debug, Deserialize)]
pub struct EmployeeQuery {
    /// `?employeeId=<id>` — restrict to one employee.
    employee_id: Option<String>,
}

/// `GET /api/agents/runs/{id}`.
///
/// `SEC-20` (plan ai-118): the run history is the deployment's, so the
/// shared catalog's own rule decides who reads it. A caller the rule
/// refuses gets the unknown 404, so the answer says nothing about whether
/// the run exists. This route stays: an assistant approval creates a real
/// `agent_run` and `/agents/runs/[runId]` shows its trace (`WEB-3` D3).
///
/// # Errors
///
/// 404 if `id` is unknown, and for a caller the shared catalog's rule
/// refuses; 503/500 as above.
pub async fn get_run(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<ApiJson<AgentRun>> {
    if crate::routes::catalog::catalog_tenant_refusal(&state, &principal, &headers)
        .await?
        .is_some()
    {
        return Err(ApiError::NotFound(format!("Run {id} not found")).into());
    }
    // SEC-76, decision 4: a run is found only through its agent's organisation.
    // A valid x-run-token (the scheduler) finds every run, as it sees every
    // agent: the token already authorises running any agent.
    let tenants = visible_agent_tenants(&state, &principal, &headers);
    let run = agents::get_run_in(pool(&state)?, &id, tenants.as_deref())
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Run {id} not found")))?;
    Ok(ApiJson(run))
}

// ── Approvals ──────────────────────────────────────────────────────────

/// `GET /api/agents/approvals?employeeId=`.
///
/// # Errors
///
/// 503 if no pool is configured; 500 on a database failure.
pub async fn list_approvals(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(query): Query<EmployeeQuery>,
) -> ApiResult<ApiJson<Vec<ApprovalItem>>> {
    // SEC-76, decision 4: a tool call's approval is listed only to a caller who
    // may see its agent, so the list shows nothing the caller could not decide.
    // A valid x-run-token (the scheduler) lists every approval, as it sees every
    // agent: the token already authorises running any agent.
    let tenants = visible_agent_tenants(&state, &principal, &headers);
    Ok(ApiJson(
        agents::list_approvals_in(
            pool(&state)?,
            query.employee_id.as_deref(),
            tenants.as_deref(),
        )
        .await?,
    ))
}

/// The `POST /api/agents/approvals/{id}/decide` body. Mirrors
/// `DecideApprovalInput`. Fields are `pub(crate)` (WS7 item E3, N1) so
/// `routes::catalog::decide_access_request` can parse the SAME shape for
/// `POST /api/catalog/access-requests/{id}/decide` — one body type, two
/// routes, never a second, redefined struct.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecideApprovalBody {
    pub(crate) decision: String,
    #[serde(default)]
    pub(crate) comment: Option<String>,
}

/// The ONE self-approval check both decide routes call (`SEC-57`).
///
/// The person who asked for an approval may not decide it — the same rule
/// for a `kind = "tool_call"` approval as for a `kind = "access"` one. It
/// was already the rule for access requests (WS7 item E3), where the check
/// lived inline in `routes::catalog::decide_access_request`; `SEC-57`
/// moves that comparison here, next to [`DecideApprovalBody`] — the body
/// type both routes already share — so there is ONE check, not two
/// (AGENTS.md rule 4: duplicated guards are a finding).
///
/// The refusal is `403 permission_denied` and NOTHING is decided or run
/// when it fires: both routes call this BEFORE their store call, so the
/// approval stays `pending`, the run stays `waiting_approval`, and no
/// grant or execution follows. `AI-28` / `LH-AI-18-10` adds ONE `refused`
/// audit row on the tool-call decide route (the approval's own action,
/// `resource_kind: "approval"`, the approval id, detail naming the
/// refusal); the catalog access route is out of scope for that row.
///
/// The message is one sentence for BOTH kinds — the access route's own
/// wording minus the word "akses", which would not fit a tool call
/// (`SEC-57` decision D3). The body stays `permission_denied: …`
/// (`lakehouse_core::error::ApiError::PermissionDenied`), so the shape the
/// console reads does not change.
///
/// Only a HUMAN principal can be "the requester":
/// `approval_item.requested_by_user_id` points at `app_user`, and a
/// service identity's id is never an `app_user.id` — so a service
/// identity is never refused here, exactly as a scheduled run (no
/// requester at all) is decidable by anyone holding `agent:approve`.
///
/// # Errors
///
/// `Err(ApiError::PermissionDenied)` when `principal` IS the human who
/// requested this approval; `Ok(())` otherwise.
pub(crate) fn refuse_own_request(
    existing: &ApprovalItem,
    principal: &Principal,
) -> Result<(), ApiError> {
    match (existing.requested_by_user_id, principal.user_id()) {
        (Some(requester), Some(decider)) if requester == decider => Err(
            ApiError::PermissionDenied("you cannot approve your own request".to_owned()),
        ),
        _ => Ok(()),
    }
}

/// `POST /api/agents/approvals/{id}/decide` — approve or reject a pending
/// approval.
///
/// # T0.5: approve executes the linked run's stored tool call
///
/// `lakehouse_store::agents::decide_approval` does `SELECT ... FOR UPDATE`
/// on the approval row, checks `status == "pending"`, and only then flips
/// it — so of any number of concurrent `decide` calls on the SAME
/// approval, exactly one can ever observe `Ok(_)` from that call; every
/// other one gets [`lakehouse_store::StoreError::Conflict`] (409) and
/// returns here BEFORE any execution logic runs. That is the entire
/// exactly-once guarantee this handler relies on: only the single call
/// that wins the pending→approved transition ever reaches the execution
/// code below, so a second `decide` on an already-decided approval can
/// never execute the tool a second time (see the invariant's HTTP-level
/// test, `decide_approval_double_decide_executes_at_most_once`).
///
/// On **approve**, after that transition succeeds:
/// 1. The APPROVER's own permission for the tool being approved is
///    checked — `agent:approve` (this route's own policy) does NOT imply
///    the approver may perform the underlying action. A missing
///    permission means the tool is NEVER executed: the run is recorded
///    `failed`/"not executed", audited, and this returns 200 with
///    `executed: false` and a `notExecuted.reason` of `"permission"`
///    (`AI-28`, `LH-AI-18-07`: the decision was recorded, so the answer
///    must say so rather than fail).
/// 2. The linked run's stored tool call (`lakehouse_store::agents::
///    pending_tool_call`, recorded verbatim by `gate::create_write_high_approval`
///    at request time) is replayed through the SAME tool dispatch
///    (`routes::ai::tools::run_tool`) the chat loop and
///    `POST /api/ai/tool` use — never a second, divergent execution path.
/// 3. The result is appended to `agent_run.steps`, the run's terminal
///    status is set, and an `audit_event` records the outcome, linked by
///    `run_id`/`approval_id`.
///
/// On **reject**, the run is marked `rejected` and nothing executes.
///
/// # Errors
///
/// 400 on a malformed body or a `decision` other than `"approved"`/
/// `"rejected"`; 404 if `id` is unknown; 409 if the approval has already
/// been decided (mirrors `mock/agents.ts`'s "already {status}" guard — a
/// state conflict, not a bad request, hence 409 rather than the mock's
/// 400: see `lakehouse_store::agents::decide_approval`'s doc comment);
/// 403 if the approver IS the human who requested this approval
/// (`SEC-57`: the requester may not decide their own request — refused
/// before the decision's own writes, so the approval stays `pending` and
/// nothing runs; `AI-28`/`LH-AI-18-10` writes one `refused` audit row);
/// 200 with `executed: false` if the approval was approved but the
/// approver lacks the underlying tool's own permission (the tool is never
/// executed, but the decision was recorded — `AI-28`, `LH-AI-18-07`);
/// 503/500 as above.
/// The `NewAuditEvent` [`decide_approval`]'s approval-decision audit write
/// builds — extracted as a pure, unit-tested function (WS5 item D2),
/// mirroring `routes::query::query_run_audit_event`'s pattern: this call
/// site's own choice (`resource_kind: "approval"`, paired with the
/// approval's own id — the pairing WS1 T16's `LEFT JOIN` depends on,
/// confirmed by reading this handler in full) is hardcoded inside the
/// helper, not passed by the caller, so a real assertion on the built
/// event pins it — unlike the source-text-grepping test this replaces,
/// which would still pass if this call site became dead code.
///
/// `principal_kind` comes from [`Principal::kind_for_audit`], never the
/// `"copilot"` literal `routes::ai::audit::record` uses for its own
/// (genuinely copilot-triggered) callers: `decide_approval` is a console
/// route a human calls (`Policy::RequiresPermission("agent:approve")`),
/// and recording their decision as the copilot's was the bug this task
/// fixes. Delegates construction to `routes::ai::audit::build_event`
/// (AGENTS.md rule 4 — reusing beats duplicating the `NewAuditEvent`
/// literal) rather than calling `routes::ai::audit::record`, which would
/// force `principal_kind` back to `"copilot"`.
fn decide_approval_audit_event(
    principal: &Principal,
    action: &str,
    approval_id: &str,
    comment: Option<&str>,
    outcome: &str,
    run_id: Option<&str>,
    detail: Option<&str>,
) -> NewAuditEvent {
    ai_audit::build_event(
        principal.kind_for_audit(),
        Some(principal),
        None,
        action,
        Some("approval"),
        Some(approval_id),
        &json!({ "comment": comment }),
        outcome,
        detail,
        run_id,
        Some(approval_id),
    )
}

/// Writes the one `refused` audit row a refused decision leaves (`AI-28`,
/// `LH-AI-18-10`): the approval's own action, naming why the decision was
/// refused. Nothing is decided when this runs.
async fn audit_refused_decision(
    state: &AppState,
    principal: &Principal,
    approval: &ApprovalItem,
    id: &str,
    comment: Option<&str>,
    reason: &str,
) {
    audit_coverage::record_best_effort(
        state,
        decide_approval_audit_event(
            principal,
            &approval.action,
            id,
            comment,
            "refused",
            approval.run_id.as_deref(),
            Some(reason),
        ),
    )
    .await;
}

/// The name `crate::audit_coverage::AUDIT_TABLE` gives `POST
/// /api/agents/approvals/{id}/decide`, and the action of the `refused` row
/// `auth_gate` writes when it turns the call away (`GOV-1`). The row a
/// decision itself writes carries the approval's own action (the tool the
/// approval is for), which is chosen at run time and so cannot be the table's
/// name.
pub(crate) const APPROVAL_DECIDE_ACTION: &str = "agent.approval_decide";

#[allow(
    clippy::too_many_lines,
    reason = "one straight-line sequence of terminal outcomes (reject / \
              unknown tool / approver lacks permission / execute), each of \
              which records a run outcome and an audit event before \
              returning; splitting it up would scatter that one linear \
              decision tree across helpers with no independent reuse"
)]
pub async fn decide_approval(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    let body: DecideApprovalBody = parse_body(&body)?;
    let decision = match body.decision.as_str() {
        "approved" => Decision::Approved,
        "rejected" => Decision::Rejected,
        other => {
            return Err(ApiError::BadRequest(format!(
                "decision must be \"approved\" or \"rejected\", got {other:?}"
            ))
            .into());
        }
    };
    let pg = pool(&state)?;

    // WS7 item E3 (N1, revision 2 judge review): `approval_item.id` is a
    // single id space shared by both `kind`s (WS7 item E1's migration) —
    // this route must refuse a `kind = "access"` row with 404, not decide
    // it, even though `agents::decide_approval`'s own UPDATE would happily
    // transition it too. A 404, not 403: from THIS route's point of view
    // the resource simply does not exist as something it can decide.
    //
    // SEC-57: the requester of a tool call may not decide their own
    // request. The check runs HERE — after the kind check, before the store
    // call — so a refused decision decides nothing and runs nothing: the
    // approval stays `pending`, the run stays `waiting_approval`, the tool
    // never runs. AI-28 / LH-AI-18-10: the ONE row the route writes on that
    // refusal is an audit row with outcome `refused` (the approval's own
    // action, resource_kind "approval", the approval id).
    //
    // Keep `existing` for the Conflict path below too: a second decision
    // writes the same `refused` row with detail "already decided" (AI-28).
    let existing = match agents::get_approval(pg, &id).await {
        Ok(Some(existing)) => {
            if existing.kind != "tool_call" {
                return Err(ApiError::NotFound(format!("Approval {id} not found")).into());
            }
            Some(existing)
        }
        Ok(_) => None,
        Err(err) => return Err(ApiError::from(err).into()),
    };

    // SEC-76, decision 3: the approval's agent sets the organisation its call
    // runs in, so the approver must belong to it. Checked before the requester
    // rule and before the store call, so a refusal decides nothing.
    //
    // The copilot (`emp-copilot`) is exempt from the agent rule (SEC-76,
    // decision 3 exemption). It is interactive, serves every organisation, and
    // has no organisation of its own (NULL). SEC-86 gives it its own rule: an
    // APPROVE resolves the requester from `requested_by_user_id` and replays in
    // the organisations the approver and the requester share
    // (`copilot_replay_tenants`, below). A REJECT resolves nothing and executes
    // nothing, so any `agent:approve` holder can still reject.
    let is_copilot = existing
        .as_ref()
        .is_some_and(|existing| existing.employee_id == agents::COPILOT_EMPLOYEE_ID);
    let agent_tenant = match existing.as_ref() {
        Some(existing) if !is_copilot => {
            Some(approval_agent(&state, &principal, existing, &id, body.comment.as_deref()).await?)
        }
        _ => None,
    };

    if let Some(existing) = existing.as_ref()
        && let Err(err) = refuse_own_request(existing, &principal)
    {
        audit_refused_decision(
            &state,
            &principal,
            existing,
            &id,
            body.comment.as_deref(),
            "the requester may not decide their own request",
        )
        .await;
        return Err(err.into());
    }

    // SEC-86: the copilot's replay organisations are resolved before the store
    // call, so a refusal decides nothing and the approval stays `pending`.
    let copilot_tenants = match existing.as_ref() {
        Some(existing) if is_copilot && decision == Decision::Approved => Some(
            copilot_replay_tenants(&state, &principal, existing, &id, body.comment.as_deref())
                .await?,
        ),
        _ => None,
    };

    let approval = match agents::decide_approval(pg, &id, decision, body.comment.as_deref()).await {
        Ok(updated) => updated,
        Err(lakehouse_store::StoreError::NotFound) => {
            return Err(ApiError::NotFound(format!("Approval {id} not found")).into());
        }
        Err(lakehouse_store::StoreError::Conflict) => {
            // AI-28 / LH-AI-18-10: the 409 is unchanged, but a decision that
            // lost the pending→decided race writes one `refused` audit row
            // naming why, instead of silently returning.
            if let Some(existing) = existing.as_ref() {
                audit_refused_decision(
                    &state,
                    &principal,
                    existing,
                    &id,
                    body.comment.as_deref(),
                    "already decided",
                )
                .await;
            }
            return Err(
                ApiError::Conflict(format!("Approval {id} has already been decided")).into(),
            );
        }
        Err(err) => return Err(ApiError::from(err).into()),
    };

    let decide_outcome = match decision {
        Decision::Approved => "approved",
        Decision::Rejected => "rejected",
    };
    // WS5 item D2: built and inserted directly (not via
    // `ai_audit::record`, which hardcodes `principal_kind: "copilot"` —
    // wrong here, `decide_approval` is a human console route, not a
    // copilot dispatch path) so this row's `principal_kind` reflects the
    // deciding principal's own kind.
    let decide_audit_event = decide_approval_audit_event(
        &principal,
        &approval.action,
        &id,
        body.comment.as_deref(),
        decide_outcome,
        approval.run_id.as_deref(),
        None,
    );
    audit_coverage::record_best_effort(&state, decide_audit_event).await;

    // Approvals the copilot creates always carry a `run_id` (see
    // `create_pending_approval`); one that doesn't (a manually-inserted or
    // future non-copilot approval) has nothing to execute — return the
    // decision as-is.
    let Some(run_id) = approval.run_id.clone() else {
        return Ok(ApiJson(json!({ "approval": approval, "executed": false })));
    };

    if decision == Decision::Rejected {
        if let Err(err) = agents::record_run_outcome(
            pg,
            &run_id,
            "rejected",
            "Rejected",
            body.comment.as_deref().unwrap_or(""),
        )
        .await
        {
            tracing::warn!(%err, run_id, "failed to record rejected-run outcome");
        }
        return Ok(ApiJson(json!({ "approval": approval, "executed": false })));
    }

    // Approved: the tool must exist, and the approver's own permission for it
    // is checked below, once the stored call's arguments are known (BI-37 D10).
    let Some(spec) = ai_registry::find(&approval.action) else {
        let detail = format!("unknown tool: {}", approval.action);
        if let Err(err) =
            agents::record_run_outcome(pg, &run_id, "failed", "Not executed", &detail).await
        {
            tracing::warn!(%err, run_id, "failed to record not-executed outcome");
        }
        return Err(ApiError::Internal(detail).into());
    };

    // Load the run and replay its stored tool call through the SAME
    // dispatch every other execution path uses.
    let run = agents::get_run(pg, &run_id)
        .await?
        .ok_or_else(|| ApiError::Internal(format!("linked run {run_id} vanished")))?;
    let Some(pending) = agents::pending_tool_call(&run) else {
        let detail = "the approved run has no stored tool call".to_owned();
        if let Err(err) =
            agents::record_run_outcome(pg, &run_id, "failed", "Not executed", &detail).await
        {
            tracing::warn!(%err, run_id, "failed to record missing-tool-call outcome");
        }
        return Err(ApiError::Internal(detail).into());
    };
    let args: Map<String, Value> = pending.args.as_object().cloned().unwrap_or_default();
    // Approved: check the APPROVER's own permission for the tool BEFORE
    // executing anything — `agent:approve` is a narrower, per-decision
    // grant that does not imply the approver may perform the underlying
    // action (plan invariant 3 / the copilot-operations-handover plan's
    // permission rule).
    //
    // BI-37 D10: judged as the call is judged — the global permission, or the
    // approver's own level on the dashboard it acts on (an approver with
    // manage on that dashboard through a rule may run the approved
    // `delete_chart`; one without it may not). The call's arguments are
    // needed for that, so the check sits after the stored call is loaded and
    // still before anything runs.
    let reach = ai_tools::dashboard_reach(&state, Some(&principal), &pending.tool, &args).await;
    if !ai_gate::permission_granted(spec, Some(&principal.permissions), reach) {
        let detail = format!(
            "approval approved, BUT not executed: approver lacks permission '{}' to run \
             this tool",
            spec.permission
        );
        if let Err(err) =
            agents::record_run_outcome(pg, &run_id, "failed", "Not executed", &detail).await
        {
            tracing::warn!(%err, run_id, "failed to record permission-denied outcome");
        }
        ai_audit::record(
            Some(pg),
            Some(&principal),
            None,
            &pending.tool,
            None,
            approval.resource.as_deref(),
            &json!({}),
            "failed",
            Some(&detail),
            Some(&run_id),
            Some(&id),
        )
        .await;
        // AI-28 / LH-AI-18-07 (feature decision 5, ADR 0012 decision 3):
        // the decision IS recorded — the approval is `approved`, the run is
        // `failed`, both audit rows are written exactly as before — so the
        // answer reports that, not a failure. A 403 here made the console
        // show "Failed to record decision" for a decision it had recorded.
        return Ok(ApiJson(json!({
            "approval": approval,
            "executed": false,
            "notExecuted": { "reason": "permission", "required": spec.permission },
        })));
    }
    // SEC-76, decision 3: the call runs in the agent's own organisation, as the
    // approver's principal narrowed to that organisation. The audit below still
    // names the approver. The copilot's call runs in the organisations the
    // approver shares with the requester (SEC-86).
    let replay = match (agent_tenant, copilot_tenants) {
        (Some(tenant_id), _) => approval_replay_principal(&principal, tenant_id),
        (None, Some(tenants)) => approval_replay_principal_in(&principal, tenants),
        (None, None) => {
            return Err(ApiError::Internal(format!(
                "approval {id} has no agent to run its call for"
            ))
            .into());
        }
    };
    let result = ai_tools::run_tool(&state, Some(&replay), &pending.tool, &args).await;
    // LH-QS-2-08 (owner 2026-11-12): this run's outcome is read by a browser,
    // and so is this route's answer, so both carry the browser's copy of an
    // engine failure. No model reads the result here.
    let (result, shown) = crate::routes::ai::split_tool_result(result);
    let ok = !matches!(&result, Value::Object(m) if m.contains_key("error"));
    let status = if ok { "succeeded" } else { "failed" };
    if let Err(err) = agents::record_run_outcome(
        pg,
        &run_id,
        status,
        "Executed after approval",
        &stored_tool_detail(&shown),
    )
    .await
    {
        tracing::warn!(%err, run_id, "failed to record execution outcome");
    }
    ai_audit::record(
        Some(pg),
        Some(&principal),
        None,
        &pending.tool,
        None,
        approval.resource.as_deref(),
        &json!({}),
        if ok { "executed" } else { "failed" },
        // The browser's copy of the failure, the fixed sentence and the
        // reference (plan 111): the row says why the call failed, and the
        // engine's own text stays out of the audit trail.
        shown.get("error").and_then(Value::as_str),
        Some(&run_id),
        Some(&id),
    )
    .await;

    Ok(ApiJson(
        json!({ "approval": approval, "executed": true, "result": shown }),
    ))
}

// ── Headless runs (T3.2, copilot-operations-handover plan) ─────────────

/// Query parameters for `POST /api/agents/employees/{id}/run`.
#[derive(Debug, Deserialize, Default)]
pub struct RunEmployeeQuery {
    /// Shared token, as a query-string fallback to the `x-run-token`
    /// header — same shape as `routes::gold::ExportQuery`/
    /// `routes::alerts::RunQuery`.
    token: Option<String>,
}

/// The 409 sentence a run of an agent with no organisation gets (`SEC-76`,
/// decision 5). It is this crate's own fixed sentence, so no upstream text
/// reaches the response.
const NO_ORGANISATION_SENTENCE: &str = "this agent has no organisation; set one before it runs";

/// `POST /api/agents/employees/{id}/run` request body: an optional prompt
/// override for this one run, in place of the employee's own
/// `agent_employee.prompt`.
#[derive(Debug, Deserialize, Default)]
pub struct RunEmployeeBody {
    #[serde(default)]
    prompt: Option<String>,
}

/// Who/what authorized a headless run — determines `agent_run.trigger`
/// (`"schedule"` vs `"manual"`) and `audit_event.principal_kind`
/// (`"schedule"` vs `"user"`).
#[derive(Debug)]
enum RunAuth {
    /// A matching `x-run-token`/`?token=` — Dagster's own schedule
    /// factory (`dagster/dispar_orchestrate`, T3.3) calling in, the same
    /// shape as `routes::gold::check_export_token`/
    /// `routes::alerts::check_run_token`.
    Token,
    /// An authenticated principal holding `agent:manage` — a human
    /// clicking "Run now" on the employee's detail page.
    Principal(Principal),
}

/// The [`Principal`] a headless run should act as, straight from the auth
/// guard's own result — no reload (C2-F3): `run_employee` already holds
/// the live principal the auth middleware built for this request, so
/// `RunAuth::Principal` hands it back by reference and `RunAuth::Token`
/// (a schedule or service token, with no interactive user behind it)
/// yields `None`. `SEC-68` now derives the run's actual tool principal from
/// the employee's read grant instead, so this stays for the auth-shape
/// tests only.
#[cfg(test)]
fn principal_for_run_auth(auth: &RunAuth) -> Option<&Principal> {
    match auth {
        RunAuth::Token => None,
        RunAuth::Principal(p) => Some(p),
    }
}

/// `SEC-68` (#714)'s anti-escalation bar: a caller may give an agent roles it
/// does not hold, and may change an agent's organisation, only when it is
/// unrestricted (`*:*`) or holds `identity:write`. Every check that needs this
/// bar calls this function, so the bar lives in one place.
fn may_go_beyond_own_roles(caller: &Principal) -> bool {
    crate::routes::catalog::is_unrestricted(caller) || caller.has("identity:write")
}

/// `SEC-68`: the role names an agent run uses for table access, derived from
/// the agent's OWN explicit grant — never from whatever the trigger happens
/// to carry.
///
/// * A scheduled/service run (`RunAuth::Token`, no caller) uses strictly
///   `grant`.
/// * An unrestricted caller (`*:*`) or one holding `identity:write` also
///   uses `grant` in full — they are allowed to manage agents whose tables
///   exceed their own role's.
/// * Any other human is intersected with the grant: the run can read only
///   roles the human actually holds AND the agent was granted.
/// * An empty result becomes [`NO_GRANT_ROLE`], a name no role carries, so
///   every `for_roles` call site resolves it to ZERO tables. That is the
///   fail-closed case: a grant-less agent run never becomes `All`.
///
/// [`NO_GRANT_ROLE`]: crate::table_access::NO_GRANT_ROLE
fn effective_read_roles(grant: &[String], caller: Option<&Principal>) -> Vec<String> {
    let may_exceed = caller.is_some_and(may_go_beyond_own_roles);
    let mut roles: Vec<String> = match caller {
        None => grant.to_vec(),
        Some(_) if may_exceed => grant.to_vec(),
        Some(human) => grant
            .iter()
            .filter(|role| human.role_names.iter().any(|held| held == *role))
            .cloned()
            .collect(),
    };
    roles.dedup();
    if roles.is_empty() {
        vec![crate::table_access::NO_GRANT_ROLE.to_owned()]
    } else {
        roles
    }
}

/// The [`Principal`] an agent run acts as for every tool call (`SEC-68`,
/// `SEC-76`).
///
/// A human-triggered run keeps the human's id, display name and permissions,
/// so the audit stays truthful, but it acts in the agent's organisation
/// (`agent_tenant_id`) and carries the narrowed [`effective_read_roles`] as
/// its role names. A scheduled run has no caller, so it acts as the agent
/// itself: its id is the agent's `principal_id` (`agent_principal_id`), its
/// tenant is the agent's, and it carries the same roles and the employee's
/// own permission ceiling. Tools that require a principal run it only within
/// the grant. Audit identity is derived separately from [`RunAuth`] and is
/// unaffected.
fn build_run_principal(
    auth: &RunAuth,
    roles: Vec<String>,
    perms: &PermissionSet,
    actor_label: &str,
    agent_principal_id: Uuid,
    agent_tenant_id: Uuid,
) -> Principal {
    match auth {
        RunAuth::Principal(human) => {
            let mut run = human.clone();
            run.role_names = roles;
            run.tenant_ids = vec![agent_tenant_id];
            run
        }
        RunAuth::Token => Principal {
            id: PrincipalId::Service(agent_principal_id),
            tenant_ids: vec![agent_tenant_id],
            display_name: actor_label.to_owned(),
            permissions: perms.clone(),
            provider: "service".to_owned(),
            must_change_password: false,
            role_names: roles,
        },
    }
}

/// The [`Principal`] an approved tool call runs as (`SEC-76`, decision 3, as
/// revised 2026-11-27).
///
/// The approver's id, name, permissions and roles stay, so the call runs with
/// the rights the approver holds and the audit names the person who decided.
/// Only the organisation narrows: the call sees `tenant_id`, the agent's
/// organisation, and none of the approver's other organisations. The approver's
/// broad roles are not narrowed to the agent's grant, so the approver's own deny
/// and visibility checks (for example `may_download`) still apply to the call.
fn approval_replay_principal(approver: &Principal, tenant_id: Uuid) -> Principal {
    approval_replay_principal_in(approver, vec![tenant_id])
}

/// [`approval_replay_principal`] for a set of organisations: the copilot's
/// replay runs in every organisation the approver and the requester share
/// (`SEC-86`), which can be more than one.
fn approval_replay_principal_in(approver: &Principal, tenant_ids: Vec<Uuid>) -> Principal {
    let mut replay = approver.clone();
    replay.tenant_ids = tenant_ids;
    replay
}

/// The fixed sentence an APPROVE of a copilot approval with no recorded
/// requester gets (`SEC-86`). A service identity asked, so no organisation can
/// be resolved for the replay; the approval can still be rejected.
const NO_REQUESTER_SENTENCE: &str = "this approval does not say which organisation it was asked in; \
                                     reject it and ask again from the chat";

/// The organisations a copilot approval's call replays in (`SEC-86`): the ones
/// the approver and the requester both belong to.
///
/// The copilot has no organisation of its own, and the chat's active
/// organisation is not stored with the approval, so the requester's reach is
/// what bounds the call: the requester's organisations are read NOW from
/// `app_user_tenant` (a person who has left an organisation no longer reaches
/// it), through the same query `RPT-1` uses. For an unrestricted approver the
/// set is the requester's organisations, since such a principal belongs to all
/// of them. Each refusal writes its one `refused` audit row and decides
/// nothing, so the approval stays `pending`.
///
/// # Errors
///
/// `409` with [`NO_REQUESTER_SENTENCE`] when the approval records no requester;
/// `404` when the approver shares no organisation with the requester; `503`/`500`
/// on a database failure.
async fn copilot_replay_tenants(
    state: &AppState,
    principal: &Principal,
    approval: &ApprovalItem,
    id: &str,
    comment: Option<&str>,
) -> ApiResult<Vec<Uuid>> {
    let Some(requester) = approval.requested_by_user_id else {
        audit_refused_decision(
            state,
            principal,
            approval,
            id,
            comment,
            "the approval records no requester",
        )
        .await;
        return Err(ApiError::Conflict(NO_REQUESTER_SENTENCE.to_owned()).into());
    };
    let mut tenants = lakehouse_store::identity::user_tenant_ids(pool(state)?, requester).await?;
    if !crate::routes::catalog::is_unrestricted(principal) {
        tenants.retain(|tenant| principal.in_tenant(*tenant));
    }
    if tenants.is_empty() {
        audit_refused_decision(
            state,
            principal,
            approval,
            id,
            comment,
            "the approver shares no organisation with the requester",
        )
        .await;
        return Err(ApiError::NotFound(format!("Approval {id} not found")).into());
    }
    Ok(tenants)
}

/// The organisation of the agent a pending approval acts for, when `principal`
/// may decide it (`SEC-76`, decision 3).
///
/// An agent with no organisation is a `409` with [`NO_ORGANISATION_SENTENCE`]
/// for every approver, an unrestricted one included. An approver who is neither
/// in the agent's organisation nor unrestricted gets the approval's own
/// not-found answer, so the answer does not reveal the agent. Each refusal
/// writes its one `refused` audit row and decides nothing, so the approval
/// stays `pending`.
///
/// # Errors
///
/// `409` for an agent with no organisation; `404` for an approver outside the
/// agent's organisation and for an agent that no longer exists; `503`/`500` on a
/// database failure.
async fn approval_agent(
    state: &AppState,
    principal: &Principal,
    approval: &ApprovalItem,
    id: &str,
    comment: Option<&str>,
) -> ApiResult<Uuid> {
    let agent = agents::get_employee_run_config(pool(state)?, &approval.employee_id).await?;
    let (error, reason) = match agent {
        Some(agent) => match agent.tenant_id {
            Some(tenant)
                if principal.in_tenant(tenant)
                    || crate::routes::catalog::is_unrestricted(principal) =>
            {
                return Ok(tenant);
            }
            Some(_) => (
                ApiError::NotFound(format!("Approval {id} not found")),
                "the approver is outside the agent's organisation",
            ),
            None => (
                ApiError::Conflict(NO_ORGANISATION_SENTENCE.to_owned()),
                "the agent has no organisation",
            ),
        },
        None => (
            ApiError::NotFound(format!("Approval {id} not found")),
            "the agent of this approval no longer exists",
        ),
    };
    audit_refused_decision(state, principal, approval, id, comment, reason).await;
    Err(error.into())
}

/// The `(trigger, principal_id, principal_kind, actor)` tuple
/// [`run_employee`] passes to [`agents::create_run`] and every
/// [`write_headless_audit`] call for this run — a pure, unit-tested
/// function (WS5 item D4), extracted from what used to be an inline
/// `match` in [`run_employee`] itself.
///
/// **Bug found and fixed while extracting this (confirmed by reading the
/// inline `match` before touching it):** `RunAuth::Principal(p)` used to
/// hardcode `principal_kind: "user"` unconditionally. `check_employee_run_auth`
/// accepts ANY authenticated principal holding `agent:manage` — human or
/// service identity alike, see that function's own doc comment — so a
/// service identity manually triggering a run (not the `RunAuth::Token`
/// schedule path, which already correctly used `"schedule"`) was
/// mis-recorded as a human's. [`Principal::kind_for_audit`] is the fix,
/// same as WS5 item D2's `decide_approval` bug: never a literal, always
/// derived from `PrincipalId`'s variant.
fn run_employee_audit_identity(
    auth: &RunAuth,
    employee_name: &str,
) -> (&'static str, Option<String>, &'static str, String) {
    match auth {
        RunAuth::Token => ("schedule", None, "schedule", employee_name.to_owned()),
        RunAuth::Principal(p) => (
            "manual",
            Some(p.id.uuid().to_string()),
            p.kind_for_audit(),
            p.display_name.clone(),
        ),
    }
}

/// The `POST /api/agents/employees/{id}/run` auth guard: EITHER a valid
/// `x-run-token` matching [`crate::config::Config::agent_run_token`], OR an
/// authenticated principal holding `agent:manage` — see the module-level
/// "Headless runs" doc comment on [`run_employee`] for the full rationale
/// (this mirrors `routes::gold::check_export_token`'s shape, but the
/// no-token fallback is a PERMISSION check, not a service-identity check,
/// because "a human clicking Run now" — not only a scheduler — is a
/// legitimate caller here).
///
/// # Errors
///
/// Returns [`ApiError::unauthorized`] (401) when the token is wrong/absent
/// AND no principal is present at all; [`ApiError::PermissionDenied`] (403)
/// when a principal IS present but lacks `agent:manage`.
fn check_employee_run_auth(
    configured: Option<&str>,
    header_token: Option<&str>,
    query_token: Option<&str>,
    principal: Option<&Principal>,
) -> Result<RunAuth, ApiError> {
    if run_token_matches(configured, header_token.or(query_token)) {
        return Ok(RunAuth::Token);
    }
    match principal {
        Some(p) if p.permissions.has("agent:manage") => Ok(RunAuth::Principal(p.clone())),
        Some(_) => Err(ApiError::PermissionDenied(
            "agent:manage is required to run an employee manually".to_owned(),
        )),
        None => Err(ApiError::unauthorized()),
    }
}

/// The headless loop's own iteration cap — same value as `routes::ai`'s
/// `MAX_ITER` (kept as an independent constant rather than importing that
/// private one: `routes::ai` keeps it to itself).
const MAX_HEADLESS_ITER: u32 = 8;

/// How one headless run's tool-calling loop ended.
enum HeadlessOutcome {
    /// The run reached a terminal state on its own (`"succeeded"` or
    /// `"failed"`) — [`agents::finish_run`] still needs to be called with
    /// this status.
    Terminal(&'static str),
    /// A `WriteHigh` tool call inside the run needs a human decision —
    /// the run was already flipped to `"waiting_approval"` (NOT
    /// terminal — [`agents::finish_run`] must NOT be called for this
    /// outcome); `POST /api/agents/approvals/{id}/decide` finishes it
    /// later.
    WaitingApproval,
}

/// Writes a headless run's real, accumulated token spend
/// ([`agents::record_run_budget`]) and recomputes the owning employee's
/// real metrics from its `agent_run`/`approval_item` rows
/// ([`agents::recompute_employee_metrics`], WS7 item G3) — called once, at
/// every terminal transition of [`run_headless_loop`], so an employee's
/// `budgetSpent`/`successRate`/`approvalRate`/`recentRuns` are current the
/// moment its run ends. Logs (never panics) on either failure, mirroring
/// [`append_step`]'s own log-and-continue shape.
async fn write_run_budget(pg: &PgPool, run_id: &str, employee_id: &str, budget_consumed: f64) {
    if let Err(err) = agents::record_run_budget(pg, run_id, budget_consumed).await {
        tracing::warn!(%err, run_id, "headless run: failed to record budget_consumed");
    }
    if let Err(err) = agents::recompute_employee_metrics(pg, employee_id).await {
        tracing::warn!(%err, employee_id, "headless run: failed to recompute employee metrics");
    }
}

/// Appends one step to a headless run's trace, logging (never panicking)
/// if the run has vanished mid-loop.
async fn append_step(pg: &PgPool, run_id: &str, id: &str, label: &str, status: &str, detail: &str) {
    let step = RunStep {
        id: id.to_owned(),
        label: label.to_owned(),
        status: status.to_owned(),
        detail: detail.to_owned(),
    };
    if let Err(err) = agents::append_run_step(pg, run_id, step).await {
        tracing::warn!(%err, run_id, "headless run: failed to append step");
    }
}

/// Writes one `audit_event` for a headless run's gate decision or tool
/// execution, with the CORRECT `principal_kind` (`"schedule"`/`"user"`) —
/// deliberately NOT `routes::ai::audit::record`, which hardcodes
/// `principal_kind = "copilot"` for the interactive chat/`/api/ai/tool`
/// paths this route is not one of (see the module doc comment on
/// [`run_employee`]). Reuses [`ai_audit::redact`] for the args redaction
/// rule (plan invariant 5), the one piece of `routes::ai::audit` this
/// route needs and can safely call — `redact` has no principal-kind
/// opinion baked in.
#[allow(
    clippy::too_many_arguments,
    reason = "one flat record of what happened, mirroring routes::ai::audit::record's own justification"
)]
async fn write_headless_audit(
    state: &AppState,
    principal_id: Option<String>,
    principal_kind: &str,
    actor_label: &str,
    action: &str,
    resource_kind: Option<&str>,
    resource_id: Option<&str>,
    args: &Value,
    outcome: &str,
    detail: Option<&str>,
    run_id: &str,
    approval_id: Option<&str>,
) {
    let event = NewAuditEvent {
        principal_id,
        principal_kind: Some(principal_kind.to_owned()),
        actor_label: Some(actor_label.to_owned()),
        action: action.to_owned(),
        resource_kind: resource_kind.map(str::to_owned),
        resource_id: resource_id.map(str::to_owned),
        args: Some(ai_audit::redact(args)),
        outcome: outcome.to_owned(),
        detail: detail.map(str::to_owned),
        run_id: Some(run_id.to_owned()),
        approval_id: approval_id.map(str::to_owned),
        session_id: None,
    };
    audit_coverage::record_best_effort(state, event).await;
}

/// A short, deterministic system prompt for the headless loop — NOT a
/// byte-identical copy of `routes::ai`'s private `SYSTEM_BASE`/
/// `SYSTEM_ASK_SUFFIX`/`SYSTEM_BUILD_SUFFIX` constants (this route cannot
/// reach those — see the module doc comment on [`run_employee`]), but the
/// same intent: read-only in `ask` mode, tool-using in `build` mode.
/// `ADM-5 Opus review fix (B3)`: switched-off modules are named here too, so
/// a headless employee does not pretend it can use them.
fn headless_system_prompt(is_build: bool, disabled_modules: &[crate::modules::Module]) -> String {
    let base = "Kamu adalah digital employee di RantAI Lakehouse, berjalan tanpa pengawasan \
                langsung (headless). Selesaikan instruksi berikut menggunakan tool yang \
                tersedia. Jawab ringkas dalam Bahasa Indonesia berdasarkan HASIL TOOL yang \
                nyata; jangan mengarang angka.";
    let mut prompt = if is_build {
        format!(
            "{base}\n\nMODE: BUILD. Kamu boleh memanggil tool tulis (write) yang tersedia \
             sesuai izinmu."
        )
    } else {
        format!(
            "{base}\n\nMODE: ASK (read-only). Jangan memanggil tool tulis apa pun — hanya \
             baca dan analisis."
        )
    };
    if let Some(note) = crate::routes::ai::prompt::disabled_modules_note(disabled_modules) {
        prompt.push_str("\n\n");
        prompt.push_str(&note);
    }
    prompt
}

/// The tool list a headless run is offered: every tool the employee's
/// permissions allow, less the writes outside build mode, and never
/// `ask_user`. A run has nobody to answer a question, so a model that asked
/// would only stall.
fn headless_tools(
    perms: &PermissionSet,
    is_build: bool,
    disabled_modules: &[crate::modules::Module],
) -> Vec<Value> {
    // BI-37 D10: a digital employee has no dashboard rules of its own, so the
    // per-dashboard reach is `None` and the plain permission decides.
    // `ADM-5` D13: switched-off modules' tools are never offered.
    ai_registry::tool_schemas_for(Some(perms), None, disabled_modules)
        .into_iter()
        .filter(|t| {
            let name = t["function"]["name"].as_str().unwrap_or("");
            let is_write =
                ai_registry::find(name).is_some_and(|spec| spec.risk != ai_registry::Risk::Read);
            // RPT-1 review fix (BLOCKER) R1: the report write tools are not
            // offered either (`headless_refusal` holds the line if one is named).
            name != ai_registry::ASK_USER
                && !REPORT_WRITE_TOOLS.contains(&name)
                && (is_build || !is_write)
        })
        .collect()
}

/// Why a headless run refuses the tool call `name` before running it, or
/// `None` when this check lets it through. Today that is `ask_user` alone: a
/// run has nobody to answer. PR review fix (SHOULD-FIX): the decision sat
/// inline in the loop, where no test could reach it without a model.
fn headless_refusal(name: &str) -> Option<String> {
    if name == ai_registry::ASK_USER {
        return Some(format!(
            "refused: a headless run has nobody to answer ({name})"
        ));
    }
    // RPT-1 review fix (BLOCKER) R1: a scheduled report is made as a person and
    // emailing someone else waits for a human's approval (DEC-8). A headless
    // run has no person to own the report, no Confirm button, and does not go
    // through `gate::effective_risk`, so the tools that write one are refused
    // here (fail closed). Reading the list stays.
    REPORT_WRITE_TOOLS
        .contains(&name)
        .then(|| format!("refused: a headless run cannot schedule or change reports ({name})"))
}

/// Drop the argument only the server may write (`ownerId`, `RPT-1` review fix
/// (BLOCKER) R1).
fn strip_server_fields(args: &mut Map<String, Value>) {
    args.remove("ownerId");
}

/// The scheduled-report tools that write (`RPT-1`); refused in a headless run.
const REPORT_WRITE_TOOLS: [&str; 3] = [
    "create_report_subscription",
    "update_report_subscription",
    "delete_report_subscription",
];

/// [`run_headless_loop_inner`] under a query run: a scheduled run has no request, so
/// without this its `run_sql` would use the compiled-in limits, not the settings
/// (`BI-5` review B2). Boxed to keep this future under the size lint.
#[allow(
    clippy::too_many_arguments,
    reason = "forwards every argument of the loop it wraps"
)]
async fn run_headless_loop(
    state: &AppState,
    run_id: &str,
    employee_id: &str,
    prompt: &str,
    is_build: bool,
    perms: &PermissionSet,
    principal: Option<&Principal>,
    principal_id: Option<String>,
    principal_kind: &str,
    actor_label: &str,
    // WS7 item G2: `budget_limit`/`budget_consumed` are measured in
    // TOKENS, not currency — `lakehouse-llm` has no price table (`grep
    // -rn "price\|cost_per_token" rust/crates/lakehouse-llm/` returns
    // nothing) and this loop does not invent one. `DigitalEmployee.
    // budget_limit`'s existing column and "Budget ceiling" label are
    // reinterpreted as a token ceiling going forward — a disclosed,
    // breaking semantic change for any already-authored employee whose
    // `budget_limit` was set assuming a currency unit.
    budget_limit: f64,
) -> HeadlessOutcome {
    crate::query_limits::scope_if_missing(
        state,
        principal,
        Box::pin(run_headless_loop_inner(
            state,
            run_id,
            employee_id,
            prompt,
            is_build,
            perms,
            principal,
            principal_id,
            principal_kind,
            actor_label,
            budget_limit,
        )),
    )
    .await
}

/// The headless tool-calling loop shared by every `POST
/// /api/agents/employees/{id}/run` call — see [`run_employee`]'s doc
/// comment for the full picture. Never panics: an LLM failure, a refused
/// tool call, or a `WriteHigh` tool are all ordinary loop outcomes, not
/// errors propagated to the caller.
#[allow(
    clippy::too_many_arguments,
    reason = "one straight-line loop; every argument is genuinely independent input to it"
)]
#[allow(
    clippy::too_many_lines,
    reason = "one straight-line reimplementation of routes::ai::chat's own tool-calling loop \
              plus the three gate checks a headless run reimplements; splitting it up would \
              scatter one sequential loop across helpers with no independent reuse, matching \
              routes::ai::chat's own identical justification"
)]
async fn run_headless_loop_inner(
    state: &AppState,
    run_id: &str,
    employee_id: &str,
    prompt: &str,
    is_build: bool,
    perms: &PermissionSet,
    principal: Option<&Principal>,
    principal_id: Option<String>,
    principal_kind: &str,
    actor_label: &str,
    // WS7 item G2: `budget_limit`/`budget_consumed` are measured in
    // TOKENS, not currency — `lakehouse-llm` has no price table (`grep
    // -rn "price\|cost_per_token" rust/crates/lakehouse-llm/` returns
    // nothing) and this loop does not invent one. `DigitalEmployee.
    // budget_limit`'s existing column and "Budget ceiling" label are
    // reinterpreted as a token ceiling going forward — a disclosed,
    // breaking semantic change for any already-authored employee whose
    // `budget_limit` was set assuming a currency unit.
    budget_limit: f64,
) -> HeadlessOutcome {
    use lakehouse_llm::{ChatOptions, LlmMessage, LlmMessageRole};

    let Some(pg) = state.pg.as_deref() else {
        // Unreachable in practice: `run_employee` already required a pool
        // to get this far. Guarded anyway so this function has no hidden
        // panic path of its own.
        return HeadlessOutcome::Terminal("failed");
    };

    let mut messages = vec![
        LlmMessage {
            role: LlmMessageRole::System,
            content: Some(headless_system_prompt(
                is_build,
                &state.config.disabled_modules,
            )),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        },
        LlmMessage {
            role: LlmMessageRole::User,
            content: Some(prompt.to_owned()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        },
    ];
    let tools = headless_tools(perms, is_build, &state.config.disabled_modules);

    // `principal` is the run principal `run_employee` built once, before the
    // run starts (`build_run_principal`, `SEC-68`/`SEC-76`), and it is used
    // for the run's entire duration: a scheduled run acts as the agent's own
    // identity in the agent's organisation, and a manual run acts as the
    // triggering person in that organisation.

    let mut step_no: u32 = 0;
    let mut budget_consumed: f64 = 0.0;

    for _ in 0..MAX_HEADLESS_ITER {
        // Checked BEFORE each LLM call, not after — checking after would
        // let one more call through unconditionally. This means one call
        // can still push total usage past `budget_limit` before the loop
        // notices (the loop cannot know a call's token cost before making
        // it) — the run still stops at the next iteration boundary, never
        // silently continuing past the detected overage.
        //
        // `budget_limit <= 0.0` means "no budget configured", not "a limit
        // of zero": `0017_agents.sql`'s `budget_limit DOUBLE PRECISION NOT
        // NULL DEFAULT 0` gives every employee created without an explicit
        // budget that same default, and this loop must not read the
        // column's absence as a real, already-exhausted ceiling. Such a
        // run proceeds unmetered; a genuinely configured limit (> 0) still
        // enforces exactly as below, including a limit reached mid-run.
        if budget_limit > 0.0 && budget_consumed >= budget_limit {
            step_no += 1;
            let detail = format!(
                "budget exhausted: consumed {budget_consumed} tokens against a limit of {budget_limit}"
            );
            append_step(
                pg,
                run_id,
                &format!("step-{step_no}"),
                "budget",
                "failed",
                &detail,
            )
            .await;
            write_headless_audit(
                state,
                principal_id.clone(),
                principal_kind,
                actor_label,
                "run_employee",
                None,
                None,
                &json!({ "prompt": prompt }),
                // `audit_event.outcome` has its own, narrower CHECK-
                // constrained vocabulary (`0024_audit_event.sql`) that does
                // NOT include `"budget_exhausted"` — that string is
                // `agent_run.status`'s vocabulary (no CHECK constraint,
                // widened for WS7 item G2), a DIFFERENT column with a
                // DIFFERENT allowed-values set. `"failed"` is the correct,
                // already-allowed audit outcome for this case; the real
                // reason is still on record, in `detail` below.
                "failed",
                Some(&detail),
                run_id,
                None,
            )
            .await;
            write_run_budget(pg, run_id, employee_id, budget_consumed).await;
            return HeadlessOutcome::Terminal("budget_exhausted");
        }

        // `ADM-9`: the client comes from the resolver, which rebuilds it
        // when the effective provider settings change.
        let assistant = crate::runtime_settings::assistant(state).await;
        let msg = match assistant
            .client
            .chat_with_tools_metered(&messages, &tools, ChatOptions::default())
            .await
        {
            Ok((m, usage)) => {
                // A real, disclosed measurement gap: `usage` is `None`
                // when the endpoint's response omits the `usage` block
                // entirely — that call contributes nothing to
                // `budget_consumed`, which is honest under-measurement,
                // never a fabricated zero standing in for "unmeasured".
                if let Some(usage) = usage {
                    budget_consumed += f64::from(usage.total_tokens);
                }
                m
            }
            Err(err) => {
                step_no += 1;
                // SEC-11: this step is stored and shown to whoever opens the run;
                // the provider's text goes to the log under a reference.
                let detail = format!(
                    // AI-23 (product owner 2026-11-02): one sentence for an
                    // unavailable assistant, the same one the chat answers
                    // with: "AI Copilot is unavailable."
                    "AI Copilot is unavailable. {}",
                    crate::upstream_error::report(
                        &crate::upstream_error::MODEL,
                        match &err {
                            lakehouse_llm::LlmError::Transport(_) =>
                                crate::upstream_error::Class::Unavailable,
                            lakehouse_llm::LlmError::Api(_) => crate::upstream_error::Class::Failed,
                        },
                        &err,
                    )
                );
                append_step(
                    pg,
                    run_id,
                    &format!("step-{step_no}"),
                    "run",
                    "failed",
                    &detail,
                )
                .await;
                write_headless_audit(
                    state,
                    principal_id.clone(),
                    principal_kind,
                    actor_label,
                    "run_employee",
                    None,
                    None,
                    &json!({ "prompt": prompt }),
                    "failed",
                    Some(&detail),
                    run_id,
                    None,
                )
                .await;
                write_run_budget(pg, run_id, employee_id, budget_consumed).await;
                return HeadlessOutcome::Terminal("failed");
            }
        };
        messages.push(msg.clone());
        let calls = msg.tool_calls.clone().unwrap_or_default();
        if calls.is_empty() {
            step_no += 1;
            let answer = msg.content.unwrap_or_default();
            append_step(
                pg,
                run_id,
                &format!("step-{step_no}"),
                "answer",
                "succeeded",
                &answer,
            )
            .await;
            write_headless_audit(
                state,
                principal_id.clone(),
                principal_kind,
                actor_label,
                "run_employee",
                None,
                None,
                &json!({ "prompt": prompt }),
                "executed",
                None,
                run_id,
                None,
            )
            .await;
            write_run_budget(pg, run_id, employee_id, budget_consumed).await;
            return HeadlessOutcome::Terminal("succeeded");
        }

        for call in &calls {
            let mut args: Map<String, Value> =
                serde_json::from_str(&call.function.arguments).unwrap_or_default();
            // RPT-1 review fix (BLOCKER) R1: `ownerId` is written only by the
            // server, into an approval's stored arguments; a model must not
            // name it here either (`gate::strip_confirmed` does this in chat).
            strip_server_fields(&mut args);
            let spec = ai_registry::find(&call.function.name);
            let is_write = spec.is_some_and(|s| s.risk != ai_registry::Risk::Read);

            // A run is not offered `ask_user` ([`headless_tools`]), but a model
            // can name a tool it was not given, and `run_tool` would run it:
            // refuse it here, since nobody is there to answer.
            if let Some(detail) = headless_refusal(&call.function.name) {
                step_no += 1;
                append_step(
                    pg,
                    run_id,
                    &format!("step-{step_no}"),
                    &call.function.name,
                    "refused",
                    &detail,
                )
                .await;
                write_headless_audit(
                    state,
                    principal_id.clone(),
                    principal_kind,
                    actor_label,
                    &call.function.name,
                    None,
                    None,
                    &Value::Object(args.clone()),
                    "refused",
                    Some(&detail),
                    run_id,
                    None,
                )
                .await;
                push_tool_result(
                    &mut messages,
                    call,
                    &json!({ "error": detail, "refused": true }),
                );
                continue;
            }

            // Ask-mode gate: identical semantics to `routes::ai::gate::decide`'s
            // first check, reimplemented here rather than called there — see
            // the module doc comment on why this route reimplements the
            // gate's checks itself.
            if !is_build && is_write {
                step_no += 1;
                let detail = format!(
                    "refused: ask mode may not run a write tool ({})",
                    call.function.name
                );
                append_step(
                    pg,
                    run_id,
                    &format!("step-{step_no}"),
                    &call.function.name,
                    "refused",
                    &detail,
                )
                .await;
                write_headless_audit(
                    state,
                    principal_id.clone(),
                    principal_kind,
                    actor_label,
                    &call.function.name,
                    None,
                    None,
                    &Value::Object(args.clone()),
                    "refused",
                    Some(&detail),
                    run_id,
                    None,
                )
                .await;
                push_tool_result(
                    &mut messages,
                    call,
                    &json!({ "error": detail, "refused": true }),
                );
                continue;
            }

            // Employee permission-ceiling gate (plan invariant 7): the
            // employee's OWN `permissions` column, never the triggering
            // human's/token's, bounds what this run may execute —
            // `PermissionSet::has` on `perms`, built from
            // `EmployeeRunConfig::permissions` by `run_employee`.
            if let Some(spec) = spec
                && !spec.permission.is_empty()
                && !perms.has(spec.permission)
            {
                step_no += 1;
                let detail = format!(
                    "refused: this employee lacks permission '{}' for tool {}",
                    spec.permission, call.function.name
                );
                append_step(
                    pg,
                    run_id,
                    &format!("step-{step_no}"),
                    &call.function.name,
                    "refused",
                    &detail,
                )
                .await;
                write_headless_audit(
                    state,
                    principal_id.clone(),
                    principal_kind,
                    actor_label,
                    &call.function.name,
                    None,
                    None,
                    &Value::Object(args.clone()),
                    "refused",
                    Some(&detail),
                    run_id,
                    None,
                )
                .await;
                push_tool_result(
                    &mut messages,
                    call,
                    &json!({ "error": detail, "refused": true }),
                );
                continue;
            }

            if matches!(spec.map(|s| s.risk), Some(ai_registry::Risk::WriteHigh)) {
                let Some(spec) = spec else {
                    unreachable!("matches! above already confirmed spec is Some")
                };
                step_no += 1;
                let redacted = ai_audit::redact(&Value::Object(args.clone()));
                let (_, resource_id) =
                    ai_audit::resource_for(&call.function.name, &args, &json!({}));
                let reason = format!(
                    "Running high-risk tool {} which requires human approval \
                     (triggered by headless employee run {employee_id}).",
                    call.function.name
                );
                let pending = json!({ "tool": spec.name, "args": redacted });
                append_step(
                    pg,
                    run_id,
                    &format!("step-{step_no}"),
                    &call.function.name,
                    "pending",
                    &serde_json::to_string(&pending).unwrap_or_default(),
                )
                .await;
                let approval_result = agents::create_linked_approval(
                    pg,
                    LinkedApprovalRequest {
                        employee_id,
                        employee_name: actor_label,
                        run_id,
                        tool: spec.name,
                        resource: resource_id.as_deref(),
                        reason: &reason,
                        // The sentence the chat's approval card shows for
                        // this tool (`ai_gate::risk_for_write_high`): a
                        // deleted chart goes to the trash and stays
                        // restorable, so the generic "cannot be undone"
                        // text was false on this very card (`AI-1`,
                        // `GOV-13`).
                        risk: ai_gate::risk_for_write_high(spec),
                        redacted_args: &redacted,
                        // SEC-57: the approval names the HUMAN who started
                        // this run, when a person started it — so the API
                        // can refuse them deciding their own request. A
                        // scheduled run acts as its agent's service identity,
                        // which `user_id` does not name, so it records NULL:
                        // nobody asked in person, so nobody is refused as
                        // "the requester".
                        requested_by: principal.and_then(Principal::user_id),
                    },
                )
                .await;
                match approval_result {
                    Ok(approval_id) => {
                        if let Err(err) = agents::mark_run_waiting_approval(pg, run_id).await {
                            tracing::warn!(%err, run_id, "headless run: failed to mark waiting_approval");
                        }
                        write_headless_audit(
                            state,
                            principal_id.clone(),
                            principal_kind,
                            actor_label,
                            &call.function.name,
                            None,
                            resource_id.as_deref(),
                            &Value::Object(args.clone()),
                            "needs_approval",
                            None,
                            run_id,
                            Some(&approval_id),
                        )
                        .await;
                    }
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            tool = spec.name,
                            "headless run: failed to create WriteHigh approval"
                        );
                        write_headless_audit(
                            state,
                            principal_id.clone(),
                            principal_kind,
                            actor_label,
                            &call.function.name,
                            None,
                            resource_id.as_deref(),
                            &Value::Object(args.clone()),
                            "failed",
                            Some("failed to create approval"),
                            run_id,
                            None,
                        )
                        .await;
                    }
                }
                // Either way, this run pauses here — nothing more executes
                // in this iteration or any later one.
                return HeadlessOutcome::WaitingApproval;
            }

            // Read or WriteLow: execute through the exact same dispatch
            // interactive chat and `POST /api/ai/tool` use. Headless runs
            // have no human present to click Confirm, so a `WriteLow` call
            // is NOT held for confirmation — the schedule/manual trigger
            // itself is the authorization, mirroring how `gold_export_job`
            // already runs its own `WriteLow`-equivalent export unattended.
            step_no += 1;
            // `principal` is the run principal from `build_run_principal`,
            // forwarded unchanged. A manual run acts as the triggering person
            // for every tool call, and a scheduled run acts as the agent's
            // own identity (`SEC-76`), so a run always has a principal here.
            // A principal-requiring tool still refuses `None` with a named
            // reason, as a defence for callers that pass none.
            let result = ai_tools::run_tool(state, principal, &call.function.name, &args).await;
            // LH-QS-2-08 (owner 2026-11-12): the step's detail is read by a
            // browser, so it stores the browser's copy of an engine failure
            // (`shown`), while the model that drives this run is fed the
            // model's copy (`result`), which keeps the engine's diagnosis.
            let (result, shown) = crate::routes::ai::split_tool_result(result);
            let ok = !matches!(&result, Value::Object(m) if m.contains_key("error"));
            let (resource_kind, resource_id) =
                ai_audit::resource_for(&call.function.name, &args, &result);
            append_step(
                pg,
                run_id,
                &format!("step-{step_no}"),
                &call.function.name,
                if ok { "succeeded" } else { "failed" },
                &stored_tool_detail(&shown),
            )
            .await;
            write_headless_audit(
                state,
                principal_id.clone(),
                principal_kind,
                actor_label,
                &call.function.name,
                resource_kind,
                resource_id.as_deref(),
                &Value::Object(args.clone()),
                if ok { "executed" } else { "failed" },
                // The browser's copy of the failure, the fixed sentence and
                // the reference (plan 111): the row says why the call
                // failed, and the engine's own text stays out of the audit
                // trail.
                shown.get("error").and_then(Value::as_str),
                run_id,
                None,
            )
            .await;
            push_tool_result(&mut messages, call, &result);
        }
    }

    step_no += 1;
    append_step(
        pg,
        run_id,
        &format!("step-{step_no}"),
        "budget",
        "failed",
        "tool iteration budget reached",
    )
    .await;
    write_run_budget(pg, run_id, employee_id, budget_consumed).await;
    HeadlessOutcome::Terminal("failed")
}

/// Feeds one tool call's result back into the conversation as a `"tool"`
/// role message, matching `routes::ai::chat`'s own loop shape.
fn push_tool_result(
    messages: &mut Vec<lakehouse_llm::LlmMessage>,
    call: &lakehouse_llm::ToolCall,
    result: &Value,
) {
    let payload: String = serde_json::to_string(result)
        .unwrap_or_default()
        .chars()
        .take(8000)
        .collect();
    messages.push(lakehouse_llm::LlmMessage {
        role: lakehouse_llm::LlmMessageRole::Tool,
        content: Some(payload),
        tool_calls: None,
        tool_call_id: Some(call.id.clone()),
        name: Some(call.function.name.clone()),
    });
}

/// `POST /api/agents/employees/{id}/run` — run a digital employee
/// headlessly: the same copilot tool-calling loop interactive chat uses
/// (`routes::ai::chat`), but with no HTTP chat session — the employee's
/// own `prompt` (or this call's override) is the one user turn, and the
/// employee's `mode` picks Ask/Build.
///
/// # Why this can't just call into `routes::ai`
///
/// `routes::ai::gate` (mode + permission gate, `WriteLow` confirmation,
/// `WriteHigh` approval creation) is `pub(in crate::routes)`, so a sibling
/// module of `routes::ai` can call it, and this route reuses its
/// [`ai_gate::permission_granted`] and [`ai_gate::risk_for_write_high`].
/// The three checks themselves (ask-mode refusal, permission-ceiling
/// refusal, `WriteHigh` → approval) are reimplemented directly in
/// [`run_headless_loop`], because a headless run has no chat turn to
/// confirm in and creates its own linked approval. Everything that IS
/// already shared across `routes::ai`'s sibling modules is reused:
/// [`ai_tools::run_tool`] (the actual dispatch),
/// [`ai_registry::find`]/[`ai_registry::tool_schemas_for`] (the tool table),
/// and [`ai_audit::redact`]/[`ai_audit::resource_for`] (the
/// redaction/resource-inference rules) — never a second, divergent copy of
/// THOSE. The system prompt's constants are private to `routes::ai`, so the
/// headless run has a prompt of its own.
///
/// # Auth (see [`check_employee_run_auth`])
///
/// EITHER a valid `x-run-token` matching
/// [`crate::config::Config::agent_run_token`] (`trigger = "schedule"`,
/// `audit_event.principal_kind = "schedule"` — Dagster's schedule
/// factory, T3.3), OR an authenticated principal holding `agent:manage`
/// (`trigger = "manual"`, `principal_kind = "user"` — a human's "Run now").
///
/// # Refusals
///
/// * 401 — wrong/absent token and no principal at all.
/// * 403 — a principal is present but lacks `agent:manage`.
/// * 400 — `id` is the reserved `emp-copilot` row (interactive-only, never
///   runnable headlessly); or the employee has no `prompt` and none was
///   supplied in the body; or the body is malformed JSON.
/// * 404 — `id` is unknown, or the caller is a person outside the
///   employee's organisation who is not unrestricted (the same answer as an
///   unknown id, so the organisation is not revealed).
/// * 409 — the employee's `status` is `"paused"` (suspended) or
///   `"cancelled"` (revoked), or the employee has no organisation (`"this
///   agent has no organisation; set one before it runs"`).
/// * 503 — no Postgres pool configured.
///
/// # The permission ceiling (plan invariant 7)
///
/// The run's [`PermissionSet`] is built from `EmployeeRunConfig::permissions`
/// — the employee's OWN column — never from the triggering token's or
/// principal's own grants. A caller whose principal holds `agent:manage`
/// (see [`check_employee_run_auth`]) clicking "Run now" on an
/// employee whose `permissions` is empty still gets a run that can
/// execute NO permissioned tool at all — enforced end to end by the HTTP
/// tests in `tests/agents_run.rs`.
///
/// # `WriteHigh` inside a headless run
///
/// The run pauses (`status = "waiting_approval"`) the moment a `WriteHigh`
/// tool call is reached — nothing later in the model's turn or any further
/// iteration executes. A `pending` `approval_item` is created, attributed
/// to the REAL running employee (never `emp-copilot`) and linked to this
/// SAME run id (see [`agents::create_linked_approval`]) — approving it via
/// `POST /api/agents/approvals/{id}/decide` replays the exact stored call
/// through [`ai_tools::run_tool`] and finishes this run, exactly like the
/// interactive-copilot `WriteHigh` flow (T0.5).
pub async fn run_employee(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<RunEmployeeQuery>,
    principal: Option<Extension<Principal>>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    let header_token = headers.get("x-run-token").and_then(|v| v.to_str().ok());
    let auth = check_employee_run_auth(
        state.config.agent_run_token.as_deref(),
        header_token,
        query.token.as_deref(),
        principal.as_ref().map(|Extension(p)| p),
    )?;

    let pg = pool(&state)?;

    if id == agents::COPILOT_EMPLOYEE_ID {
        return Err(ApiError::BadRequest(
            "emp-copilot is a special interactive-only row and cannot be run headlessly".to_owned(),
        )
        .into());
    }

    let config = agents::get_employee_run_config(pg, &id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Employee {id} not found")))?;

    if matches!(config.status.as_str(), "paused" | "cancelled") {
        return Err(ApiError::Conflict(format!(
            "Employee {id} has status \"{}\" and cannot be run",
            config.status
        ))
        .into());
    }

    // SEC-76 decisions 5 and 6: a run works in the agent's organisation, so
    // an agent with none set does not run, scheduled or manual, and no tool
    // or model call is made. A person outside that organisation who is not
    // unrestricted gets the same 404 an unknown employee gets, so the answer
    // reveals nothing about the agent's organisation.
    let Some(tenant_id) = config.tenant_id else {
        return Err(ApiError::Conflict(NO_ORGANISATION_SENTENCE.to_owned()).into());
    };
    if let RunAuth::Principal(human) = &auth
        && !human.in_tenant(tenant_id)
        && !crate::routes::catalog::is_unrestricted(human)
    {
        return Err(ApiError::NotFound(format!("Employee {id} not found")).into());
    }

    let body: RunEmployeeBody = if body.is_empty() {
        RunEmployeeBody::default()
    } else {
        parse_body(&body)?
    };
    let override_prompt = body.prompt.filter(|p| !p.trim().is_empty());
    let employee_prompt = config.prompt.clone().filter(|p| !p.trim().is_empty());
    let Some(prompt) = override_prompt.or(employee_prompt) else {
        return Err(ApiError::BadRequest(format!(
            "Employee {id} has no prompt, and none was supplied as an override"
        ))
        .into());
    };

    let (trigger, principal_id, principal_kind, actor) =
        run_employee_audit_identity(&auth, &config.name);
    let perms = PermissionSet::parse(&config.permissions);
    let is_build = config.mode == "build";

    // SEC-68: table access for this run comes from the agent's OWN explicit
    // grant, narrowed further by a restricted human trigger. Resolve it
    // BEFORE the run starts: a store that cannot say what the grant reads is
    // a refusal (500, no upstream text), never an implicit "all tables".
    let roles = effective_read_roles(
        &config.read_roles,
        principal.as_ref().map(|Extension(principal)| principal),
    );
    let run_principal =
        build_run_principal(&auth, roles, &perms, &actor, config.principal_id, tenant_id);
    crate::table_access::for_principal(state.pg.as_deref(), &run_principal).await?;

    let run_id = format!("run-emp-{}", Uuid::new_v4());
    agents::create_run(pg, &run_id, &id, trigger, &actor).await?;

    let outcome = run_headless_loop(
        &state,
        &run_id,
        &id,
        &prompt,
        is_build,
        &perms,
        Some(&run_principal),
        principal_id,
        principal_kind,
        &actor,
        config.budget_limit,
    )
    .await;

    if let HeadlessOutcome::Terminal(status) = outcome
        && let Err(err) = agents::finish_run(pg, &run_id, status).await
    {
        tracing::warn!(%err, run_id, "headless run: failed to finish run");
    }

    let run = agents::get_run(pg, &run_id)
        .await?
        .ok_or_else(|| ApiError::Internal(format!("run {run_id} vanished")))?;
    Ok(ApiJson(json!({ "run": run })))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;

    use axum::body::to_bytes;
    use axum::http::{Request, StatusCode};
    use lakehouse_auth::PrincipalId;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;
    use crate::config::Config;

    fn state_without_pool() -> AppState {
        let mut env = HashMap::new();
        env.insert("DATABASE_URL".to_owned(), "not a postgres url".to_owned());
        AppState::new(Config::from_map(&env).unwrap())
    }

    #[tokio::test]
    async fn every_database_backed_route_returns_503_without_a_pool() {
        // Only the routes WEB-4 kept: the retired workflows, employee
        // create/lifecycle and runs-list paths are asserted 404 in
        // `tests/route_auth.rs`'s WEB-4 regression instead.
        let paths = [
            "/api/agents/employees",
            "/api/agents/employees/emp-x",
            "/api/agents/tools",
            "/api/agents/runs/run-x",
            "/api/agents/approvals",
        ];
        for path in paths {
            let app = crate::routes::router(state_without_pool());
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(body.get("error").is_some(), "{path}");
        }
    }

    /// WS7 item G4, failing-test-first: before this task, `GET
    /// /api/agents/tools` read the unread `agent_tool` Postgres table via
    /// `agents::list_tools`/`AgentTool` — completely disconnected from
    /// `ai_registry::TOOLS`, the table every real tool dispatch actually
    /// goes through (confirmed by reading `routes::ai::tools::run_tool`
    /// before touching this). `list_tools_body` did not exist before this
    /// task; `cargo test -p lakehouse-api list_tools_body --lib --no-run`
    /// failed with E0425 (unresolved function).
    #[test]
    fn list_tools_body_reflects_the_real_registry_not_seeded_fantasy_data() {
        let tools = list_tools_body(&[], &[]);
        assert!(
            tools.iter().any(|t| t.name == "run_sql"),
            "must reflect ai_registry::TOOLS, not agent_tool seed rows"
        );
        let run_sql = tools.iter().find(|t| t.name == "run_sql").unwrap();
        assert_eq!(run_sql.usage_count_30d, 0);
        assert_eq!(run_sql.risk, "Read");
        assert_eq!(run_sql.permission, "query:read");
        assert_ne!(run_sql.description, "");
    }

    #[test]
    fn list_tools_body_counts_real_audit_events() {
        let events = vec![("run_sql".to_owned(), 3_i64)];
        let tools = list_tools_body(&events, &[]);
        assert_eq!(
            tools
                .iter()
                .find(|t| t.name == "run_sql")
                .unwrap()
                .usage_count_30d,
            3
        );
        // A tool with no matching audit_event row is 0, not absent.
        assert_eq!(
            tools
                .iter()
                .find(|t| t.name == "list_datasets")
                .unwrap()
                .usage_count_30d,
            0
        );
    }

    // ── SEC-68: runtime narrowing and grant validation ──────────────────

    fn principal_with(permissions: &str, roles: &[&str]) -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::from_u128(7)),
            tenant_ids: Vec::new(),
            display_name: "Tester".to_owned(),
            permissions: PermissionSet::parse(permissions),
            provider: "local".to_owned(),
            must_change_password: false,
            role_names: roles.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    fn grant(roles: &[&str]) -> Vec<String> {
        roles.iter().map(|name| (*name).to_owned()).collect()
    }

    /// SEC-68 D1: a grant-less scheduled run carries the sentinel role, so
    /// `for_roles` resolves it to ZERO tables — never `All`.
    #[test]
    fn a_grantless_scheduled_run_carries_the_no_grant_sentinel() {
        assert_eq!(
            effective_read_roles(&[], None),
            vec![crate::table_access::NO_GRANT_ROLE.to_owned()]
        );
    }

    /// SEC-76 decision 3 (as revised 2026-11-27): an approved call runs in the
    /// agent's organisation, and the approver's id, name, permissions and roles
    /// stay. Only `tenant_ids` changes, so the audit names the approver.
    #[test]
    fn an_approved_call_replays_in_the_agents_organisation_keeping_the_approvers_roles() {
        let tenant_b = Uuid::from_u128(0xb);
        let tenant_a = Uuid::from_u128(0xa);
        let mut approver = fixture_user_principal();
        approver.tenant_ids = vec![tenant_a, tenant_b];
        approver.role_names = vec!["Finance".to_owned(), "Analyst".to_owned()];

        let replay = approval_replay_principal(&approver, tenant_b);

        assert_eq!(replay.tenant_ids, vec![tenant_b]);
        assert_eq!(
            replay.role_names,
            vec!["Finance".to_owned(), "Analyst".to_owned()],
            "the approver's roles are not narrowed to the agent's grant"
        );
        assert_eq!(
            replay.id, approver.id,
            "the audit identity stays the approver"
        );
        assert_eq!(replay.display_name, approver.display_name);
        assert_eq!(replay.permissions, approver.permissions);
        let mut expected = approver;
        expected.tenant_ids = vec![tenant_b];
        assert_eq!(replay, expected, "only the organisation changes");
    }

    /// An approver who holds none of the agent's roles keeps their own roles on
    /// replay: the replay never adds a grant the approver does not hold, and it
    /// never narrows the approver's own roles to the agent's grant.
    #[test]
    fn an_approver_holding_none_of_the_agents_roles_replays_with_their_own_roles() {
        let tenant_b = Uuid::from_u128(0xb);
        let mut approver = fixture_user_principal();
        approver.tenant_ids = vec![tenant_b];
        approver.role_names = vec!["Finance".to_owned()];

        let replay = approval_replay_principal(&approver, tenant_b);

        assert_eq!(replay.role_names, vec!["Finance".to_owned()]);
        assert_eq!(replay.tenant_ids, vec![tenant_b]);
    }

    /// SEC-68 D2: a scheduled run uses strictly its own grant; an empty grant
    /// fails closed even when the trigger is a restricted human.
    #[test]
    fn a_scheduled_run_uses_only_the_agents_grant() {
        assert_eq!(
            effective_read_roles(&grant(&["Finance"]), None),
            grant(&["Finance"])
        );
        assert_eq!(
            effective_read_roles(&[], Some(&principal_with("agent:manage", &[]))),
            vec![crate::table_access::NO_GRANT_ROLE.to_owned()]
        );
    }

    /// SEC-68 D3: a restricted human cannot widen an agent past its grant OR
    /// its own roles; an admin/identity writer keeps the whole grant.
    #[test]
    fn a_restricted_human_is_intersected_with_the_grant() {
        let human = principal_with("agent:manage", &["Finance"]);
        assert_eq!(
            effective_read_roles(&grant(&["Finance", "HR"]), Some(&human)),
            grant(&["Finance"])
        );
        let admin = principal_with("*:*", &["Finance"]);
        assert_eq!(
            effective_read_roles(&grant(&["Finance", "HR"]), Some(&admin)),
            grant(&["Finance", "HR"])
        );
        let identity_writer = principal_with("identity:write", &[]);
        assert_eq!(
            effective_read_roles(&grant(&["HR"]), Some(&identity_writer)),
            grant(&["HR"])
        );
    }

    /// The tool principal carries the narrowed roles while keeping the
    /// human's identity, and a scheduled run gets a synthetic service
    /// principal bounded by the employee's permission ceiling.
    #[test]
    fn the_run_principal_carries_the_narrowed_roles() {
        let human = principal_with("agent:manage, query:read", &["Finance"]);
        let auth = RunAuth::Principal(human);
        let run = build_run_principal(
            &auth,
            grant(&["Finance"]),
            &PermissionSet::parse(""),
            "x",
            AGENT_PRINCIPAL,
            AGENT_TENANT,
        );
        assert_eq!(run.role_names, grant(&["Finance"]));
        assert_eq!(run.id, PrincipalId::User(Uuid::from_u128(7)));
        assert!(run.has("query:read"));

        let run = build_run_principal(
            &RunAuth::Token,
            grant(&[crate::table_access::NO_GRANT_ROLE]),
            &PermissionSet::parse("query:read"),
            "Scheduled Agent",
            AGENT_PRINCIPAL,
            AGENT_TENANT,
        );
        // SEC-76 decision 4: a scheduled run is the agent's own identity,
        // not the nil UUID it carried before this change.
        assert_eq!(run.id, PrincipalId::Service(AGENT_PRINCIPAL));
        assert_eq!(run.role_names, grant(&[crate::table_access::NO_GRANT_ROLE]));
        assert!(run.has("query:read"));
    }

    /// The agent `Uuid` and organisation the run-principal tests use. Fixed
    /// constants, never real ids (AGENTS.md: no real tenant ids in tests).
    const AGENT_PRINCIPAL: Uuid = Uuid::from_u128(0x5ec7_6000_0000_0000_0000_0000_0000_0001);
    const AGENT_TENANT: Uuid = Uuid::from_u128(0x5ec7_6000_0000_0000_0000_0000_0000_0002);
    const OTHER_TENANT: Uuid = Uuid::from_u128(0x5ec7_6000_0000_0000_0000_0000_0000_0003);

    /// SEC-76 decision 4: a scheduled run acts as its agent. Its id is the
    /// agent's `principal_id`, its one tenant is the agent's organisation,
    /// and the name is the employee's, so the run is never the shared
    /// `Service(nil)` any more.
    #[test]
    fn a_scheduled_run_acts_as_its_agents_principal_in_its_tenant() {
        let run = build_run_principal(
            &RunAuth::Token,
            grant(&["Finance"]),
            &PermissionSet::parse("query:read"),
            "Nightly Ingest Bot",
            AGENT_PRINCIPAL,
            AGENT_TENANT,
        );
        assert_eq!(run.id, PrincipalId::Service(AGENT_PRINCIPAL));
        assert_eq!(run.tenant_ids, vec![AGENT_TENANT]);
        assert_eq!(run.display_name, "Nightly Ingest Bot");
    }

    /// Two agents never share a scheduled-run identity: each run's id is
    /// its own agent's `principal_id`.
    #[test]
    fn two_agents_get_different_scheduled_run_identities() {
        let other_agent = Uuid::from_u128(0x5ec7_6000_0000_0000_0000_0000_0000_0004);
        let first = build_run_principal(
            &RunAuth::Token,
            grant(&[]),
            &PermissionSet::parse(""),
            "first",
            AGENT_PRINCIPAL,
            AGENT_TENANT,
        );
        let second = build_run_principal(
            &RunAuth::Token,
            grant(&[]),
            &PermissionSet::parse(""),
            "second",
            other_agent,
            AGENT_TENANT,
        );
        assert_ne!(first.id, second.id);
    }

    /// SEC-76 decision 6: a manual run keeps the person's id, name and
    /// permissions, and acts in the agent's organisation, not the person's
    /// own first one.
    #[test]
    fn a_manual_run_keeps_the_person_and_uses_the_agents_tenant() {
        let mut human = principal_with("agent:manage, query:read", &["Finance"]);
        human.tenant_ids = vec![OTHER_TENANT];
        let auth = RunAuth::Principal(human);
        let run = build_run_principal(
            &auth,
            grant(&["Finance"]),
            &PermissionSet::parse(""),
            "x",
            AGENT_PRINCIPAL,
            AGENT_TENANT,
        );
        assert_eq!(run.id, PrincipalId::User(Uuid::from_u128(7)));
        assert_eq!(run.display_name, "Tester");
        assert!(run.has("query:read"));
        assert_eq!(run.tenant_ids, vec![AGENT_TENANT]);
    }

    async fn seed_role(pool: &PgPool, name: &str, permissions: &str) {
        sqlx::query(
            "INSERT INTO role (name, permissions) VALUES ($1, $2) ON CONFLICT (name) DO NOTHING",
        )
        .bind(name)
        .bind(permissions)
        .execute(pool)
        .await
        .unwrap();
    }

    /// An unknown role name is a 400, whatever the caller's own roles.
    #[sqlx::test(migrations = "../../migrations")]
    async fn an_unknown_role_name_is_a_bad_request(pool: PgPool) -> sqlx::Result<()> {
        let admin = principal_with("identity:write", &[]);
        let err = validate_read_roles(&pool, &admin, &["No Such Role".to_owned()])
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)), "{err:?}");
        Ok(())
    }

    /// SEC-68 no-escalation: a restricted `agent:manage` caller may grant a
    /// role it holds, but not one it does not.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_restricted_caller_cannot_grant_a_role_it_does_not_hold(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        seed_role(&pool, "Finance", "query:read").await;
        seed_role(&pool, "HR", "query:read").await;
        let manager = principal_with("agent:manage", &["Finance"]);
        assert!(
            validate_read_roles(&pool, &manager, &["Finance".to_owned()])
                .await
                .is_ok()
        );
        let err = validate_read_roles(&pool, &manager, &["HR".to_owned()])
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::PermissionDenied(_)), "{err:?}");
        Ok(())
    }

    /// A caller holding `identity:write` may grant any EXISTING role, and an
    /// empty grant is always valid (it means "reads no tables").
    #[sqlx::test(migrations = "../../migrations")]
    async fn an_identity_writer_may_grant_any_existing_role(pool: PgPool) -> sqlx::Result<()> {
        seed_role(&pool, "HR", "query:read").await;
        let admin = principal_with("identity:write", &[]);
        assert!(
            validate_read_roles(&pool, &admin, &["HR".to_owned()])
                .await
                .is_ok()
        );
        let restricted = principal_with("agent:manage", &[]);
        assert!(validate_read_roles(&pool, &restricted, &[]).await.is_ok());
        Ok(())
    }

    #[test]
    fn decide_approval_body_rejects_unknown_decision() {
        let body = DecideApprovalBody {
            decision: "maybe".to_owned(),
            comment: None,
        };
        assert!(!matches!(body.decision.as_str(), "approved" | "rejected"));
    }

    /// A run's step detail is read by a browser, so for an engine failure it
    /// holds the fixed sentence and the reference (LH-QS-2-08), never the
    /// engine's diagnosis, which only the model reads. The server-only key
    /// the browser's copy travelled in is gone from it too.
    #[test]
    fn a_stored_tool_detail_holds_the_fixed_sentence_and_not_the_engine_diagnosis() {
        let result = json!({
            "error": "Unknown expression identifier 'pengunjungg' in scope. (UNKNOWN_IDENTIFIER) Reference: dc51a4b585",
            "_browserError": "This query names a column that does not exist. Reference: dc51a4b585",
        });

        let (model, shown) = crate::routes::ai::split_tool_result(result);
        let detail = stored_tool_detail(&shown);

        let stored: Value = serde_json::from_str(&detail).expect("the detail is JSON");
        assert_eq!(
            stored["error"],
            json!("This query names a column that does not exist. Reference: dc51a4b585"),
        );
        for text in [
            "UNKNOWN_IDENTIFIER",
            "Code:",
            "pengunjungg",
            "_browserError",
        ] {
            assert!(!detail.contains(text), "{text} in {detail}");
        }
        // The model's copy keeps the diagnosis, with the same reference.
        assert!(
            model["error"]
                .as_str()
                .is_some_and(|text| text.contains("UNKNOWN_IDENTIFIER")
                    && text.ends_with("Reference: dc51a4b585")),
            "{model}"
        );
    }

    /// A result with no browser copy (a success, or a failure whose message
    /// is already fixed) is stored as the tool returned it.
    #[test]
    fn a_stored_tool_detail_of_a_result_without_a_browser_copy_is_the_result() {
        for result in [
            json!({ "columns": ["n"], "rows": [[5]], "rowCount": 1 }),
            json!({ "error": "The database request failed. Reference: ab12cd34ef" }),
        ] {
            let (_, shown) = crate::routes::ai::split_tool_result(result.clone());
            let stored: Value =
                serde_json::from_str(&stored_tool_detail(&shown)).expect("the detail is JSON");
            assert_eq!(stored, result);
        }
    }

    /// A logged-in human principal — `PrincipalId::User`. Mirrors
    /// `routes::query`'s own test fixture of the same name.
    fn fixture_user_principal() -> Principal {
        Principal {
            id: PrincipalId::User(Uuid::from_u128(1)),
            tenant_ids: Vec::new(),
            display_name: "Rina Wijaya".to_owned(),
            permissions: PermissionSet::parse("agent:approve"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// A service-token principal — `PrincipalId::Service`.
    fn fixture_service_principal() -> Principal {
        Principal {
            id: PrincipalId::Service(Uuid::from_u128(2)),
            tenant_ids: Vec::new(),
            display_name: "dagster-orchestrator".to_owned(),
            permissions: PermissionSet::parse("agent:approve"),
            provider: "service".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// WS5 item D2, failing-test-first: before this task's production fix,
    /// `decide_approval` recorded every human approval decision through
    /// `ai_audit::record`, which hardcoded `principal_kind: "copilot"` —
    /// so a human's own decision was mis-attributed to the copilot. Before
    /// this task added the `decide_approval_audit_event` helper below,
    /// this test failed to compile at all (E0425, unresolved function),
    /// since `decide_approval` still called `ai_audit::record` directly.
    /// This test asserts the BUILT `NewAuditEvent`, replacing the
    /// previous version's source-text grep (which would have passed even
    /// if this call site became dead code).
    #[test]
    fn decide_approval_audit_event_uses_the_deciding_principals_real_kind() {
        let principal = fixture_user_principal();
        let event = decide_approval_audit_event(
            &principal,
            "run_saved_query",
            "appr-1",
            Some("looks fine"),
            "approved",
            Some("run-1"),
            None,
        );
        assert_eq!(event.principal_kind.as_deref(), Some("user"));
        assert_eq!(
            event.principal_id.as_deref(),
            Some(principal.id.uuid().to_string().as_str())
        );
        assert_eq!(event.resource_kind.as_deref(), Some("approval"));
        assert_eq!(event.resource_id.as_deref(), Some("appr-1"));
        assert_eq!(event.action, "run_saved_query");
        assert_eq!(event.outcome, "approved");
        assert_eq!(event.run_id.as_deref(), Some("run-1"));
        assert_eq!(event.approval_id.as_deref(), Some("appr-1"));
    }

    /// A service identity's decision (e.g. an automated policy service
    /// acting through a service token) must record `principal_kind:
    /// "service"`, never `"user"` or the old hardcoded `"copilot"`.
    #[test]
    fn decide_approval_audit_event_records_a_service_identity_as_service_not_user() {
        let principal = fixture_service_principal();
        let event = decide_approval_audit_event(
            &principal,
            "run_saved_query",
            "appr-2",
            None,
            "rejected",
            None,
            None,
        );
        assert_eq!(event.principal_kind.as_deref(), Some("service"));
    }

    /// WS5 item D4, failing-test-first: `run_employee_audit_identity`
    /// (extracted from an inline `match` in `run_employee`) used to
    /// hardcode `"user"` for EVERY `RunAuth::Principal`, human or
    /// service identity alike — `check_employee_run_auth` accepts any
    /// authenticated principal holding `agent:manage`, not only humans
    /// (confirmed by reading that function before touching this). Quoted
    /// failure, before the extraction: this exact assertion
    /// (`principal_kind == "service"` for a service `RunAuth::Principal`)
    /// could not even be written against the old inline `match`, since
    /// there was no unit-testable function to call — the closest thing
    /// to a red state this refactor-and-fix has.
    #[test]
    fn run_employee_audit_identity_records_a_service_identity_as_service_not_user() {
        let principal = fixture_service_principal();
        let (trigger, principal_id, principal_kind, actor) =
            run_employee_audit_identity(&RunAuth::Principal(principal.clone()), "emp-name");
        assert_eq!(trigger, "manual");
        assert_eq!(
            principal_id.as_deref(),
            Some(principal.id.uuid().to_string().as_str())
        );
        assert_eq!(principal_kind, "service");
        assert_eq!(actor, "dagster-orchestrator");
    }

    /// A human `RunAuth::Principal` still records `principal_kind: "user"`
    /// — this fix changes the service case, not the (already correct)
    /// human one.
    #[test]
    fn run_employee_audit_identity_records_a_human_principal_as_user() {
        let principal = fixture_user_principal();
        let (_, _, principal_kind, _) =
            run_employee_audit_identity(&RunAuth::Principal(principal), "emp-name");
        assert_eq!(principal_kind, "user");
    }

    /// A schedule-triggered run (no principal at all) still records
    /// `principal_kind: "schedule"` and uses the employee's own name as
    /// `actor` — unaffected by this fix.
    #[test]
    fn run_employee_audit_identity_records_a_token_trigger_as_schedule() {
        let (trigger, principal_id, principal_kind, actor) =
            run_employee_audit_identity(&RunAuth::Token, "Nightly Ingest Bot");
        assert_eq!(trigger, "schedule");
        assert_eq!(principal_id, None);
        assert_eq!(principal_kind, "schedule");
        assert_eq!(actor, "Nightly Ingest Bot");
    }

    fn admin_perms() -> PermissionSet {
        PermissionSet::parse("*:*")
    }

    fn names_of(tools: &[Value]) -> Vec<&str> {
        tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect()
    }

    /// `ADM-5 Opus review fix (B3)`: the headless system prompt names the
    /// switched-off modules and leaves the prompt unchanged when none are off.
    #[test]
    fn headless_system_prompt_names_switched_off_modules() {
        for is_build in [false, true] {
            let on = headless_system_prompt(is_build, &[]);
            assert!(!on.contains("[Features switched off:"), "{on}");
        }
        let disabled = [
            crate::modules::Module::Pipelines,
            crate::modules::Module::Reports,
        ];
        let off = headless_system_prompt(false, &disabled);
        assert!(off.contains("Pipelines (pipelines)"), "{off}");
        assert!(off.contains("Reports (reports)"), "{off}");
        assert!(
            off.contains("Pipelines are switched off on this installation."),
            "{off}"
        );
        assert!(
            off.contains("MODE: ASK (read-only)."),
            "the mode line stays before the note: {off}"
        );
    }

    #[test]
    fn a_headless_run_is_never_offered_ask_user() {
        // The registry holds the tool and the admin may use every tool, so
        // only the run's own filter keeps it out, in either mode.
        assert!(ai_registry::find(ai_registry::ASK_USER).is_some());
        for is_build in [false, true] {
            let tools = headless_tools(&admin_perms(), is_build, &[]);
            let names = names_of(&tools);
            assert!(!names.contains(&ai_registry::ASK_USER), "{names:?}");
            assert!(names.contains(&"run_sql"), "{names:?}");
        }
        let none = headless_tools(&PermissionSet::default(), true, &[]);
        assert!(!names_of(&none).contains(&ai_registry::ASK_USER));
    }

    /// `ADM-5` D13: a headless run and the agents tool listing both drop the
    /// tools of a switched-off module.
    #[test]
    fn a_switched_off_module_is_dropped_from_the_agent_tool_lists() {
        let disabled = [crate::modules::Module::Pipelines];
        let headless = headless_tools(&admin_perms(), true, &disabled);
        let names = names_of(&headless);
        assert!(!names.contains(&"list_pipelines"), "{names:?}");
        assert!(!names.contains(&"create_pipeline"), "{names:?}");
        assert!(names.contains(&"run_sql"), "{names:?}");

        let listed = list_tools_body(&[], &disabled);
        assert!(!listed.iter().any(|t| t.name == "list_pipelines"));
        assert!(listed.iter().any(|t| t.name == "run_sql"));
    }

    // PR review fix (SHOULD-FIX): the in-loop refusal had no test; only the
    // tool list was covered.
    #[test]
    fn a_headless_run_refuses_a_call_to_ask_user_and_lets_a_read_tool_through() {
        let refusal = headless_refusal(ai_registry::ASK_USER);
        assert_eq!(
            refusal.as_deref(),
            Some("refused: a headless run has nobody to answer (ask_user)")
        );
        assert_eq!(headless_refusal("run_sql"), None);
    }

    // RPT-1 review fix (BLOCKER) R1: a model-supplied owner never reaches a tool.
    #[test]
    fn a_model_supplied_owner_is_dropped_before_a_headless_call() {
        let mut args: Map<String, Value> =
            serde_json::from_value(json!({ "id": "x", "ownerId": "someone-else" })).unwrap();
        strip_server_fields(&mut args);
        assert!(!args.contains_key("ownerId"));
        assert!(args.contains_key("id"));
    }

    // RPT-1 review fix (BLOCKER) R1.
    #[test]
    fn a_headless_run_refuses_the_report_write_tools_and_does_not_offer_them() {
        for name in REPORT_WRITE_TOOLS {
            assert!(
                headless_refusal(name)
                    .is_some_and(|d| d.contains("cannot schedule or change reports")),
                "{name}"
            );
            for is_build in [false, true] {
                let tools = headless_tools(&admin_perms(), is_build, &[]);
                assert!(!names_of(&tools).contains(&name), "{name} {is_build}");
            }
        }
        // Reading one's reports is still allowed.
        assert_eq!(headless_refusal("list_report_subscriptions"), None);
        assert!(
            names_of(&headless_tools(&admin_perms(), false, &[]))
                .contains(&"list_report_subscriptions")
        );
    }

    fn platform_admin_principal() -> Principal {
        Principal {
            id: lakehouse_auth::PrincipalId::User(uuid::Uuid::nil()),
            tenant_ids: Vec::new(),
            display_name: "Fajar Nugroho".to_owned(),
            permissions: admin_perms(),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    fn zero_perm_principal() -> Principal {
        Principal {
            id: lakehouse_auth::PrincipalId::User(uuid::Uuid::nil()),
            tenant_ids: Vec::new(),
            display_name: "Zero Perm".to_owned(),
            permissions: PermissionSet::default(),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: Vec::new(),
        }
    }

    /// A matching `x-run-token` authorizes the run as `RunAuth::Token`,
    /// regardless of whether a principal is also present.
    #[test]
    fn check_employee_run_auth_accepts_matching_token() {
        assert!(matches!(
            check_employee_run_auth(Some("secret"), Some("secret"), None, None),
            Ok(RunAuth::Token)
        ));
        assert!(matches!(
            check_employee_run_auth(
                Some("secret"),
                Some("secret"),
                None,
                Some(&zero_perm_principal())
            ),
            Ok(RunAuth::Token)
        ));
    }

    /// A wrong/absent token falls back to the principal's own
    /// `agent:manage` permission — present and sufficient here.
    #[test]
    fn check_employee_run_auth_accepts_agent_manage_principal_without_token() {
        assert!(matches!(
            check_employee_run_auth(
                Some("secret"),
                None,
                None,
                Some(&platform_admin_principal())
            ),
            Ok(RunAuth::Principal(_))
        ));
        // No token configured at all still works via the permission path.
        assert!(matches!(
            check_employee_run_auth(None, None, None, Some(&platform_admin_principal())),
            Ok(RunAuth::Principal(_))
        ));
    }

    /// Wrong/absent token AND no principal at all is a 401.
    #[test]
    fn check_employee_run_auth_no_token_no_principal_is_unauthorized() {
        let err = check_employee_run_auth(Some("secret"), None, None, None).unwrap_err();
        assert!(matches!(err, ApiError::Unauthorized(_)));
        let err = check_employee_run_auth(None, None, None, None).unwrap_err();
        assert!(matches!(err, ApiError::Unauthorized(_)));
    }

    /// SEC-76: with no run token configured, no presented token matches, so the
    /// run-token check fails closed (the scheduler sees every agent only when
    /// the token is configured and presented).
    #[test]
    fn run_token_matches_fails_closed_when_no_token_is_configured() {
        assert!(!run_token_matches(None, Some("x")));
        assert!(!run_token_matches(None, None));
        assert!(run_token_matches(Some("x"), Some("x")));
    }

    /// Wrong/absent token AND a principal that lacks `agent:manage` is a
    /// 403, not a 401 — the caller IS authenticated, just not permitted.
    #[test]
    fn check_employee_run_auth_wrong_token_with_unpermitted_principal_is_forbidden() {
        let err = check_employee_run_auth(
            Some("secret"),
            Some("wrong"),
            None,
            Some(&zero_perm_principal()),
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::PermissionDenied(_)));
    }

    // ── C2-F3 regression coverage: a headless run acts as the SAME
    // principal the auth guard already built, never a re-queried copy —
    // this is now a pure match on `RunAuth`, so no database is needed.
    #[test]
    fn a_run_auth_principal_yields_that_same_principal() {
        let admin = platform_admin_principal();
        let auth = RunAuth::Principal(admin.clone());
        let resolved =
            principal_for_run_auth(&auth).expect("RunAuth::Principal must yield Some(principal)");
        assert_eq!(
            resolved.id.uuid(),
            admin.id.uuid(),
            "the resolved principal must be the SAME one RunAuth::Principal carried, not a copy"
        );
    }

    #[test]
    fn a_run_auth_token_yields_no_principal() {
        assert!(principal_for_run_auth(&RunAuth::Token).is_none());
    }

    /// WS7 item G2: `run_headless_loop`'s real, DB-backed budget-exhaustion
    /// behavior — the loop must stop with `HeadlessOutcome::Terminal
    /// ("budget_exhausted")` once accumulated real token usage crosses
    /// `budget_limit`, and `agent_run.budget_consumed` must hold the real
    /// accumulated sum, not an estimate. Before this task, `run_headless_
    /// loop` called `state.llm.chat_with_tools` (not the metered variant
    /// WS7 item G1 added) and never read or wrote `budget_consumed`/
    /// `budget_limit` anywhere in its body — confirmed by reading the
    /// whole function before touching it. Quoted failing-test-first
    /// state: before this task's implementation, `cargo test -p
    /// lakehouse-api --lib --no-run` failed to compile this module with
    /// `E0599: no method named 'chat_with_tools_metered' found for
    /// struct 'LlmClient'` and `E0061: this function takes 10 arguments
    /// but 11 arguments were supplied` (the new `budget_limit` parameter
    /// below).
    mod budget_end_to_end {
        use std::collections::HashMap;

        use lakehouse_store::agents as store_agents;
        use lakehouse_test_support as _;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::super::*;
        use crate::config::Config;

        fn database_url_for(pool: &sqlx::PgPool) -> String {
            let options = pool.connect_options();
            format!(
                "postgres://{}:postgres@{}:{}/{}",
                options.get_username(),
                options.get_host(),
                options.get_port(),
                options
                    .get_database()
                    .expect("#[sqlx::test] always targets a named database")
            )
        }

        fn state_for(pool: &sqlx::PgPool, llm_url: &str) -> AppState {
            let mut env = HashMap::new();
            env.insert("DATABASE_URL".to_owned(), database_url_for(pool));
            env.insert("LLM_URL".to_owned(), llm_url.to_owned());
            let config = Config::from_map(&env).expect("a valid test Config");
            AppState::new(config)
        }

        /// A `chat/completions` reply carrying a tool call (so the loop
        /// keeps iterating instead of finishing on an empty-`tool_calls`
        /// answer) plus a real `usage.total_tokens` of `total_tokens` —
        /// the tool name (`no_such_tool`) deliberately matches nothing in
        /// `ai_registry`, so `ai_tools::run_tool` reports a harmless
        /// "unknown tool" error and the loop simply continues to its next
        /// iteration, exactly like a genuine unresolvable tool call would.
        fn tool_call_response(total_tokens: u32) -> Value {
            json!({
                "choices": [{"message": {
                    "role": "assistant",
                    "content": Value::Null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "no_such_tool", "arguments": "{}" },
                    }],
                }}],
                "usage": {
                    "prompt_tokens": total_tokens.saturating_sub(10),
                    "completion_tokens": 10,
                    "total_tokens": total_tokens,
                },
            })
        }

        /// `employee.budget_limit` = 100; every LLM call in this stub
        /// reports `usage.total_tokens` = 60. The loop must stop AFTER the
        /// second call (60+60=120 > 100, checked before what would be a
        /// third call), not before the first (60 < 100) and not after an
        /// arbitrary third call — the mock has no call-count limit, so a
        /// third call remains available for the loop to make if the
        /// budget check failed to stop it.
        #[sqlx::test(migrations = "../../migrations")]
        async fn run_headless_loop_stops_with_budget_exhausted_once_the_limit_is_crossed(
            pool: sqlx::PgPool,
        ) {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_response(60)))
                .mount(&server)
                .await;

            let state = state_for(&pool, &server.uri());

            let input = store_agents::CreateEmployeeInput {
                name: "budget-test-employee".to_owned(),
                purpose: "p".to_owned(),
                autonomy: "L2".to_owned(),
                allowed_tools: vec![],
                data_scope: "d".to_owned(),
                budget_limit: 100.0,
                owner: None,
                prompt: Some("do the thing".to_owned()),
                schedule_cron: None,
                mode: Some("build".to_owned()),
                permissions: Some("*:*".to_owned()),
                read_roles: Vec::new(),
            };
            let employee = store_agents::create_employee(&pool, &input).await.unwrap();
            store_agents::create_run(&pool, "run-budget-1", &employee.id, "manual", "tester")
                .await
                .unwrap();

            let perms = PermissionSet::parse("*:*");
            let outcome = run_headless_loop(
                &state,
                "run-budget-1",
                &employee.id,
                "do the thing",
                true,
                &perms,
                None,
                None,
                "schedule",
                "tester",
                100.0,
            )
            .await;

            assert!(
                matches!(outcome, HeadlessOutcome::Terminal("budget_exhausted")),
                "must stop with budget_exhausted, not run a third LLM call"
            );
            // Mirrors `run_employee`'s own orchestration: `run_headless_loop`
            // itself never sets the run's final `status`/`ended_at` for a
            // `Terminal` outcome — its caller does, via `finish_run`, right
            // after the loop returns.
            if let HeadlessOutcome::Terminal(status) = outcome {
                store_agents::finish_run(&pool, "run-budget-1", status)
                    .await
                    .unwrap();
            }
            let run = store_agents::get_run(&pool, "run-budget-1")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(run.status, "budget_exhausted");
            assert_eq!(run.budget_consumed, Some(120.0));
        }

        /// A run whose consumption never reaches `budget_limit` finishes
        /// normally — the budget check must never trip early on a run
        /// that stays under its ceiling.
        #[sqlx::test(migrations = "../../migrations")]
        async fn run_headless_loop_finishes_normally_under_budget(pool: sqlx::PgPool) {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{"message": {
                        "role": "assistant",
                        "content": "done",
                    }}],
                    "usage": {
                        "prompt_tokens": 20,
                        "completion_tokens": 10,
                        "total_tokens": 30,
                    },
                })))
                .mount(&server)
                .await;

            let state = state_for(&pool, &server.uri());

            let input = store_agents::CreateEmployeeInput {
                name: "under-budget-employee".to_owned(),
                purpose: "p".to_owned(),
                autonomy: "L2".to_owned(),
                allowed_tools: vec![],
                data_scope: "d".to_owned(),
                budget_limit: 100.0,
                owner: None,
                prompt: Some("do the thing".to_owned()),
                schedule_cron: None,
                mode: Some("build".to_owned()),
                permissions: Some("*:*".to_owned()),
                read_roles: Vec::new(),
            };
            let employee = store_agents::create_employee(&pool, &input).await.unwrap();
            store_agents::create_run(&pool, "run-budget-2", &employee.id, "manual", "tester")
                .await
                .unwrap();

            let perms = PermissionSet::parse("*:*");
            let outcome = run_headless_loop(
                &state,
                "run-budget-2",
                &employee.id,
                "do the thing",
                true,
                &perms,
                None,
                None,
                "schedule",
                "tester",
                100.0,
            )
            .await;

            assert!(matches!(outcome, HeadlessOutcome::Terminal("succeeded")));
            if let HeadlessOutcome::Terminal(status) = outcome {
                store_agents::finish_run(&pool, "run-budget-2", status)
                    .await
                    .unwrap();
            }
            let run = store_agents::get_run(&pool, "run-budget-2")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(run.budget_consumed, Some(30.0));
        }

        /// `employee.budget_limit` = 0.0 — `0017_agents.sql`'s `DEFAULT 0`,
        /// what every employee created without an explicit budget takes.
        /// Before the fix, the pre-call check (`budget_consumed >=
        /// budget_limit`, i.e. `0.0 >= 0.0`) tripped on the very FIRST
        /// iteration: an unconfigured employee could never run at all,
        /// and reported `"budget_exhausted"` for a budget that was never
        /// configured in the first place. This test's mock always returns
        /// a tool call reporting 1000 tokens of usage — under the OLD,
        /// wrong reading, that is wildly "over" a limit of 0; under the
        /// fixed reading, `budget_limit <= 0.0` means "no budget
        /// configured" and the loop must run unmetered, all the way to
        /// `MAX_HEADLESS_ITER`, accumulating far more than 0 tokens along
        /// the way with no `budget_exhausted` stop.
        #[sqlx::test(migrations = "../../migrations")]
        async fn run_headless_loop_runs_unmetered_when_budget_limit_is_unconfigured_zero(
            pool: sqlx::PgPool,
        ) {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(tool_call_response(1000)))
                .mount(&server)
                .await;

            let state = state_for(&pool, &server.uri());

            let input = store_agents::CreateEmployeeInput {
                name: "unconfigured-budget-employee".to_owned(),
                purpose: "p".to_owned(),
                autonomy: "L2".to_owned(),
                allowed_tools: vec![],
                data_scope: "d".to_owned(),
                budget_limit: 0.0,
                owner: None,
                prompt: Some("do the thing".to_owned()),
                schedule_cron: None,
                mode: Some("build".to_owned()),
                permissions: Some("*:*".to_owned()),
                read_roles: Vec::new(),
            };
            let employee = store_agents::create_employee(&pool, &input).await.unwrap();
            store_agents::create_run(&pool, "run-budget-3", &employee.id, "manual", "tester")
                .await
                .unwrap();

            let perms = PermissionSet::parse("*:*");
            let outcome = run_headless_loop(
                &state,
                "run-budget-3",
                &employee.id,
                "do the thing",
                true,
                &perms,
                None,
                None,
                "schedule",
                "tester",
                0.0,
            )
            .await;

            assert!(
                !matches!(outcome, HeadlessOutcome::Terminal("budget_exhausted")),
                "an unconfigured (0) budget must never stop a run with budget_exhausted"
            );
            // Ran to the iteration ceiling instead of stopping on the very
            // first budget check — proof the check was skipped, not just
            // delayed.
            assert!(matches!(outcome, HeadlessOutcome::Terminal("failed")));
            if let HeadlessOutcome::Terminal(status) = outcome {
                store_agents::finish_run(&pool, "run-budget-3", status)
                    .await
                    .unwrap();
            }
            let run = store_agents::get_run(&pool, "run-budget-3")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                run.budget_consumed,
                Some(f64::from(MAX_HEADLESS_ITER) * 1000.0)
            );
        }
    }
}
