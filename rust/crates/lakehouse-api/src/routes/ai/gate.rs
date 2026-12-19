//! The copilot's dispatch-site gate: enforces both the Ask-mode
//! read-only restriction and the calling principal's `resource:action`
//! permissions, for EVERY tool call about to execute.
//!
//! This replaces the old `WRITE_TOOLS: [&str; 5]` array + `write_tool_refusal`
//! pair that used to live directly in `ai.rs`: the same semantics for
//! Ask-mode, plus (T0.2 of the copilot-operations-handover plan) a second
//! check so the copilot can never let a principal execute a tool whose
//! equivalent console route they could not call.
//!
//! ## Role-impact table (T0.2, current seed data — `0002_seed_identity.sql`)
//!
//! Wiring [`ToolSpec::permission`](super::registry::ToolSpec::permission)
//! into this gate is a real, visible behaviour change for six of the seven
//! seeded roles, because only Platform Admin (`*:*`) and Dashboard Viewer
//! (`dashboard:read`) hold any `dashboard:*` grant, and only Platform Admin
//! holds `dashboard:write`:
//!
//! | Role | Loses copilot access to | Keeps |
//! | --- | --- | --- |
//! | Analyst (`query:read, catalog:read, lineage:read`) | `describe_mart`, `list_charts`, `list_boards`, `suggest_dashboard`, `set_board_view_filters` (need `dashboard:read`); `create_chart`/`update_chart`/`create_board`/`delete_chart`/`rename_board`/`delete_board`/`arrange_board`/`move_chart`/`save_board_filters` (need `dashboard:write`) | `run_sql`, `list_datasets`, `describe_dataset`, `get_lineage` |
//! | Data Scientist (`query:read, feature:write, notebook:run`) | same dashboard tools as Analyst | `run_sql`, `list_datasets`, `describe_dataset` |
//! | Approver (`agent:approve, policy:review`) | all dashboard tools; also `run_sql`/`list_datasets`/etc (no `query:read`/`catalog:read`) | — |
//! | Governance Admin (`policy:*, residency:*, audit:read`) | all dashboard tools; data tools too (no `query:read`/`catalog:read`/`lineage:read`) | — |
//! | Data Engineer (`pipeline:*, catalog:write, connector:manage`) | all dashboard tools | `trigger_lakehouse_build`, `get_build_status` (`pipeline:*`) |
//! | Dashboard Viewer (`dashboard:read`) | dashboard **writes** only (incl. the five new write tools) | `describe_mart`, `list_charts`, `list_boards`, `suggest_dashboard`, `set_board_view_filters` |
//! | Platform Admin (`*:*`) | nothing | everything |
//!
//! This is **correct** — it matches exactly what each role can already do
//! through the console (`POST /api/dashboard/specs` requires
//! `dashboard:write`, `policy.rs:226`) — but it is a visible regression in
//! what the copilot could do a moment ago, when it had no permission check
//! at all. Granting `dashboard:read` (or `dashboard:write`) more widely to
//! restore copilot dashboard access for these roles is a deliberate,
//! separate product decision — **not** made by this change. Do not add
//! role grants to work around this table.
//!
//! ## The vulnerability this closes
//!
//! Before this change, `run_tool` executed every tool with no permission
//! check at all — only the Ask/Build mode split gated writes. Since
//! `POST /api/dashboard/specs` (`create_chart`'s console equivalent)
//! requires `dashboard:write`, and only Platform Admin holds it, **an
//! Analyst who is refused a chart in the console (403) could create the
//! same chart by asking the copilot in Build mode** — the copilot was an
//! unguarded privilege-escalation path around `POLICY_TABLE`. See
//! [`tests::analyst_cannot_create_chart_the_console_would_refuse`] for the
//! regression test.

use lakehouse_auth::PermissionSet;
use lakehouse_store::PgPool;
use lakehouse_store::agents::{self as store_agents, NewApprovalRequest};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::registry::{Risk, ToolSpec};

/// The Ask-mode refusal shape (unchanged from before T0.2) — the model
/// sees this exact JSON when it (or a forged/XML-extracted call) tries a
/// non-[`Read`](Risk::Read) tool in `mode: "ask"`.
fn ask_mode_refusal(tool_name: &str) -> Value {
    json!({
        "error": "refused: Ask mode cannot run a tool that changes anything; switch to Build mode",
        "refused": true,
        "tool": tool_name,
    })
}

/// The new permission-refusal shape (T0.2): the caller is authenticated
/// (`POST /api/ai/chat` is `Policy::RequiresAuth`) but their merged
/// [`PermissionSet`] lacks the tool's required `resource:action`.
fn permission_refusal(tool_name: &str, required: &str) -> Value {
    json!({
        "error": format!(
            "refused: this user lacks the '{required}' permission this tool needs"
        ),
        "refused": true,
        "tool": tool_name,
        "reason": "permission",
        "required": required,
    })
}

/// T0.4: the pending-confirmation shape for a [`Risk::WriteLow`] tool call
/// that did not carry `"confirmed": true` in its arguments. The model
/// relays this to the user; the frontend renders `summary` with a Confirm /
/// Cancel pair, and Confirm re-sends the SAME call (via
/// `POST /api/ai/tool`, [`super::tool_call`]) with `confirmed: true` merged
/// into `args`. Nothing executes when this is returned.
fn needs_confirmation(spec: &ToolSpec, args: &Map<String, Value>) -> Value {
    json!({
        "needs_confirmation": true,
        "tool": spec.name,
        "args": args,
        "summary": summary_for(spec, args),
    })
}

/// T0.5: [`decide`]'s internal signal for a [`Risk::WriteHigh`] call that
/// has passed both the ask-mode and permission checks. This is NEVER
/// returned to the model/frontend as-is — it only tells the caller (the
/// chat loop / `POST /api/ai/tool`) "create the approval now, then build
/// the real `needs_approval` response" (see [`create_write_high_approval`]
/// and [`is_write_high_pending`]). Kept as a `decide`-produced value
/// (rather than a third enum variant) so `decide` stays a single pure,
/// synchronous function — approval creation is an async database write
/// and does not belong inside it.
fn write_high_pending_marker(tool_name: &str) -> Value {
    json!({
        "__write_high_pending__": true,
        "tool": tool_name,
    })
}

/// `true` for exactly the marker [`write_high_pending_marker`] produces —
/// distinguishes "this call needs a real `WriteHigh` approval created" from
/// every other [`decide`] result (a genuine refusal, or `needs_confirmation`).
#[must_use]
pub fn is_write_high_pending(value: &Value) -> bool {
    value.get("__write_high_pending__").and_then(Value::as_bool) == Some(true)
}

/// A short, deterministic English reason sentence for a [`Risk::WriteHigh`]
/// approval request — the same "never ask the LLM" discipline as
/// [`summary_for`], with its own match arms since a `WriteHigh` tool's
/// phrasing reads differently from a `WriteLow` confirmation. The console is
/// English; a sentence a person reads on an approval card must be too
/// (`AI-31`, D11).
fn reason_for_write_high(spec: &ToolSpec, args: &Map<String, Value>) -> String {
    let s = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("");
    match spec.name {
        // BI-18 part C, part 2: a deleted chart goes to the trash, not away.
        "delete_chart" => format!(
            "Moves chart {} from its dashboard to the trash; it can be restored for 30 days.",
            s("id")
        ),
        "delete_calculated_field" => format!("Deletes calculated field {} permanently.", s("id")),
        // BI-18 part C, part 2: a deleted board and its charts go to the
        // trash, not away.
        "delete_board" => format!(
            "Moves dashboard {} and every chart on it to the trash; they can be restored for 30 days.",
            s("id")
        ),
        "delete_metric" => format!("Deletes metric {} permanently.", s("id")),
        "create_report_subscription" | "update_report_subscription" => {
            let others = args
                .get("recipients")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let outside: Vec<&str> = args
                .get("recipients")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|r| r.get("email").and_then(Value::as_str))
                .collect();
            let board_or_id = if s("board").is_empty() {
                s("id")
            } else {
                s("board")
            };
            let outside_list = if outside.is_empty() {
                "none".to_owned()
            } else {
                outside.join(", ")
            };
            if spec.name == "create_report_subscription" {
                format!(
                    "Sends dashboard {board_or_id} as a scheduled report to {others} recipient(s) besides the requester (outside addresses: {outside_list}). Recipients see the data as the requester may see it, not as you may."
                )
            } else {
                format!(
                    "Changes scheduled report {board_or_id} so it goes to {others} recipient(s) besides the requester (outside addresses: {outside_list}). Recipients see the data as the requester may see it, not as you may."
                )
            }
        }
        "delete_report_subscription" => {
            format!("Deletes scheduled report {} permanently.", s("id"))
        }
        // BI-18 part D (T4): a deleted report goes to the trash, a template away.
        "delete_report" => format!(
            "Moves report {} to the trash; it can be restored for 30 days.",
            s("id")
        ),
        "delete_template" => format!(
            "Deletes dashboard template {} permanently; dashboards created from it remain.",
            s("id")
        ),
        "delete_tab" => format!(
            "Deletes tab {} from dashboard {}; its charts move to the first tab.",
            s("tab"),
            s("board")
        ),
        // BI-26 slice 2 D9: the two WriteHigh embed tools. The first says who
        // can reach the dashboard after it, the second what a viewer may change.
        "enable_embed" | "set_embed_filter_modes" => embed_write_high_reason(spec.name, args),
        "run_bronze_maintenance" => "Runs Bronze maintenance: permanently deletes orphaned Iceberg data and manifest files (not a dry run)."
            .to_owned(),
        "kill_query" => format!(
            "Stops ClickHouse query {} by force (a real KILL QUERY).",
            s("id")
        ),
        _ => format!(
            "{} is a high-risk action; it runs only after a human approves it in Approvals.",
            spec.name
        ),
    }
}

/// The reason sentence of `create_public_link` (`AI-11` decision 1), split
/// out of [`reason_for_write_high`] because it is the one arm that reads
/// state: the card says WHICH of the two the call does — a new link, or the
/// live link keeping its address — because the two read differently to
/// whoever is asked to approve. The live check is the store's row, the same
/// one `put_link` acts on at execution (which re-reads it: the route's own
/// check stays authoritative). With no database the honest sentence is the
/// one that covers both; the approval step refuses anyway when nothing can
/// be stored.
async fn public_link_reason(
    pg: Option<&lakehouse_store::PgPool>,
    args: &Map<String, Value>,
) -> String {
    let board = args
        .get("board")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let days = args
        .get("days")
        .and_then(Value::as_i64)
        .filter(|d| (1..=30).contains(d))
        .unwrap_or(30);
    let live = match pg {
        Some(pool) => lakehouse_store::public_links::get_for_board(pool, board)
            .await
            .ok()
            .flatten()
            .is_some_and(|link| link.expires_at > time::OffsetDateTime::now_utc()),
        None => false,
    };
    if live {
        format!(
            "Moves dashboard {board}'s public link to expire in {days} days. The link keeps its address; anyone who has it can still open the dashboard."
        )
    } else {
        format!(
            "Makes a new link for dashboard {board}: anyone with its address can open the dashboard, until it expires in {days} days or someone ends it."
        )
    }
}

