//! Chart alerts (`BI-19` part C, decision D12 of
//! `docs/superpowers/plans/2026-10-18-bi-19-sharing.md`; feature page
//! `docs/core/features/sharing-and-delivery.md`, C1 to C4).
//!
//! A chart alert watches one number of one chart of a dashboard. Two things live
//! here because they need the API's dashboard code, which `lakehouse-alerts`
//! cannot depend on:
//!
//! - [`evaluate`]: the 15-minute pass reads the dashboard **as the person who
//!   set the alert** (C4) through [`crate::routes::dashboard::payload_for`], the
//!   same read their browser makes, so their roles, masking, row filters and
//!   dashboard rules apply, and the rule's filters ride in the same `filters`
//!   parameter the dashboard takes. The number is taken from the chart's tile
//!   (`lakehouse_alerts::chart_number`) and settled with
//!   [`lakehouse_alerts::settle`], so it fires once and recovers once (D11).
//! - [`authorise_save`] and [`may_manage`]: who may save, test or remove such a rule
//!   (C3), checked in the handler because the router's floor for
//!   `/api/alerts` is "signed in".
//!
//! # Planner decisions of 2026-10-26 (cited at the sites below)
//!
//! 1. Self-only target (C3) means the owner's **own email address** only; there
//!    is no console channel.
//! 2. C4 started with chart rules in this part; `BI-39` D1 extended it to every
//!    threshold rule (a mart or metric rule now reads as its owner too), so the
//!    fixed viewer role is left only to a rule saved before owners existed
//!    (`BI-39` D4) and to a digest (`BI-39` D1, out of scope).
//! 3. A chart alert's fired instance detail never carries the value
//!    (`alert_instance` is one list for everyone).
//!
//! # Restricted dashboards (`BI-19` Q-R12)
//!
//! An alert leaves the console by email or webhook, outside the dashboard's
//! rules, so on a dashboard marked "only the people listed" (itself or through a
//! folder above it) the only allowed target is the owner's own address. It is
//! refused when saved and skipped with a recorded reason when the restriction
//! is added later. A store that cannot answer counts as restricted.

use axum::http::{HeaderMap, StatusCode};
use lakehouse_alerts::{
    AlertChannel, AlertKind, AlertRule, AlertRuleInput, Reading, RunResult, SilenceSource,
    StateSource,
};
use lakehouse_auth::{Principal, PrincipalId};
use lakehouse_bi::access::Viewer;
use lakehouse_bi::store;
use lakehouse_core::ApiError;
use lakehouse_notify::{EmailSender, WebhookSender};
use serde_json::Value;

use crate::routes::dashboard_access::{board_is_restricted, viewer_for};
use crate::state::AppState;

const NO_OWNER: &str = lakehouse_alerts::NO_OWNER;
/// `BI-39` D5: one sentence for every kind of threshold rule, kept in the
/// alerts crate next to [`lakehouse_alerts::stop`] (rule 4).
const OWNER_GONE: &str = lakehouse_alerts::OWNER_GONE;
const LOST_ACCESS: &str = "The person who set this alert can no longer see this chart.";
const CHART_GONE: &str = "The chart was deleted.";
const RESTRICTED: &str = "The dashboard is restricted to the people listed, so its alert is not sent outside the console, except to the person who set it.";
const UNREADABLE: &str = "The chart could not be read.";
const NO_NUMBER_NOW: &str = "The chart no longer has a single number.";
/// The refusal when saving a chart alert for a restricted dashboard with another
/// target.
const RESTRICTED_SAVE: &str = "This dashboard is restricted to the people listed, so its alert can only be sent to your own email address.";
const OWN_EMAIL_ONLY: &str =
    "Without the alert permission an alert can only be sent to your own email address.";
const CHART_NOT_FOUND: &str = "chart not found.";
/// `SEC-89`: a scheduled digest reads as its live human owner intersected with
/// `Dashboard Viewer`, so a service identity cannot own one (consistent with
/// `SEC-88`'s `PUBLIC_LINKS_FOR_PEOPLE`).
pub(crate) const DIGESTS_FOR_PEOPLE: &str =
    "Scheduled digests can only be created or updated by a signed-in user.";

