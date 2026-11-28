//! The `governance` sub-router, extracted from `routes/governance.rs` so every
//! `.route(` registration is visible to the SEC-11 source scan. This module
//! deliberately contains no test module at all.

use crate::routes::audit_events;
use crate::routes::lineage;
use crate::routes::quality;
use crate::routes::quality_anomaly;
use crate::routes::quality_incidents;
use crate::routes::quality_schedules;
use crate::state::AppState;
use axum::Router;

/// The static (non-`{kind}`) `/api/governance/*` routes, split out for the
/// same `clippy::too_many_lines` reason as [`pipelines_router`]. Each is
/// mounted ahead of the generic `/api/governance/{kind}` fallback in
/// [`router`] — static segments match before captures, matching the
/// `lineage`/`policies` precedent documented on [`router`] itself.
#[allow(
    clippy::too_many_lines,
    reason = "the static governance doors stay in one registration block so none is swallowed by the /api/governance/{kind} capture"
)]
pub(crate) fn routes() -> Router<AppState> {
    // Every static governance door must be registered before the /api/governance/{kind} catch-all, so none is swallowed by it.
    Router::new()
        .route(
            "/api/governance/lineage",
            axum::routing::get(super::governance::lineage),
        )
        // GOV-1 part B: the audit trail's search, one event and CSV export.
        // Three or more segments after `/api/governance/`, so the `{kind}`
        // capture below, which is one segment, never sees them.
        .route(
            "/api/governance/audit/events",
            axum::routing::get(audit_events::search),
        )
        .route(
            "/api/governance/audit/events/{id}",
            axum::routing::get(audit_events::one),
        )
        .route(
            "/api/governance/audit/export.csv",
            axum::routing::get(audit_events::export),
        )
        // `GOV-1` acceptance follow-up (D2): the person filter's list of
        // the trail's actors, static ahead of the `{kind}` capture like
        // the routes above.
        .route(
            "/api/governance/audit/actors",
            axum::routing::get(audit_events::actors),
        )
        // DATA-13: column-level lineage. A static path ahead of the
        // `{kind}` capture like `lineage` above (and four segments deep).
        .route(
            "/api/governance/lineage/columns",
            axum::routing::get(super::governance::column_lineage),
        )
        // BI-14 (D5): the charts that read a table. Static, ahead of `{kind}`.
        .route(
            "/api/governance/lineage/used-by",
            axum::routing::get(lineage::used_by::used_by),
        )
        // DATA-14 (F2): quality incidents. Static segments, mounted ahead of
        // `/api/governance/quality/{id}` and the `{kind}` capture.
        .route(
            "/api/governance/quality/incidents",
            axum::routing::get(quality_incidents::list_incidents),
        )
        .route(
            "/api/governance/quality/incidents/{id}/resolve",
            axum::routing::post(quality_incidents::resolve_incident),
        )
        // DATA-14 (F3): when a table's rules run. Static `schedules` segment,
        // so `/api/governance/quality/{id}/run` cannot capture it.
        .route(
            "/api/governance/quality/schedules",
            axum::routing::get(quality_schedules::list_schedules),
        )
        .route(
            // WEB-3 S3a-D3: a table's own schedule, or its absence (the
            // default every 60 minutes).
            "/api/governance/quality/schedules/{asset}",
            axum::routing::put(quality_schedules::put_schedule)
                .delete(quality_schedules::delete_schedule),
        )
        // DATA-14 (F5): whether a table's anomalies are being raised yet.
        .route(
            "/api/governance/quality/learning/{asset}",
            axum::routing::get(quality_anomaly::learning_status),
        )
        // DATA-14 (F7): a rule's run history. `runs` is not `run`, so it
        // cannot be captured by the POST route below.
        .route(
            "/api/governance/quality/{id}/runs",
            axum::routing::get(quality::rule_runs),
        )
        // Evaluates one authored quality rule on request. Three segments
        // deep, so it cannot collide with the `{kind}` capture.
        .route(
            "/api/governance/quality/{id}/run",
            axum::routing::post(quality::run_rule),
        )
        .route(
            "/api/governance/quality/{id}",
            axum::routing::put(quality::update_rule).delete(quality::delete_rule),
        )
        .route(
            // A dedicated route (WS3 item 17), mounted alongside `lineage`
            // immediately above — never a seventh `{kind}` dispatch value
            // (see `governance.rs`'s module doc comment).
            "/api/governance/ingest-runs",
            axum::routing::get(super::governance::ingest_runs),
        )
        // WEB-8 S2 T8 (D8): the row filter grammar the console's help line
        // names, read from the validator's own constants. Static, ahead of
        // the `{kind}` capture like `lineage`, `policies` and `sla`.
        .route(
            "/api/governance/row-filter-grammar",
            axum::routing::get(super::governance::row_filter_grammar),
        )
        .route(
            "/api/governance/policies",
            axum::routing::get(super::governance::list_policies)
                .post(super::governance::create_policy_route),
        )
        // WS7 item A5: real policy impact preview (closes WS1 task 12's
        // deferred half).
        .route(
            "/api/governance/policies/preview",
            axum::routing::post(super::governance::preview_policy),
        )
        .route(
            "/api/governance/policies/{id}",
            axum::routing::delete(super::governance::delete_policy),
        )
        .route(
            "/api/governance/policies/{id}/status",
            axum::routing::put(super::governance::set_policy_status),
        )
        // WS5 item E1 (Y6): dataset freshness SLA.
        .route(
            "/api/governance/sla",
            axum::routing::get(super::governance::get_sla).put(super::governance::put_sla),
        )
        .route(
            "/api/governance/sla/{table}",
            axum::routing::delete(super::governance::delete_sla),
        )
        .route(
            "/api/governance/classification/{id}",
            axum::routing::delete(super::governance::delete_classification_rule),
        )
        // DATA-12 part 2: governed tag keys. Static segments, so they match
        // ahead of the `{kind}` capture, as `policies` and `sla` do.
        .route(
            "/api/governance/tag-keys",
            axum::routing::get(super::governance::list_tag_keys)
                .post(super::governance::create_tag_key),
        )
        .route(
            "/api/governance/tag-keys/{key}",
            axum::routing::put(super::governance::update_tag_key)
                .delete(super::governance::delete_tag_key),
        )
}