/// The two `WriteHigh` embed tools' sentences (`BI-26` slice 2 D9): the sites
/// `enable_embed` adds and who can then reach the dashboard, and each column
/// `set_embed_filter_modes` sets with what an embed's viewer may change. Split
/// out of [`reason_for_write_high`] to keep its match within the line limit.
/// English, the console's language (`AI-31`, D11).
fn embed_write_high_reason(name: &str, args: &Map<String, Value>) -> String {
    let board = args
        .get("board")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if name == "enable_embed" {
        let sites: Vec<&str> = args
            .get("sites")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        return format!(
            "Makes dashboard {board} embeddable on {}. Anyone whose server signs a token for that site can show this dashboard as a fixed viewer role.",
            if sites.is_empty() {
                "(no site yet)".to_owned()
            } else {
                sites.join(", ")
            }
        );
    }
    let modes: Vec<String> = args
        .get("modes")
        .and_then(Value::as_object)
        .map(|modes| {
            modes
                .iter()
                .map(|(column, mode)| format!("{} {}", column, mode.as_str().unwrap_or("?")))
                .collect()
        })
        .unwrap_or_default();
    format!(
        "Sets the embed filter modes of dashboard {board}: {}. An embed viewer can change an editable filter.",
        if modes.is_empty() {
            "(no filter yet)".to_owned()
        } else {
            modes.join(", ")
        }
    )
}

/// The generic risk statement stored on a `WriteHigh` approval: it tells the
/// reader the action cannot be undone once executed. English, the console's
/// language (`AI-31`, D11).
///
/// Today it is the sentence [`risk_for_write_high`] gives every `WriteHigh`
/// tool except `delete_chart`, `delete_board`, `delete_report`,
/// `pause_pipeline` and `set_embed_filter_modes` — a deleted chart, board or
/// report goes to the trash and can be restored, a paused pipeline runs again
/// after a resume, and the embed filter modes can be set again; so they get
/// [`WRITE_HIGH_RISK_TRASHED_CHART`], [`WRITE_HIGH_RISK_TRASHED_BOARD`],
/// [`WRITE_HIGH_RISK_TRASHED_REPORT`], [`WRITE_HIGH_RISK_PAUSED_PIPELINE`] and
/// [`WRITE_HIGH_RISK_EMBED_FILTER_MODES`] instead;
/// [`risk_for_write_high`] picks between the sentences (`AI-1`, `BI-18` part D).
const WRITE_HIGH_RISK: &str = "High-risk action: it cannot be undone once it runs.";

/// The risk statement for `delete_chart`: the chart is not gone, it is in the
/// trash and can be restored, so the generic sentence would contradict the
/// reason on the very same approval card (`AI-1`).
///
/// The `30` is the trash's retention, `lakehouse_bi::trash::RETENTION_DAYS`
/// (30 days). It is a literal because [`risk_for_write_high`] returns a
/// `&'static str` and a `u32` cannot be interpolated into one; the approval
/// stores the sentence as it stands (`NewApprovalRequest.risk` is a `&str`).
/// The constant is named here so the two are changed together.
const WRITE_HIGH_RISK_TRASHED_CHART: &str =
    "High-risk action: the chart goes to the trash and can be restored for 30 days.";

/// The risk statement for `delete_board`: the board and its charts are not
/// gone, they are in the trash and can be restored, so the generic sentence
/// would contradict the reason on the very same approval card (`AI-1`).
///
/// The `30` is the trash's retention, `lakehouse_bi::trash::RETENTION_DAYS`
/// (30 days). It is a literal because [`risk_for_write_high`] returns a
/// `&'static str` and a `u32` cannot be interpolated into one; the approval
/// stores the sentence as it stands (`NewApprovalRequest.risk` is a `&str`).
/// The constant is named here so the two are changed together.
const WRITE_HIGH_RISK_TRASHED_BOARD: &str = "High-risk action: the dashboard and its charts go to the trash and can be restored for 30 days.";

/// The risk statement for `delete_report` (`BI-18` part D): the report is not
/// gone, it is in the trash and can be restored, so the generic sentence would
/// contradict the reason on the very same approval card (as for `AI-1`).
///
/// The `30` is the trash's retention, `lakehouse_bi::trash::RETENTION_DAYS`
/// (30 days), a literal for the reason given at
/// [`WRITE_HIGH_RISK_TRASHED_CHART`].
const WRITE_HIGH_RISK_TRASHED_REPORT: &str =
    "High-risk action: the report goes to the trash and can be restored for 30 days.";

/// The risk statement for `pause_pipeline`: the pipeline only stops running
/// until `resume_pipeline` starts it again, so the generic sentence would be
/// false (`AI-1`).
///
/// Both tools call the console's own handlers (`routes::pipelines::pause` and
/// `routes::pipelines::resume`), and each writes the same state back: the
/// pipeline's status, its Dagster schedule, the chained-pipeline sensor and
/// the orchestrator reload. The constant is named here so it is changed
/// together with [`risk_for_write_high`].
const WRITE_HIGH_RISK_PAUSED_PIPELINE: &str =
    "High-risk action: the pipeline stops running until it is resumed.";

/// The risk statement for `set_embed_filter_modes`: the modes are an event in
/// `console.bi_board_embed_event` where the newest event wins, so they can be
/// set again, or reset, at any time; the generic sentence would be false
/// (`AI-1`).
///
/// The constant is named here so it is changed together with
/// [`risk_for_write_high`].
const WRITE_HIGH_RISK_EMBED_FILTER_MODES: &str =
    "High-risk action: changes the filters locked for embeds; they can be set again at any time.";

/// The risk statement for `create_public_link` (`AI-11`): the generic
/// "cannot be undone" sentence would be false — a link ends when it expires,
/// when someone revokes it, or when an administrator switches public links
/// off. What makes the call high-risk is what the link DOES while it is
/// live: anyone with the address can open the dashboard.
const WRITE_HIGH_RISK_PUBLIC_LINK: &str = "High-risk action: the dashboard becomes open to anyone with the link's address, until it expires or someone ends it.";

/// The risk sentence stored on a `WriteHigh` approval, chosen per tool.
///
/// One sentence for every tool hid the mismatch: `delete_chart`,
/// `delete_board` and `delete_report` go to the trash and stay restorable,
/// `pause_pipeline` runs again after a `resume_pipeline`, and
/// `set_embed_filter_modes` can be set again, so the generic "cannot be
/// undone" sentence contradicted the reason line on the same card (`AI-1`).
/// Every other `WriteHigh` tool keeps [`WRITE_HIGH_RISK`] word for word.
///
/// `pub(in crate::routes)`: the headless agent run (`routes::agents`) stores
/// the same sentence on the approval it creates, so there is one source for
/// it (`AGENTS.md` rule 4).
pub(in crate::routes) fn risk_for_write_high(spec: &ToolSpec) -> &'static str {
    match spec.name {
        "delete_chart" => WRITE_HIGH_RISK_TRASHED_CHART,
        "delete_board" => WRITE_HIGH_RISK_TRASHED_BOARD,
        // BI-18 part D (OPS-32 merge, aligned with #525): a deleted report goes
        // to the trash too, so its card says so, as its reason line does.
        "delete_report" => WRITE_HIGH_RISK_TRASHED_REPORT,
        "pause_pipeline" => WRITE_HIGH_RISK_PAUSED_PIPELINE,
        "set_embed_filter_modes" => WRITE_HIGH_RISK_EMBED_FILTER_MODES,
        // AI-11: a link anyone can open until it expires or someone ends it,
        // so the generic "cannot be undone" sentence would be false.
        "create_public_link" => WRITE_HIGH_RISK_PUBLIC_LINK,
        _ => WRITE_HIGH_RISK,
    }
}

/// T0.5: the real approvals-inbox flow for a [`Risk::WriteHigh`] call that
/// [`decide`] has already flagged with [`write_high_pending_marker`] (mode
/// and permission checks already passed). Creates the linked `agent_run`
/// (`waiting_approval`, attributed to `emp-copilot`) + `approval_item`
/// (`pending`) pair and returns the `needs_approval` JSON the model/frontend
/// see — **nothing executes here or until a human approves it** (see
/// `routes::agents::decide_approval`).
///
/// `redacted_args` MUST already be redacted (plan invariant 5 — see
/// `super::audit::redact`); this function stores them verbatim into
/// `approval_item.evidence` and the linked run's stored tool call.
///
/// With no Postgres pool configured, this fails closed: a `refused` result
/// is returned and NOTHING is created — there is nowhere durable to put an
/// approval a human could later see and act on, so silently allowing the
/// call through would be worse than refusing it.
///
/// `requested_by` is the human who ASKED for the call, when a person did
/// (`SEC-57`): the signed-in principal's `app_user.id` for the chat loop
/// and `POST /api/ai/tool`. It is written to
/// `approval_item.requested_by_user_id` so the API can refuse the requester
/// deciding their own request (`routes::agents::refuse_own_request`).
/// `None` when no human asked — a service identity, or a call with no
/// principal at all. The column's foreign key points at `app_user`, so a
/// service identity's id must never be written there.
pub async fn create_write_high_approval(
    pg: Option<&PgPool>,
    actor: &str,
    spec: &ToolSpec,
    raw_args: &Map<String, Value>,
    redacted_args: &Value,
    resource_id: Option<&str>,
    requested_by: Option<Uuid>,
) -> Value {
    let Some(pool) = pg else {
        return json!({
            "error": "refused: approvals are unavailable (no Postgres configured)",
            "refused": true,
            "tool": spec.name,
        });
    };
    let reason = match spec.name {
        // AI-11 decision 1: this arm reads state, so it is an async arm.
        "create_public_link" => public_link_reason(pg, raw_args).await,
        _ => reason_for_write_high(spec, raw_args),
    };
    let req = NewApprovalRequest {
        tool: spec.name,
        actor,
        resource: resource_id,
        reason: &reason,
        risk: risk_for_write_high(spec),
        redacted_args,
        requested_by,
    };
    match store_agents::create_pending_approval(pool, req).await {
        Ok(created) => json!({
            "needs_approval": true,
            "approval_id": created.approval_id,
            "run_id": created.run_id,
            "tool": spec.name,
            "summary": reason,
        }),
        Err(err) => {
            tracing::warn!(
                %err,
                tool = spec.name,
                "copilot: failed to create WriteHigh approval; refusing the call"
            );
            json!({
                "error": "refused: the approval request could not be created",
                "refused": true,
                "tool": spec.name,
            })
        }
    }
}

/// The `trigger_pipeline` arm of [`summary_for`], split out because it is
/// the only arm that inspects a nested argument rather than reading a flat
/// key. F2.9 (PR #59 review, `plans/pipelines/day-1-fixes/
/// f2-tenant-scope-and-run-config.md` Part D): the pre-F2.9 gate had no
/// `trigger_pipeline` arm, so the user confirmed a call without seeing WHICH
/// pipeline the copilot was about to run, or whether it carried a `runConfig`
/// override (the latter being the operationally interesting half, because a
/// non-default config is what elevates the tool's risk to `WriteHigh` — see
/// [`effective_risk`]).
///
/// The format follows the same English one-liner shape every other
/// `WriteLow` arm produces, with the pipeline id and the top-level keys of
/// `runConfig` when one was supplied. Listing the KEYS (not the values)
/// matches [`crate::routes::pipelines::record_pipeline_audit`]'s own
/// `configKeys` audit shape, so the chat confirmation and the audit row agree
/// on what the run actually carried.
fn pipeline_summary(args: &Map<String, Value>) -> String {
    let s = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("");
    let pipeline_id = s("id");
    match args.get("runConfig") {
        Some(Value::Object(map)) => {
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            let keys_part = if keys.is_empty() {
                "with a runConfig that has no keys".to_owned()
            } else {
                format!("with runConfig ({})", keys.join(", "))
            };
            format!("Runs pipeline {pipeline_id} {keys_part}.")
        }
        _ => format!("Runs pipeline {pipeline_id} with its default configuration."),
    }
}