/// How a check that did not produce a [`Reading`] ends.
enum Unreadable {
    /// The rule cannot run for now and says why (C4): state `stopped`.
    Stop(&'static str),
    /// This check could not run; the state stays (C2).
    Failed(String),
}

fn failed(reason: &str) -> Unreadable {
    Unreadable::Failed(reason.to_owned())
}

/// The address of `owner`, lower-cased; `None` when it cannot be read.
/// `pub(crate)` for the assistant's "alert me" (`BI-37` D3), which fills a
/// chart alert's target from the caller's own account rather than a guessed
/// string.
pub(crate) async fn address_of(state: &AppState, owner: &str) -> Option<String> {
    let pg = state.pg.as_deref()?;
    lakehouse_store::identity::get_user(pg, owner)
        .await
        .ok()
        // ADM-11 D9: an account without an email address has no target —
        // `None`, not an empty string.
        .and_then(|u| u.email.map(|e| e.trim().to_ascii_lowercase()))
}

/// Whether the rule's only target is the owner's own address (decision 1).
async fn targets_only_the_owner(state: &AppState, owner: &str, rule: &AlertRule) -> bool {
    rule.channel == AlertChannel::Email
        && address_of(state, owner)
            .await
            .is_some_and(|own| own == rule.target.trim().to_ascii_lowercase())
}

/// The number locale a message writes its values in: the workspace's, from
/// Settings, Reporting (`BI-73`, finding e), the one the console reads. When the
/// setting cannot be read the message is written in the default locale and the
/// gap is logged, so an unreadable setting never stops an alert from being sent.
pub(crate) async fn number_locale(state: &AppState) -> String {
    if let Ok(settings) = crate::routes::settings::format_settings(state).await {
        settings.number_locale
    } else {
        tracing::warn!("alerts: the number locale could not be read, the default is used");
        crate::routes::settings::FormatSettings::default().number_locale
    }
}

/// Read one chart rule's number as its owner, its numbers written in `locale`.
async fn read(state: &AppState, rule: &AlertRule, locale: &str) -> Result<Reading, Unreadable> {
    let ch = &state.clickhouse;
    let Some(owner) = rule.owner_id.as_deref() else {
        return Err(Unreadable::Stop(NO_OWNER));
    };
    let chart_id = rule.chart.as_deref().unwrap_or_default();
    let principal = match crate::routes::render::principal_of(state, owner).await {
        Ok(Some(principal)) => principal,
        Ok(None) => return Err(Unreadable::Stop(OWNER_GONE)),
        Err(_) => return Err(failed("The person who set this alert could not be read.")),
    };
    let viewer = match viewer_for(state, &principal).await {
        Ok(viewer) => viewer,
        Err(ApiError::PermissionDenied(_)) => return Err(Unreadable::Stop(LOST_ACCESS)),
        Err(_) => return Err(failed(UNREADABLE)),
    };
    let visible = store::list_stored_charts(ch, &viewer)
        .await
        .map_err(|_| failed(UNREADABLE))?;
    let Some(chart) = visible.iter().find(|c| c.spec.id == chart_id) else {
        // Told apart for the person reading the reason: a chart that is gone, or
        // one the owner's rules no longer reach.
        let all = store::list_stored_charts(ch, &Viewer::system())
            .await
            .map_err(|_| failed(UNREADABLE))?;
        return Err(Unreadable::Stop(
            if all.iter().any(|c| c.spec.id == chart_id) {
                LOST_ACCESS
            } else {
                CHART_GONE
            },
        ));
    };
    // Q-R12: fail closed, a store that cannot answer counts as restricted.
    let restricted = board_is_restricted(state.pg.as_deref(), ch, &chart.board)
        .await
        .unwrap_or(true);
    if restricted && !targets_only_the_owner(state, owner, rule).await {
        return Err(failed(RESTRICTED));
    }
    let filters = if rule.filters.is_empty() {
        None
    } else {
        serde_json::to_string(&rule.filters).ok()
    };
    let query = crate::routes::dashboard::DashboardQuery::for_render(
        &chart.board,
        filters.as_deref(),
        None,
        None,
    )
    // BI-19 C (PR #250 CI): a number that decides a send is never a remembered
    // one (the recovery would arrive a cache age late).
    .fresh_chart(chart_id)
    // `BI-39` D7: the alert decides from this one tile, so the board's other
    // charts are not computed for it.
    .only_chart(chart_id);
    // `SEC-50` slice 2 M4: the chart alert reads as the person who set it —
    // their first tenant, because the runner sends no `X-Tenant` header.
    // A refusal is the tile's own error, which this module already turns
    // into `failed(UNREADABLE)`.
    let payload =
        match crate::routes::dashboard::payload_for(state, &principal, &query, &HeaderMap::new())
            .await
        {
            Ok(payload) => payload,
            Err(response) => {
                return Err(match response.status() {
                    StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => Unreadable::Stop(LOST_ACCESS),
                    _ => failed(UNREADABLE),
                });
            }
        };
    let Some(tile) = payload.get("results").and_then(|r| r.get(chart_id)) else {
        return Err(failed(UNREADABLE));
    };
    if tile.get("error").is_some() {
        return Err(failed(UNREADABLE));
    }
    let columns: Vec<String> = tile
        .get("columns")
        .and_then(Value::as_array)
        .map(|c| {
            c.iter()
                .filter_map(|n| n.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let rows: &[Value] = tile
        .get("rows")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    let watched = format!("chart \"{}\"", chart.spec.title);
    if rule.condition.as_deref() == Some("any_rows") {
        return Ok(Reading::any_rows(&watched, rows.len()));
    }
    let shape = lakehouse_alerts::number_shape(chart.def.kind);
    if shape == lakehouse_alerts::NumberShape::NoNumber {
        return Err(failed(NO_NUMBER_NOW));
    }
    let value = lakehouse_alerts::chart_number(shape, rule.series.as_deref(), &columns, rows)
        .map_err(Unreadable::Failed)?;
    Ok(Reading::against_threshold(rule, &watched, value, locale))
}

/// The 15-minute pass over every enabled chart rule (`only` narrows it to one
/// id, as `?id=` does). Each rule is read as its owner and settled, so it
/// sends once on a crossing and once on the recovery.
pub(crate) async fn evaluate(
    state: &AppState,
    senders: (&WebhookSender, &EmailSender),
    silence: Option<&dyn SilenceSource>,
    states: Option<&dyn StateSource>,
    only: Option<&str>,
) -> Vec<RunResult> {
    let rules = match lakehouse_alerts::list_rules(&state.clickhouse).await {
        Ok(rules) => rules,
        Err(err) => {
            tracing::warn!(%err, "chart alerts: the rules could not be listed");
            return Vec::new();
        }
    };
    let locale = number_locale(state).await;
    let mut out = Vec::new();
    for rule in rules.iter().filter(|r| {
        r.enabled
            && r.kind == AlertKind::Alert
            && r.chart.is_some()
            && only.is_none_or(|id| id == r.id)
    }) {
        out.push(match read(state, rule, &locale).await {
            Ok(reading) => {
                lakehouse_alerts::settle(senders, silence, states, rule, Ok(reading)).await
            }
            Err(Unreadable::Stop(reason)) => lakehouse_alerts::stop(states, rule, reason).await,
            Err(Unreadable::Failed(reason)) => {
                lakehouse_alerts::settle(senders, silence, states, rule, Err(reason)).await
            }
        });
    }
    out
}

/// The stored rule `id`, for the save and delete guards.
///
/// # Errors
///
/// 503 when the rules cannot be read.
pub(crate) async fn stored_rule(state: &AppState, id: &str) -> Result<Option<AlertRule>, ApiError> {
    lakehouse_alerts::get_rule(&state.clickhouse, id)
        .await
        .map_err(|err| {
            tracing::warn!(%err, "an alert rule could not be read before a change");
            ApiError::Unavailable("the alert rules could not be read".to_owned())
        })
}

/// Whether `principal` may manage `rule` (create/edit/delete — `BI-19` C3):
/// the `alert:write` permission, or their own chart rule. With no principal it
/// is `false` (`BI-19` C review SF-4, principle 3: the guard never opens for an
/// unknown caller).
///
/// `SEC-91` (`LH-EXTRA-12`, amending `DEC-16`): `alert:write` is **not** an
/// alert administrator. This function governs edit/delete permission ONLY;
/// seeing a rule's webhook/email target, reading observed values, and
/// test-running a rule are governed by [`may_see_target`]
/// (`alert_scope::is_owner_or_admin`), which admits only the rule's owner and
/// Platform Admin (`*:*`).
pub(crate) fn may_manage(principal: Option<&Principal>, rule: Option<&AlertRule>) -> bool {
    let Some(principal) = principal else {
        return false;
    };
    principal.has("alert:write")
        || rule.is_some_and(|r| {
            r.chart.is_some()
                && r.owner_id.as_deref() == Some(principal.id.uuid().to_string().as_str())
        })
}

/// `SEC-91` (`LH-EXTRA-12`, amending `DEC-16`): whether `principal` may see
/// `rule`'s webhook/email target, see observed values, or test-run it.
///
/// True only for the rule's owner or a Platform Admin (`*:*`) — split out from
/// [`may_manage`] so non-owner `alert:write` holders cannot read another user's
/// webhook secrets or run their rules.
pub(crate) fn may_see_target(principal: Option<&Principal>, rule: Option<&AlertRule>) -> bool {
    rule.is_some_and(|r| crate::routes::alert_scope::is_owner_or_admin(principal, r))
}

/// The save guard of `POST` and `PUT /api/alerts` (`BI-19` part C, C3), run
/// after the scope checks: the router's floor is "signed in", so the permission
/// is judged here. `stored` is the rule `id` names, read once by the caller
/// ([`stored_rule`]), which also uses it to decide whether the rule's state is
/// kept.
///
/// - Without `alert:write`, only a chart alert whose target is the person's own
///   address (planner decision 1), on a chart they can view; and a change needs
///   an existing **chart** rule that they own: any other id, an unknown one
///   included, is 403 (`BI-19` C review C-R1).
/// - A chart alert needs the chart visible to the caller (404 as for an unknown
///   one) and, on a restricted dashboard, an own-address target (Q-R12). When
///   `preserved_hidden_target` is `true` (`SEC-91 review fix`, BLOCKER B1),
///   Q-R12 is checked against the stored owner's own address rather than
///   skipped, so a non-owner cannot redirect a hidden webhook or external email
///   onto a restricted chart.
/// - Sets `input.owner_id` (`BI-39` D2, `SEC-89`): the saving human caller for
///   every `alert` and `digest` rule that is saved, a new one or a changed one
///   — chart or not (`BI-19` C review C-R2: a rule is read as whoever ends up
///   owning it, and its chart/board, filters and target were judged as the
///   caller, so it is not kept as the previous owner). Service identities
///   cannot create or update a `digest` rule (`SEC-89`: 400).
///   `SEC-91` / `SEC-89 Opus R1 review fix` (B1): when
///   `preserved_hidden_target` is `true` (a non-owner `alert:write` caller
///   submitted an edit with a blank target to preserve a hidden stored target),
///   ownership stays with `stored.owner_id` (for both `alert` and `digest`
///   rules) so the editor cannot take ownership and read back the previous
///   owner's secret webhook/email URL. Event kinds keep the stored owner;
///   nothing for a new one.
///
/// # Errors
///
/// 401 for a chart alert or digest with no principal; 400 when a service
/// identity saves a digest or for a restricted dashboard; 403 `alert:write`;
/// 404 for a chart the caller cannot see.
pub(crate) async fn authorise_save(
    state: &AppState,
    principal: Option<&Principal>,
    id: Option<&str>,
    stored: Option<&AlertRule>,
    preserved_hidden_target: bool,
    input: &mut AlertRuleInput,
) -> Result<(), ApiError> {
    let chart = input
        .chart
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned);
    let kind = AlertKind::from_input(input.kind.as_deref());
    let Some(principal) = principal else {
        return if chart.is_some() || kind == AlertKind::Digest {
            Err(ApiError::unauthorized())
        } else {
            Ok(())
        };
    };
    let me = principal.id.uuid().to_string();
    let has_write = principal.has("alert:write");
    let kind_is_alert = kind == AlertKind::Alert;
    // BI-19 C review C-R1: without the permission a change is to one's own
    // chart rule or nothing, whatever kind the stored rule is.
    if !has_write
        && id.is_some()
        && !stored.is_some_and(|r| r.chart.is_some() && r.owner_id.as_deref() == Some(me.as_str()))
    {
        return Err(ApiError::PermissionDenied("alert:write".to_owned()));
    }
    if kind == AlertKind::Digest {
        // SEC-89: digests read as their live human owner intersected with
        // `Dashboard Viewer`, so only a human principal can own one.
        let PrincipalId::User(uid) = principal.id else {
            return Err(ApiError::BadRequest(DIGESTS_FOR_PEOPLE.to_owned()));
        };
        if !has_write {
            return Err(ApiError::PermissionDenied("alert:write".to_owned()));
        }
        // SEC-89 Opus R1 review fix (B1: keep SEC-91 hidden-target owner
        // preservation on digest PUT): when a non-owner preserves a hidden
        // stored target unchanged, keep `stored.owner_id` (or `None` for legacy
        // ownerless digests so the next run stops closed with `NO_OWNER`) so
        // the editor cannot take ownership and read back the previous owner's
        // secret webhook/email URL.
        input.owner_id = if preserved_hidden_target {
            stored.and_then(|r| r.owner_id.clone())
        } else {
            Some(uid.to_string())
        };
        return Ok(());
    }
    if chart.is_none() || !kind_is_alert {
        if !has_write {
            return Err(ApiError::PermissionDenied("alert:write".to_owned()));
        }
        // `BI-39` D2: a saved alert rule belongs to whoever saved it last, so
        // `watches_differ` (`owner_id`) starts its state over when the owner
        // changes — the number is read as somebody else now.
        // `SEC-91`: if a non-owner preserved a hidden target unchanged, keep
        // `stored.owner_id` so the editor cannot read back the secret target.
        // Event kinds are not threshold rules and keep today's owner.
        input.owner_id = if kind_is_alert && !preserved_hidden_target {
            Some(me)
        } else {
            stored.and_then(|r| r.owner_id.clone())
        };
        return Ok(());
    }
    let Some(chart) = chart else {
        return Ok(());
    };
    let own_target = input.channel.as_deref() == Some("email")
        && address_of(state, &me).await.is_some_and(|own| {
            own == input
                .target
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        });
    if !has_write && !own_target {
        return Err(ApiError::PermissionDenied(OWN_EMAIL_ONLY.to_owned()));
    }
    let viewer = viewer_for(state, principal).await?;
    let visible = store::list_stored_charts(&state.clickhouse, &viewer)
        .await
        .map_err(|err| crate::routes::dashboard_folders::classify_ch_error(&err))?;
    let Some(found) = visible.iter().find(|c| c.spec.id == chart) else {
        return Err(ApiError::NotFound(CHART_NOT_FOUND.to_owned()));
    };
    let restricted = board_is_restricted(state.pg.as_deref(), &state.clickhouse, &found.board)
        .await
        .unwrap_or(true);
    // `SEC-91 review fix` (BLOCKER B1): never skip Q-R12 when preserving a
    // hidden target; verify the preserved target is the stored owner's own
    // email address so a non-owner cannot redirect a hidden webhook or external
    // email onto a restricted chart (or keep one after a board becomes
    // restricted).
    let target_allowed_on_restricted = if preserved_hidden_target {
        match stored.and_then(|r| r.owner_id.as_deref().map(|owner| (owner, r))) {
            Some((owner, rule)) => targets_only_the_owner(state, owner, rule).await,
            None => false,
        }
    } else {
        own_target
    };
    if restricted && !target_allowed_on_restricted {
        return Err(ApiError::BadRequest(RESTRICTED_SAVE.to_owned()));
    }
    // BI-19 C review C-R2 / SEC-91: the caller owns the rule from this save on
    // unless they preserved the previous owner's hidden target unchanged.
    input.owner_id = if preserved_hidden_target {
        stored.and_then(|r| r.owner_id.clone())
    } else {
        Some(me)
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{may_manage, may_see_target};

    /// `BI-19` C review SF-4: with no principal the guard is closed.
    #[test]
    fn a_delete_with_no_principal_is_refused() {
        assert!(!may_manage(None, None));
        assert!(!may_see_target(None, None));
    }
}