/// A short, deterministic English sentence — English is the console's
/// language (`AI-31`, D11) — describing exactly what a [`Risk::WriteLow`]
/// tool call is about to do, generated from the tool
/// name and its (not yet stripped of `confirmed`) arguments — NEVER from
/// asking the LLM, so the summary can't drift from what will actually
/// execute. One arm per `WriteLow` tool; an unlisted tool (there is none
/// today, but a future `WriteLow` addition that forgets to extend this
/// falls through here rather than failing to compile) gets a generic
/// fallback. The `trigger_pipeline` arm is the one whose summary the
/// user actually sees — it names the pipeline id and the top-level
/// keys of `runConfig` when one is supplied, because the
/// `WriteHigh`-elevation call ([`effective_risk`]) only fires when
/// `runConfig` is present, and a model confirming a call without
/// seeing those keys would be confirming in the dark.
/// The confirmation line of the two formatting tools (`BI-17` part A), apart from
/// [`summary_for`] to keep that match under clippy's line limit.
fn look_summary(name: &str, args: &Map<String, Value>) -> String {
    let get = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("");
    let or_same = |key: &str| {
        let v = get(key);
        if v.is_empty() { "unchanged" } else { v }
    };
    if name == "format_chart" {
        return format!(
            "Changes how chart {} looks (formats, colours, axes, reference lines).",
            get("chart")
        );
    }
    if name == "set_cache_rule" {
        let rule = match (get("rule"), args.get("minutes").and_then(Value::as_i64)) {
            ("minutes", Some(n)) => format!("remembered for {n} minutes"),
            ("fresh", _) => "always fresh".to_owned(),
            _ => "following the rule above it".to_owned(),
        };
        let (kind, id) = if get("chart").is_empty() {
            ("dashboard", get("board"))
        } else {
            ("chart", get("chart"))
        };
        return format!("Sets how long the results of {kind} {id} are remembered ({rule}).");
    }
    format!(
        "Sets the theme and font of dashboard {} (theme: {}, font: {}).",
        get("board"),
        or_same("theme"),
        or_same("font")
    )
}

/// The confirmation sentence of `set_pipeline_target_lag` (`AI-50`, QA
/// `LH-BLD-2-07`): plain words for a time target ("at most N minutes behind"),
/// a downstream target, or clearing the target lag. The tool used to fall
/// through to the generic `"… is ready: the user confirms it with the Confirm
/// button … does not go to Approvals."` text on the card.
fn target_lag_summary(args: &Map<String, Value>) -> String {
    let pipeline = args
        .get("pipeline")
        .and_then(Value::as_str)
        .unwrap_or("the pipeline");
    let clear = || {
        format!(
            "Clears the target lag of pipeline {pipeline}; it runs only on its schedule and triggers."
        )
    };
    match args.get("targetLag") {
        Some(Value::Null) => clear(),
        Some(Value::Object(target)) => match target.get("kind").and_then(Value::as_str) {
            Some("lag") => match target.get("minutes").and_then(Value::as_i64) {
                Some(minutes) => format!(
                    "Sets pipeline {pipeline} to stay at most {minutes} minutes behind its inputs."
                ),
                None => format!("Sets a time target lag on pipeline {pipeline}."),
            },
            Some("downstream") => format!(
                "Sets pipeline {pipeline} to a downstream target lag: it refreshes when its downstream readers need it."
            ),
            // QA AI-50 retest: the model sends `{}` (or a null/empty kind) to
            // clear, so an object without a known kind reads as a clear too.
            _ => clear(),
        },
        _ => format!("Sets or clears the target lag of pipeline {pipeline}."),
    }
}

/// The confirmation sentence of `arrange_board` and `save_board_filters`.
/// Split out of [`summary_for`] when the board tools of main met phase 3's tab
/// and look tools there and took it over the line limit (merge of main into
/// phase 3).
fn board_layout_summary(name: &str, args: &Map<String, Value>) -> String {
    let board = args.get("board").and_then(Value::as_str).unwrap_or("");
    if name == "arrange_board" {
        let n = args
            .get("tiles")
            .and_then(Value::as_object)
            .map_or(0, Map::len);
        return format!(
            "Rearranges {n} tiles on dashboard {board} (12-column grid; only the tiles named change)."
        );
    }
    let n = args
        .get("filters")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    format!("Saves {n} filters as the default of dashboard {board} for everyone.")
}

/// The confirmation sentence of the report tools (`RPT-1`): what is scheduled
/// and, in words, that it goes to the person alone (anything else is an approval).
/// `AI-44` (QA `LH-RPT-1-08`): it names the time the call will save, with the
/// product's default 08:00 applied when the model left the hour out.
fn report_summary(name: &str, args: &Map<String, Value>) -> String {
    let s = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("");
    let when = args
        .get("schedule")
        .and_then(super::tools::reports::schedule_phrase)
        .map_or_else(
            || "the same schedule".to_owned(),
            |phrase| match args.get("timeZone").and_then(Value::as_str) {
                Some(zone) if !zone.trim().is_empty() => format!("{phrase} ({})", zone.trim()),
                _ => format!("{phrase} (the report time zone)"),
            },
        );
    if name == "create_report_subscription" {
        format!(
            "Schedules dashboard {} as a report {when}, by email to you alone.",
            s("board")
        )
    } else {
        format!(
            "Changes scheduled report {} (no new recipients; the current ones stay or become fewer; {when}).",
            s("id")
        )
    }
}

/// The confirmation sentence of the two alert tools (`BI-37` D5): what is
/// watched — a chart, a metric or a mart aggregate — the condition and the
/// threshold when there is one, and where the message goes. Before this, both
/// fell to the generic fallback and a chart alert's card named neither the
/// chart nor the condition.
fn alert_summary(name: &str, args: &Map<String, Value>) -> String {
    let s = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("");
    let number = || {
        args.get("threshold")
            .and_then(Value::as_f64)
            .map_or_else(|| "-".to_owned(), |t| t.to_string())
    };
    let verb = if name == "create_alert_rule" {
        "Creates"
    } else {
        "Changes"
    };
    let watched = if !s("chart").is_empty() {
        let series = if s("series").is_empty() {
            String::new()
        } else {
            format!(", series \"{}\"", s("series"))
        };
        let rule = match s("condition") {
            "any_rows" => "when it shows rows".to_owned(),
            "below" => format!("when its value is below {}", number()),
            _ => format!("when its value is above {}", number()),
        };
        format!("chart {}{series}, {rule}", s("chart"))
    } else if !s("metric").is_empty() {
        format!("metric {} ({} {})", s("metric"), s("op"), number())
    } else if !s("mart").is_empty() {
        format!("{} {} {} ({})", s("mart"), s("measure"), s("agg"), s("op"))
    } else {
        format!("dashboard {}", s("board"))
    };
    let channel = if s("channel") == "email" {
        "email"
    } else {
        "webhook"
    };
    let target = if s("target").is_empty() {
        "your address".to_owned()
    } else {
        s("target").to_owned()
    };
    format!(
        "{verb} alert rule \"{}\" on {watched}, by {channel} to {target}.",
        s("name")
    )
}

/// The Confirm card's sentence for the report and template writes (`BI-18`
/// part D, T4): what is made or changed, and how many charts it places.
fn written_summary(name: &str, args: &Map<String, Value>) -> String {
    let s = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("");
    let charts = |key: &str| {
        args.get(key)
            .and_then(Value::as_array)
            .map_or(0, |b| b.iter().filter(|b| b["type"] == "chart").count())
    };
    match name {
        "create_report" => format!(
            "Creates report \"{}\" with {} chart(s) directly from the dashboard.",
            s("title"),
            charts("blocks")
        ),
        "update_report" => {
            let added = charts("append") + usize::from(!s("chart").trim().is_empty());
            if args.contains_key("blocks") {
                format!(
                    "Replaces all contents of report {} ({} chart(s)).",
                    s("id"),
                    charts("blocks")
                )
            } else if added > 0 || args.contains_key("append") {
                format!(
                    "Appends content to report {} ({added} new chart(s)).",
                    s("id")
                )
            } else {
                format!("Updates report {}.", s("id"))
            }
        }
        _ => format!(
            "Creates a new dashboard \"{}\" from template {}; this copy does not change the template.",
            s("name"),
            s("template")
        ),
    }
}

/// The `AI-31` (D14) tail of the `create_chart` card: when a chart has layers,
/// name every extra question's source so the person confirms all of them, not
/// just the chart's own mart. Empty for a single-question chart, so the card
/// keeps its one-line shape. Split out of [`summary_for`] to keep its match
/// within clippy's line limit.
fn create_chart_layers_part(args: &Map<String, Value>) -> String {
    let layers: Vec<String> = args
        .get("layers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|layer| {
            let l = |key: &str| layer.get(key).and_then(Value::as_str).unwrap_or("");
            if l("sqlSource").is_empty() {
                format!("mart {}", l("mart"))
            } else {
                format!("SQL source {}", l("sqlSource"))
            }
        })
        .collect();
    if layers.is_empty() {
        return String::new();
    }
    let noun = if layers.len() == 1 {
        "question"
    } else {
        "questions"
    };
    format!(
        ", with {} more {} from {}",
        layers.len(),
        noun,
        layers.join(", ")
    )
}

pub(crate) fn summary_for(spec: &ToolSpec, args: &Map<String, Value>) -> String {
    let s = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("");
    match spec.name {
        "trigger_lakehouse_build" => "Rebuilds the lakehouse (Bronze → Silver → Gold).".to_owned(),
        "trigger_pipeline" => pipeline_summary(args),
        "set_pipeline_target_lag" => target_lag_summary(args),
        "create_chart" => {
            // A chart reads either a mart or a dashboard SQL source; name
            // whichever one the call actually uses. The layers tail names
            // every extra question the card makes (`AI-31`, D14).
            let from = if s("sqlSource").is_empty() {
                format!("mart {}", s("mart"))
            } else {
                format!("SQL source {}", s("sqlSource"))
            };
            format!(
                "Creates a new chart \"{}\" ({}) from {from}{}.",
                s("title"),
                s("kind"),
                create_chart_layers_part(args)
            )
        }
        "update_chart" => format!(
            "Changes chart {} to \"{}\" ({}).",
            s("id"),
            s("title"),
            s("kind")
        ),
        "format_chart" | "set_dashboard_theme" | "set_cache_rule" => look_summary(spec.name, args),
        "create_board" => format!("Creates a new dashboard named \"{}\".", s("name")),
        "create_tab" => format!("Adds tab \"{}\" to dashboard {}.", s("title"), s("board")),
        "rename_tab" => format!(
            "Renames tab {} on dashboard {} to \"{}\".",
            s("tab"),
            s("board"),
            s("title")
        ),
        "move_charts_to_tab" => format!(
            "Moves charts to tab {} on dashboard {}.",
            s("tab"),
            s("board")
        ),
        "move_tab" => format!("Changes the order of the tabs on dashboard {}.", s("board")),
        "rename_board" => format!("Renames dashboard {} to \"{}\".", s("id"), s("name")),
        "arrange_board" | "save_board_filters" => board_layout_summary(spec.name, args),
        "move_chart" => format!("Moves chart {} to dashboard {}.", s("id"), s("board")),
        // AI-21: the card says what goes back and what the undo sends to the trash.
        "undo_last_change" => format!(
            "Takes dashboard {} back to how it was before the assistant's last change to it. Charts added since then go to the trash; metrics, parameters and alerts are not changed.",
            s("board")
        ),
        // BI-26 slice 2 D9: the Confirm card's text for the one embed write
        // that only narrows access.
        "withdraw_embed_tokens" => format!(
            "Withdraws every embed token of dashboard {}; tokens signed before now stop working.",
            s("board")
        ),
        // AI-11: ending a public link narrows access, so it is a Confirm; the
        // card says what the person is confirming, as every other arm does.
        "revoke_public_link" => format!(
            "Ends the public link of dashboard {}; anyone who has its address stops getting in.",
            s("board")
        ),
        "create_report_subscription" | "update_report_subscription" => {
            report_summary(spec.name, args)
        }
        "create_alert_rule" | "update_alert_rule" => alert_summary(spec.name, args),
        // BI-18 part D (T4): the Confirm card's text for the report and template writes.
        "create_report" | "update_report" | "create_dashboard_from_template" => {
            written_summary(spec.name, args)
        }
        "create_calculated_field" => format!(
            "Creates calculated field \"{}\" = {} (on {}).",
            s("name"),
            s("formula"),
            if s("sqlSource").is_empty() {
                format!("mart {}", s("mart"))
            } else {
                format!("SQL source {}", s("sqlSource"))
            }
        ),
        "update_calculated_field" => format!(
            "Changes the formula of calculated field {} to {}.",
            s("id"),
            s("formula")
        ),
        "create_metric" => format!(
            "Creates metric \"{}\" = {} (on {}).",
            s("name"),
            s("formula"),
            if s("sqlSource").is_empty() {
                format!("mart {}", s("mart"))
            } else {
                format!("SQL source {}", s("sqlSource"))
            }
        ),
        "update_metric" => format!(
            "Changes metric {} to {}; every chart that uses it changes too.",
            s("id"),
            s("formula")
        ),
        _ => format!(
            "{} is ready: the user confirms it with the Confirm button under this message. This is not an approval and does not go to Approvals.",
            spec.name
        ),
    }
}

/// Strips the `confirmed` key that [`decide`] reads out of a `WriteLow`
/// call's args before those args ever reach a tool body — no tool
/// implementation should see it as a real argument (T0.4). Safe to call on
/// args for ANY tool, not only `WriteLow` ones: a no-op when the key is
/// absent.
#[must_use]
pub fn strip_confirmed(args: &Map<String, Value>) -> Map<String, Value> {
    let mut out = args.clone();
    out.remove("confirmed");
    // `ownerId` is written only by the server, into the stored arguments of an
    // approval (`tools::reports::approval_args`, `RPT-1`); a model must not be
    // able to name the person a report is made as.
    out.remove("ownerId");
    out
}

/// Classifies a [`decide`]/[`decide_by_name`] result into the
/// `audit_event.outcome` string it corresponds to, for the "gate refused
/// or asked for confirmation, so there is no run to classify by success"
/// half of the audit story (`super::audit::record`'s callers use this for
/// `Some(refusal)`; the "actually ran" half is classified by the caller
/// from whether [`super::tools::run_tool`]'s result carries an `"error"`
/// key, matching the trace's existing `ok` computation).
#[must_use]
pub fn outcome_of(refusal: &Value) -> &'static str {
    if refusal.get("needs_confirmation").and_then(Value::as_bool) == Some(true) {
        "needs_confirmation"
    } else {
        "refused"
    }
}

/// D3: the dispatch-site enforcement of the tool registry's risk tier
/// **and** its required permission, called from inside the tool-execution
/// loop in [`super::chat`] for EVERY call about to be executed — not only
/// ones the model was offered in its `tools` schema. Advertising a
/// filtered tool list to the model (`ask` mode never lists non-`Read`
/// tools; [`super::registry::tool_schemas_for`] additionally drops tools
/// the principal lacks permission for) stops a well-behaved model from
/// choosing one, but does nothing about a `MiniMax` XML
/// `<invoke name="delete_chart">` embedded in free-form model text
/// (`parse_minimax_tool_calls` extracts calls from text unconditionally,
/// regardless of what was advertised) or a hallucinated `tool_calls`
/// entry — both reach the dispatch loop looking exactly like a legitimate
/// call. This function is the actual gate: `Some(refusal)` means "do not
/// call [`super::tools::run_tool`], return this JSON instead"; `None`
/// means the call is authorized for the current mode and principal, and
/// dispatch should proceed normally.
///
/// Checks run in order and the first that fails wins:
///
/// 1. Ask mode + non-[`Read`](Risk::Read) risk → [`ask_mode_refusal`]
///    (byte-identical to the pre-T0.2 behaviour; existing tests pin this).
/// 2. A non-empty [`ToolSpec::permission`] the principal's `perms` lacks →
///    [`permission_refusal`]. Checked for **every** risk tier, including
///    `Read` — a tool's permission requirement is not limited to writes
///    (e.g. `describe_mart` requires `dashboard:read`).
/// 3. Otherwise, `None` (allowed).
///
/// `perms: None` means "no principal was resolved for this request" —
/// see the module doc comment on the absent-principal decision. It is
/// treated as "authenticated but grants nothing": every tool with a
/// non-empty `permission` is refused, and every tool with an empty
/// `permission` (`""`, meaning "authenticated only" — see
/// [`ToolSpec::permission`]) is allowed, since `POST /api/ai/chat` itself
/// already requires authentication.
///
/// The refusal is a normal tool RESULT (`{"error": ..., "refused": true}`),
/// fed back into the conversation exactly like any other tool result — the
/// model sees it was denied and can tell the user, rather than the call
/// being dropped silently and the model assuming it happened.
///
/// An unregistered tool name is never refused here (`None`): it isn't a
/// write tool, it's not a tool at all, and `run_tool` reports it as
/// unrecognised instead.
///
/// # T0.4: risk-tier branching (checked last, only once mode+permission
/// both pass)
///
/// - [`Risk::Read`] → allowed (`None`).
/// - [`Risk::WriteLow`] → allowed if `args["confirmed"] == true`;
///   otherwise a [`needs_confirmation`] result — nothing executes, and the
///   model/frontend must resend the identical call with `confirmed: true`
///   (see `POST /api/ai/tool`, [`super::tool_call`]).
/// - [`Risk::WriteHigh`] → always [`write_high_pending_marker`] — an
///   internal signal, never returned to the model/frontend as-is, that
///   tells the caller to create a real approval via
///   [`create_write_high_approval`] (T0.5). This is deliberately NOT the
///   same as executing, and NOT the `WriteLow` confirmation path — a
///   `WriteHigh` call must never slip through by carrying `confirmed: true`.
#[cfg(test)]
#[must_use]
pub fn decide(
    is_build: bool,
    perms: Option<&PermissionSet>,
    spec: &ToolSpec,
    args: &Map<String, Value>,
) -> Option<Value> {
    decide_with(is_build, perms, spec, args, None, None, None)
}

/// The permission half of [`decide_with`], for `BI-37` D10: the global
/// permission, or — for a tool on `registry::DASHBOARD_SCOPED` — the caller's
/// own level `reach` on the dashboard the call acts on. `reach` is a fact the
/// server worked out before the gate (`tools::dashboard_reach`), never
/// something the model can set. A tool not on the list keeps the plain check,
/// so nothing else is widened.
#[must_use]
pub fn permission_granted(
    spec: &ToolSpec,
    perms: Option<&PermissionSet>,
    reach: Option<lakehouse_bi::access::Level>,
) -> bool {
    if spec.permission.is_empty() {
        return true;
    }
    // ADM-13 (D6), ADM-13 review round 1, S2: use shared assistant_reads helper
    // for query:read / catalog:read stand-in when holding assistant:ask.
    if spec.risk == Risk::Read && super::assistant_reads(perms, spec.permission) {
        return true;
    }
    if perms.is_some_and(|p| p.has(spec.permission)) {
        return true;
    }
    super::registry::reach_offers(spec.name, spec.permission, reach)
}

/// [`decide`] with a fact the server worked out about the call, which the
/// model cannot see or set. `RPT-1` review fix (BLOCKER) R2: for
/// `update_report_subscription`, `audience_needs_approval` says whether the
/// recipients the call leaves in place include anyone but the requester and the
/// call does more than narrow them (`tools::report_audience`, loaded before the
/// gate at every dispatch site). `None`: not worked out, the arguments alone
/// decide.
#[must_use]
pub fn decide_with(
    is_build: bool,
    perms: Option<&PermissionSet>,
    spec: &ToolSpec,
    args: &Map<String, Value>,
    audience_needs_approval: Option<bool>,
    reach: Option<lakehouse_bi::access::Level>,
    move_widens: Option<bool>,
) -> Option<Value> {
    // F2.9 (PR #59 review): the Ask-mode / permission gates check the
    // STATIC risk (a Read tool must never refuse in Ask mode regardless
    // of args), but the risk-tier branch at the bottom uses the
    // context-dependent [`effective_risk`] — so `trigger_pipeline` with
    // `runConfig` routes through the `WriteHigh` approval flow instead
    // of the `WriteLow` confirmation path. Ask mode is intentionally
    // unaffected: a non-Read call is refused in Ask mode whether the
    // tool is `WriteLow` or `WriteHigh` in this call.
    let effective = effective_risk_with(spec, args, audience_needs_approval, move_widens);
    if !is_build && effective != Risk::Read {
        return Some(ask_mode_refusal(spec.name));
    }
    if !permission_granted(spec, perms, reach) {
        return Some(permission_refusal(spec.name, spec.permission));
    }
    match effective {
        Risk::Read => None,
        Risk::WriteHigh => Some(write_high_pending_marker(spec.name)),
        Risk::WriteLow => {
            let confirmed = args.get("confirmed") == Some(&Value::Bool(true));
            if confirmed {
                None
            } else {
                Some(needs_confirmation(spec, args))
            }
        }
    }
}

/// F2.9 (PR #59 review): the effective risk tier for a tool call,
/// resolved from the static [`ToolSpec::risk`] PLUS any
/// context-dependent elevation the registry permits. Today exactly
/// one rule:
///
/// - `trigger_pipeline` with a `runConfig` is `WriteHigh`, not the
///   static `WriteLow`. A custom run config is the only way a
///   `pipeline:write` holder can drive an `ingest_job` or `agent_run_job`
///   with an arbitrary `connector_id` / `employee_id`, the resource
///   the dedicated routes gate on a stricter permission for
///   (`connector:manage` / `agent:manage`); the route layer refuses
///   the disallowed jobs at the config-shape check, but a model that
///   has not been steered away from the bad config still deserves a
///   `WriteHigh` approval before the run lands. The elevation is
///   per-call, not per-tool — a `trigger_pipeline` call without
///   `runConfig` keeps its `WriteLow` confirmation path, the same
///   posture every other config-less run has.
///
/// Pure: every input is passed in by the caller. The helper is
/// `pub` because the `decide` / `decide_by_name` arms in this module
/// consult it directly, and the tests in `mod tests` pin both
/// directions (with / without `runConfig`).
#[cfg(test)]
#[must_use]
pub fn effective_risk(spec: &ToolSpec, args: &Map<String, Value>) -> Risk {
    effective_risk_with(spec, args, None, None)
}

/// [`effective_risk`] with the server-side facts of [`decide_with`]. The
/// second fact is `move_chart`'s (`AI-11` decision 6):
/// `Some(true)` when moving the chart to the named board lists somebody new
/// or brings the starting point back, `Some(false)` for the same or narrower
/// audience, `None` when the comparison cannot be answered — or for every
/// other tool.
#[must_use]
pub fn effective_risk_with(
    spec: &ToolSpec,
    args: &Map<String, Value>,
    audience_needs_approval: Option<bool>,
    move_widens: Option<bool>,
) -> Risk {
    if spec.name == "trigger_pipeline" && matches!(args.get("runConfig"), Some(Value::Object(_))) {
        return Risk::WriteHigh;
    }
    // AI-11 decision 6: a move that widens who can see the chart waits for a
    // human's approval, like every other change that opens a dashboard to
    // somebody who cannot see it now. Fail closed: when the comparison
    // cannot be answered (a chart or a board that cannot be read), the call
    // gets the approval, never the bare confirm. A tool that is not
    // `move_chart` carries no such fact and is unaffected.
    if spec.name == "move_chart" && move_widens != Some(false) {
        return Risk::WriteHigh;
    }
    // RPT-1 / AI-10 (feature decision 10; product owner, 2026-10-17): a report
    // that goes only to the person asking is a confirmation; naming any other
    // recipient emails someone else, so that call waits for a human's approval.
    // Per call, not per tool, like `trigger_pipeline` above. A list that only
    // holds the empty array names nobody.
    let names_others = args
        .get("recipients")
        .and_then(Value::as_array)
        .is_some_and(|others| !others.is_empty());
    match (spec.name, audience_needs_approval) {
        // RPT-1 review fix (BLOCKER) R2: an update is judged by who ends up
        // receiving it, which the server looked up (the stored list when the
        // call names none), not by the recipients it names: a new chart sent to
        // a stored outside list is an approval; pausing or removing a recipient
        // is a Confirm.
        ("update_report_subscription", Some(needs)) => {
            if needs {
                return Risk::WriteHigh;
            }
        }
        ("create_report_subscription" | "update_report_subscription", _) if names_others => {
            return Risk::WriteHigh;
        }
        _ => {}
    }
    spec.risk
}

/// [`decide`] by tool name, looking the [`ToolSpec`] up via
/// [`super::registry::find`] first. An unregistered name is never refused
/// here either, matching [`decide`]'s own contract for that case.
#[must_use]
pub fn decide_by_name(
    is_build: bool,
    perms: Option<&PermissionSet>,
    tool_name: &str,
    args: &Map<String, Value>,
    audience_needs_approval: Option<bool>,
    reach: Option<lakehouse_bi::access::Level>,
    move_widens: Option<bool>,
) -> Option<Value> {
    let spec = super::registry::find(tool_name)?;
    decide_with(
        is_build,
        perms,
        spec,
        args,
        audience_needs_approval,
        reach,
        move_widens,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::routes::ai::registry;

    /// The five former `WRITE_TOOLS` names, kept here (rather than pulled
    /// from `registry::TOOLS` by risk) so this test independently
    /// pins down the set the gate must refuse — matching the original
    /// `WRITE_TOOLS` regression test.
    const WRITE_TOOLS: [&str; 5] = [
        "trigger_lakehouse_build",
        "create_chart",
        "update_chart",
        "delete_chart",
        "create_board",
    ];

    /// BI-17 part A / AI-8: the two formatting tools are `WriteLow` like `update_chart`.
    const FORMAT_TOOLS: [&str; 3] = ["format_chart", "set_dashboard_theme", "set_cache_rule"];

    /// A `PermissionSet` granting everything (`*:*`) — Platform Admin.
    fn admin_perms() -> PermissionSet {
        PermissionSet::parse("*:*")
    }

    /// A `PermissionSet` matching the seeded Analyst role.
    fn analyst_perms() -> PermissionSet {
        PermissionSet::parse("query:read, catalog:read, lineage:read")
    }

    fn spec(name: &str) -> &'static registry::ToolSpec {
        registry::find(name).expect("registered tool")
    }

    /// BI-17 part A / AI-8: the formatting tools wait for the chat's confirmation, do not execute
    /// without it, are refused to a user without `dashboard:write`, and (being `WriteLow`) need no approval.
    /// RPT-1 review fix (BLOCKER) R2: the audience fact, not the named
    /// recipients, decides an update; creating still goes by what it names.
    #[test]
    fn a_report_update_is_judged_by_the_servers_audience_fact_when_there_is_one() {
        let update = spec("update_report_subscription");
        let create = spec("create_report_subscription");
        let none = no_args();
        assert_eq!(
            effective_risk_with(update, &none, Some(true), None),
            Risk::WriteHigh
        );
        assert_eq!(
            effective_risk_with(update, &none, Some(false), None),
            Risk::WriteLow
        );
        // Without the fact the arguments decide, as before.
        assert_eq!(
            effective_risk_with(update, &none, None, None),
            Risk::WriteLow
        );
        let mut named = Map::new();
        named.insert("recipients".to_owned(), json!([{ "email": "a@b.example" }]));
        assert_eq!(
            effective_risk_with(update, &named, None, None),
            Risk::WriteHigh
        );
        // The fact says narrowing: naming a subset is a Confirm.
        assert_eq!(
            effective_risk_with(update, &named, Some(false), None),
            Risk::WriteLow
        );
        assert_eq!(
            effective_risk_with(create, &named, Some(false), None),
            Risk::WriteHigh
        );
        assert_eq!(
            effective_risk_with(create, &none, None, None),
            Risk::WriteLow
        );
    }

    #[test]
    fn the_formatting_tools_need_confirmation_and_dashboard_write() {
        let admin = admin_perms();
        let editor = PermissionSet::parse("dashboard:read, dashboard:write");
        let reader = PermissionSet::parse("dashboard:read");
        for name in FORMAT_TOOLS {
            let mut args = Map::new();
            args.insert("chart".to_owned(), json!("c1"));
            args.insert("board".to_owned(), json!("b1"));
            let pending =
                decide(true, Some(&editor), spec(name), &args).expect("must wait for confirmation");
            assert_eq!(pending["needs_confirmation"], json!(true), "{name}");
            assert!(
                pending["summary"]
                    .as_str()
                    .is_some_and(|s| s.contains("c1") || s.contains("b1")),
                "{name}"
            );
            assert_eq!(
                decide(true, Some(&admin), spec(name), &confirmed_args()),
                None,
                "{name}"
            );
            let refused =
                decide(true, Some(&reader), spec(name), &confirmed_args()).expect("refused");
            assert!(
                refused.get("needs_confirmation").is_none() && refused.get("error").is_some(),
                "{name}: {refused}"
            );
            let ask = decide(false, Some(&admin), spec(name), &confirmed_args())
                .expect("refused in ask mode");
            assert!(ask.get("error").is_some(), "{name}");
        }
    }

    #[test]
    fn create_chart_confirmation_names_the_sql_source_when_one_is_used() {
        let mut args = Map::new();
        args.insert("title".to_owned(), Value::from("T"));
        args.insert("kind".to_owned(), Value::from("bar"));
        args.insert("sqlSource".to_owned(), Value::from("s_1234abcd"));
        assert_eq!(
            summary_for(spec("create_chart"), &args),
            "Creates a new chart \"T\" (bar) from SQL source s_1234abcd."
        );
        args.remove("sqlSource");
        args.insert("mart".to_owned(), Value::from("mart_x"));
        assert_eq!(
            summary_for(spec("create_chart"), &args),
            "Creates a new chart \"T\" (bar) from mart mart_x."
        );
    }

    /// An empty args map — the common case for tests that don't care about
    /// `confirmed` (ask-mode and permission checks run before the
    /// risk-tier branch, so they're unaffected by it).
    fn no_args() -> Map<String, Value> {
        Map::new()
    }

    /// `{"confirmed": true}` — what a resent `WriteLow` call carries after
    /// the user hits Confirm (T0.4).
    fn confirmed_args() -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("confirmed".to_owned(), json!(true));
        m
    }

    /// D3: a forged write-tool invocation (whether a hallucinated
    /// `tool_calls` entry or a `MiniMax` XML `<invoke>` the model was never
    /// offered — [`decide`] doesn't care how the call arrived, only its
    /// name and the current mode) is refused, not executed, in `ask` mode,
    /// for a principal who otherwise has every permission.
    #[test]
    fn write_tool_is_refused_in_ask_mode() {
        let perms = admin_perms();
        for name in WRITE_TOOLS {
            let refused = decide(false, Some(&perms), spec(name), &no_args())
                .expect("write tool must be refused");
            assert_eq!(refused["refused"], json!(true));
            assert_eq!(refused["tool"], json!(name));
            assert!(refused.get("error").is_some());
            assert!(
                refused.get("reason").is_none(),
                "ask-mode refusal must not carry a permission `reason`"
            );
        }
    }

    /// T0.4: the same forged call, replayed in `mode: "build"` (the
    /// write-capable mode) with a principal that has every permission, is
    /// authorized for the four `WriteLow` tools ONLY once `confirmed: true`
    /// is present — [`decide`] returns `None` and dispatch proceeds to
    /// `run_tool` normally. `delete_chart` (`WriteHigh`) is covered
    /// separately: it is never allowed by this path.
    #[test]
    fn write_low_tool_confirmed_is_allowed_in_build_mode_for_admin() {
        let perms = admin_perms();
        for name in [
            "trigger_lakehouse_build",
            "create_chart",
            "update_chart",
            "create_board",
        ] {
            assert_eq!(
                decide(true, Some(&perms), spec(name), &confirmed_args()),
                None,
                "{name} must be allowed to dispatch in build mode for an admin once confirmed"
            );
        }
    }

    /// T0.4: a `WriteLow` call in build mode for an admin, WITHOUT
    /// `confirmed: true`, executes nothing — it gets the
    /// `needs_confirmation` shape instead of `None`.
    #[test]
    fn write_low_tool_without_confirmed_needs_confirmation_and_does_not_execute() {
        let perms = admin_perms();
        for name in [
            "trigger_lakehouse_build",
            "create_chart",
            "update_chart",
            "create_board",
        ] {
            let result = decide(true, Some(&perms), spec(name), &no_args())
                .expect("unconfirmed WriteLow call must not return None (i.e. must not execute)");
            assert_eq!(result["needs_confirmation"], json!(true));
            assert_eq!(result["tool"], json!(name));
            assert_eq!(result["args"], json!(no_args()));
            let summary = result["summary"]
                .as_str()
                .expect("summary must be a string");
            assert!(!summary.is_empty(), "{name} must have a non-empty summary");
        }
    }

    /// T0.4: `confirmed: false` (present but not `true`) is treated
    /// identically to absent — still needs confirmation.
    #[test]
    fn write_low_tool_confirmed_false_still_needs_confirmation() {
        let perms = admin_perms();
        let mut args = Map::new();
        args.insert("confirmed".to_owned(), json!(false));
        let result =
            decide(true, Some(&perms), spec("create_board"), &args).expect("must not execute");
        assert_eq!(result["needs_confirmation"], json!(true));
    }

    /// T0.4: the `create_chart` summary is generated deterministically from
    /// its own args (title/kind/mart), not the LLM.
    #[test]
    fn create_chart_summary_reflects_its_own_args() {
        let perms = admin_perms();
        let mut args = Map::new();
        args.insert("title".to_owned(), json!("Kunjungan Harian"));
        args.insert("kind".to_owned(), json!("bar"));
        args.insert("mart".to_owned(), json!("mart_wisman"));
        let result =
            decide(true, Some(&perms), spec("create_chart"), &args).expect("must not execute");
        let summary = result["summary"].as_str().expect("summary string");
        assert!(summary.contains("Kunjungan Harian"));
        assert!(summary.contains("bar"));
        assert!(summary.contains("mart_wisman"));
    }

    /// The card the person confirms shows this sentence. The model reads the
    /// chart's definition from its own `definition` key, so the sentence must
    /// not change with it: a change here is a change to the card.
    #[test]
    fn the_create_chart_card_summary_keeps_its_exact_text() {
        let perms = admin_perms();
        let mut args = Map::new();
        args.insert("title".to_owned(), json!("Kunjungan Harian"));
        args.insert("kind".to_owned(), json!("bar"));
        args.insert("mart".to_owned(), json!("mart_wisman"));
        args.insert("dimension".to_owned(), json!("provinsi"));
        args.insert("limit".to_owned(), json!(10));
        let result =
            decide(true, Some(&perms), spec("create_chart"), &args).expect("must not execute");
        assert_eq!(
            result["summary"],
            json!("Creates a new chart \"Kunjungan Harian\" (bar) from mart mart_wisman.")
        );
        args.remove("mart");
        args.insert("sqlSource".to_owned(), json!("s_1"));
        let result =
            decide(true, Some(&perms), spec("create_chart"), &args).expect("must not execute");
        assert_eq!(
            result["summary"],
            json!("Creates a new chart \"Kunjungan Harian\" (bar) from SQL source s_1.")
        );
    }

    /// F2.9 (PR #59 review, `plans/pipelines/day-1-fixes/
    /// f2-tenant-scope-and-run-config.md` Part D): `trigger_pipeline`'s
    /// gate summary names the id AND the top-level keys of `runConfig`
    /// when one is supplied — a model that did not see the id or the
    /// config keys in its confirmation was confirming in the dark. The
    /// arm follows the existing English one-liner shape
    /// ([`summary_for`]'s other `WriteLow` arms) so a UI rendering one
    /// arm renders the other the same way.
    ///
    /// **Planned**: removing the `trigger_pipeline` arm from
    /// `summary_for` makes the test fall through to the generic
    /// `"{} is ready: …"` summary — a body that names neither the id
    /// nor the keys.
    #[test]
    fn trigger_pipeline_summary_names_the_id_and_runconfig_keys() {
        let mut args = Map::new();
        args.insert("id".to_owned(), json!("pl-orders-hourly"));
        args.insert(
            "runConfig".to_owned(),
            json!({ "resources": {}, "execution": { "config": { "in_process": true } } }),
        );
        let summary = summary_for(spec("trigger_pipeline"), &args);
        assert!(
            summary.contains("pl-orders-hourly"),
            "summary must name the pipeline id: {summary:?}"
        );
        // Top-level KEYS are listed (not values); the audit row carries
        // the same shape via [`record_pipeline_audit`]'s
        // `configKeys` column, so chat + audit agree on what the
        // call carried.
        assert!(
            summary.contains("execution") && summary.contains("resources"),
            "summary must list the top-level runConfig keys: {summary:?}"
        );
    }

    /// `AI-44` (QA `LH-RPT-1-08`): a weekly report call with no hour states
    /// the product default 08:00 in the Confirm card, and a given time zone
    /// travels with the phrase.
    #[test]
    fn a_report_schedule_without_an_hour_states_the_default_time_on_the_card() {
        let mut args = Map::new();
        args.insert("board".to_owned(), json!("b_1"));
        args.insert(
            "schedule".to_owned(),
            json!({ "kind": "weekly", "weekday": 1 }),
        );
        let summary = summary_for(spec("create_report_subscription"), &args);
        assert!(
            summary.contains("every Monday at 08:00 (the report time zone)"),
            "{summary}"
        );
        args.insert("timeZone".to_owned(), json!("Asia/Jakarta"));
        let zoned = summary_for(spec("create_report_subscription"), &args);
        assert!(
            zoned.contains("every Monday at 08:00 (Asia/Jakarta)"),
            "{zoned}"
        );
    }

    /// AI-50 (QA `LH-BLD-2-07`): the confirmation card for
    /// `set_pipeline_target_lag` says in plain words what changes — a time
    /// target, a downstream target, or clearing it — and never falls back to
    /// the internal "is ready: ... Confirm button ... Approvals" text.
    #[test]
    fn set_pipeline_target_lag_summary_says_the_change_in_plain_words() {
        let mut args = Map::new();
        args.insert("pipeline".to_owned(), json!("qa_evan_p2"));
        args.insert(
            "targetLag".to_owned(),
            json!({ "kind": "lag", "minutes": 10 }),
        );
        let summary = summary_for(spec("set_pipeline_target_lag"), &args);
        assert_eq!(
            summary,
            "Sets pipeline qa_evan_p2 to stay at most 10 minutes behind its inputs."
        );
        assert!(!summary.contains("is ready"), "{summary}");
        assert!(!summary.contains("Confirm button"), "{summary}");
        assert!(!summary.contains("Approvals"), "{summary}");

        args.insert("targetLag".to_owned(), json!({ "kind": "downstream" }));
        let summary = summary_for(spec("set_pipeline_target_lag"), &args);
        assert_eq!(
            summary,
            "Sets pipeline qa_evan_p2 to a downstream target lag: it refreshes when its downstream readers need it."
        );

        args.insert("targetLag".to_owned(), Value::Null);
        let summary = summary_for(spec("set_pipeline_target_lag"), &args);
        assert_eq!(
            summary,
            "Clears the target lag of pipeline qa_evan_p2; it runs only on its schedule and triggers."
        );

        // QA AI-50 retest: `{}` (or a null/empty kind) means clear too.
        for empty in [json!({}), json!({ "kind": null }), json!({ "kind": "" })] {
            args.insert("targetLag".to_owned(), empty);
            let summary = summary_for(spec("set_pipeline_target_lag"), &args);
            assert_eq!(
                summary,
                "Clears the target lag of pipeline qa_evan_p2; it runs only on its schedule and triggers."
            );
        }
    }

    /// F2.9 (PR #59 review): `trigger_pipeline` without `runConfig`
    /// keeps its static `WriteLow` risk — the contextual elevation
    /// [`effective_risk`] applies is gated on the `runConfig` key
    /// being present as a JSON object (a null / array / string does
    /// not elevate; the dedicated route's job-name allowlist already
    /// refuses the dangerous ones).
    ///
    /// **Planned**: editing [`effective_risk`] to always return
    /// `WriteHigh` for `trigger_pipeline` makes this test fail (the
    /// call would be `WriteHigh` instead of `WriteLow`).
    #[test]
    fn trigger_pipeline_without_run_config_keeps_write_low_risk() {
        let mut args = Map::new();
        args.insert("id".to_owned(), json!("pl-orders-hourly"));
        let spec = spec("trigger_pipeline");
        assert_eq!(
            effective_risk(spec, &args),
            Risk::WriteLow,
            "trigger_pipeline without runConfig MUST stay WriteLow"
        );
        // The decision reflects the same — admin with confirmed:true
        // gets `None` (allowed). The WriteHigh elevation would have
        // routed through the pending-approval flow instead.
        let perms = admin_perms();
        assert_eq!(
            decide(true, Some(&perms), spec, &confirmed_args()),
            None,
            "trigger_pipeline without runConfig + confirmed:true must dispatch normally"
        );
    }

    /// F2.9 (PR #59 review): `trigger_pipeline` WITH a `runConfig`
    /// object is elevated to `WriteHigh` regardless of the static
    /// `WriteLow` registry entry — the elevation is the whole point
    /// of F2.9 (a custom run config is what bypasses the dedicated
    /// route's stricter permission; the approvals is the human gate
    /// that closes that gap).
    ///
    /// **Planned**: editing [`effective_risk`] to ignore `runConfig`
    /// makes this test fail (the call would be `WriteLow` and would
    /// dispatch after a confirmed, not wait for an approval).
    #[test]
    fn trigger_pipeline_with_run_config_is_elevated_to_write_high() {
        // The decision has to see the `runConfig` (the elevation is
        // args-dependent) AND the `confirmed: true` flag (the
        // "WriteHigh never respects confirmed" invariant the gate
        // enforces — see `decide`'s match arm and T0.4). `confirmed_args()`
        // alone would not trigger the elevation, so the args Map is
        // built from scratch here.
        let mut args = Map::new();
        args.insert("id".to_owned(), json!("pl-orders-hourly"));
        args.insert(
            "runConfig".to_owned(),
            json!({ "execution": { "config": { "in_process": true } } }),
        );
        args.insert("confirmed".to_owned(), json!(true));
        let spec = spec("trigger_pipeline");
        assert_eq!(
            effective_risk(spec, &args),
            Risk::WriteHigh,
            "trigger_pipeline WITH runConfig MUST be WriteHigh (elevation to F2.9)"
        );
        // The decision reflects the same — admin with confirmed:true
        // STILL gets the pending marker (WriteHigh never executes
        // through `confirmed`, only `WriteLow` does; T0.4 documented
        // this contract). The end-to-end flow would then call
        // [`create_write_high_approval`].
        let perms = admin_perms();
        let pending = decide(true, Some(&perms), spec, &args)
            .expect("WriteHigh must never return None (i.e. must never execute) from this gate");
        assert!(
            is_write_high_pending(&pending),
            "trigger_pipeline with runConfig + confirmed:true must route through approvals, not dispatch"
        );
    }

    /// F2.9 (PR #59 review): a `trigger_pipeline` whose `runConfig` is
    /// `null`, a string, an array, or a number does NOT elevate the
    /// risk — the elevation is gated on `Value::Object(_)` because
    /// the route layer's contract is "a JSON object or nothing" (a
    /// string runs through `pipeline:write` as a YAML payload and
    /// would be refused at the route layer anyway; same for an array
    /// or number). Without the type guard, a model that typed the
    /// wrong shape would inadvertently route through approvals.
    #[test]
    fn trigger_pipeline_with_non_object_run_config_does_not_elevate_risk() {
        let spec = spec("trigger_pipeline");
        for non_object in [
            json!(null),
            json!("ops.silver_rebuild_op.config.target_table=foo"),
            json!(["ops"]),
            json!(42),
        ] {
            let mut args = Map::new();
            args.insert("id".to_owned(), json!("pl-orders-hourly"));
            args.insert("runConfig".to_owned(), non_object);
            assert_eq!(
                effective_risk(spec, &args),
                Risk::WriteLow,
                "non-object runConfig MUST NOT elevate: got {args:?}"
            );
        }
    }

    /// T0.5: `WriteHigh` (`delete_chart`) is never executed by this gate,
    /// even with `confirmed: true` — that flag only means something for
    /// `WriteLow`. It gets the internal [`write_high_pending_marker`]
    /// signal, distinct from both the ask-mode/permission refusal shape and
    /// `needs_confirmation` — the caller must turn it into a real approval
    /// via [`create_write_high_approval`], not treat it as a refusal.
    #[test]
    fn write_high_tool_is_pending_approval_even_when_confirmed() {
        let perms = admin_perms();
        let pending = decide(true, Some(&perms), spec("delete_chart"), &confirmed_args())
            .expect("WriteHigh must never return None (i.e. must never execute) from this gate");
        assert!(is_write_high_pending(&pending));
        assert!(pending.get("refused").is_none());
        assert!(pending.get("needs_confirmation").is_none());
    }

    /// The card a person reads before approving a chart deletion must not
    /// contradict its own reason sentence: a deleted chart goes to the trash
    /// and can be restored, so the risk line says so instead of claiming the
    /// action cannot be undone (`AI-1`).
    ///
    /// **Planned**: giving `delete_chart` the generic [`WRITE_HIGH_RISK`]
    /// sentence makes this test fail.
    #[test]
    fn a_deleted_chart_says_it_can_be_restored_for_thirty_days() {
        let risk = risk_for_write_high(spec("delete_chart"));
        assert_eq!(
            risk,
            "High-risk action: the chart goes to the trash and can be restored for 30 days."
        );
        assert!(
            !risk.contains("cannot be undone"),
            "the card must not say the action cannot be undone: {risk}"
        );
        assert!(risk.contains("30 days"), "{risk}");
    }

    /// `BI-18` part D (OPS-32 merge, aligned with #525): a deleted report is in
    /// the trash for 30 days, so its card says so and never that the action
    /// cannot be undone.
    #[test]
    fn a_deleted_report_says_it_can_be_restored_for_thirty_days() {
        let risk = risk_for_write_high(spec("delete_report"));
        assert_eq!(
            risk,
            "High-risk action: the report goes to the trash and can be restored for 30 days."
        );
        assert!(
            !risk.contains("cannot be undone"),
            "the card must not say the action cannot be undone: {risk}"
        );
        assert!(risk.contains("30 days"), "{risk}");
    }

    /// The card a person reads before approving a board deletion must not
    /// contradict its own reason sentence: a deleted board and its charts go
    /// to the trash and can be restored, so the risk line says so instead of
    /// claiming the action cannot be undone (`AI-1`).
    #[test]
    fn a_deleted_board_says_it_can_be_restored_for_thirty_days() {
        let mut args = Map::new();
        args.insert("id".to_owned(), json!("b1"));
        let risk = risk_for_write_high(spec("delete_board"));
        assert_eq!(
            risk,
            "High-risk action: the dashboard and its charts go to the trash and can be restored for 30 days."
        );
        let reason = reason_for_write_high(spec("delete_board"), &args);
        assert!(
            reason.contains("b1"),
            "the reason must name the board: {reason}"
        );
        assert!(reason.contains("30 days"), "{reason}");
        for sentence in [risk, reason.as_str()] {
            assert!(
                !sentence.contains("permanently"),
                "the card must not say the board is permanent: {sentence}"
            );
            assert!(
                !sentence.contains("cannot be undone"),
                "the card must not say the action cannot be undone: {sentence}"
            );
        }
    }

    /// Every other `WriteHigh` tool keeps today's sentence, word for word
    /// (`AI-1`).
    ///
    /// `delete_calculated_field` and `delete_metric` are permanent: they
    /// tombstone their row (`is_deleted = 1`), and nothing brings it back.
    #[test]
    fn the_other_write_high_tools_keep_the_generic_risk_sentence() {
        // `delete_template` removes the template for good (`BI-18` part D).
        for name in [
            "delete_calculated_field",
            "delete_metric",
            "delete_template",
        ] {
            assert_eq!(
                risk_for_write_high(spec(name)),
                "High-risk action: it cannot be undone once it runs.",
                "{name}"
            );
        }
    }

    /// The card a person reads before approving a pipeline pause must not
    /// contradict its own reason sentence: a pause only stops the pipeline
    /// until `resume_pipeline` starts it again, so the risk line says so
    /// instead of claiming the action cannot be undone (`AI-1`).
    ///
    /// Both tools call the console's own handlers (`routes::pipelines::pause`
    /// and `routes::pipelines::resume`), and each writes the same state back:
    /// the pipeline's status, its Dagster schedule, the chained-pipeline sensor
    /// and the orchestrator reload.
    #[test]
    fn a_paused_pipeline_says_it_runs_again_after_a_resume() {
        let risk = risk_for_write_high(spec("pause_pipeline"));
        assert_eq!(
            risk,
            "High-risk action: the pipeline stops running until it is resumed."
        );
        assert!(
            !risk.contains("cannot be undone"),
            "the card must not say the action cannot be undone: {risk}"
        );
    }

    /// The card a person reads before approving an embed filter change must
    /// not claim the change cannot be undone: the modes are an event in
    /// `console.bi_board_embed_event` where the newest event wins, so they can
    /// be set again, or reset, at any time (`AI-1`).
    #[test]
    fn an_embed_filter_change_says_it_can_be_reset() {
        let risk = risk_for_write_high(spec("set_embed_filter_modes"));
        assert_eq!(
            risk,
            "High-risk action: changes the filters locked for embeds; they can be set again at any time."
        );
        assert!(
            !risk.contains("cannot be undone"),
            "the card must not say the action cannot be undone: {risk}"
        );
    }

    /// `enable_embed` keeps the generic sentence: `withdraw_embed_tokens`
    /// revokes the tokens already issued and nothing else, so it leaves the
    /// board's embed flag and its origins in place and the dashboard stays
    /// embeddable. No tool undoes `enable_embed`, so the generic sentence is
    /// the honest one (`AI-1`).
    #[test]
    fn enabling_an_embed_keeps_the_generic_risk_sentence() {
        assert_eq!(
            risk_for_write_high(spec("enable_embed")),
            "High-risk action: it cannot be undone once it runs."
        );
    }

    /// A non-write tool is never refused for ask-mode reasons, in either
    /// mode, for a principal with every permission.
    #[test]
    fn read_only_tool_is_never_refused_for_admin() {
        let perms = admin_perms();
        assert_eq!(
            decide(false, Some(&perms), spec("run_sql"), &no_args()),
            None
        );
        assert_eq!(
            decide(true, Some(&perms), spec("run_sql"), &no_args()),
            None
        );
    }

    /// An unregistered name is never refused by the gate — it isn't a
    /// write tool, and `run_tool` (not the gate) is what reports it as
    /// unrecognised.
    #[test]
    fn unregistered_tool_is_never_refused() {
        assert_eq!(
            decide_by_name(false, None, "not_a_real_tool", &no_args(), None, None, None),
            None
        );
        assert_eq!(
            decide_by_name(true, None, "not_a_real_tool", &no_args(), None, None, None),
            None
        );
    }

    /// T0.2 invariant 1 (plan 3.6): an Analyst-like `PermissionSet`
    /// (`query:read, catalog:read, lineage:read` — no `dashboard:*`) is
    /// refused `create_chart` with `reason: "permission"`.
    #[test]
    fn analyst_is_refused_create_chart_for_permission() {
        let perms = analyst_perms();
        let refused = decide(true, Some(&perms), spec("create_chart"), &confirmed_args())
            .expect("must be refused");
        assert_eq!(refused["refused"], json!(true));
        assert_eq!(refused["tool"], json!("create_chart"));
        assert_eq!(refused["reason"], json!("permission"));
        assert_eq!(refused["required"], json!("dashboard:write"));
    }

    /// T0.2 invariant 2 (extended for T0.4): a Platform Admin
    /// `PermissionSet` (`*:*`) is allowed `create_chart` once confirmed.
    #[test]
    fn platform_admin_is_allowed_create_chart_when_confirmed() {
        let perms = admin_perms();
        assert_eq!(
            decide(true, Some(&perms), spec("create_chart"), &confirmed_args()),
            None
        );
    }

    /// Ask-mode precedes the permission check: a principal WITH
    /// `dashboard:write` (so the permission check alone would allow this
    /// call) is still refused in ask mode, and the refusal is the ask-mode
    /// shape (no `reason` field), not the permission shape.
    #[test]
    fn ask_mode_refusal_precedes_permission_check() {
        let perms = PermissionSet::parse("dashboard:write");
        let refused =
            decide(false, Some(&perms), spec("create_chart"), &no_args()).expect("must be refused");
        assert_eq!(
            refused,
            ask_mode_refusal("create_chart"),
            "ask-mode refusal must win even though the principal has the permission"
        );
        assert!(refused.get("reason").is_none());
    }

    /// Permission checks apply to `Read` tools too, not only writes:
    /// `describe_mart` requires `dashboard:read`, which the Analyst lacks.
    #[test]
    fn read_tool_missing_permission_is_refused() {
        let perms = analyst_perms();
        let read_spec = spec("describe_mart");
        assert_eq!(read_spec.risk, Risk::Read);
        let refused = decide(true, Some(&perms), read_spec, &no_args()).expect("must be refused");
        assert_eq!(refused["reason"], json!("permission"));
        assert_eq!(refused["required"], json!("dashboard:read"));
    }

    /// A tool with an empty `permission` (`get_query_limits`: no narrower route
    /// permission than `RequiresAuth`) is allowed for any authenticated
    /// principal, even one with no grants at all.
    #[test]
    fn empty_permission_tool_is_allowed_for_any_authenticated_principal() {
        let perms = PermissionSet::default();
        let empty_perm_spec = spec("get_query_limits");
        assert_eq!(empty_perm_spec.permission, "");
        assert_eq!(
            decide(true, Some(&perms), empty_perm_spec, &no_args()),
            None
        );
    }

    /// AI-49: every pipeline write tool is refused to a role without
    /// `pipeline:write` with the permission named, and the read side stays
    /// allowed to a `pipeline:read` role.
    #[test]
    fn pipeline_write_tools_are_refused_without_pipeline_write_and_name_it() {
        let reader = PermissionSet::parse("assistant:use, query:read, pipeline:read");
        for tool in [
            "trigger_lakehouse_build",
            "trigger_pipeline",
            "retry_pipeline_run",
            "pause_pipeline",
            "resume_pipeline",
            "cancel_pipeline_run",
            "create_pipeline",
            "mark_pipeline_ready",
            "set_pipeline_target_lag",
        ] {
            let refused = decide(true, Some(&reader), spec(tool), &confirmed_args())
                .unwrap_or_else(|| panic!("{tool} must be refused without pipeline:write"));
            assert_eq!(refused["reason"], json!("permission"), "{tool}");
            assert_eq!(refused["required"], json!("pipeline:write"), "{tool}");
        }
        for read in [
            "list_pipelines",
            "list_pipeline_runs",
            "get_pipeline_run_logs",
        ] {
            assert_eq!(
                decide(false, Some(&reader), spec(read), &no_args()),
                None,
                "reading pipelines still works: {read}"
            );
        }
    }

    /// Named regression test for the privilege-escalation this task
    /// closes: `POST /api/dashboard/specs` (`create_chart`'s console
    /// equivalent) requires `dashboard:write` (`policy.rs:226`); of the
    /// seven seeded roles only Platform Admin holds it
    /// (`0002_seed_identity.sql`). Before T0.2, `run_tool` executed
    /// `create_chart` for ANY authenticated Build-mode principal with no
    /// permission check at all, so an Analyst who is refused a chart in
    /// the console (403) could create the same chart by asking the
    /// copilot instead — the copilot was an unguarded path around
    /// `POLICY_TABLE`. This test pins that `decide` now refuses exactly
    /// that call.
    #[test]
    fn analyst_cannot_create_chart_the_console_would_refuse() {
        let perms = analyst_perms();
        let refused = decide(true, Some(&perms), spec("create_chart"), &confirmed_args())
            .expect("an Analyst must not be able to create a chart via the copilot");
        assert_eq!(refused["reason"], json!("permission"));
        assert_eq!(refused["required"], json!("dashboard:write"));
    }

    /// SEC-9-AC2: the assistant's two SQL tools need the same `query:read`
    /// Query Studio's route needs, and the refusal names it. `decide` is the
    /// only thing between a signed-in caller and the tool body, so a refusal
    /// here is a refusal before any engine is contacted.
    #[test]
    fn the_sql_tools_are_refused_without_query_read_and_name_the_permission() {
        let without = [
            PermissionSet::default(),
            PermissionSet::parse("catalog:read"),
        ];
        for tool in ["run_sql", "run_saved_query"] {
            for perms in &without {
                let refused = decide_by_name(true, Some(perms), tool, &no_args(), None, None, None)
                    .unwrap_or_else(|| panic!("{tool} must be refused without query:read"));
                assert_eq!(refused["reason"], json!("permission"), "{tool}");
                assert_eq!(refused["required"], json!("query:read"), "{tool}");
            }
            assert_eq!(
                decide_by_name(
                    true,
                    Some(&PermissionSet::parse("query:read")),
                    tool,
                    &no_args(),
                    None,
                    None,
                    None
                ),
                None,
                "{tool} must be allowed with query:read"
            );
        }
    }

    /// ADM-13 (D6): `run_sql` is granted to `assistant:ask` without `query:read`.
    /// A principal with only `assistant:use` and no `query:read` is still refused `run_sql`.
    /// A principal with neither is still refused `run_sql`.
    #[test]
    fn run_sql_is_granted_to_assistant_ask_and_refused_to_assistant_use_alone() {
        let ask = PermissionSet::parse("assistant:ask");
        assert_eq!(
            decide_by_name(false, Some(&ask), "run_sql", &no_args(), None, None, None),
            None,
            "run_sql must be granted to assistant:ask"
        );

        let use_only = PermissionSet::parse("assistant:use");
        let refused_use = decide_by_name(
            false,
            Some(&use_only),
            "run_sql",
            &no_args(),
            None,
            None,
            None,
        )
        .expect("assistant:use alone must be refused run_sql without query:read");
        assert_eq!(refused_use["reason"], json!("permission"));
        assert_eq!(refused_use["required"], json!("query:read"));

        let neither = PermissionSet::default();
        let refused_neither = decide_by_name(
            false,
            Some(&neither),
            "run_sql",
            &no_args(),
            None,
            None,
            None,
        )
        .expect("principal with neither must be refused run_sql");
        assert_eq!(refused_neither["reason"], json!("permission"));
        assert_eq!(refused_neither["required"], json!("query:read"));
    }

    /// ADM-13 (D6): a write tool call in ask mode (or forced to ask mode
    /// for an `AskOnly` principal) is refused with the Ask-mode message.
    #[test]
    fn write_tool_in_ask_mode_is_refused_with_ask_mode_message() {
        let ask = PermissionSet::parse("assistant:ask");
        let refused = decide_by_name(
            false,
            Some(&ask),
            "create_chart",
            &no_args(),
            None,
            None,
            None,
        )
        .expect("write tool in ask mode must be refused");
        assert_eq!(refused, ask_mode_refusal("create_chart"));
        assert!(
            refused["error"]
                .as_str()
                .unwrap_or_default()
                .contains("Ask mode cannot run a tool that changes anything"),
            "refusal error must mention Ask mode: {:?}",
            refused["error"]
        );
    }

    /// SEC-23 (F3): the copilot was a second way to add a governance rule
    /// without `governance:write`. `POST /api/governance/{kind}` now needs
    /// it, and so do both rule-drafting tools: an Analyst is refused before
    /// `run_tool` runs, so nothing is stored; a principal with the grant
    /// reaches the confirmation step as before.
    #[test]
    fn analyst_cannot_draft_a_governance_rule_the_console_would_refuse() {
        let analyst = analyst_perms();
        let writer = PermissionSet::parse("governance:write");
        for name in ["draft_classification_rule", "draft_quality_rule"] {
            let refused = decide(true, Some(&analyst), spec(name), &confirmed_args())
                .expect("an Analyst must not be able to add a rule via the copilot");
            assert_eq!(refused["reason"], json!("permission"), "{name}");
            assert_eq!(refused["required"], json!("governance:write"), "{name}");
            assert_eq!(
                decide(true, Some(&writer), spec(name), &confirmed_args()),
                None,
                "{name} must run for a governance:write holder"
            );
        }
    }

    /// Absent-principal case (fail closed): with no principal at all,
    /// every tool with a non-empty permission is refused, even in build
    /// mode.
    #[test]
    fn absent_principal_is_refused_every_permissioned_tool() {
        for t in registry::TOOLS.iter().filter(|t| !t.permission.is_empty()) {
            let refused = decide(true, None, t, &confirmed_args());
            assert!(
                refused.is_some(),
                "{} must be refused with no principal",
                t.name
            );
            assert_eq!(refused.unwrap()["reason"], json!("permission"));
        }
    }

    /// Absent-principal case: a tool with an empty `permission` is still
    /// allowed with no principal — `chat`'s route policy is
    /// `RequiresAuth`, so in practice this never happens, but the gate's
    /// own contract (documented on [`decide`]) is that an absent principal
    /// behaves like "authenticated, no grants", not like Ask mode.
    #[test]
    fn absent_principal_is_allowed_empty_permission_tool() {
        assert_eq!(
            decide(true, None, spec("get_query_limits"), &no_args()),
            None
        );
    }

    /// [`strip_confirmed`] removes only the `confirmed` key, leaving every
    /// other argument untouched, and is a no-op when the key is absent.
    #[test]
    fn strip_confirmed_removes_only_that_key() {
        let mut args = Map::new();
        args.insert("confirmed".to_owned(), json!(true));
        args.insert("title".to_owned(), json!("T"));
        let stripped = strip_confirmed(&args);
        assert!(!stripped.contains_key("confirmed"));
        assert_eq!(stripped.get("title"), Some(&json!("T")));

        let no_confirmed = strip_confirmed(&no_args());
        assert!(no_confirmed.is_empty());
    }

    /// [`outcome_of`] classifies the two refusal shapes [`decide`] can
    /// produce: `needs_confirmation` vs everything else ("refused").
    #[test]
    fn outcome_of_classifies_needs_confirmation_vs_refused() {
        let perms = admin_perms();
        let needs_confirm = decide(true, Some(&perms), spec("create_board"), &no_args())
            .expect("must need confirmation");
        assert_eq!(outcome_of(&needs_confirm), "needs_confirmation");

        let refused = decide(false, Some(&perms), spec("create_board"), &no_args())
            .expect("must be refused (ask mode)");
        assert_eq!(outcome_of(&refused), "refused");
    }

    /// The `WriteHigh` pending marker is not a [`decide`]/[`outcome_of`]
    /// refusal at all — callers must check [`is_write_high_pending`]
    /// BEFORE calling [`outcome_of`] on a `decide` result (the chat loop
    /// and `POST /api/ai/tool` dispatch do exactly that).
    #[test]
    fn write_high_pending_is_not_classified_by_outcome_of() {
        let perms = admin_perms();
        let pending = decide(true, Some(&perms), spec("delete_chart"), &confirmed_args())
            .expect("must be pending approval");
        assert!(is_write_high_pending(&pending));
    }

    /// `BI-37` D10: a listed dashboard tool accepts the caller's own level on
    /// the dashboard in place of `dashboard:read`/`dashboard:write`, and still
    /// refuses the cheaper level than the tool asks for.
    #[test]
    fn a_listed_dashboard_tool_accepts_the_callers_level_on_that_dashboard() {
        use lakehouse_bi::access::Level;
        let analyst = PermissionSet::parse("query:read");
        let read = spec("export_chart");
        let refused = decide_with(true, Some(&analyst), read, &no_args(), None, None, None)
            .expect("must be refused without the permission or a level");
        assert_eq!(refused["required"], json!("dashboard:read"));
        assert_eq!(
            decide_with(
                true,
                Some(&analyst),
                read,
                &no_args(),
                None,
                Some(Level::View),
                None
            ),
            None,
            "view on the dashboard is what reading its chart needs"
        );

        let write = spec("create_chart");
        let refused = decide_with(
            true,
            Some(&analyst),
            write,
            &confirmed_args(),
            None,
            Some(Level::View),
            None,
        )
        .expect("a viewer may not create a chart");
        assert_eq!(refused["required"], json!("dashboard:write"));
        assert_eq!(
            decide_with(
                true,
                Some(&analyst),
                write,
                &confirmed_args(),
                None,
                Some(Level::Edit),
                None
            ),
            None,
            "edit on the dashboard is what changing it needs"
        );
    }

    /// `BI-37` D10: a level never widens a tool outside the list, so the gate's
    /// plain check stays exactly as it was for every other tool.
    #[test]
    fn a_level_never_widens_a_tool_outside_the_list() {
        use lakehouse_bi::access::Level;
        let analyst = PermissionSet::parse("query:read");
        for name in [
            "delete_calculated_field",
            "create_report_subscription",
            "list_maps",
        ] {
            let refused = decide_with(
                true,
                Some(&analyst),
                spec(name),
                &confirmed_args(),
                None,
                Some(Level::Manage),
                None,
            )
            .unwrap_or_else(|| panic!("{name} must stay refused"));
            assert_eq!(refused["reason"], json!("permission"), "{name}");
        }
        // A tool that has no dashboard permission at all is untouched too.
        assert_eq!(
            decide(true, Some(&analyst), spec("run_sql"), &no_args()),
            None,
            "query:read is enough for run_sql, as before"
        );
    }

    /// `AI-31` (D14): a layered chart asks more than one question, and the
    /// card the person confirms must name every one of them — not just the
    /// chart's own mart. The summary lists each extra question's source in
    /// the order the layers were given.
    #[test]
    fn a_chart_with_layers_names_each_question_on_its_card() {
        let mut args = Map::new();
        args.insert("title".to_owned(), json!("T"));
        args.insert("kind".to_owned(), json!("bar"));
        args.insert("mart".to_owned(), json!("mart_x"));
        args.insert(
            "layers".to_owned(),
            json!([
                { "mart": "mart_y", "measure": "y", "draw": "bar", "axis": "left" },
                { "sqlSource": "s_1", "measure": "s", "draw": "line", "axis": "right" },
            ]),
        );
        assert_eq!(
            summary_for(spec("create_chart"), &args),
            "Creates a new chart \"T\" (bar) from mart mart_x, with 2 more questions from mart mart_y, SQL source s_1."
        );
    }

    /// `AI-31` (D11): the console is English, so every sentence a confirmation
    /// or approval card shows must be English. Build every `WriteLow` summary
    /// and every `WriteHigh` reason/risk over the registry with empty args;
    /// none may contain an Indonesian word from the old cards.
    #[test]
    fn no_card_sentence_contains_an_indonesian_word() {
        let banned = [
            "Membuat",
            "Mengubah",
            "Menghapus",
            "Memindahkan",
            "Menjalankan",
            "Tindakan",
            "dengan",
            "tidak",
        ];
        let empty = Map::new();
        for tool in registry::TOOLS {
            let sentences: Vec<String> = match tool.risk {
                Risk::WriteLow => vec![summary_for(tool, &empty)],
                Risk::WriteHigh => vec![
                    reason_for_write_high(tool, &empty),
                    risk_for_write_high(tool).to_owned(),
                ],
                Risk::Read => Vec::new(),
            };
            for sentence in sentences {
                for word in banned {
                    assert!(
                        !sentence.contains(word),
                        "{} card sentence contains {word:?}: {sentence}",
                        tool.name
                    );
                }
            }
        }
    }
}
