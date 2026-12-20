//! `GET`/`PUT /api/settings/reporting` — the deployment's report time zone
//! and first day of the week (`BI-9`), and the number locale, company palette
//! and allowed fonts (`BI-17` part A, migration `0086`), and the sites image
//! and web cards may load from (`BI-16` part B, migration `0087`).
//!
//! # Why one deployment-wide setting
//!
//! Grouping a timestamp by day or month, and the relative date filters
//! ("this month", "last 7 days"), both need to know which zone's midnight
//! counts. One zone for everybody keeps a chart and a filter from disagreeing
//! (feature page `docs/core/features/time-grain.md`, "Limits to tell a
//! customer"). Stored in Postgres (`reporting_settings`, migration `0070`);
//! with no row saved the defaults apply (`Asia/Jakarta`, Monday).
//!
//! # Who may do what
//!
//! Reading needs only a sign-in: the console reads the zone and the first day
//! to label axes. Changing needs `settings:write`, a new permission string
//! that follows the rules at the top of `policy.rs`: no seed grant, only a
//! `*:*` holder (Platform Admin) has it until an operator grants it to a role.
//!
//! Two lists are in the answer only for a caller with `settings:write` (`PR
//! #204` review (SHOULD-FIX) 3): the roles that may not download
//! (`downloadDeniedRoles`) and the outside domains a report may go to
//! (`reportAllowedDomains`). They name the deployment's roles and its
//! partners, which every signed-in person has no business reading. Everything
//! else — the content sites among it — is everybody's.
//!
//! # The formatting fields
//!
//! `numberLocale` (`en-US` or `id-ID`), `companyPalette` (empty, or 2 to 12
//! `#rrggbb`) and `fonts` (a subset of the console's shipped fonts) are
//! optional on the body: one that is not sent keeps the value stored (or the
//! default), so the time zone form of `BI-9` still works unchanged. They
//! reach every view through the dashboard payload's `reporting` object
//! ([`add_formatting`]), so a public link and a signed embed format numbers
//! and pick colours the way the console does.
//!
//! # Content sites
//!
//! `contentSites` (0 to 50 entries, `https://host[:port]`, no wildcard) is the
//! list an image or web card's address must belong to
//! ([`lakehouse_bi::embed_access::validate_content_sites`], the same parser as
//! the signed-embed sites). It is optional like the formatting fields, rides in
//! the `reporting` object so every view applies the same list, and an empty
//! list (the default) means no such card can be saved: fail closed. The
//! console and the assistant check a card's address against it at save
//! (`lakehouse_bi::types_b::check_content_url`).
//!
//! # The zone is checked against the engine
//!
//! A name is saved only if it has the shape of a zone name
//! ([`lakehouse_bi::grain::TimeZoneName`]) and `system.time_zones` lists it,
//! so a typo cannot reach every dashboard's SQL. That table is readable by a
//! user with `SELECT` on one database only (measured on `ClickHouse` 26.8), so
//! the check needs no privilege the API's user lacks. A failure of the engine
//! or the database goes through `upstream_error`.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::multipart::MultipartError;
use axum::extract::{Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use lakehouse_auth::Principal;
use lakehouse_bi::embed_access::validate_content_sites;
use lakehouse_bi::formatting::{COMPANY_PALETTE_LEN, NUMBER_LOCALES, SHIPPED_FONTS, is_hex_color};
use lakehouse_bi::grain::{TimeContext, WeekStart};
use lakehouse_core::ApiError;
use lakehouse_core::ident::SqlLiteral;
use lakehouse_store::audit::NewAuditEvent;
use lakehouse_store::workspace_settings::{self, ImageKind, StoredImage, WorkspaceSettings};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Digest as _;
use std::collections::BTreeSet;
use uuid::Uuid;

use crate::audit_coverage;
use crate::error::ApiResult;
use crate::json::ApiJson;
use crate::runtime_settings::{
    EffectiveAssistant, EffectiveEmail, EffectiveSignIn, EffectiveSso, Source,
    check_assistant_address,
};
use crate::state::AppState;
use crate::upstream_error;

/// What the person is told when `contentSites` is not a list of sites.
const CONTENT_SITES_REFUSED: &str = "contentSites must be at most 50 sites, each written \
https://host or https://host:port, with no wildcard, path or user name.";

/// What the person is told when `downloadDeniedRoles` names a role that does
/// not exist.
const DOWNLOAD_ROLES_REFUSED: &str = "downloadDeniedRoles must name roles that exist.";

/// What the person is told when `reportAllowedDomains` is not at most 50
/// domain names (`RPT-1`, D8).
const REPORT_DOMAINS_REFUSED: &str = "reportAllowedDomains must be at most 50 domain names such as example.com, with no wildcard, address or path.";

/// What the person is told when `resultCache` is not a freshness rule or its
/// minutes are out of range (`BI-4` part B, feature decision 2).
const RESULT_CACHE_REFUSED: &str = "resultCache must be {\"mode\": \"default\"} or {\"mode\": \"fresh\"}, or {\"mode\": \"minutes\", \"minutes\": a whole number from 1 to 1440}.";

/// What the person is told when their roles may not download (`BI-1`, D7).
pub(crate) const DOWNLOADS_OFF: &str = "Downloads are switched off for your role.";

/// What the person is told when the body is not the two fields.
const BODY_SHAPE: &str = "body must be {\"timeZone\": string, \"weekStart\": \"monday\"|\"sunday\", \
\"numberLocale\"?: \"en-US\"|\"id-ID\", \"companyPalette\"?: [\"#rrggbb\", ...], \"fonts\"?: [string, ...], \"contentSites\"?: [\"https://host\", ...], \"downloadDeniedRoles\"?: [string, ...], \"reportAllowedDomains\"?: [string, ...], \"publicLinksEnabled\"?: boolean, \"resultCache\"?: {\"mode\": \"default\"|\"fresh\"|\"minutes\", \"minutes\"?: number}}";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SettingsBody {
    time_zone: String,
    week_start: String,
    number_locale: Option<String>,
    company_palette: Option<Vec<String>>,
    fonts: Option<Vec<String>>,
    content_sites: Option<Vec<String>>,
    download_denied_roles: Option<Vec<String>>,
    report_allowed_domains: Option<Vec<String>>,
    public_links_enabled: Option<bool>,
    /// `BI-4` part B: absent keeps the stored rule. Read as raw JSON so a
    /// malformed rule gets [`RESULT_CACHE_REFUSED`], not the body-shape text.
    result_cache: Option<Value>,
}

/// The formatting half of the settings, as the console reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FormatSettings {
    pub number_locale: String,
    pub company_palette: Vec<String>,
    pub fonts: Vec<String>,
    pub content_sites: Vec<String>,
    /// Role names that may not download (`BI-1`, D7). Not part of
    /// [`Self::to_json`]: the payload every view reads (a public link and a
    /// signed embed included) must not list the deployment's role names; the
    /// settings screen reads it through `body_json`, and the dashboard page
    /// gets only the answer for its own viewer (`canDownload`).
    pub download_denied_roles: Vec<String>,
    /// The outside email domains a scheduled report may go to (`RPT-1`, D8).
    /// Like `download_denied_roles`, not part of [`Self::to_json`].
    pub report_allowed_domains: Vec<String>,
    /// Whether public links work (`BI-19` part A, feature A7). Not part of
    /// [`Self::to_json`]: an anonymous reader has no use for it, and an
    /// administrator reads it through `body_json`.
    pub public_links_enabled: bool,
    /// The install's freshness rule for remembered dashboard results (`BI-4`
    /// part B). Not part of [`Self::to_json`]: the dashboard payload carries
    /// the board's effective rule as `cacheRule`; the settings screen reads
    /// this one through `body_json`.
    pub result_cache: lakehouse_bi::cache_rule::CacheRule,
}

impl Default for FormatSettings {
    /// What a deployment that never saved gets: `en-US` separators, no
    /// company palette, every shipped font allowed (so no chart changes).
    fn default() -> Self {
        Self {
            number_locale: NUMBER_LOCALES[0].to_owned(),
            company_palette: Vec::new(),
            fonts: SHIPPED_FONTS.iter().map(|f| (*f).to_owned()).collect(),
            content_sites: Vec::new(),
            download_denied_roles: Vec::new(),
            report_allowed_domains: Vec::new(),
            public_links_enabled: true,
            result_cache: lakehouse_bi::cache_rule::CacheRule::Follow,
        }
    }
}

impl FormatSettings {
    fn from_row(row: &lakehouse_store::reporting_settings::ReportingSettings) -> Self {
        Self {
            number_locale: row.number_locale.clone(),
            company_palette: row.company_palette.clone(),
            fonts: row.fonts.clone(),
            content_sites: row.content_sites.clone(),
            download_denied_roles: row.download_denied_roles.clone(),
            report_allowed_domains: row.report_allowed_domains.clone(),
            public_links_enabled: row.public_links_enabled,
            // A stored pair the CHECKs should have refused reads as "always
            // fresh" (fail closed), never as the default.
            result_cache: lakehouse_bi::cache_rule::CacheRule::parse(
                &row.result_cache_mode,
                row.result_cache_minutes.map(i64::from),
            )
            .unwrap_or(lakehouse_bi::cache_rule::CacheRule::Fresh),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "numberLocale": self.number_locale,
            "companyPalette": self.company_palette,
            "fonts": self.fonts,
            "contentSites": self.content_sites,
        })
    }
}

/// The formatting settings every dashboard read carries, loaded once per
/// request. No Postgres pool or no saved row means the defaults.
///
/// # Errors
///
/// A database failure is reported through `upstream_error`.
pub(crate) async fn format_settings(state: &AppState) -> Result<FormatSettings, ApiError> {
    let Some(pool) = state.pg.as_deref() else {
        return Ok(FormatSettings::default());
    };
    let saved = lakehouse_store::reporting_settings::get(pool)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    Ok(saved
        .as_ref()
        .map_or_else(FormatSettings::default, FormatSettings::from_row))
}

/// Add the formatting settings to a dashboard payload's `reporting` object
/// (`BI-17` part A, D5), so the console, a public link and a signed embed all
/// read them from the one place `BI-9` put the time zone.
pub(crate) fn add_formatting(body: &mut Value, format: &FormatSettings) {
    let Some(reporting) = body.get_mut("reporting").and_then(Value::as_object_mut) else {
        return;
    };
    if let Value::Object(fields) = format.to_json() {
        reporting.extend(fields);
    }
}

/// The content sites of a board's image and web cards: the deployment's list,
/// in the order it was saved, narrowed to the origins those cards load from
/// (their address as `https://host[:port]`; every other kind has none).
///
/// `PR #233 review SHOULD-FIX 1`: the embed payload (`embed::render_board_payload`)
/// and the frame answer (`embed::board_content_sites`) both narrow with this
/// one function over the same cards (`embed::board_cards`), so the policy can
/// neither refuse a card the payload shows nor allow a site no card uses. The
/// whole list would tell whoever reads a shared link which sites the
/// deployment allows (`PR #199 review M SHOULD-FIX BI-16 1`, decision M6), and
/// a card whose site was taken off the list is not in it any more, so the card
/// says so, as it does in the console.
pub(crate) fn content_sites_of_cards(
    cards: &[&lakehouse_bi::store::StoredChartSpec],
    format: &FormatSettings,
) -> Vec<String> {
    let mut origins: Vec<String> = Vec::new();
    for card in cards {
        // The stored definition of an image or web card carries its address;
        // every other kind has none.
        let Some(url) = card.def.types.url.as_deref() else {
            continue;
        };
        if let Some(origin) = lakehouse_bi::embed_access::https_origin_of(url)
            && !origins.contains(&origin)
        {
            origins.push(origin);
        }
    }
    format
        .content_sites
        .iter()
        .filter(|site| origins.contains(site))
        .cloned()
        .collect()
}

/// Add the formatting settings to an anonymous payload (a public link or a
/// signed embed): the number locale, the company palette and the fonts as
/// everywhere, and the content sites of that dashboard's own image and web
/// cards, already narrowed by [`content_sites_of_cards`].
pub(crate) fn add_formatting_for_anonymous(
    body: &mut Value,
    format: &FormatSettings,
    content_sites: &[String],
) {
    add_formatting(body, format);
    let Some(reporting) = body.get_mut("reporting").and_then(Value::as_object_mut) else {
        return;
    };
    reporting.insert("contentSites".to_owned(), json!(content_sites));
}

/// Check the optional formatting fields of a body against the closed lists,
/// with the sentence the person is told.
fn checked_formatting(
    parsed: &SettingsBody,
    current: &FormatSettings,
    known_roles: Option<&[String]>,
) -> Result<FormatSettings, ApiError> {
    let number_locale = match &parsed.number_locale {
        Some(l) if NUMBER_LOCALES.contains(&l.as_str()) => l.clone(),
        Some(_) => {
            return Err(ApiError::BadRequest(
                "numberLocale must be en-US or id-ID.".to_owned(),
            ));
        }
        None => current.number_locale.clone(),
    };
    let company_palette = match &parsed.company_palette {
        Some(p) if p.is_empty() => Vec::new(),
        Some(p) if !COMPANY_PALETTE_LEN.contains(&p.len()) => {
            return Err(ApiError::BadRequest(
                "The company palette needs 2 to 12 colours, or none.".to_owned(),
            ));
        }
        Some(p) if !p.iter().all(|c| is_hex_color(c)) => {
            return Err(ApiError::BadRequest(
                "Every company palette colour must look like #1a2b3c.".to_owned(),
            ));
        }
        Some(p) => p.iter().map(|c| c.to_ascii_lowercase()).collect(),
        None => current.company_palette.clone(),
    };
    let fonts = match &parsed.fonts {
        Some(f) if f.iter().all(|id| SHIPPED_FONTS.contains(&id.as_str())) => {
            // Shipped order, no duplicates: the stored list is a set.
            SHIPPED_FONTS
                .iter()
                .filter(|id| f.iter().any(|x| x == **id))
                .map(|id| (*id).to_owned())
                .collect()
        }
        Some(_) => {
            return Err(ApiError::BadRequest(
                "fonts must be chosen from the fonts the console ships.".to_owned(),
            ));
        }
        None => current.fonts.clone(),
    };
    let content_sites = match &parsed.content_sites {
        // A fixed sentence: the validator names the first bad entry, and an
        // entry is the administrator's own text, but a response never echoes
        // text built by a validator (SEC-11's guard reads this line).
        Some(sites) => validate_content_sites(sites)
            .map_err(|_| ApiError::BadRequest(CONTENT_SITES_REFUSED.to_owned()))?,
        None => current.content_sites.clone(),
    };
    let download_denied_roles = match (&parsed.download_denied_roles, known_roles) {
        (Some(roles), Some(known)) => {
            // `BI-1` D7: only names of roles that exist, so a typo does not
            // look like a rule. A fixed sentence (the names are the
            // caller's own text).
            if roles.iter().all(|r| known.contains(r)) {
                let mut roles = roles.clone();
                roles.sort();
                roles.dedup();
                roles
            } else {
                return Err(ApiError::BadRequest(DOWNLOAD_ROLES_REFUSED.to_owned()));
            }
        }
        _ => current.download_denied_roles.clone(),
    };
    let report_allowed_domains = match &parsed.report_allowed_domains {
        // A fixed sentence: the entries are the administrator's own text.
        Some(domains) => validate_report_domains(domains)
            .ok_or_else(|| ApiError::BadRequest(REPORT_DOMAINS_REFUSED.to_owned()))?,
        None => current.report_allowed_domains.clone(),
    };
    Ok(FormatSettings {
        number_locale,
        company_palette,
        fonts,
        content_sites,
        download_denied_roles,
        report_allowed_domains,
        public_links_enabled: parsed
            .public_links_enabled
            .unwrap_or(current.public_links_enabled),
        result_cache: match &parsed.result_cache {
            // A fixed sentence: the rule is the caller's own text.
            Some(raw) => serde_json::from_value(raw.clone())
                .map_err(|_| ApiError::BadRequest(RESULT_CACHE_REFUSED.to_owned()))?,
            None => current.result_cache,
        },
    })
}

/// The outside email domains for reports (`RPT-1`, D8): at most 50, each a
/// valid domain name (`report_runner::domain_is_valid`: no wildcard, at least
/// two labels), lower-cased, sorted, no duplicates. `None` when any entry or the
/// count is refused.
fn validate_report_domains(domains: &[String]) -> Option<Vec<String>> {
    if domains.len() > 50 {
        return None;
    }
    let mut out = Vec::with_capacity(domains.len());
    for raw in domains {
        let domain = raw.trim().to_ascii_lowercase();
        if !crate::routes::report_runner::domain_is_valid(&domain) {
            return None;
        }
        out.push(domain);
    }
    out.sort();
    out.dedup();
    Some(out)
}

/// Whether `principal` may download (`BI-1`, D7): a Platform Admin always,
/// and when no role is switched off everyone; otherwise a person who holds
/// at least one role that is not on the list. The one copy: the PDF route,
/// the chart and table exports, the dashboard payload's `canDownload` and the
/// assistant's tools all call it (rule 4).
#[must_use]
pub(crate) fn may_download(principal: &Principal, denied_roles: &[String]) -> bool {
    // QA `LH-ADM-6-01`: an SSO-mapped Platform Admin holds `*:*` in
    // `permissions` but no role in `role_names`, so the role-name check
    // alone would refuse them when the deny list is non-empty.
    if denied_roles.is_empty()
        || principal.permissions.grants_unrestricted()
        || principal
            .role_names
            .iter()
            .any(|r| r == PLATFORM_ADMIN_ROLE)
    {
        return true;
    }
    principal
        .role_names
        .iter()
        .any(|role| !denied_roles.contains(role))
}

/// The role that always may download, whatever the list says.
const PLATFORM_ADMIN_ROLE: &str = "Platform Admin";

/// Refuse with [`DOWNLOADS_OFF`] unless `principal` may download.
///
/// # Errors
///
/// 403 when every role of the person is switched off; the settings read
/// failing is reported through `upstream_error`.
pub(crate) async fn require_download(
    state: &AppState,
    principal: &Principal,
) -> Result<(), ApiError> {
    let settings = format_settings(state).await?;
    if may_download(principal, &settings.download_denied_roles) {
        Ok(())
    } else {
        Err(ApiError::PermissionDenied(DOWNLOADS_OFF.to_owned()))
    }
}

/// Today's date in the report time zone, `YYYY-MM-DD`, for a download's file
/// name (`BI-1` review note: it was the UTC date). The engine knows the zone
/// list, so it is asked (`toDate(now(zone))`, the same expression "today" is
/// everywhere else); when it cannot answer, the UTC date stands and the failure
/// is logged under a reference.
pub(crate) async fn report_date(state: &AppState) -> String {
    let utc = || chrono::Utc::now().format("%Y-%m-%d").to_string();
    let Ok(time) = time_context(state).await else {
        return utc();
    };
    let sql = format!("SELECT toString({}) AS d", time.today_expr());
    match state.clickhouse.rows(&sql, None).await {
        Ok(rows) => rows
            .first()
            .and_then(|r| r.get("d"))
            .and_then(Value::as_str)
            .filter(|d| d.len() == 10 && d.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
            .map_or_else(utc, str::to_owned),
        Err(err) => {
            let _logged = upstream_error::report_ch(&upstream_error::DATABASE, &err);
            utc()
        }
    }
}

/// The time context every dashboard read uses, loaded once per request.
///
/// No Postgres pool or no saved row means the defaults, not an error: a
/// deployment that never opened Settings behaves as it was told it would.
///
/// # Errors
///
/// A database failure is reported through `upstream_error` (no fabricated
/// default, which would shift every date silently); a stored row that no
/// longer validates (edited by hand around the CHECKs) is a fixed `500`.
pub(crate) async fn time_context(state: &AppState) -> Result<TimeContext, ApiError> {
    let ctx = base_time_context(state).await?;
    // BI-16 part C3: the uploaded maps `RegionOf` may name ride in the context
    // every formula compile receives. A map list that cannot be read leaves
    // none (logged): `RegionOf` then says it finds no such map.
    let Some(pool) = state.pg.as_deref() else {
        return Ok(ctx);
    };
    let maps = match lakehouse_store::geo_map::list(pool).await {
        Ok(rows) => rows
            .into_iter()
            .map(|m| lakehouse_bi::geo::SpatialMap {
                id: m.id,
                name: m.name,
                region_lookup: m.region_lookup,
            })
            .collect(),
        Err(err) => {
            tracing::warn!(%err, "the uploaded maps could not be listed for the formula compiler");
            Vec::new()
        }
    };
    Ok(ctx.with_maps(maps))
}

/// [`time_context`] without the uploaded maps.
async fn base_time_context(state: &AppState) -> Result<TimeContext, ApiError> {
    let Some(pool) = state.pg.as_deref() else {
        return Ok(TimeContext::default());
    };
    let saved = lakehouse_store::reporting_settings::get(pool)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let Some(saved) = saved else {
        return Ok(TimeContext::default());
    };
    let week_start = WeekStart::parse(&saved.week_start);
    week_start
        .and_then(|w| TimeContext::new(&saved.time_zone, w).ok())
        // BI-16 part B: the content sites ride in the context every chart
        // save already receives (see `TimeContext`).
        .map(|ctx| {
            ctx.with_content_sites(saved.content_sites.clone())
                // BI-17 part A, decision 6: the company palette rides in the
                // context every chart save already receives, so the
                // assistant's `create_chart` can draw a new chart with it.
                .with_company_palette(saved.company_palette.clone())
        })
        .ok_or_else(|| ApiError::Internal("The reporting settings are invalid.".to_owned()))
}

/// The settings answer. `administrator` says whether the caller may read the
/// two lists only an administrator reads (the roles that may not download and
/// the outside domains a report may go to); they are left out of the answer
/// for anyone else (`PR #204` review (SHOULD-FIX) 3).
fn body_json(
    ctx: &TimeContext,
    format: &FormatSettings,
    saved: bool,
    administrator: bool,
) -> Value {
    let mut body = json!({
        "timeZone": ctx.zone(),
        "weekStart": ctx.week_start().as_str(),
        "saved": saved,
        // BI-19 part A and BI-4 part B: the public-links switch and the
        // result-cache rule are read by everyone who signs in (the first by
        // the public-link pages, the second by every dashboard read), so
        // they are in the answer for every caller.
        "publicLinksEnabled": format.public_links_enabled,
        "resultCache": format.result_cache.to_json(),
    });
    // PR #204 review (SHOULD-FIX) 3: the two lists only an administrator
    // reads are in the answer only for a caller with `settings:write`.
    if administrator {
        body["downloadDeniedRoles"] = json!(format.download_denied_roles);
        body["reportAllowedDomains"] = json!(format.report_allowed_domains);
    }
    if let (Some(map), Value::Object(fields)) = (body.as_object_mut(), format.to_json()) {
        map.extend(fields);
    }
    body
}

/// `GET /api/settings/reporting` — the zone and first day in use, and whether
/// they were ever saved (`saved: false` means these are the defaults).
///
/// The two lists only an administrator reads — the roles that may not download
/// and the outside domains a report may go to — are in the answer only for a
/// caller with `settings:write` (`PR #204` review (SHOULD-FIX) 3): they name
/// the deployment's roles and its partners, which every signed-in person has
/// no business reading. Everything else, the content sites among it, is
/// everybody's (`SEC-47`'s Content-Security-Policy reads this answer from the
/// console server for every signed-in page).
///
/// # Errors
///
/// 5xx from [`time_context`] when the settings cannot be read.
pub async fn get_reporting(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<ApiJson<Value>> {
    let ctx = time_context(&state).await?;
    let format = format_settings(&state).await?;
    let saved = match state.pg.as_deref() {
        Some(pool) => lakehouse_store::reporting_settings::get(pool)
            .await
            .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?
            .is_some(),
        None => false,
    };
    Ok(ApiJson(body_json(
        &ctx,
        &format,
        saved,
        principal.has("settings:write"),
    )))
}

/// `PUT /api/settings/reporting` — save `{timeZone, weekStart}` and, when
/// sent, `{numberLocale, companyPalette, fonts, contentSites}`.
///
/// The route's audit rows are the handler's (plan D3): the save writes one
/// naming the settings that changed, and a save this handler refuses writes
/// its own `refused` row.
///
/// # Errors
///
/// 400 with a fixed message when the body is not those fields, the first
/// day is not `monday` or `sunday`, the locale, palette, fonts or content
/// sites are outside their lists, or the engine does not know the zone;
/// 503 without a Postgres pool; 5xx through `upstream_error` when the engine
/// or the database fails.
pub async fn put_reporting(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    let reply = save_reporting(&state, &principal, body).await;
    match reply {
        Ok(reply) => Ok(reply),
        Err(err) => {
            // Plan D3: the route's refusal row is now the handler's to write;
            // the gate's 403 row is separate and already written there.
            if let Some(status) = handler_refusal_status(&err) {
                audit_settings_refusal(
                    &state,
                    &principal,
                    "settings.reporting.update",
                    "reporting",
                    status,
                )
                .await;
            }
            Err(err.into())
        }
    }
}

/// The settings as the console names them, under `reporting` (plan D3): the
/// snapshot the save's row diffs against, so the paths read
/// `reporting.resultCache.mode` the way the console's answer names them.
fn reporting_snapshot(row: &lakehouse_store::reporting_settings::ReportingSettings) -> Value {
    json!({
        "reporting": {
            "timeZone": row.time_zone,
            "weekStart": row.week_start,
            "numberLocale": row.number_locale,
            "companyPalette": row.company_palette,
            "fonts": row.fonts,
            "contentSites": row.content_sites,
            "downloadDeniedRoles": row.download_denied_roles,
            "reportAllowedDomains": row.report_allowed_domains,
            "publicLinksEnabled": row.public_links_enabled,
            "resultCache": {
                "mode": row.result_cache_mode,
                "minutes": row.result_cache_minutes,
            },
        }
    })
}

/// The save behind [`put_reporting`], whose errors the wrapper turns into the
/// refusal row.
async fn save_reporting(
    state: &AppState,
    principal: &Principal,
    body: Bytes,
) -> Result<ApiJson<Value>, ApiError> {
    // Parsed by hand so a malformed body gets this module's message.
    let parsed: SettingsBody =
        serde_json::from_slice(&body).map_err(|_| ApiError::BadRequest(BODY_SHAPE.to_owned()))?;
    let week_start = WeekStart::parse(&parsed.week_start)
        .ok_or_else(|| ApiError::BadRequest("weekStart must be monday or sunday.".to_owned()))?;
    let ctx = TimeContext::new(&parsed.time_zone, week_start)
        .map_err(|_| ApiError::BadRequest("Unknown time zone.".to_owned()))?;
    let Some(pool) = state.pg.as_deref() else {
        return Err(ApiError::Unavailable(
            "Settings need a database, and none is configured.".to_owned(),
        ));
    };
    let current = format_settings(state).await?;
    // Role names are read only when the body sends the list.
    let known_roles = if parsed.download_denied_roles.is_some() {
        Some(
            lakehouse_store::identity::list_roles(pool)
                .await
                .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?
                .into_iter()
                .map(|r| r.name)
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };
    let format = checked_formatting(&parsed, &current, known_roles.as_deref())?;
    if !engine_knows_zone(state, ctx.zone()).await? {
        return Err(ApiError::BadRequest("Unknown time zone.".to_owned()));
    }
    // Plan D3b: the save returns the row it replaced, read in the save's own
    // transaction, so two racing saves cannot name each other's settings as
    // unchanged.
    let (replaced, stored) = lakehouse_store::reporting_settings::upsert(
        pool,
        &lakehouse_store::reporting_settings::ReportingSettings {
            time_zone: ctx.zone().to_owned(),
            week_start: week_start.as_str().to_owned(),
            number_locale: format.number_locale,
            company_palette: format.company_palette,
            fonts: format.fonts,
            content_sites: format.content_sites,
            download_denied_roles: format.download_denied_roles,
            report_allowed_domains: format.report_allowed_domains,
            public_links_enabled: format.public_links_enabled,
            result_cache_mode: format.result_cache.mode().to_owned(),
            result_cache_minutes: format
                .result_cache
                .minutes()
                .and_then(|m| i32::try_from(m).ok()),
        },
        &principal.id.uuid().to_string(),
    )
    .await
    .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    // Plan D3: the row names the settings that changed, from the row this
    // save replaced against the row now stored — the paths only, never a
    // value. No row existed before: the save set every part of it, so it
    // diffs against an empty `reporting`.
    let paths = changed_setting_paths(
        &replaced
            .as_ref()
            .map_or_else(|| json!({ "reporting": {} }), reporting_snapshot),
        &reporting_snapshot(&stored),
    );
    let detail = (!paths.is_empty()).then(|| paths.join(", "));
    audit_settings_event(
        state,
        principal,
        "settings.reporting.update",
        "reporting",
        json!({ "fields": paths }),
        detail.as_deref(),
    )
    .await;
    // Echo what was stored, through the same constructor reads use.
    let echoed = WeekStart::parse(&stored.week_start)
        .and_then(|w| TimeContext::new(&stored.time_zone, w).ok())
        .unwrap_or(ctx);
    Ok(ApiJson(body_json(
        &echoed,
        &FormatSettings::from_row(&stored),
        true,
        // The caller may save, so they may read the two lists back.
        true,
    )))
}

/// Whether `system.time_zones` lists `zone`. `zone` already has the shape of
/// a zone name and is printed as a literal.
async fn engine_knows_zone(state: &AppState, zone: &str) -> Result<bool, ApiError> {
    let sql = format!(
        "SELECT count() AS n FROM system.time_zones WHERE time_zone = {}",
        SqlLiteral::from(zone)
    );
    let rows = state
        .clickhouse
        .rows(&sql, None)
        .await
        .map_err(|err| upstream_error::ch_error(&upstream_error::DATABASE, &err))?;
    let n = rows
        .first()
        .and_then(|r| r.get("n"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0);
    Ok(n > 0)
}

// ── ADM-7: the deployment's email settings ───────────────────────────────

/// What the person is told when the body is not the email fields.
const EMAIL_BODY_SHAPE: &str = "body must be {\"host\"?: string|null, \"port\"?: number|null, \
\"security\"?: \"tls\"|\"starttls\"|null, \"user\"?: string|null, \"password\"?: string|null, \
\"from\"?: string|null, \"consolePublicUrl\"?: string|null}";

/// What the person is told when the body sends a field the server's
/// environment owns (plan D1). Nothing is written.
const SET_BY_THE_SERVER: &str =
    "This setting is set in the server's environment and cannot be changed here.";

/// What the person is told when the mail server's name is not a host name.
const HOST_REFUSED: &str = "host must be a mail server name, such as smtp.example.com.";

/// What the person is told when the port is not a port number.
const PORT_REFUSED: &str = "port must be a whole number from 1 to 65535.";

/// What the person is told when the security mode is not one of the two.
const SECURITY_REFUSED: &str = "security must be tls or starttls.";

/// What the person is told when the user name is not text.
const USER_REFUSED: &str = "user must be text.";

/// What the person is told when the sender address is not an address.
const FROM_REFUSED: &str = "from must be an email address, such as reports@example.com.";

/// What the person is told when the console's public address is not an
/// http(s) address.
const CONSOLE_URL_REFUSED: &str = "consolePublicUrl must start with http:// or https://.";

/// What the person is told when the caller's account has no address a test
/// email could go to.
const NO_ACCOUNT_ADDRESS: &str = "This account has no email address, so no test email can be sent.";

/// What the person is told when they ask for too many test emails.
const TEST_EMAIL_TOO_SOON: &str = "Wait a moment before asking for another test email.";

/// What the person is told when the installation key that seals the password
/// is not configured.
const NO_INSTALLATION_KEY: &str =
    "The installation key is not configured, so a password cannot be saved.";

/// The product's name as a person reads it in an email (`RPT-3`): the test
/// email and the scheduled report's sign-off both use it, so it lives here.
pub(crate) const PRODUCT_NAME: &str = "RantAI Lakehouse";

/// The subject of the test email (plan D10).
const TEST_EMAIL_SUBJECT: &str = "Test email from RantAI Lakehouse";

/// The fields the body of a save may carry (plan D9). A field that is not
/// there keeps what is stored; a field that is there and `null` clears it.
const EMAIL_FIELDS: [&str; 7] = [
    "host",
    "port",
    "security",
    "user",
    "password",
    "from",
    "consolePublicUrl",
];

/// The body of a save, read as a map of the fields it carries.
///
/// A map, not a struct: a struct with `Option` fields cannot tell a field
/// that was not sent from a field that was sent as `null`, and the two mean
/// different things (keep the stored value, or clear it — plan D5).
///
/// `fields` are the names the body may carry; anything else is refused with
/// `shape`, the fixed sentence that names them.
// ADM-11 review 1 S3: pub(crate) so routes::identity reuses this helper for PATCH parsing.
pub(crate) fn parse_body(
    body: &Bytes,
    fields: &[&str],
    shape: &str,
) -> Result<serde_json::Map<String, Value>, ApiError> {
    let parsed: Value =
        serde_json::from_slice(body).map_err(|_| ApiError::BadRequest(shape.to_owned()))?;
    let Value::Object(sent) = parsed else {
        return Err(ApiError::BadRequest(shape.to_owned()));
    };
    for key in sent.keys() {
        if !fields.contains(&key.as_str()) {
            return Err(ApiError::BadRequest(shape.to_owned()));
        }
    }
    Ok(sent)
}

/// The body of an email save, read as a map of the fields it carries.
fn parse_email_body(body: &Bytes) -> Result<serde_json::Map<String, Value>, ApiError> {
    parse_body(body, &EMAIL_FIELDS, EMAIL_BODY_SHAPE)
}

/// The string a field carries, or `None` when it carries an explicit `null`
/// (which clears the setting). `refused` is the fixed sentence the person
/// is told when the value is not text (plan D9).
fn string_field(refused: &str, value: &Value) -> Result<Option<String>, ApiError> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        _ => Err(ApiError::BadRequest(refused.to_owned())),
    }
}

/// One field of the answer: its effective value and where it came from
/// (plan D1).
fn field_json(value: impl Into<Value>, source: Source) -> Value {
    json!({ "value": value.into(), "source": source.as_str() })
}

/// The email settings answer: every field's effective value and its source.
///
/// The password is never in it — only whether one is set (plan D5). The
/// console shows a field the server owns as read-only, and this is where it
/// learns that.
fn email_settings_json(effective: &EffectiveEmail) -> Value {
    json!({
        "host": field_json(effective.host.clone(), effective.host_source),
        "port": field_json(effective.port, effective.port_source),
        "security": field_json(effective.security.as_str(), effective.security_source),
        "user": field_json(effective.user.clone(), effective.user_source),
        "password": {
            "set": effective.password_set,
            "source": effective.password_source.as_str(),
        },
        "from": field_json(effective.from.clone(), effective.from_source),
        "consolePublicUrl": field_json(
            effective.console_public_url.clone(),
            effective.console_public_url_source,
        ),
    })
}

/// `GET /api/settings/email` — the effective email settings, and where each
/// value comes from (plan D1).
///
/// Reading needs `settings:write` like changing does (plan D4): a mail
/// server's name and account are not for every signed-in person.
///
/// # Errors
///
/// 5xx through `upstream_error` when the saved row cannot be read: the
/// answer must not claim a value is "not set" when the database could not
/// be asked.
pub async fn get_email(State(state): State<AppState>) -> ApiResult<ApiJson<Value>> {
    let effective = crate::runtime_settings::email_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    Ok(ApiJson(email_settings_json(&effective)))
}

/// The new value of a text field, and whether the stored value moves.
///
/// `sent` is `None` when the body did not send the field (keep what is
/// stored), `Some(Value::Null)` when it sent an explicit null (clear it),
/// and a value when it sent one. `check` validates the text and returns the
/// value to store, or `None` when the text is not usable (which is refused
/// with `refused`, the fixed sentence that names the field).
fn text_field(
    sent: Option<&Value>,
    old: Option<&str>,
    refused: &str,
    check: impl Fn(&str) -> Option<String>,
) -> Result<(Option<String>, bool), ApiError> {
    let Some(value) = sent else {
        return Ok((old.map(str::to_owned), false));
    };
    let Some(text) = string_field(refused, value)? else {
        return Ok((None, old.is_some()));
    };
    let checked = check(&text).ok_or_else(|| ApiError::BadRequest(refused.to_owned()))?;
    let changed = old != Some(checked.as_str());
    Ok((Some(checked), changed))
}

/// The new port, and whether the stored port moves.
fn port_field(sent: Option<&Value>, old: Option<i32>) -> Result<(Option<i32>, bool), ApiError> {
    let Some(value) = sent else {
        return Ok((old, false));
    };
    if value.is_null() {
        return Ok((None, old.is_some()));
    }
    let number = value
        .as_i64()
        .ok_or_else(|| ApiError::BadRequest(PORT_REFUSED.to_owned()))?;
    let number = u16::try_from(number)
        .ok()
        .filter(|port| *port > 0)
        .map(i32::from)
        .ok_or_else(|| ApiError::BadRequest(PORT_REFUSED.to_owned()))?;
    Ok((Some(number), old != Some(number)))
}

/// The new sealed secret, and whether the stored one moves.
///
/// The plaintext is sealed before it is stored and never reaches a row, a
/// log or a response (plan D5). The sealed bytes are never compared (the
/// seal is randomised), so a secret that is sent always counts as changed.
///
/// `seal_name` is the associated-data name the secret is sealed under (plan
/// D2) and `refused` the fixed sentence the person is told when the value
/// is not text.
fn secret_field(
    state: &AppState,
    sent: Option<&Value>,
    old: Option<&[u8]>,
    seal_name: &str,
    refused: &str,
) -> Result<(Option<Vec<u8>>, bool), ApiError> {
    let Some(value) = sent else {
        return Ok((old.map(<[u8]>::to_vec), false));
    };
    let Some(plain) = string_field(refused, value)? else {
        return Ok((None, old.is_some()));
    };
    let keyring = state
        .connector_secret_store
        .keyring()
        .map_err(|_| ApiError::Unavailable(NO_INSTALLATION_KEY.to_owned()))?;
    let sealed = keyring
        .seal(seal_name, plain.as_bytes())
        .map_err(|_| ApiError::Unavailable(NO_INSTALLATION_KEY.to_owned()))?;
    Ok((Some(sealed), true))
}

/// The row a save writes, and the names of the fields it changes (plan D6).
///
/// Every field follows the same rule (plan D5): not sent keeps what is
/// stored, an explicit `null` clears it, a value replaces it.
fn email_row_to_save(
    state: &AppState,
    parsed: &serde_json::Map<String, Value>,
    current: Option<&lakehouse_store::email_settings::EmailSettings>,
) -> Result<
    (
        lakehouse_store::email_settings::EmailSettings,
        Vec<&'static str>,
    ),
    ApiError,
> {
    let old_host = current.and_then(|c| c.smtp_host.as_deref());
    let old_port = current.and_then(|c| c.smtp_port);
    let old_security = current.and_then(|c| c.smtp_security.as_deref());
    let old_user = current.and_then(|c| c.smtp_user.as_deref());
    let old_password = current.and_then(|c| c.smtp_pass.as_deref());
    let old_from = current.and_then(|c| c.smtp_from.as_deref());
    let old_url = current.and_then(|c| c.console_public_url.as_deref());

    let (host, host_changed) = text_field(parsed.get("host"), old_host, HOST_REFUSED, |text| {
        let text = text.trim();
        // The workspace's one hostname rule
        // (`lakehouse_store::ingest_spec::validate_hostname`).
        lakehouse_store::ingest_spec::validate_hostname("host", text)
            .ok()
            .map(|()| text.to_owned())
    })?;
    let (port, port_changed) = port_field(parsed.get("port"), old_port)?;
    let (security, security_changed) = text_field(
        parsed.get("security"),
        old_security,
        SECURITY_REFUSED,
        |text| {
            let text = text.trim().to_ascii_lowercase();
            crate::runtime_settings::EmailSecurity::parse(&text).map(|_| text)
        },
    )?;
    let (user, user_changed) = text_field(parsed.get("user"), old_user, USER_REFUSED, |text| {
        // An empty name means "no account": the sender then sends no
        // credentials at all.
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    })?;
    let (password, password_changed) = secret_field(
        state,
        parsed.get("password"),
        old_password,
        crate::runtime_settings::EMAIL_PASSWORD_SEAL_NAME,
        USER_REFUSED,
    )?;
    let (from, from_changed) = text_field(parsed.get("from"), old_from, FROM_REFUSED, |text| {
        // The workspace's one address rule
        // (`routes::report_runner::normalise_address`).
        crate::routes::report_runner::normalise_address(text)
    })?;
    let (console_public_url, url_changed) = text_field(
        parsed.get("consolePublicUrl"),
        old_url,
        CONSOLE_URL_REFUSED,
        |text| {
            let text = text.trim().trim_end_matches('/');
            (text.starts_with("https://") || text.starts_with("http://")).then(|| text.to_owned())
        },
    )?;

    let mut changed: Vec<&'static str> = Vec::new();
    if host_changed {
        changed.push("host");
    }
    if port_changed {
        changed.push("port");
    }
    if security_changed {
        changed.push("security");
    }
    if user_changed {
        changed.push("user");
    }
    if password_changed {
        changed.push("password");
    }
    if from_changed {
        changed.push("from");
    }
    if url_changed {
        changed.push("consolePublicUrl");
    }
    Ok((
        lakehouse_store::email_settings::EmailSettings {
            smtp_host: host,
            smtp_port: port,
            smtp_security: security,
            smtp_user: user,
            smtp_pass: password,
            smtp_from: from,
            console_public_url,
        },
        changed,
    ))
}

/// One feature of the deployment, as the console shows it (plan D8).
fn feature(name: &str, on: bool, missing: &[&str], source: &str) -> Value {
    json!({
        "feature": name,
        "on": on,
        "missing": missing,
        "where": source,
    })
}

/// Which of the deployment's features are set up, and what is missing for
/// the ones that are not (plan D8).
///
/// It reports CONFIGURATION, never health: "on" means the settings are in
/// place, which is what the console can honestly say. Whether the mail
/// server really answers is the test email's question.
///
/// A missing setting is named the way the operator sets it: the environment
/// variable for a setting only the server owns, the console's own field
/// name for a setting the console can set. `where` says which of the two
/// it is — a feature the server owns is read-only in the console.
fn deployment_features(
    state: &AppState,
    email: &EffectiveEmail,
    assistant: &EffectiveAssistant,
    sso: &crate::runtime_settings::EffectiveSso,
    single_sign_on: bool,
) -> Vec<Value> {
    let config = &state.config;
    // PDF export needs all three of these (feature decision 6).
    let mut pdf_missing: Vec<&str> = Vec::new();
    if config.gotenberg_url.is_none() {
        pdf_missing.push("GOTENBERG_URL");
    }
    if config.console_internal_url.is_none() {
        pdf_missing.push("CONSOLE_INTERNAL_URL");
    }
    if config.render_token_secret.is_none() {
        pdf_missing.push("RENDER_TOKEN_SECRET");
    }
    let sso_missing: Vec<&str> = if single_sign_on {
        Vec::new()
    } else if sso.issuer_source == Source::Server {
        vec!["OIDC_ISSUER", "OIDC_CLIENT_ID"]
    } else {
        vec!["issuer", "clientId"]
    };
    // The assistant is on when it has a key — the environment's or the
    // console's (`ADM-9` reads the saved one; the environment owns the key
    // whenever it holds one).
    let assistant_on = assistant.key_set;
    let assistant_missing: Vec<&str> = if assistant_on {
        Vec::new()
    } else if assistant.key_source == Source::Server {
        vec!["LLM_KEY"]
    } else {
        vec!["key"]
    };
    vec![
        feature("pdfExport", pdf_missing.is_empty(), &pdf_missing, "server"),
        feature(
            "email",
            email.host.is_some(),
            if email.host.is_some() {
                &[]
            } else if email.host_source == Source::Server {
                // The environment owns the connection (`ADM-7 review R1`),
                // so the host is set in the environment, and the name says
                // where the operator sets it.
                &["SMTP_HOST"]
            } else {
                &["host"]
            },
            if email.host_source == Source::Server {
                "server"
            } else {
                "console"
            },
        ),
        feature(
            "consoleAddress",
            email.console_public_url.is_some(),
            if email.console_public_url.is_some() {
                &[]
            } else {
                &["consolePublicUrl"]
            },
            if email.console_public_url_source == Source::Server {
                "server"
            } else {
                "console"
            },
        ),
        feature(
            "singleSignOn",
            single_sign_on,
            &sso_missing,
            if sso.issuer_source == Source::Server {
                "server"
            } else {
                "console"
            },
        ),
        feature(
            "assistant",
            assistant_on,
            &assistant_missing,
            if assistant.key_source == Source::Server {
                "server"
            } else {
                "console"
            },
        ),
    ]
}

/// `GET /api/settings/deployment` — which of the deployment's features are
/// set up, and what is missing for the ones that are not (plan D8).
///
/// `installMode` and `queryEngine` (`BI-44`) are additive top-level fields
/// naming the configuration this process resolved at boot. They let the
/// console and an operator see which installation they are looking at
/// without reading the deployment's environment; they are facts about the
/// deployment, not a claim that any service is healthy.
///
/// In `bi-only` mode the answer also carries `supportedInPlaceSources`, the
/// source matrix of the one installed engine. It is omitted in `full` mode,
/// where the three-field body is byte-compatible with the console's older
/// readers and no source is read in place.
///
/// It reports configuration, never health: a feature is "on" when its
/// settings are in place. Backups are not in the list — the API cannot see
/// the backup container's settings (feature page, Limits).
///
/// # Errors
///
/// 5xx through `upstream_error` when the saved email settings cannot be
/// read: the answer must not claim a feature is off when the database
/// could not be asked.
pub async fn get_deployment(State(state): State<AppState>) -> ApiResult<ApiJson<Value>> {
    let email = crate::runtime_settings::email_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let assistant = crate::runtime_settings::assistant_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let sso = crate::runtime_settings::sso_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let single_sign_on = crate::runtime_settings::oidc(&state).await.is_some();
    let mut body = json!({
        "features": deployment_features(&state, &email, &assistant, &sso, single_sign_on),
        "installMode": state.config.install_mode.name(),
        "queryEngine": state.config.default_query_engine_name(),
    });
    // `BI-44` slice 2: the source matrix is a fact about a `bi-only`
    // installation, so it is reported from the same single source of truth
    // the connector gate uses. In `full` mode the body keeps the three keys
    // the console has always read — an additive field here would break the
    // byte-shaped deployment test, and a full stack does not read sources
    // in place.
    if state.config.is_bi_only() {
        let supported: Vec<&str> =
            crate::in_place::supported_source_types(state.config.query_engine).to_vec();
        body["supportedInPlaceSources"] = json!(supported);
    }
    Ok(ApiJson(body))
}

/// `PUT /api/settings/email` — save the mail server, the account, the
/// password, the `From` address and the console's public address (plan D9).
///
/// A field that is not sent keeps what is stored; a field sent as `null` is
/// cleared; a field sent with a value replaces what is stored (plan D5).
/// A field the server's environment owns is refused with a 409 and nothing
/// is written (plan D1).
///
/// # Errors
///
/// 400 with a fixed sentence when the body is not the email fields or a
/// value is not usable; 409 when the environment owns a field the body
/// sends; 503 without a Postgres pool or without the installation key;
/// 5xx through `upstream_error` when the database fails.
pub async fn put_email(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    // Parsed by hand so a malformed body gets this module's message.
    let parsed = parse_email_body(&body)?;
    let Some(pool) = state.pg.as_deref() else {
        return Err(ApiError::Unavailable(
            "Settings need a database, and none is configured.".to_owned(),
        )
        .into());
    };
    // The effective values, to know which fields the environment owns.
    let effective = crate::runtime_settings::email_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    for (sent, source) in [
        (parsed.contains_key("host"), effective.host_source),
        (parsed.contains_key("port"), effective.port_source),
        (parsed.contains_key("security"), effective.security_source),
        (parsed.contains_key("user"), effective.user_source),
        (parsed.contains_key("password"), effective.password_source),
        (parsed.contains_key("from"), effective.from_source),
        (
            parsed.contains_key("consolePublicUrl"),
            effective.console_public_url_source,
        ),
    ] {
        if sent && source == Source::Server {
            return Err(ApiError::Conflict(SET_BY_THE_SERVER.to_owned()).into());
        }
    }

    let current = lakehouse_store::email_settings::get(pool)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let (row, changed) = email_row_to_save(&state, &parsed, current.as_ref())?;

    lakehouse_store::email_settings::upsert(pool, &row, &principal.id.uuid().to_string())
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    // The save is visible to the next send on this process at once (D3).
    state.settings_caches.email.clear().await;
    // One audit row for the save, naming the fields that changed (D6).
    audit_settings_update(
        &state,
        &principal,
        "settings.email.update",
        "email",
        &changed,
    )
    .await;

    let effective = crate::runtime_settings::email_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    Ok(ApiJson(email_settings_json(&effective)))
}

/// `POST /api/settings/email/test` — send one short email to the caller's
/// own account address, with the effective settings (plan D10).
///
/// The body carries no address: the recipient is the caller's own account
/// address, so the button cannot be used to send mail to anyone else. At
/// most one per caller every ten seconds (a 429 with a `Retry-After`).
///
/// The answer is one of the fixed sentences of plan D7, mapped from
/// `lakehouse_notify`'s failure kinds — never from the mail server's own
/// words.
///
/// # Errors
///
/// 400 when the caller's account has no address a test email could go to;
/// 429 when the caller asked too soon; 503 without a Postgres pool; 5xx
/// through `upstream_error` when the database fails.
pub async fn post_email_test(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<ApiJson<Value>> {
    if let Err(wait) = state
        .email_test_limiter
        .claim(principal.id.uuid(), std::time::Instant::now())
        .await
    {
        return Err(ApiError::TooManyRequests {
            message: TEST_EMAIL_TOO_SOON.to_owned(),
            retry_after_secs: wait,
        }
        .into());
    }
    let Some(pool) = state.pg.as_deref() else {
        return Err(ApiError::Unavailable(
            "Settings need a database, and none is configured.".to_owned(),
        )
        .into());
    };
    // The recipient: the caller's own account address, and nothing else.
    let Some(user_id) = principal.user_id() else {
        return Err(ApiError::BadRequest(NO_ACCOUNT_ADDRESS.to_owned()).into());
    };
    let user = lakehouse_store::identity::get_user(pool, &user_id.to_string())
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let Some(address) = user
        .email
        .as_deref()
        .and_then(crate::routes::report_runner::normalise_address)
    else {
        return Err(ApiError::BadRequest(NO_ACCOUNT_ADDRESS.to_owned()).into());
    };
    // The effective settings: what a send would use, saved or from the
    // environment. The body of this request is never read.
    let effective = crate::runtime_settings::email_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let sender = lakehouse_notify::EmailSender::new(effective.smtp());
    let html = test_email_html(effective.console_public_url.as_deref());
    match sender
        .send_classified(&address, TEST_EMAIL_SUBJECT, &html)
        .await
    {
        Ok(()) => Ok(ApiJson(json!({
            "sent": true,
            "message": format!("Sent to {address}."),
        }))),
        Err(failure) => Ok(ApiJson(json!({
            "sent": false,
            "message": test_email_sentence(failure),
        }))),
    }
}

/// The one sentence for each way a test email can fail (plan D7). The
/// `lakehouse_notify` kind decides the sentence; the mail server's own
/// words never reach it.
fn test_email_sentence(failure: lakehouse_notify::DeliveryFailure) -> &'static str {
    match failure {
        lakehouse_notify::DeliveryFailure::EmailNotConfigured => {
            "Email is not set up: the mail server is missing."
        }
        // The webhook kinds cannot happen on an email send. They share the
        // one sentence so that a kind this feature does not know still
        // answers with a fixed sentence (plan D7), never with a new one.
        lakehouse_notify::DeliveryFailure::MailServerUnreachable
        | lakehouse_notify::DeliveryFailure::WebhookUnreachable
        | lakehouse_notify::DeliveryFailure::WebhookAddressRefused
        | lakehouse_notify::DeliveryFailure::WebhookServerError
        | lakehouse_notify::DeliveryFailure::WebhookRedirected
        | lakehouse_notify::DeliveryFailure::ChannelUnsupported => {
            "Could not reach the mail server."
        }
        lakehouse_notify::DeliveryFailure::MailServerRefused => {
            "The mail server refused the user name or password."
        }
        lakehouse_notify::DeliveryFailure::MailServerTlsFailed => {
            "The secure connection to the mail server failed."
        }
        // The address was refused before the message left: the account has
        // no address this deployment can send to.
        lakehouse_notify::DeliveryFailure::EmailAddressRefused => NO_ACCOUNT_ADDRESS,
    }
}

/// The body of the test email: short, and carrying the console's public
/// address when one is set.
fn test_email_html(console_public_url: Option<&str>) -> String {
    let link = match console_public_url {
        Some(url) => format!("<p>Open the console at <a href=\"{url}\">{url}</a>.</p>"),
        None => "<p>Open the console to see your dashboards.</p>".to_owned(),
    };
    format!(
        "<div style=\"font-family:system-ui,sans-serif\"><p>This is a test email from your {PRODUCT_NAME} console.</p>{link}</div>"
    )
}

// ── ADM-8: the deployment's sign-in limits ───────────────────────────────

/// What the person is told when the body is not the sign-in fields.
const SIGN_IN_BODY_SHAPE: &str = "body must be {\"maxFailures\"?: number|null, \
\"failureWindowSecs\"?: number|null, \"lockoutSecs\"?: number|null, \
\"retentionDays\"?: number|null, \"embedMaxLifetimeSecs\"?: number|null}";

/// The fields the body of a sign-in save may carry (plan D12).
const SIGN_IN_FIELDS: [&str; 5] = [
    "maxFailures",
    "failureWindowSecs",
    "lockoutSecs",
    "retentionDays",
    "embedMaxLifetimeSecs",
];

/// What the person is told when the failed-login limit is out of range.
const MAX_FAILURES_REFUSED: &str = "maxFailures must be a whole number from 3 to 20.";

/// What the person is told when the failure window is out of range.
const FAILURE_WINDOW_REFUSED: &str = "failureWindowSecs must be a whole number from 60 to 86400.";

/// What the person is told when the lockout is out of range.
const LOCKOUT_REFUSED: &str = "lockoutSecs must be a whole number from 60 to 86400.";

/// What the person is told when the retention is out of range.
const RETENTION_REFUSED: &str = "retentionDays must be a whole number from 7 to 3650.";

/// What the person is told when the embed lifetime is out of range.
const EMBED_LIFETIME_REFUSED: &str =
    "embedMaxLifetimeSecs must be a whole number from 300 to 86400.";

/// The sign-in limits answer: every field's effective value and its source
/// (plan D1).
fn sign_in_settings_json(effective: &EffectiveSignIn) -> Value {
    json!({
        "maxFailures": field_json(effective.max_failures, effective.max_failures_source),
        "failureWindowSecs": field_json(
            effective.failure_window_secs,
            effective.failure_window_secs_source,
        ),
        "lockoutSecs": field_json(effective.lockout_secs, effective.lockout_secs_source),
        "retentionDays": field_json(effective.retention_days, effective.retention_days_source),
        "embedMaxLifetimeSecs": field_json(
            effective.embed_max_lifetime_secs,
            effective.embed_max_lifetime_secs_source,
        ),
    })
}

/// `GET /api/settings/sign-in` — the effective sign-in limits, and where each
/// value comes from (plan D12).
///
/// Reading needs `settings:write` like changing does (plan D4): the limits
/// are the deployment's own.
///
/// # Errors
///
/// 5xx through `upstream_error` when the saved row cannot be read: the
/// answer must not claim a value is "not set" when the database could not
/// be asked.
pub async fn get_sign_in(State(state): State<AppState>) -> ApiResult<ApiJson<Value>> {
    let effective = crate::runtime_settings::sign_in_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    Ok(ApiJson(sign_in_settings_json(&effective)))
}

/// The new value of a whole-number field, and whether the stored value moves.
///
/// `range` is the range plan D12 names; a value outside it is refused with
/// `refused`, the fixed sentence that names the field.
fn number_field(
    sent: Option<&Value>,
    old: Option<i32>,
    refused: &str,
    range: std::ops::RangeInclusive<i64>,
) -> Result<(Option<i32>, bool), ApiError> {
    let Some(value) = sent else {
        return Ok((old, false));
    };
    if value.is_null() {
        return Ok((None, old.is_some()));
    }
    let number = value
        .as_i64()
        .filter(|number| range.contains(number))
        .ok_or_else(|| ApiError::BadRequest(refused.to_owned()))?;
    let number = i32::try_from(number).map_err(|_| ApiError::BadRequest(refused.to_owned()))?;
    Ok((Some(number), old != Some(number)))
}

/// The row a sign-in save writes, and the names of the fields it changes
/// (plan D6).
fn sign_in_row_to_save(
    parsed: &serde_json::Map<String, Value>,
    current: Option<&lakehouse_store::sign_in_settings::SignInSettings>,
) -> Result<
    (
        lakehouse_store::sign_in_settings::SignInSettings,
        Vec<&'static str>,
    ),
    ApiError,
> {
    let old_max_failures = current.and_then(|c| c.max_failures);
    let old_window = current.and_then(|c| c.failure_window_secs);
    let old_lockout = current.and_then(|c| c.lockout_secs);
    let old_retention = current.and_then(|c| c.retention_days);
    let old_embed = current.and_then(|c| c.embed_max_lifetime_secs);

    let (max_failures, max_failures_changed) = number_field(
        parsed.get("maxFailures"),
        old_max_failures,
        MAX_FAILURES_REFUSED,
        3..=20,
    )?;
    let (failure_window_secs, failure_window_changed) = number_field(
        parsed.get("failureWindowSecs"),
        old_window,
        FAILURE_WINDOW_REFUSED,
        60..=86_400,
    )?;
    let (lockout_secs, lockout_changed) = number_field(
        parsed.get("lockoutSecs"),
        old_lockout,
        LOCKOUT_REFUSED,
        60..=86_400,
    )?;
    let (retention_days, retention_changed) = number_field(
        parsed.get("retentionDays"),
        old_retention,
        RETENTION_REFUSED,
        7..=3650,
    )?;
    let (embed_max_lifetime_secs, embed_changed) = number_field(
        parsed.get("embedMaxLifetimeSecs"),
        old_embed,
        EMBED_LIFETIME_REFUSED,
        300..=86_400,
    )?;

    let mut changed: Vec<&'static str> = Vec::new();
    if max_failures_changed {
        changed.push("maxFailures");
    }
    if failure_window_changed {
        changed.push("failureWindowSecs");
    }
    if lockout_changed {
        changed.push("lockoutSecs");
    }
    if retention_changed {
        changed.push("retentionDays");
    }
    if embed_changed {
        changed.push("embedMaxLifetimeSecs");
    }
    Ok((
        lakehouse_store::sign_in_settings::SignInSettings {
            max_failures,
            failure_window_secs,
            lockout_secs,
            retention_days,
            embed_max_lifetime_secs,
        },
        changed,
    ))
}

/// `PUT /api/settings/sign-in` — save the sign-in limits (plan D12).
///
/// A field that is not sent keeps what is stored; a field sent as `null` is
/// cleared; a field sent with a value replaces what is stored (plan D5). A
/// field the server's environment owns is refused with a 409 and nothing is
/// written (plan D1). A value outside the range plan D12 names is refused
/// with a 400 and the sentence that names the field.
///
/// # Errors
///
/// 400 with a fixed sentence when the body is not the sign-in fields or a
/// value is out of range; 409 when the environment owns a field the body
/// sends; 503 without a Postgres pool; 5xx through `upstream_error` when the
/// database fails.
pub async fn put_sign_in(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    let parsed = parse_body(&body, &SIGN_IN_FIELDS, SIGN_IN_BODY_SHAPE)?;
    let Some(pool) = state.pg.as_deref() else {
        return Err(ApiError::Unavailable(
            "Settings need a database, and none is configured.".to_owned(),
        )
        .into());
    };
    // The effective values, to know which fields the environment owns.
    let effective = crate::runtime_settings::sign_in_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    for (sent, source) in [
        (
            parsed.contains_key("maxFailures"),
            effective.max_failures_source,
        ),
        (
            parsed.contains_key("failureWindowSecs"),
            effective.failure_window_secs_source,
        ),
        (
            parsed.contains_key("lockoutSecs"),
            effective.lockout_secs_source,
        ),
        (
            parsed.contains_key("retentionDays"),
            effective.retention_days_source,
        ),
        (
            parsed.contains_key("embedMaxLifetimeSecs"),
            effective.embed_max_lifetime_secs_source,
        ),
    ] {
        if sent && source == Source::Server {
            return Err(ApiError::Conflict(SET_BY_THE_SERVER.to_owned()).into());
        }
    }

    let current = lakehouse_store::sign_in_settings::get(pool)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let (row, changed) = sign_in_row_to_save(&parsed, current.as_ref())?;

    lakehouse_store::sign_in_settings::upsert(pool, &row, &principal.id.uuid().to_string())
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    // The save is visible to the next sign-in on this process at once (D3).
    state.settings_caches.sign_in.clear().await;
    // One audit row for the save, naming the fields that changed (D6).
    audit_settings_update(
        &state,
        &principal,
        "settings.sign_in.update",
        "sign-in",
        &changed,
    )
    .await;

    let effective = crate::runtime_settings::sign_in_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    Ok(ApiJson(sign_in_settings_json(&effective)))
}

// ── ADM-9: the deployment's assistant provider ───────────────────────────

/// What the person is told when the body is not the assistant fields.
const ASSISTANT_BODY_SHAPE: &str = "body must be {\"url\"?: string|null, \"model\"?: string|null, \
\"key\"?: string|null}";

/// The fields the body of an assistant save may carry (plan D13).
const ASSISTANT_FIELDS: [&str; 3] = ["url", "model", "key"];

/// What the person is told when the provider address is not an address this
/// deployment may dial.
const URL_REFUSED: &str =
    "url must be an https:// address of the provider, such as https://api.example.com/v1.";

/// What the person is told when the provider address points inside this
/// deployment's network.
const URL_INTERNAL_REFUSED: &str = "url must not point inside this deployment's network.";

/// What the person is told when the provider address does not resolve.
const URL_UNRESOLVED_REFUSED: &str =
    "url must be an address this deployment can reach: its name did not resolve.";

/// What the person is told when the model name is not text.
const MODEL_REFUSED: &str = "model must be the provider's model name.";

/// What the person is told when the key is not text.
const KEY_REFUSED: &str = "key must be text.";

/// What the person is told when the address is cleared while a key is set.
const URL_CLEARED_REFUSED: &str = "The provider address cannot be cleared while a key is set: \
the key would go to the default provider.";

/// The sentence for each way a provider address is refused (plan D13).
fn assistant_url_sentence(problem: crate::runtime_settings::AddressProblem) -> &'static str {
    use crate::runtime_settings::AddressProblem;
    match problem {
        AddressProblem::NotHttps | AddressProblem::NoHost => URL_REFUSED,
        AddressProblem::Unresolved => URL_UNRESOLVED_REFUSED,
        AddressProblem::Internal => URL_INTERNAL_REFUSED,
    }
}

/// What the person is told when the issuer address is not https.
pub(crate) const ISSUER_NOT_HTTPS: &str = "issuer must start with https://.";

/// What the person is told when the issuer address resolves to an internal network.
pub(crate) const ISSUER_INTERNAL_REFUSED: &str =
    "issuer must be an external address, not an address inside this deployment's network.";

/// What the person is told when the issuer address does not resolve.
pub(crate) const ISSUER_UNRESOLVED_REFUSED: &str =
    "issuer must be an address this deployment can reach: its name did not resolve.";

/// The sentence for each way an issuer address is refused (plan D6).
pub(crate) fn issuer_url_sentence(
    problem: crate::runtime_settings::AddressProblem,
) -> &'static str {
    use crate::runtime_settings::AddressProblem;
    match problem {
        AddressProblem::NotHttps | AddressProblem::NoHost => ISSUER_NOT_HTTPS,
        AddressProblem::Unresolved => ISSUER_UNRESOLVED_REFUSED,
        AddressProblem::Internal => ISSUER_INTERNAL_REFUSED,
    }
}

/// Validate a console-supplied issuer address (plan D6).
pub(crate) async fn validate_sso_issuer(
    url: &str,
    internal_hosts: &crate::internal_hosts::InternalHosts,
) -> Result<String, ApiError> {
    let text = url.trim().trim_end_matches('/');
    if text.is_empty() {
        return Err(ApiError::BadRequest(ISSUER_NOT_HTTPS.to_owned()));
    }
    crate::runtime_settings::check_issuer_address(text, internal_hosts)
        .await
        .map_err(|problem| ApiError::BadRequest(issuer_url_sentence(problem).to_owned()))?;
    Ok(text.to_owned())
}

/// Validate role map rows: each entry must have group and role text, and the role
/// must exist in the deployment (plan D7).
pub(crate) fn validate_role_map_entries(
    items: &[serde_json::Value],
    known_roles: &[String],
) -> Result<Vec<crate::runtime_settings::RoleMapEntry>, ApiError> {
    let mut entries = Vec::new();
    for item in items {
        let (Some(group), Some(role)) = (
            item.get("group").and_then(Value::as_str),
            item.get("role").and_then(Value::as_str),
        ) else {
            return Err(ApiError::BadRequest(
                "Each roleMap entry must have group and role text.".to_owned(),
            ));
        };
        let group = group.trim();
        let role = role.trim();
        if group.is_empty() || role.is_empty() {
            return Err(ApiError::BadRequest(
                "roleMap group and role must not be empty.".to_owned(),
            ));
        }
        if !known_roles.iter().any(|r| r == role) {
            return Err(ApiError::BadRequest(format!("Unknown role: \"{role}\".")));
        }
        entries.push(crate::runtime_settings::RoleMapEntry {
            group: group.to_owned(),
            role: role.to_owned(),
        });
    }
    Ok(entries)
}

/// The assistant answer: the effective address and model, and whether a key
/// is in effect (plan D5: the key itself never comes back).
fn assistant_settings_json(effective: &EffectiveAssistant) -> Value {
    json!({
        "url": field_json(effective.url.clone(), effective.url_source),
        "model": field_json(effective.model.clone(), effective.model_source),
        "key": {
            "set": effective.key_set,
            "source": effective.key_source.as_str(),
        },
    })
}

/// `GET /api/settings/assistant` — the effective provider address, model and
/// key, and where each comes from (plan D13).
///
/// Reading needs `settings:write` like changing does (plan D4): a provider
/// address and a key are the deployment's own.
///
/// # Errors
///
/// 5xx through `upstream_error` when the saved row cannot be read: the
/// answer must not claim a value is "not set" when the database could not
/// be asked.
pub async fn get_assistant(State(state): State<AppState>) -> ApiResult<ApiJson<Value>> {
    let effective = crate::runtime_settings::assistant_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    Ok(ApiJson(assistant_settings_json(&effective)))
}

/// The new provider address, and whether the stored one moves.
///
/// The address is checked here, at save time, with the same
/// internal-address check the connector dials use: an administrator's
/// account must not be able to point the API at a service inside the
/// deployment's network (plan D13).
async fn assistant_url(
    state: &AppState,
    sent: Option<&Value>,
    old: Option<&str>,
) -> Result<(Option<String>, bool), ApiError> {
    let Some(value) = sent else {
        return Ok((old.map(str::to_owned), false));
    };
    let Some(text) = string_field(URL_REFUSED, value)? else {
        // An explicit `null` clears the address.
        return Ok((None, old.is_some()));
    };
    let text = text.trim().trim_end_matches('/');
    check_assistant_address(text, &state.config.connector_internal_hosts())
        .await
        .map_err(|problem| ApiError::BadRequest(assistant_url_sentence(problem).to_owned()))?;
    Ok((Some(text.to_owned()), old != Some(text)))
}

/// `PUT /api/settings/assistant` — save the provider address, the model and
/// the key (plan D13).
///
/// A field that is not sent keeps what is stored; a field sent as `null` is
/// cleared; a field sent with a value replaces what is stored (plan D5). A
/// field the server's environment owns is refused with a 409 and nothing is
/// written (plan D1) — and the environment owns all three of them as soon
/// as it holds a key, so a key kept in files is never sent to an address
/// chosen here.
///
/// # Errors
///
/// 400 with a fixed sentence when the body is not the assistant fields, the
/// address is not one this deployment may dial, or a value is not usable;
/// 409 when the environment owns a field the body sends; 503 without a
/// Postgres pool or without the installation key; 5xx through
/// `upstream_error` when the database fails.
pub async fn put_assistant(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    let parsed = parse_body(&body, &ASSISTANT_FIELDS, ASSISTANT_BODY_SHAPE)?;
    let Some(pool) = state.pg.as_deref() else {
        return Err(ApiError::Unavailable(
            "Settings need a database, and none is configured.".to_owned(),
        )
        .into());
    };
    // The effective values, to know which fields the environment owns.
    let effective = crate::runtime_settings::assistant_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    for (sent, source) in [
        (parsed.contains_key("url"), effective.url_source),
        (parsed.contains_key("model"), effective.model_source),
        (parsed.contains_key("key"), effective.key_source),
    ] {
        if sent && source == Source::Server {
            return Err(ApiError::Conflict(SET_BY_THE_SERVER.to_owned()).into());
        }
    }

    let current = lakehouse_store::assistant_settings::get(pool)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let old_url = current.as_ref().and_then(|c| c.llm_url.as_deref());
    let old_model = current.as_ref().and_then(|c| c.llm_model.as_deref());
    let old_key = current.as_ref().and_then(|c| c.llm_key.as_deref());

    let (url, url_changed) = assistant_url(&state, parsed.get("url"), old_url).await?;
    let (model, model_changed) =
        text_field(parsed.get("model"), old_model, MODEL_REFUSED, |text| {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        })?;
    let (key, key_changed) = secret_field(
        &state,
        parsed.get("key"),
        old_key,
        crate::runtime_settings::ASSISTANT_KEY_SEAL_NAME,
        KEY_REFUSED,
    )?;

    // The provider is one unit: an address cleared while a key is set would
    // send that key to the deployment's default provider.
    let clears_the_key = parsed.get("key").is_some_and(Value::is_null);
    if url.is_none() && effective.key_set && !clears_the_key {
        return Err(ApiError::BadRequest(URL_CLEARED_REFUSED.to_owned()).into());
    }

    let mut changed: Vec<&'static str> = Vec::new();
    if url_changed {
        changed.push("url");
    }
    if model_changed {
        changed.push("model");
    }
    if key_changed {
        changed.push("key");
    }

    lakehouse_store::assistant_settings::upsert(
        pool,
        &lakehouse_store::assistant_settings::AssistantSettings {
            llm_url: url,
            llm_model: model,
            llm_key: key,
        },
        &principal.id.uuid().to_string(),
    )
    .await
    .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    // The save is visible to the next message on this process at once (D3).
    state.settings_caches.assistant.clear().await;
    // One audit row for the save, naming the fields that changed (D6).
    audit_settings_update(
        &state,
        &principal,
        "settings.assistant.update",
        "assistant",
        &changed,
    )
    .await;

    let effective = crate::runtime_settings::assistant_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    Ok(ApiJson(assistant_settings_json(&effective)))
}

/// The one sentence for each way the provider can answer the test (plan
/// D13). The provider's own words never reach it.
fn assistant_test_sentence(err: &lakehouse_llm::LlmError) -> &'static str {
    match err.status() {
        // The provider refused the key.
        Some(401 | 403) => "The provider refused the key.",
        // The provider did not accept the request: a model name it does not
        // know, or an address it does not serve.
        Some(400 | 404 | 422) => "The provider does not know that model.",
        // A connection that failed, or a status that says nothing about the
        // key or the model: the provider was not reached.
        _ => "Could not reach the provider.",
    }
}

/// `POST /api/settings/assistant/test` — one minimal request with the saved
/// values, and what came of it (plan D13).
///
/// The request is made with the effective settings — the saved ones where the
/// console has them — never with the unsaved form. The answer is one of the
/// fixed sentences, never the provider's own words.
///
/// # Errors
///
/// 5xx through `upstream_error` when the saved row cannot be read.
pub async fn post_assistant_test(State(state): State<AppState>) -> ApiResult<ApiJson<Value>> {
    // The client the assistant itself uses: the saved provider, rebuilt when
    // it changed, and its address checked again.
    let assistant = crate::runtime_settings::assistant(&state).await;
    let messages = [lakehouse_llm::ChatMessage {
        role: lakehouse_llm::ChatRole::User,
        content: "ping".to_owned(),
    }];
    let options = lakehouse_llm::ChatOptions {
        temperature: Some(0.0),
        max_tokens: Some(8),
    };
    let answer = assistant.client.chat(&messages, options).await;
    let message = match &answer {
        Ok(_) => "The assistant answered.",
        Err(err) => assistant_test_sentence(err),
    };
    Ok(ApiJson(json!({
        "answered": answer.is_ok(),
        "message": message,
    })))
}

/// One audit row for a save of a settings section (plan D6): the action and
/// the NAMES of the fields that changed, never a value and never a secret.
///
/// Best effort, like every other audit write: a failed audit write never
/// fails, or undoes, the save it records, and is counted
/// ([`audit_coverage::record_best_effort`]).
pub(crate) async fn audit_settings_update(
    state: &AppState,
    principal: &Principal,
    action: &str,
    resource: &str,
    fields: &[&str],
) {
    audit_settings_event(
        state,
        principal,
        action,
        resource,
        json!({ "fields": fields }),
        None,
    )
    .await;
}

/// The same audit row with any `args`, for a save whose record is not a list
/// of field names (`ADM-2`: a picture's kind, type and size). The caller owns
/// the rule that `args` never holds a value or a secret. `detail` is the row's
/// own sentence (the names of what changed, or `None` for a save whose row
/// needs no more than `args`).
pub(crate) async fn audit_settings_event(
    state: &AppState,
    principal: &Principal,
    action: &str,
    resource: &str,
    args: Value,
    detail: Option<&str>,
) {
    let event = NewAuditEvent {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_kind: Some(principal.kind_for_audit().to_owned()),
        actor_label: Some(principal.display_name.clone()),
        action: action.to_owned(),
        resource_kind: Some("settings".to_owned()),
        resource_id: Some(resource.to_owned()),
        args: Some(args),
        outcome: "executed".to_owned(),
        detail: detail.map(str::to_owned),
        run_id: None,
        approval_id: None,
        session_id: None,
    };
    audit_coverage::record_best_effort(state, event).await;
}

/// The dotted paths where two settings snapshots differ, sorted (plan D3). A
/// key added or removed counts, an array compares whole, and a path is a
/// name only, never a value: whoever reads the trail reads these paths.
///
/// A key that exists on one side only is walked key by key like any other
/// object, so the path names the setting that changed
/// (`roles.Viewer.timeoutSeconds`), not the object that holds it.
///
/// Both arguments are the settings as JSON objects with the console's
/// camelCase names, so the paths read like the console's fields
/// (`install.chartRows`, `roles.Analyst.timeoutSeconds`,
/// `reporting.resultCache.mode`).
pub(crate) fn changed_setting_paths(before: &Value, after: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    changed_paths("", before, after, &mut paths);
    paths.sort();
    paths
}

/// The walker behind [`changed_setting_paths`]: two objects are walked key by
/// key, a key on one side only is walked into (its other side is nothing),
/// and anything else — a scalar or an array — is a leaf compared whole.
fn changed_paths(prefix: &str, before: &Value, after: &Value, out: &mut Vec<String>) {
    let empty = serde_json::Map::new();
    match (before, after) {
        (Value::Object(before_map), Value::Object(after_map)) => {
            changed_keys(prefix, before_map, after_map, out);
        }
        // A key that exists on one side only: the side that has it is walked
        // key by key, so the path names the setting, not the object.
        (Value::Object(before_map), Value::Null) => {
            changed_keys(prefix, before_map, &empty, out);
        }
        (Value::Null, Value::Object(after_map)) => {
            changed_keys(prefix, &empty, after_map, out);
        }
        _ if before != after => out.push(prefix.to_owned()),
        _ => {}
    }
}

/// The key-by-key walk behind [`changed_paths`]: every key of either side,
/// and for each of them the two values (nothing on the side that does not
/// have the key).
fn changed_keys(
    prefix: &str,
    before: &serde_json::Map<String, Value>,
    after: &serde_json::Map<String, Value>,
    out: &mut Vec<String>,
) {
    let keys: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    for key in keys {
        let path = if prefix.is_empty() {
            (*key).clone()
        } else {
            format!("{prefix}.{key}")
        };
        changed_paths(
            &path,
            before.get(key).unwrap_or(&Value::Null),
            after.get(key).unwrap_or(&Value::Null),
            out,
        );
    }
}

/// The fixed sentence of a settings save the handler refused (plan D3). It
/// names the status the way the central writer's row named it, and nothing
/// else: never the payload that did not parse.
fn settings_refusal_detail(status: u16) -> String {
    format!("The settings save was refused with HTTP {status}; the values sent were not valid.")
}

/// The status that makes a handler's own error a refusal for the trail (plan
/// D3): the validation failures it answers with `400`/`422`. A `403` never
/// reaches the handler (the gate writes that refusal row), and a `5xx` is a
/// failure, not a refusal. Shared by both settings routes' save wrappers.
pub(crate) fn handler_refusal_status(err: &ApiError) -> Option<u16> {
    match err {
        ApiError::BadRequest(_) | ApiError::Unprocessable(_) => {
            Some(if matches!(err, ApiError::BadRequest(_)) {
                400
            } else {
                422
            })
        }
        _ => None,
    }
}

/// The `refused` row of a settings save the handler itself turned away with
/// `400`/`422` (plan D3). The route's rows are now the handler's to write, so
/// a refused save keeps its row: outcome `refused`, the paths unknown (the
/// payload may never have parsed), and the fixed sentence in `detail` — never
/// the payload. Best effort, like [`audit_settings_event`].
pub(crate) async fn audit_settings_refusal(
    state: &AppState,
    principal: &Principal,
    action: &str,
    resource: &str,
    status: u16,
) {
    let event = NewAuditEvent {
        principal_id: Some(principal.id.uuid().to_string()),
        principal_kind: Some(principal.kind_for_audit().to_owned()),
        actor_label: Some(principal.display_name.clone()),
        action: action.to_owned(),
        resource_kind: Some("settings".to_owned()),
        resource_id: Some(resource.to_owned()),
        args: Some(json!({ "fields": [] })),
        outcome: "refused".to_owned(),
        detail: Some(settings_refusal_detail(status)),
        run_id: None,
        approval_id: None,
        session_id: None,
    };
    audit_coverage::record_best_effort(state, event).await;
}

// ── Single Sign-On / OIDC (`ADM-12`) ─────────────────────────────────────

/// What a caller who is not a Platform Admin is told when they try to save,
/// test or read a test of the single sign-on connection (`ADM-12` D5).
///
/// QA LH-ADM-12-04 (`ADM-21`): these three refusals answered
/// `ApiError::Forbidden`, whose body is the embed feature's fixed
/// `embedding_disabled` — a sentence about a different feature entirely, and
/// no explanation of what the caller would need. The global
/// [`ApiError::Forbidden`] body stays as it is (embed clients depend on it);
/// this is a permission refusal, so it is [`ApiError::PermissionDenied`] with
/// one sentence, which the console renders as written
/// (`src/services/errors.ts` `readDenied`).
const SSO_ADMIN_ONLY: &str = "Only a Platform Admin can change single sign-on settings.";

/// What the person is told when the body is not the SSO fields.
const SSO_BODY_SHAPE: &str = "body must be {\"issuer\"?: string|null, \"clientId\"?: string|null, \
\"clientSecret\"?: string|null, \"providerName\"?: string|null, \"groupsClaim\"?: string|null, \
\"roleMap\"?: array|null, \"jitProvisioning\"?: boolean|null, \"trustEmail\"?: boolean|null}";

/// The fields the body of an SSO save may carry (`ADM-12`, plan D1;
/// `SEC-65` D3 adds `trustEmail`).
const SSO_FIELDS: [&str; 8] = [
    "issuer",
    "clientId",
    "clientSecret",
    "providerName",
    "groupsClaim",
    "roleMap",
    "jitProvisioning",
    "trustEmail",
];

/// What the person is told when the client ID is not text.
const CLIENT_ID_REFUSED: &str = "clientId must be text.";

/// What the person is told when the client secret is not text.
const CLIENT_SECRET_REFUSED: &str = "clientSecret must be text.";

/// What the person is told when the provider name is not text.
const PROVIDER_NAME_REFUSED: &str = "providerName must be text.";

/// What the person is told when the groups claim is not text.
const GROUPS_CLAIM_REFUSED: &str = "groupsClaim must be text.";

/// What the person is told when the role map is not a list.
const ROLE_MAP_REFUSED: &str = "roleMap must be a list of {group, role} objects.";

/// What the person is told when the JIT provisioning toggle is not a boolean.
const JIT_REFUSED: &str = "jitProvisioning must be a boolean.";

/// What the person is told when the "trust this provider's emails" toggle is
/// not a boolean (`SEC-65` D3).
const TRUST_EMAIL_REFUSED: &str = "trustEmail must be a boolean.";

/// The new value of a boolean field, and whether the stored value moves.
fn boolean_field(
    sent: Option<&Value>,
    old: Option<bool>,
    refused: &str,
) -> Result<(Option<bool>, bool), ApiError> {
    let Some(value) = sent else {
        return Ok((old, false));
    };
    if value.is_null() {
        return Ok((None, old.is_some()));
    }
    let Some(b) = value.as_bool() else {
        return Err(ApiError::BadRequest(refused.to_owned()));
    };
    let changed = old != Some(b);
    Ok((Some(b), changed))
}

/// The new value of the role map field, and whether the stored value moves.
fn role_map_field(
    sent: Option<&Value>,
    old: Option<&Value>,
    known_roles: &[String],
) -> Result<(Option<Value>, bool), ApiError> {
    let Some(value) = sent else {
        return Ok((old.cloned(), false));
    };
    if value.is_null() {
        return Ok((None, old.is_some()));
    }
    let Some(arr) = value.as_array() else {
        return Err(ApiError::BadRequest(ROLE_MAP_REFUSED.to_owned()));
    };
    let entries = validate_role_map_entries(arr, known_roles)?;
    let new_val = serde_json::to_value(&entries)
        .map_err(|_| ApiError::BadRequest(ROLE_MAP_REFUSED.to_owned()))?;
    let changed = old != Some(&new_val);
    Ok((Some(new_val), changed))
}

/// The new console-supplied issuer address, and whether the stored one moves.
async fn sso_issuer_field(
    state: &AppState,
    sent: Option<&Value>,
    old: Option<&str>,
) -> Result<(Option<String>, bool), ApiError> {
    let Some(value) = sent else {
        return Ok((old.map(str::to_owned), false));
    };
    let Some(text) = string_field(ISSUER_NOT_HTTPS, value)? else {
        return Ok((None, old.is_some()));
    };
    let checked = validate_sso_issuer(&text, &state.config.connector_internal_hosts()).await?;
    let changed = old != Some(checked.as_str());
    Ok((Some(checked), changed))
}

/// Format the single sign-on settings response with each field's value and
/// source, plus whether a sign-in can be offered and why not (`ADM-12`
/// D10). `notReadyReason` is a fixed sentence naming what to set; nothing
/// from the provider appears in it.
fn sso_settings_json(
    effective: &EffectiveSso,
    can_edit: bool,
    not_ready_reason: Option<&'static str>,
) -> Value {
    json!({
        "issuer": field_json(effective.issuer.clone(), effective.issuer_source),
        "clientId": field_json(effective.client_id.clone(), effective.client_id_source),
        "clientSecret": {
            "set": effective.client_secret_set,
            "source": effective.client_secret_source.as_str(),
        },
        "providerName": field_json(effective.provider_name.clone(), effective.provider_name_source),
        "groupsClaim": field_json(effective.groups_claim.clone(), effective.groups_claim_source),
        "roleMap": field_json(
            serde_json::to_value(&effective.role_map_rows).unwrap_or_default(),
            effective.role_map_source,
        ),
        "jitProvisioning": field_json(effective.jit_provisioning, effective.jit_provisioning_source),
        "trustEmail": field_json(effective.trust_email, effective.trust_email_source),
        "canEdit": can_edit,
        "ready": not_ready_reason.is_none(),
        "notReadyReason": not_ready_reason,
    })
}

/// `GET /api/settings/sso` — the effective single sign-on settings, and where
/// each value comes from (`ADM-12`, plan D1, D3, D10).
///
/// Floor: `RequiresPermission("settings:write")`.
/// Returns `canEdit: bool`, true if caller is unrestricted (`*:*`), and
/// `ready` with `notReadyReason` when a saved connection cannot be used.
///
/// # Errors
///
/// 5xx through `upstream_error` when the saved row cannot be read: the
/// answer must not claim a value is "not set" when the database could not
/// be asked.
pub async fn get_sso(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<ApiJson<Value>> {
    let runtime = crate::runtime_settings::sso_runtime_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let can_edit = crate::routes::catalog::is_unrestricted(&principal);
    Ok(ApiJson(sso_settings_json(
        &runtime.settings,
        can_edit,
        runtime.not_ready_reason(),
    )))
}

/// `PUT /api/settings/sso` — save the SSO / OIDC settings (`ADM-12`, plan D1, D5).
///
/// Floor: `RequiresPermission("settings:write")`.
/// Choke point: Also requires `crate::routes::catalog::is_unrestricted(&principal)`,
/// answering 403 with [`SSO_ADMIN_ONLY`] because a role map can grant Platform Admin.
#[allow(
    clippy::too_many_lines,
    reason = "validates each SSO setting field against server ownership, saves sealed secret and role map, clears cache and records audit"
)]
pub async fn put_sso(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    // Choke point (D5): only a Platform Admin (*:*) may configure SSO or role mapping,
    // because role mapping can grant Platform Admin.
    // QA LH-ADM-12-04 (`ADM-21`): a permission refusal says so, not the
    // embed feature's `embedding_disabled`.
    if !crate::routes::catalog::is_unrestricted(&principal) {
        return Err(ApiError::PermissionDenied(SSO_ADMIN_ONLY.to_owned()).into());
    }

    let parsed = parse_body(&body, &SSO_FIELDS, SSO_BODY_SHAPE)?;
    let Some(pool) = state.pg.as_deref() else {
        return Err(ApiError::Unavailable(
            "Settings need a database, and none is configured.".to_owned(),
        )
        .into());
    };

    let effective = crate::runtime_settings::sso_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;

    for (sent, source) in [
        (parsed.contains_key("issuer"), effective.issuer_source),
        (parsed.contains_key("clientId"), effective.client_id_source),
        (
            parsed.contains_key("clientSecret"),
            effective.client_secret_source,
        ),
        (
            parsed.contains_key("providerName"),
            effective.provider_name_source,
        ),
        (
            parsed.contains_key("groupsClaim"),
            effective.groups_claim_source,
        ),
        (parsed.contains_key("roleMap"), effective.role_map_source),
        (
            parsed.contains_key("jitProvisioning"),
            effective.jit_provisioning_source,
        ),
        (
            parsed.contains_key("trustEmail"),
            effective.trust_email_source,
        ),
    ] {
        if sent && source == Source::Server {
            return Err(ApiError::Conflict(SET_BY_THE_SERVER.to_owned()).into());
        }
    }

    let current = lakehouse_store::sso_settings::get(pool)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;

    let old_issuer = current.as_ref().and_then(|c| c.oidc_issuer.as_deref());
    let old_client_id = current.as_ref().and_then(|c| c.oidc_client_id.as_deref());
    let old_secret = current
        .as_ref()
        .and_then(|c| c.oidc_client_secret.as_deref());
    let old_provider_name = current
        .as_ref()
        .and_then(|c| c.oidc_provider_name.as_deref());
    let old_groups_claim = current
        .as_ref()
        .and_then(|c| c.oidc_groups_claim.as_deref());
    let old_role_map = current.as_ref().and_then(|c| c.oidc_role_map.as_ref());
    let old_jit = current.as_ref().and_then(|c| c.oidc_jit_provisioning);
    let old_trust = current.as_ref().and_then(|c| c.oidc_trust_email);

    let (issuer, issuer_changed) =
        sso_issuer_field(&state, parsed.get("issuer"), old_issuer).await?;
    let (client_id, client_id_changed) = text_field(
        parsed.get("clientId"),
        old_client_id,
        CLIENT_ID_REFUSED,
        |text| {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        },
    )?;
    let (client_secret, secret_changed) = secret_field(
        &state,
        parsed.get("clientSecret"),
        old_secret,
        crate::runtime_settings::SSO_CLIENT_SECRET_SEAL_NAME,
        CLIENT_SECRET_REFUSED,
    )?;
    let (provider_name, provider_name_changed) = text_field(
        parsed.get("providerName"),
        old_provider_name,
        PROVIDER_NAME_REFUSED,
        |text| {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        },
    )?;
    let (groups_claim, groups_claim_changed) = text_field(
        parsed.get("groupsClaim"),
        old_groups_claim,
        GROUPS_CLAIM_REFUSED,
        |text| {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        },
    )?;

    // `ADM-12` review round 1, S3: the store already lists roles
    // (`lakehouse_store::identity::list_roles`, rule 4) — the role map is
    // validated against its names, not a second query.
    let known_roles: Vec<String> = lakehouse_store::identity::list_roles(pool)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?
        .into_iter()
        .map(|role| role.name)
        .collect();

    let (role_map, role_map_changed) =
        role_map_field(parsed.get("roleMap"), old_role_map, &known_roles)?;
    let (jit_provisioning, jit_changed) =
        boolean_field(parsed.get("jitProvisioning"), old_jit, JIT_REFUSED)?;
    let (trust_email, trust_changed) =
        boolean_field(parsed.get("trustEmail"), old_trust, TRUST_EMAIL_REFUSED)?;

    let mut changed: Vec<&'static str> = Vec::new();
    if issuer_changed {
        changed.push("issuer");
    }
    if client_id_changed {
        changed.push("clientId");
    }
    if secret_changed {
        changed.push("clientSecret");
    }
    if provider_name_changed {
        changed.push("providerName");
    }
    if groups_claim_changed {
        changed.push("groupsClaim");
    }
    if role_map_changed {
        changed.push("roleMap");
    }
    if jit_changed {
        changed.push("jitProvisioning");
    }
    if trust_changed {
        changed.push("trustEmail");
    }

    lakehouse_store::sso_settings::upsert(
        pool,
        &lakehouse_store::sso_settings::SsoSettings {
            oidc_issuer: issuer,
            oidc_client_id: client_id,
            oidc_client_secret: client_secret,
            oidc_provider_name: provider_name,
            oidc_groups_claim: groups_claim,
            oidc_role_map: role_map,
            oidc_jit_provisioning: jit_provisioning,
            oidc_trust_email: trust_email,
        },
        &principal.id.uuid().to_string(),
    )
    .await
    .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;

    // Clear runtime settings cache and swappable OIDC authenticator so the next request
    // picks up the changes immediately.
    state.settings_caches.sso.clear().await;
    *state.oidc.write().await = None;

    audit_settings_update(&state, &principal, "settings.sso.update", "sso", &changed).await;

    // `ADM-12` D10: `PUT` saves even when the connection cannot be used
    // yet; the answer says whether it can, and why not.
    let runtime = crate::runtime_settings::sso_runtime_or_fail(&state)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
    let can_edit = crate::routes::catalog::is_unrestricted(&principal);
    Ok(ApiJson(sso_settings_json(
        &runtime.settings,
        can_edit,
        runtime.not_ready_reason(),
    )))
}

/// `POST /api/settings/sso/test` — begin a test sign-in flow against a draft configuration (`ADM-12`, plan D8).
///
/// Floor: `RequiresPermission("settings:write")`.
/// Choke point: Also requires `crate::routes::catalog::is_unrestricted(&principal)`.
#[allow(
    clippy::too_many_lines,
    reason = "validates test draft configuration, seals secret, creates temporary test run and builds authorization URL"
)]
pub async fn post_sso_test(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<Response> {
    // Choke point (D5): only a Platform Admin (*:*) may test SSO settings.
    // QA LH-ADM-12-04 (`ADM-21`): a permission refusal says so, not the
    // embed feature's `embedding_disabled`.
    if !crate::routes::catalog::is_unrestricted(&principal) {
        return Err(ApiError::PermissionDenied(SSO_ADMIN_ONLY.to_owned()).into());
    }

    let parsed = parse_body(&body, &SSO_FIELDS, SSO_BODY_SHAPE)?;
    let Some(pool) = state.pg.as_deref() else {
        return Err(ApiError::Unavailable(
            "Settings need a database, and none is configured.".to_owned(),
        )
        .into());
    };

    let issuer_val = parsed
        .get("issuer")
        .ok_or_else(|| ApiError::BadRequest("issuer is required for a test sign-in.".to_owned()))?;
    let issuer_str = string_field(ISSUER_NOT_HTTPS, issuer_val)?
        .ok_or_else(|| ApiError::BadRequest("issuer is required for a test sign-in.".to_owned()))?;
    let validated_issuer =
        validate_sso_issuer(&issuer_str, &state.config.connector_internal_hosts()).await?;

    let client_id_val = parsed.get("clientId").ok_or_else(|| {
        ApiError::BadRequest("clientId is required for a test sign-in.".to_owned())
    })?;
    let client_id_str = string_field(CLIENT_ID_REFUSED, client_id_val)?.ok_or_else(|| {
        ApiError::BadRequest("clientId is required for a test sign-in.".to_owned())
    })?;
    let client_id_str = client_id_str.trim().to_owned();
    if client_id_str.is_empty() {
        return Err(ApiError::BadRequest(CLIENT_ID_REFUSED.to_owned()).into());
    }

    let provider_name = if let Some(v) = parsed.get("providerName") {
        string_field(PROVIDER_NAME_REFUSED, v)?.unwrap_or_else(|| "default".to_owned())
    } else {
        "default".to_owned()
    };

    let groups_claim = if let Some(v) = parsed.get("groupsClaim") {
        string_field(GROUPS_CLAIM_REFUSED, v)?.unwrap_or_else(|| "groups".to_owned())
    } else {
        "groups".to_owned()
    };

    // `ADM-12` review round 1, S3: one store call, the same one `PUT` uses.
    let known_roles: Vec<String> = lakehouse_store::identity::list_roles(pool)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?
        .into_iter()
        .map(|role| role.name)
        .collect();

    let role_map_json = if let Some(v) = parsed.get("roleMap") {
        if v.is_null() {
            None
        } else {
            let Some(arr) = v.as_array() else {
                return Err(ApiError::BadRequest(ROLE_MAP_REFUSED.to_owned()).into());
            };
            let entries = validate_role_map_entries(arr, &known_roles)?;
            Some(
                serde_json::to_value(&entries)
                    .map_err(|_| ApiError::BadRequest(ROLE_MAP_REFUSED.to_owned()))?,
            )
        }
    } else {
        None
    };

    let jit_provisioning = if let Some(v) = parsed.get("jitProvisioning") {
        if v.is_null() {
            None
        } else {
            let Some(b) = v.as_bool() else {
                return Err(ApiError::BadRequest(JIT_REFUSED.to_owned()).into());
            };
            Some(b)
        }
    } else {
        None
    };

    // `SEC-65` D3: the draft carries the switch, so a test sign-in shows
    // what a provider that does not confirm the email would do with it on.
    let trust_email = if let Some(v) = parsed.get("trustEmail") {
        if v.is_null() {
            None
        } else {
            let Some(b) = v.as_bool() else {
                return Err(ApiError::BadRequest(TRUST_EMAIL_REFUSED.to_owned()).into());
            };
            Some(b)
        }
    } else {
        None
    };

    // Client secret: if provided in draft, seal it.
    // If not provided in draft (or null), reuse saved sealed secret or env secret.
    let draft_secret = if let Some(v) = parsed.get("clientSecret") {
        if let Some(plain) = string_field(CLIENT_SECRET_REFUSED, v)? {
            let keyring = state
                .connector_secret_store
                .keyring()
                .map_err(|_| ApiError::Unavailable(NO_INSTALLATION_KEY.to_owned()))?;
            Some(
                keyring
                    .seal(
                        crate::runtime_settings::SSO_CLIENT_SECRET_SEAL_NAME,
                        plain.as_bytes(),
                    )
                    .map_err(|_| ApiError::Unavailable(NO_INSTALLATION_KEY.to_owned()))?,
            )
        } else {
            None
        }
    } else {
        // Reuse saved secret if any
        let current = lakehouse_store::sso_settings::get(pool)
            .await
            .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;
        if let Some(s) = current.and_then(|c| c.oidc_client_secret) {
            Some(s)
        } else if let Some(ref env_sec) = state.config.oidc_client_secret {
            let keyring = state
                .connector_secret_store
                .keyring()
                .map_err(|_| ApiError::Unavailable(NO_INSTALLATION_KEY.to_owned()))?;
            Some(
                keyring
                    .seal(
                        crate::runtime_settings::SSO_CLIENT_SECRET_SEAL_NAME,
                        env_sec.as_bytes(),
                    )
                    .map_err(|_| ApiError::Unavailable(NO_INSTALLATION_KEY.to_owned()))?,
            )
        } else {
            None
        }
    };

    // `ADM-12` review round 1, B2: the authorize address comes from the
    // DRAFT's own discovery document, through the same builder the live path
    // uses — never from the live connection, and never a guessed
    // `<issuer>/authorize`. A draft that cannot be used is a 400 with the
    // builder's fixed sentence, before a run is created.
    let draft = json!({
        "issuer": validated_issuer,
        "clientId": client_id_str,
        "providerName": provider_name,
        "groupsClaim": groups_claim,
        "roleMap": role_map_json,
        "jitProvisioning": jit_provisioning,
        "trustEmail": trust_email,
    });
    let draft_runtime = crate::runtime_settings::sso_runtime_for_settings(
        &state,
        crate::runtime_settings::draft_sso_settings(&state.config, &draft),
    )
    .await;
    let (Some(authorize_base), Some(redirect_uri)) = (
        draft_runtime.settings.authorize_url.as_deref(),
        draft_runtime.settings.redirect_uri.as_deref(),
    ) else {
        return Err(ApiError::BadRequest(
            draft_runtime
                .not_ready_reason()
                .unwrap_or("The draft connection cannot be used to test a sign-in.")
                .to_owned(),
        )
        .into());
    };

    let test_run_id = Uuid::new_v4();

    let new_run = lakehouse_store::sso_settings::NewSsoTestRun {
        id: test_run_id,
        created_by: principal.id.uuid(),
        draft,
        draft_secret,
        expires_at: time::OffsetDateTime::now_utc() + time::Duration::minutes(10),
    };

    lakehouse_store::sso_settings::create_test_run(pool, &new_run)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;

    let state_token = lakehouse_auth::generate_opaque_token();
    let nonce = lakehouse_auth::generate_opaque_token();
    let code_verifier = lakehouse_auth::generate_opaque_token();
    let challenge_digest = sha2::Sha256::digest(code_verifier.expose().as_bytes());
    let code_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(challenge_digest);

    let flow = crate::routes::auth::OidcFlow {
        state: state_token.expose().to_owned(),
        nonce: nonce.expose().to_owned(),
        code_verifier: code_verifier.expose().to_owned(),
        next: String::new(),
        test_run_id: Some(test_run_id),
    };

    let mut redirect = url::Url::parse(authorize_base)
        .map_err(|_| ApiError::Unavailable("OIDC authorize URL is not a valid URL".to_owned()))?;
    redirect
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id_str)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", "openid email profile")
        .append_pair("state", &flow.state)
        .append_pair("nonce", &flow.nonce)
        .append_pair("code_challenge", &code_challenge)
        .append_pair("code_challenge_method", "S256");

    let authorize_url = redirect.to_string();

    let mut response = (
        StatusCode::OK,
        ApiJson(json!({
            "id": test_run_id,
            "authorizeUrl": authorize_url,
        })),
    )
        .into_response();

    response.headers_mut().append(
        header::SET_COOKIE,
        crate::routes::auth::oidc_flow_cookie_header(state.config.is_dev, Some(&flow)),
    );

    Ok(response)
}

/// `GET /api/settings/sso/test/{id}` — read the result of a test sign-in run (`ADM-12`, plan D8).
///
/// Floor: `RequiresPermission("settings:write")`.
/// Only `created_by` may read it, and only before expiry. Anyone else gets 404.
pub async fn get_sso_test(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    axum::extract::Path(id): axum::extract::Path<Uuid>,
) -> ApiResult<ApiJson<Value>> {
    // Choke point (D5): only a Platform Admin (*:*) may view SSO test results.
    // QA LH-ADM-12-04 (`ADM-21`): the same refusal the save and test routes
    // give — a permission refusal says so, not the embed feature's
    // `embedding_disabled`.
    if !crate::routes::catalog::is_unrestricted(&principal) {
        return Err(ApiError::PermissionDenied(SSO_ADMIN_ONLY.to_owned()).into());
    }

    let Some(pool) = state.pg.as_deref() else {
        return Err(ApiError::Unavailable(
            "Settings need a database, and none is configured.".to_owned(),
        )
        .into());
    };

    let run = lakehouse_store::sso_settings::get_test_run(pool, id)
        .await
        .map_err(|err| upstream_error::internal_error(&upstream_error::STORE, &err))?;

    let Some(run) = run else {
        return Err(ApiError::NotFound("test run not found".to_owned()).into());
    };

    // Plan D8: Only created_by may read it, and only before expiry. Anyone else gets 404.
    if run.created_by != principal.id.uuid() || run.expires_at <= time::OffsetDateTime::now_utc() {
        return Err(ApiError::NotFound("test run not found".to_owned()).into());
    }

    Ok(ApiJson(run.result.unwrap_or(serde_json::Value::Null)))
}

// ── ADM-2: the workspace's name, logo, dark-mode logo and icon ───────────

/// What the person is told when the body is not the one field.
const GENERAL_BODY_SHAPE: &str = "body must be {\"workspaceName\": string|null}";

/// What the person is told when the name is over 60 characters. There is no
/// "too short" sentence: an empty name clears it.
const NAME_TOO_LONG: &str = "The workspace name must be at most 60 characters.";

/// What the person is told when the name holds a control character.
const NAME_CONTROL: &str = "The workspace name cannot contain control characters.";

/// What the person is told when a logo is not PNG, JPEG or WebP.
const LOGO_TYPE_REFUSED: &str = "The logo must be a PNG, JPEG or WebP image.";

/// What the person is told when a logo is over 512 KB.
const LOGO_SIZE_REFUSED: &str = "The logo must be at most 512 KB.";

/// What the person is told when the icon is not a PNG of at most 64 KB.
const ICON_REFUSED: &str = "The icon must be a PNG image of at most 64 KB.";

/// What the person is told when the form has no `file` part.
const NO_PICTURE_PART: &str = "The form has no part named file.";

/// What the person is told when the form cannot be read to its end.
const PICTURE_UNREADABLE: &str = "The upload could not be read.";

/// What the person is told for a picture kind outside the list.
const NO_SUCH_PICTURE: &str = "No such picture.";

/// What the person is told when the public route is asked for a kind outside
/// the list.
const KIND_REFUSED: &str = "The picture must be logo, logo-dark or icon.";

/// The largest request body of the picture route, 1 MiB: the 512 KB logo
/// limit and the form's own framing fit, and no other route takes more than
/// the default for it (`routes/mod.rs` sets it on this route only).
pub const PICTURE_BODY_LIMIT_BYTES: usize = 1024 * 1024;

/// The longest logo, 512 KB (migration `0147`'s `CHECK` says the same).
const LOGO_MAX_BYTES: usize = 524_288;

/// The longest icon, 64 KB (migration `0147`'s `CHECK` says the same).
const ICON_MAX_BYTES: usize = 65_536;

/// The longest name, in characters (migration `0147`'s `CHECK` says the same).
const NAME_MAX_CHARS: usize = 60;

/// The media type a file's first bytes say it is, from the three the console
/// accepts: PNG, JPEG and WebP. The file name and the part's `Content-Type`
/// are the sender's claim and are never read; an SVG or a text file named
/// `logo.png` has none of these first bytes and is `None`.
fn sniff_picture_type(bytes: &[u8]) -> Option<&'static str> {
    const PNG: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF];
    if bytes.starts_with(PNG) {
        Some("image/png")
    } else if bytes.starts_with(JPEG) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        Some("image/webp")
    } else {
        None
    }
}

/// The picture kind a path names, from the fixed list. A `match`, never
/// text put into a path or a column name.
///
/// `pub(crate)`, not private: `routes::picture_drain` reads the same list,
/// so a kind it refuses to drain is a kind the route does not serve.
///
/// # Errors
///
/// 404 through `ApiError::NotFound` when the kind is not one of the three
/// the route serves (`logo`, `logo-dark`, `icon`): a picture that does not
/// exist.
pub(crate) fn picture_kind(kind: &str) -> Result<ImageKind, ApiError> {
    match kind {
        "logo" => Ok(ImageKind::Logo),
        "logo-dark" => Ok(ImageKind::LogoDark),
        "icon" => Ok(ImageKind::Icon),
        _ => Err(ApiError::NotFound(NO_SUCH_PICTURE.to_owned())),
    }
}

/// The kind as the audit trail and the address spell it.
fn picture_label(kind: ImageKind) -> &'static str {
    match kind {
        ImageKind::Logo => "logo",
        ImageKind::LogoDark => "logo-dark",
        ImageKind::Icon => "icon",
    }
}

/// The sentence for a picture that breaks the size rule of its kind.
///
/// `pub(crate)`, not private: `routes::picture_drain` answers a body over
/// its cap with the same sentence, so the rule the person is told about is
/// the rule the server keeps.
pub(crate) fn picture_size_sentence(kind: ImageKind) -> &'static str {
    match kind {
        ImageKind::Icon => ICON_REFUSED,
        ImageKind::Logo | ImageKind::LogoDark => LOGO_SIZE_REFUSED,
    }
}

/// The media type of an accepted picture, or the 422 that names the rule it
/// breaks. The type comes from the first bytes only ([`sniff_picture_type`]).
fn check_picture(kind: ImageKind, bytes: &[u8]) -> Result<&'static str, ApiError> {
    let found = sniff_picture_type(bytes);
    let refused = |sentence: &str| ApiError::Unprocessable(sentence.to_owned());
    match kind {
        ImageKind::Icon => match found {
            Some(media_type @ "image/png") if bytes.len() <= ICON_MAX_BYTES => Ok(media_type),
            _ => Err(refused(ICON_REFUSED)),
        },
        ImageKind::Logo | ImageKind::LogoDark => {
            let media_type = found.ok_or_else(|| refused(LOGO_TYPE_REFUSED))?;
            if bytes.len() > LOGO_MAX_BYTES {
                return Err(refused(LOGO_SIZE_REFUSED));
            }
            Ok(media_type)
        }
    }
}

/// A form that could not be read to its end. A body over the route's limit is
/// the size rule broken, in the sentence of the kind.
fn refused_picture_read(err: &MultipartError, kind: ImageKind) -> ApiError {
    if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return ApiError::Unprocessable(picture_size_sentence(kind).to_owned());
    }
    tracing::warn!(%err, "a workspace picture form could not be read");
    ApiError::BadRequest(PICTURE_UNREADABLE.to_owned())
}

/// The bytes of the form's `file` part. Other parts are skipped, unread.
async fn read_picture(mut form: Multipart, kind: ImageKind) -> Result<Vec<u8>, ApiError> {
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|err| refused_picture_read(&err, kind))?
    {
        if field.name() == Some("file") {
            let bytes = field
                .bytes()
                .await
                .map_err(|err| refused_picture_read(&err, kind))?;
            return Ok(bytes.to_vec());
        }
    }
    Err(ApiError::BadRequest(NO_PICTURE_PART.to_owned()))
}

/// The name a body carries, trimmed: `None` clears it (`null`, an empty
/// string, or spaces only), `Some` is 1 to 60 characters with no control
/// character.
fn parse_workspace_name(body: &Bytes) -> Result<Option<String>, ApiError> {
    let parsed = parse_body(body, &["workspaceName"], GENERAL_BODY_SHAPE)?;
    let sent = parsed
        .get("workspaceName")
        .ok_or_else(|| ApiError::BadRequest(GENERAL_BODY_SHAPE.to_owned()))?;
    let Some(text) = string_field(GENERAL_BODY_SHAPE, sent)? else {
        return Ok(None);
    };
    // The name is trimmed: the spaces around it are the sender's typing, and
    // a name of spaces alone is the empty name, which clears it (decision 4).
    let name = text.trim();
    if name.is_empty() {
        return Ok(None);
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::Unprocessable(NAME_CONTROL.to_owned()));
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(ApiError::Unprocessable(NAME_TOO_LONG.to_owned()));
    }
    Ok(Some(name.to_owned()))
}

/// One picture as the administrator's answer shows it: whether it is set, its
/// type and its size, never the file.
fn picture_summary(image: Option<&StoredImage>) -> Value {
    json!({
        "set": image.is_some(),
        "type": image.map(|image| image.content_type.as_str()),
        "bytes": image.map(|image| image.bytes.len()),
    })
}

/// The administrator's answer: the name, each picture's summary and when the
/// row was last saved. Nothing saved is all-empty with a `null` date.
fn general_settings_json(row: Option<&WorkspaceSettings>) -> Value {
    json!({
        "workspaceName": row.and_then(|row| row.workspace_name.as_deref()),
        "logo": picture_summary(row.and_then(|row| row.logo.as_ref())),
        "logoDark": picture_summary(row.and_then(|row| row.logo_dark.as_ref())),
        "icon": picture_summary(row.and_then(|row| row.icon.as_ref())),
        "updatedAt": row.and_then(|row| {
            row.updated_at.format(&time::format_description::well_known::Rfc3339).ok()
        }),
    })
}

/// One picture as the public answer shows it: its type and a version that
/// changes with its bytes, so the console can bypass a cached older picture.
fn picture_public(image: Option<&StoredImage>) -> Value {
    match image {
        Some(image) => json!({ "type": image.content_type, "version": image.version }),
        None => Value::Null,
    }
}

/// The error a failed store call becomes: the raw text goes to the log under a
/// reference id and the caller gets a fixed sentence (principle 4).
fn workspace_store_failed(err: &lakehouse_store::StoreError) -> ApiError {
    upstream_error::internal_error(&upstream_error::STORE, err)
}

/// The refusal when the deployment has no database to save into.
fn workspace_needs_a_database() -> ApiError {
    ApiError::Unavailable("Settings need a database, and none is configured.".to_owned())
}

/// `GET /api/settings/general` — the name and the three pictures as the
/// administrator sees them (`ADM-2`): whether each picture is set, its type
/// and its size. Needs `settings:write`. Nothing saved is the empty answer.
///
/// # Errors
///
/// 5xx through `upstream_error` when the database fails.
pub async fn get_general(State(state): State<AppState>) -> ApiResult<ApiJson<Value>> {
    let row = crate::runtime_settings::workspace_settings_row(&state)
        .await
        .map_err(|err| workspace_store_failed(&err))?;
    Ok(ApiJson(general_settings_json(row.as_ref())))
}

/// `PUT /api/settings/general` with `{ "workspaceName": string|null }` — save
/// the name. An empty string, spaces only or `null` clears it, so the
/// product's own name is shown. One audit row names `workspaceName` when it
/// changed.
///
/// # Errors
///
/// 400 when the body is not the one field; 422 with a fixed sentence when the
/// name is over 60 characters or holds a control character; 503 without a
/// Postgres pool; 5xx through `upstream_error` when the database fails.
pub async fn put_general(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> ApiResult<ApiJson<Value>> {
    let name = parse_workspace_name(&body)?;
    let Some(pool) = state.pg.as_deref() else {
        return Err(workspace_needs_a_database().into());
    };

    let saved =
        workspace_settings::upsert_name(pool, name.as_deref(), &principal.id.uuid().to_string())
            .await
            .map_err(|err| workspace_store_failed(&err))?;
    // The save is visible to the next reader on this process at once (decision 6).
    state.settings_caches.workspace.clear().await;
    // The changed list comes from the name the write replaced, which the
    // store read under the row's lock in the write's own transaction. A
    // read before the write cannot say that: when two saves race, it is the
    // value the other save wrote, and the row would be logged as unchanged
    // although the name did change (`ADM-2`, plan adm-120 step 3b).
    //
    // The direct comparison this route used is gone: the governance plan's
    // D3b left the route to `adm-120`, which owns the race.
    let changed = saved.previous_name.as_deref() != name.as_deref();
    let fields: &[&str] = if changed { &["workspaceName"] } else { &[] };
    audit_settings_update(
        &state,
        &principal,
        "settings.general.update",
        "general",
        fields,
    )
    .await;
    Ok(ApiJson(general_settings_json(Some(&saved.settings))))
}

/// `PUT /api/settings/general/images/{kind}` — store one picture from a form
/// with one part named `file`. `kind` is `logo`, `logo-dark` or `icon`. The
/// type comes from the file's first bytes, never from its name or the part's
/// own type; a logo is a PNG, JPEG or WebP of at most 512 KB, the icon a PNG
/// of at most 64 KB. One audit row names the kind, the type and the size.
///
/// # Errors
///
/// 404 for a kind outside the list; 400 when the form has no `file` part or
/// cannot be read; 422 with the sentence of the rule broken for a file that is
/// the wrong type or too large; 503 without a Postgres pool; 5xx through
/// `upstream_error` when the database fails.
pub async fn put_general_image(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(kind): Path<String>,
    form: Multipart,
) -> ApiResult<ApiJson<Value>> {
    let kind = picture_kind(&kind)?;
    let Some(pool) = state.pg.as_deref() else {
        return Err(workspace_needs_a_database().into());
    };
    let bytes = read_picture(form, kind).await?;
    let media_type = check_picture(kind, &bytes)?;

    let saved = workspace_settings::set_image(
        pool,
        kind,
        media_type,
        &bytes,
        &principal.id.uuid().to_string(),
    )
    .await
    .map_err(|err| workspace_store_failed(&err))?;
    state.settings_caches.workspace.clear().await;
    // The kind, the type and the size, never the picture.
    audit_settings_event(
        &state,
        &principal,
        "settings.general.image_upload",
        "general",
        json!({ "kind": picture_label(kind), "type": media_type, "bytes": bytes.len() }),
        None,
    )
    .await;
    Ok(ApiJson(general_settings_json(Some(&saved))))
}

/// `DELETE /api/settings/general/images/{kind}` — remove one picture. Removing
/// one that is not set is not an error. One audit row names the kind and what
/// was removed (its type and size, or `null` and 0 when nothing was set).
///
/// # Errors
///
/// 404 for a kind outside the list; 503 without a Postgres pool; 5xx through
/// `upstream_error` when the database fails.
pub async fn delete_general_image(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(kind): Path<String>,
) -> ApiResult<ApiJson<Value>> {
    let kind = picture_kind(&kind)?;
    let Some(pool) = state.pg.as_deref() else {
        return Err(workspace_needs_a_database().into());
    };
    let current = workspace_settings::get(pool)
        .await
        .map_err(|err| workspace_store_failed(&err))?;
    let removed = current.as_ref().and_then(|row| match kind {
        ImageKind::Logo => row.logo.as_ref(),
        ImageKind::LogoDark => row.logo_dark.as_ref(),
        ImageKind::Icon => row.icon.as_ref(),
    });
    let args = json!({
        "kind": picture_label(kind),
        "type": removed.map(|image| image.content_type.as_str()),
        "bytes": removed.map_or(0, |image| image.bytes.len()),
    });

    let saved = workspace_settings::clear_image(pool, kind, &principal.id.uuid().to_string())
        .await
        .map_err(|err| workspace_store_failed(&err))?;
    state.settings_caches.workspace.clear().await;
    audit_settings_event(
        &state,
        &principal,
        "settings.general.image_remove",
        "general",
        args,
        None,
    )
    .await;
    Ok(ApiJson(general_settings_json(Some(&saved))))
}

/// `DELETE /api/settings/general` — reset: clear the name and all three
/// pictures, so the console shows the product's own name and pictures.
///
/// # Errors
///
/// 503 without a Postgres pool; 5xx through `upstream_error` when the
/// database fails.
pub async fn delete_general(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<ApiJson<Value>> {
    let Some(pool) = state.pg.as_deref() else {
        return Err(workspace_needs_a_database().into());
    };
    workspace_settings::reset(pool)
        .await
        .map_err(|err| workspace_store_failed(&err))?;
    state.settings_caches.workspace.clear().await;
    audit_settings_event(
        &state,
        &principal,
        "settings.general.reset",
        "general",
        json!({}),
        None,
    )
    .await;
    Ok(ApiJson(general_settings_json(None)))
}

/// `GET /api/branding` — public: the name and each picture's type and
/// version, for the sign-in page that loads before any session exists. It
/// holds nothing else from the settings row (not who saved it, not when) and
/// no picture bytes. Read through the 30-second cache.
///
/// # Errors
///
/// 5xx through `upstream_error` when the database fails.
pub async fn get_branding(State(state): State<AppState>) -> ApiResult<ApiJson<Value>> {
    let row = crate::runtime_settings::workspace_settings_row(&state)
        .await
        .map_err(|err| workspace_store_failed(&err))?;
    let row = row.as_ref();
    Ok(ApiJson(json!({
        "workspaceName": row.and_then(|row| row.workspace_name.as_deref()),
        "logo": picture_public(row.and_then(|row| row.logo.as_ref())),
        "logoDark": picture_public(row.and_then(|row| row.logo_dark.as_ref())),
        "icon": picture_public(row.and_then(|row| row.icon.as_ref())),
    })))
}

/// `GET /api/branding/images/{kind}` — public: one stored picture with its
/// own type. The headers keep a stored file from being anything but a picture
/// (`nosniff`, a sandboxing `Content-Security-Policy`, `inline`), and the
/// `ETag` is the picture's version, so a matching `If-None-Match` answers 304.
///
/// # Errors
///
/// 400 for a kind outside the list; 404 for a picture that is not set; 5xx
/// through `upstream_error` when the database fails.
pub async fn get_branding_image(
    State(state): State<AppState>,
    Path(kind): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    // A kind outside the list is a 400 here, unlike the admin routes' 404:
    // `routes::route_policy_tests` probes every `POLICY_TABLE` pattern with a
    // placeholder segment and reads a 404 as "this entry is not mounted", so a
    // public route with a `{kind}` must not answer the placeholder with one.
    let kind = picture_kind(&kind).map_err(|_| ApiError::BadRequest(KIND_REFUSED.to_owned()))?;
    let row = crate::runtime_settings::workspace_settings_row(&state)
        .await
        .map_err(|err| workspace_store_failed(&err))?;
    let image = row
        .and_then(|row| match kind {
            ImageKind::Logo => row.logo,
            ImageKind::LogoDark => row.logo_dark,
            ImageKind::Icon => row.icon,
        })
        .ok_or_else(|| ApiError::NotFound(NO_SUCH_PICTURE.to_owned()))?;

    let etag = format!("\"{}\"", image.version);
    let cache = "public, max-age=60";
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|sent| {
            sent.split(',')
                .any(|tag| tag.trim().trim_start_matches("W/") == etag)
        });
    if unchanged {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, cache.to_owned()),
            ],
        )
            .into_response());
    }
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, image.content_type.clone()),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, cache.to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; sandbox".to_owned(),
            ),
            (header::CONTENT_DISPOSITION, "inline".to_owned()),
        ],
        Bytes::copy_from_slice(&image.bytes),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// Plan D3: the helper behind the settings rows names the dotted paths
    /// that differ — a changed leaf, a key added, a key removed, an array
    /// compared whole — sorted, and never a value.
    #[test]
    fn changed_setting_paths_names_the_dotted_paths_that_differ_sorted_and_holds_no_value() {
        let before = json!({
            "install": { "timeoutSeconds": 60, "chartRows": 2000 },
            "reporting": { "weekStart": "monday", "fonts": ["inter", "system"] },
            "roles": { "Analyst": { "timeoutSeconds": 300 } },
        });
        let after = json!({
            "install": { "timeoutSeconds": 60, "chartRows": 3000 },
            "reporting": { "weekStart": "sunday", "fonts": ["inter"] },
            "roles": { "Analyst": { "timeoutSeconds": 300 }, "Viewer": { "timeoutSeconds": 120 } },
        });
        assert_eq!(
            changed_setting_paths(&before, &after),
            vec![
                "install.chartRows".to_owned(),
                "reporting.fonts".to_owned(),
                "reporting.weekStart".to_owned(),
                "roles.Viewer.timeoutSeconds".to_owned(),
            ],
            "a changed leaf, a whole-array change and an added role, sorted"
        );
        // Removed keys count too, and the paths hold no value from either
        // side.
        let after_removal = json!({
            "install": { "timeoutSeconds": 60 },
            "reporting": { "weekStart": "monday", "fonts": ["inter", "system"] },
            "roles": { "Analyst": { "timeoutSeconds": 300 } },
        });
        assert_eq!(
            changed_setting_paths(&before, &after_removal),
            vec!["install.chartRows".to_owned()],
        );
        let no_path_holds_a_value = changed_setting_paths(&before, &after).iter().all(|path| {
            !path.contains("2000")
                && !path.contains("3000")
                && !path.contains("monday")
                && !path.contains("sunday")
        });
        assert!(
            no_path_holds_a_value,
            "a path is a name: {:#?}",
            changed_setting_paths(&before, &after)
        );
    }

    /// A save that changes nothing records `fields: []`, so two equal
    /// snapshots name no path (plan D3).
    #[test]
    fn identical_snapshots_name_no_changed_path() {
        let one = json!({
            "install": { "timeoutSeconds": 60, "chartRows": 2000 },
            "roles": { "Analyst": { "timeoutSeconds": 300 } },
        });
        let two = json!({
            "roles": { "Analyst": { "timeoutSeconds": 300 } },
            "install": { "chartRows": 2000, "timeoutSeconds": 60 },
        });
        assert!(
            changed_setting_paths(&one, &two).is_empty(),
            "key order is not a change"
        );
    }

    /// The first save diffs against an empty `reporting`, so every part of
    /// the settings counts as set by it.
    #[test]
    fn a_first_save_against_no_stored_settings_names_every_part_of_them() {
        let stored = json!({ "reporting": { "timeZone": "UTC", "weekStart": "monday" } });
        assert_eq!(
            changed_setting_paths(&json!({ "reporting": {} }), &stored),
            vec![
                "reporting.timeZone".to_owned(),
                "reporting.weekStart".to_owned(),
            ]
        );
    }

    /// The first bytes decide the type: the three accepted signatures, and the
    /// near misses that must not pass for them.
    #[test]
    fn workspace_picture_type_comes_from_the_first_bytes_only() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0];
        assert_eq!(sniff_picture_type(&png), Some("image/png"));
        assert_eq!(
            sniff_picture_type(&[0xFF, 0xD8, 0xFF, 0xE0, 0]),
            Some("image/jpeg")
        );
        assert_eq!(
            sniff_picture_type(b"RIFF\x10\0\0\0WEBPVP8 "),
            Some("image/webp")
        );

        assert_eq!(
            sniff_picture_type(b"RIFF\x10\0\0\0WAVEfmt "),
            None,
            "RIFF but not WebP"
        );
        assert_eq!(sniff_picture_type(b"RIFF\x10\0\0\0WEB"), None, "cut short");
        assert_eq!(
            sniff_picture_type(b"WEBPRIFF\x10\0\0\0"),
            None,
            "tags swapped"
        );
        assert_eq!(
            sniff_picture_type(&png[..7]),
            None,
            "PNG signature cut short"
        );
        assert_eq!(
            sniff_picture_type(&[0xFF, 0xD8]),
            None,
            "JPEG signature cut short"
        );
        assert_eq!(sniff_picture_type(b"GIF89a"), None, "a GIF");
        assert_eq!(
            sniff_picture_type(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
            None
        );
        assert_eq!(sniff_picture_type(b"<?xml version=\"1.0\"?><svg/>"), None);
        assert_eq!(sniff_picture_type(b""), None);
    }

    #[test]
    fn workspace_picture_rules_differ_for_the_logo_and_the_icon() {
        let png = |len: usize| {
            let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
            bytes.resize(len, 0);
            bytes
        };
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0, 0];

        assert_eq!(check_picture(ImageKind::Logo, &jpeg).unwrap(), "image/jpeg");
        assert_eq!(
            check_picture(ImageKind::LogoDark, &png(524_288)).unwrap(),
            "image/png"
        );
        assert!(check_picture(ImageKind::Logo, &png(524_289)).is_err());
        assert_eq!(
            check_picture(ImageKind::Icon, &png(65_536)).unwrap(),
            "image/png"
        );
        assert!(check_picture(ImageKind::Icon, &png(65_537)).is_err());
        assert!(
            check_picture(ImageKind::Icon, &jpeg).is_err(),
            "the icon is PNG only"
        );
    }

    #[test]
    fn workspace_picture_kinds_are_the_fixed_list() {
        assert_eq!(picture_kind("logo").unwrap(), ImageKind::Logo);
        assert_eq!(picture_kind("logo-dark").unwrap(), ImageKind::LogoDark);
        assert_eq!(picture_kind("icon").unwrap(), ImageKind::Icon);
        for other in ["", "Logo", "logo_dark", "logo/../icon", "icon "] {
            assert!(picture_kind(other).is_err(), "{other:?}");
        }
    }

    #[test]
    fn the_body_requires_both_fields_and_refuses_extra_ones() {
        assert!(
            serde_json::from_str::<SettingsBody>(r#"{"timeZone":"UTC","weekStart":"monday"}"#)
                .is_ok()
        );
        for bad in [
            r#"{"timeZone":"UTC"}"#,
            r#"{"weekStart":"monday"}"#,
            r#"{"timeZone":"UTC","weekStart":"monday","x":1}"#,
            r#"{"timeZone":1,"weekStart":"monday"}"#,
            "[]",
        ] {
            assert!(serde_json::from_str::<SettingsBody>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_response_names_the_zone_the_first_day_and_whether_it_was_saved() {
        let ctx = TimeContext::new("Europe/Berlin", WeekStart::Sunday).unwrap();
        assert_eq!(
            body_json(&ctx, &FormatSettings::default(), true, true),
            json!({
                "timeZone": "Europe/Berlin", "weekStart": "sunday", "saved": true,
                "numberLocale": "en-US", "companyPalette": [],
                "fonts": ["inter", "ibm-plex-sans", "source-serif", "jetbrains-mono", "system"],
                "contentSites": [], "downloadDeniedRoles": [], "reportAllowedDomains": [], "publicLinksEnabled": true,
                "resultCache": {"mode": "default"},
            })
        );
        assert_eq!(
            body_json(
                &TimeContext::default(),
                &FormatSettings::default(),
                false,
                true
            )["saved"],
            json!(false)
        );
    }

    /// `PR #204` review (SHOULD-FIX) 3: the two lists only an administrator
    /// reads are left out of the answer for anyone else.
    #[test]
    fn the_two_administrator_lists_are_left_out_for_anyone_else() {
        let denied = FormatSettings {
            download_denied_roles: vec!["Viewer".to_owned()],
            report_allowed_domains: vec!["partner.example".to_owned()],
            ..FormatSettings::default()
        };
        let body = body_json(&TimeContext::default(), &denied, true, false);
        assert!(body.get("downloadDeniedRoles").is_none(), "{body}");
        assert!(body.get("reportAllowedDomains").is_none(), "{body}");
        // Everything else is everybody's.
        assert_eq!(body["contentSites"], json!([]));
        assert_eq!(body["numberLocale"], json!("en-US"));
    }

    fn body(extra: &str) -> SettingsBody {
        serde_json::from_str(&format!(
            r#"{{"timeZone":"UTC","weekStart":"monday"{extra}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn a_body_without_formatting_fields_keeps_what_is_stored() {
        let current = FormatSettings {
            number_locale: "id-ID".to_owned(),
            company_palette: vec!["#112233".to_owned(), "#445566".to_owned()],
            fonts: vec!["inter".to_owned()],
            content_sites: vec!["https://img.example".to_owned()],
            download_denied_roles: vec!["Viewer".to_owned()],
            report_allowed_domains: vec!["example.com".to_owned()],
            public_links_enabled: false,
            result_cache: lakehouse_bi::cache_rule::CacheRule::Minutes(45),
        };
        assert_eq!(
            checked_formatting(&body(""), &current, None).unwrap(),
            current
        );
    }

    /// `BI-19` part A (feature A7): the switch is kept when the body does not
    /// send it, changed when it does, and is for the settings screen only.
    #[test]
    fn the_public_links_switch_is_kept_changed_and_kept_out_of_the_dashboard_payload() {
        let on = FormatSettings::default();
        assert!(on.public_links_enabled, "on at first, as before");
        let off = checked_formatting(&body(r#","publicLinksEnabled":false"#), &on, None).unwrap();
        assert!(!off.public_links_enabled);
        assert!(
            !checked_formatting(&body(""), &off, None)
                .unwrap()
                .public_links_enabled
        );
        assert!(
            checked_formatting(&body(r#","publicLinksEnabled":true"#), &off, None)
                .unwrap()
                .public_links_enabled
        );
        assert!(off.to_json().get("publicLinksEnabled").is_none());
        // `false`: the switch is everybody's (only the two lists of `PR #204`
        // review SHOULD-FIX 3 are an administrator's), so it must be in the
        // answer for a caller without `settings:write` too.
        assert_eq!(
            body_json(&TimeContext::default(), &off, true, false)["publicLinksEnabled"],
            json!(false)
        );
        // `true`: an administrator reads the same switch.
        assert_eq!(
            body_json(&TimeContext::default(), &off, true, true)["publicLinksEnabled"],
            json!(false)
        );
    }

    /// `BI-4` part B T3: the install's freshness rule is kept when the body
    /// does not send it, changed when it does, and refused with one sentence
    /// when its minutes are out of range or it is not a rule.
    #[test]
    fn the_result_cache_rule_is_kept_changed_and_refused_with_a_sentence() {
        use lakehouse_bi::cache_rule::CacheRule;
        let first = FormatSettings::default();
        assert_eq!(first.result_cache, CacheRule::Follow);
        let set = checked_formatting(
            &body(r#","resultCache":{"mode":"minutes","minutes":30}"#),
            &first,
            None,
        )
        .unwrap();
        assert_eq!(set.result_cache, CacheRule::Minutes(30));
        assert_eq!(
            checked_formatting(&body(""), &set, None)
                .unwrap()
                .result_cache,
            CacheRule::Minutes(30),
            "a body without the rule keeps it"
        );
        // `false`: the freshness rule is everybody's (only the two lists of
        // `PR #204` review SHOULD-FIX 3 are an administrator's), so it must
        // be in the answer for a caller without `settings:write` too.
        assert_eq!(
            body_json(&TimeContext::default(), &set, true, false)["resultCache"],
            json!({"mode": "minutes", "minutes": 30})
        );
        for bad in [
            r#","resultCache":{"mode":"minutes","minutes":0}"#,
            r#","resultCache":{"mode":"minutes","minutes":1441}"#,
            r#","resultCache":{"mode":"minutes"}"#,
            r#","resultCache":{"mode":"fresh","minutes":5}"#,
            r#","resultCache":{"mode":"sometimes"}"#,
            r#","resultCache":"fresh""#,
        ] {
            let err = checked_formatting(&body(bad), &set, None).unwrap_err();
            assert!(
                matches!(&err, ApiError::BadRequest(m) if m == RESULT_CACHE_REFUSED),
                "{bad}"
            );
        }
    }

    #[test]
    fn each_formatting_field_outside_its_list_is_refused_with_a_sentence() {
        let cases = [
            (
                r#","numberLocale":"fr-FR""#,
                "numberLocale must be en-US or id-ID.",
            ),
            (
                r##","companyPalette":["#112233"]"##,
                "The company palette needs 2 to 12 colours, or none.",
            ),
            (
                r##","companyPalette":["#112233","blue"]"##,
                "Every company palette colour must look like #1a2b3c.",
            ),
            (
                r#","fonts":["comic-sans"]"#,
                "fonts must be chosen from the fonts the console ships.",
            ),
        ];
        for (extra, message) in cases {
            let err =
                checked_formatting(&body(extra), &FormatSettings::default(), None).unwrap_err();
            assert!(
                matches!(&err, ApiError::BadRequest(m) if m == message),
                "{extra}: {err:?}"
            );
        }
        let wildcard = checked_formatting(
            &body(r#","contentSites":["https://*.example"]"#),
            &FormatSettings::default(),
            None,
        )
        .unwrap_err();
        assert!(matches!(&wildcard, ApiError::BadRequest(m) if m == CONTENT_SITES_REFUSED));
        let thirteen: Vec<String> = (0..13).map(|_| "\"#000000\"".to_owned()).collect();
        let extra = format!(r#","companyPalette":[{}]"#, thirteen.join(","));
        assert!(checked_formatting(&body(&extra), &FormatSettings::default(), None).is_err());
    }

    #[test]
    fn colours_are_stored_lower_case_and_fonts_in_shipped_order_without_duplicates() {
        let got = checked_formatting(
            &body(
                r##","companyPalette":["#AABBCC","#112233"],"fonts":["system","inter","inter"]"##,
            ),
            &FormatSettings::default(),
            None,
        )
        .unwrap();
        assert_eq!(got.company_palette, ["#aabbcc", "#112233"]);
        assert_eq!(got.fonts, ["inter", "system"]);
    }

    fn person(roles: &[&str]) -> Principal {
        Principal {
            id: lakehouse_auth::PrincipalId::User(uuid::Uuid::nil()),
            tenant_ids: Vec::new(),
            display_name: "Test".to_owned(),
            permissions: lakehouse_auth::PermissionSet::parse("dashboard:read"),
            provider: "session".to_owned(),
            must_change_password: false,
            role_names: roles.iter().map(|r| (*r).to_owned()).collect(),
        }
    }

    /// `GOV-1` Decision 4: a settings save whose audit row cannot be written
    /// still succeeds and the failed write is counted. A state with no
    /// database fails every audit write without a container.
    #[tokio::test]
    async fn a_failed_settings_audit_write_is_counted() {
        let state = AppState::without_a_database();
        assert_eq!(state.audit_write_failure_count(), 0);

        audit_settings_update(
            &state,
            &person(&[]),
            "settings.email.update",
            "email",
            &["host"],
        )
        .await;

        assert_eq!(state.audit_write_failure_count(), 1);
    }

    #[test]
    fn nothing_is_switched_off_until_an_administrator_chooses() {
        assert!(may_download(&person(&["Viewer"]), &[]));
        assert!(may_download(&person(&[]), &[]));
    }

    #[test]
    fn a_platform_admin_may_download_whatever_the_list_says() {
        let denied = vec!["Platform Admin".to_owned(), "Viewer".to_owned()];
        assert!(may_download(&person(&["Platform Admin"]), &denied));
    }

    /// QA `LH-ADM-6-01`: an SSO-mapped Platform Admin holds `*:*` in
    /// `permissions` and no local role in `role_names`, and still may
    /// download whatever the deny list says.
    #[test]
    fn an_sso_mapped_platform_admin_without_a_local_role_may_download() {
        let mut admin = person(&[]);
        admin.permissions = lakehouse_auth::PermissionSet::parse("*:*");
        let denied = vec![
            "Platform Admin".to_owned(),
            "Viewer".to_owned(),
            "Analyst".to_owned(),
        ];
        assert!(may_download(&admin, &denied));
    }

    #[test]
    fn one_role_off_does_not_stop_a_person_who_holds_another() {
        let denied = vec!["Viewer".to_owned()];
        assert!(may_download(&person(&["Viewer", "Analyst"]), &denied));
        assert!(!may_download(&person(&["Viewer"]), &denied));
    }

    #[test]
    fn a_person_whose_every_role_is_off_cannot_download() {
        let denied = vec!["Viewer".to_owned(), "Analyst".to_owned()];
        assert!(!may_download(&person(&["Viewer", "Analyst"]), &denied));
        assert!(
            !may_download(&person(&[]), &denied),
            "no role is not a way around the list"
        );
    }

    #[test]
    fn denied_roles_must_exist_and_are_sorted_without_duplicates() {
        let known = vec!["Analyst".to_owned(), "Viewer".to_owned()];
        let got = checked_formatting(
            &body(r#","downloadDeniedRoles":["Viewer","Analyst","Viewer"]"#),
            &FormatSettings::default(),
            Some(&known),
        )
        .unwrap();
        assert_eq!(got.download_denied_roles, ["Analyst", "Viewer"]);
        let err = checked_formatting(
            &body(r#","downloadDeniedRoles":["Nobody"]"#),
            &FormatSettings::default(),
            Some(&known),
        )
        .unwrap_err();
        assert!(matches!(&err, ApiError::BadRequest(m) if m == DOWNLOAD_ROLES_REFUSED));
    }

    #[test]
    fn the_payload_reporting_object_never_lists_role_names() {
        let denied = FormatSettings {
            download_denied_roles: vec!["Viewer".to_owned()],
            ..FormatSettings::default()
        };
        assert!(denied.to_json().get("downloadDeniedRoles").is_none());
        assert_eq!(
            body_json(&TimeContext::default(), &denied, true, true)["downloadDeniedRoles"],
            json!(["Viewer"])
        );
    }

    /// A stored `kind` chart on `board`, with `def` as saved.
    fn card(
        kind: &str,
        board: &str,
        def: serde_json::Value,
    ) -> lakehouse_bi::store::StoredChartSpec {
        lakehouse_bi::store::StoredChartSpec {
            spec: serde_json::from_value(json!({
                "id": "c", "title": "C", "kind": kind, "mart": "mart_a",
                "sql": "", "x": "", "y": "visitors"
            }))
            .unwrap(),
            source: lakehouse_bi::specs::ChartSource::Ui,
            board: board.to_owned(),
            def: serde_json::from_value(def).unwrap(),
            has_year: false,
            created_by: None,
            created_at: None,
        }
    }

    /// A stored image card on `board` whose address is `url`.
    fn image_card(board: &str, url: &str) -> lakehouse_bi::store::StoredChartSpec {
        card(
            "image",
            board,
            json!({
                "title": "C", "mart": "mart_a", "kind": "image",
                "measures": ["visitors"], "url": url
            }),
        )
    }

    /// `PR #199 review M SHOULD-FIX BI-16 1` (decision M6) and `PR #233
    /// review SHOULD-FIX 1`: an anonymous payload carries only the origins of
    /// that dashboard's own image and web cards, and only the ones an
    /// administrator still allows.
    #[test]
    fn the_content_sites_are_the_ones_the_boards_cards_load_from() {
        let img = image_card("b1", "https://img.example/logo.png");
        let status = image_card("b1", "https://status.example/board");
        // A bar chart has no address of its own.
        let bar = card(
            "bar",
            "b1",
            json!({
                "title": "B", "mart": "mart_a", "kind": "bar",
                "dimension": "x", "measures": ["visitors"]
            }),
        );
        let format = FormatSettings {
            content_sites: vec![
                "https://img.example".to_owned(),
                "https://status.example".to_owned(),
                "https://other.example".to_owned(),
            ],
            ..FormatSettings::default()
        };
        assert_eq!(
            content_sites_of_cards(&[&img, &status, &bar], &format),
            ["https://img.example", "https://status.example"]
        );
        // A card whose site was taken off the list is not in it, so the card
        // says the site is no longer allowed.
        let mut without = format.clone();
        without.content_sites = vec!["https://other.example".to_owned()];
        assert_eq!(
            content_sites_of_cards(&[&img], &without),
            [] as [std::string::String; 0]
        );
        assert_eq!(
            content_sites_of_cards(&[], &format),
            [] as [std::string::String; 0]
        );
    }

    #[test]
    fn an_anonymous_payload_carries_the_content_sites_it_is_given() {
        let mut payload = json!({ "reporting": { "timeZone": "UTC" } });
        let format = FormatSettings {
            content_sites: vec![
                "https://img.example".to_owned(),
                "https://other.example".to_owned(),
            ],
            ..FormatSettings::default()
        };
        add_formatting_for_anonymous(&mut payload, &format, &["https://img.example".to_owned()]);
        assert_eq!(
            payload["reporting"]["contentSites"],
            json!(["https://img.example"])
        );
        // The rest of the formatting rides along as everywhere.
        assert_eq!(payload["reporting"]["numberLocale"], json!("en-US"));

        let mut none = json!({ "reporting": { "timeZone": "UTC" } });
        add_formatting_for_anonymous(&mut none, &format, &[]);
        assert_eq!(none["reporting"]["contentSites"], json!([]));
    }

    #[test]
    fn the_formatting_settings_join_the_payload_reporting_object() {
        let mut payload = json!({"reporting": {"timeZone": "UTC"}});
        add_formatting(&mut payload, &FormatSettings::default());
        assert_eq!(payload["reporting"]["timeZone"], json!("UTC"));
        assert_eq!(payload["reporting"]["numberLocale"], json!("en-US"));
        let mut none = json!({});
        add_formatting(&mut none, &FormatSettings::default());
        assert_eq!(none, json!({}));
    }

    /// `RPT-1` D8: the outside domains are validated names, lower-cased, sorted,
    /// without duplicates, at most 50, and refused with one fixed sentence.
    #[test]
    fn report_domains_are_validated_lower_cased_and_bounded() {
        let current = FormatSettings::default();
        let got = checked_formatting(
            &body(r#","reportAllowedDomains":["Partner.Example "," a.example","partner.example"]"#),
            &current,
            None,
        )
        .unwrap();
        assert_eq!(got.report_allowed_domains, ["a.example", "partner.example"]);
        for bad in [
            r#"["*.example.com"]"#,
            r#"["example"]"#,
            r#"["a@example.com"]"#,
            r#"["https://example.com"]"#,
            r#"[""]"#,
        ] {
            let err = checked_formatting(
                &body(&format!(r#","reportAllowedDomains":{bad}"#)),
                &current,
                None,
            )
            .unwrap_err();
            assert!(
                matches!(&err, ApiError::BadRequest(m) if m == REPORT_DOMAINS_REFUSED),
                "{bad}"
            );
        }
        let fifty_one: Vec<String> = (0..51).map(|i| format!("d{i}.example")).collect();
        assert!(validate_report_domains(&fifty_one).is_none());
        assert!(validate_report_domains(&fifty_one[..50]).is_some());
        // Absent: what is stored stays.
        let kept = FormatSettings {
            report_allowed_domains: vec!["x.example".to_owned()],
            ..FormatSettings::default()
        };
        assert_eq!(
            checked_formatting(&body(""), &kept, None)
                .unwrap()
                .report_allowed_domains,
            ["x.example"]
        );
    }

    #[test]
    fn the_domain_list_is_in_the_settings_screen_and_not_in_the_dashboard_payload() {
        let f = FormatSettings {
            report_allowed_domains: vec!["x.example".to_owned()],
            ..FormatSettings::default()
        };
        assert!(f.to_json().get("reportAllowedDomains").is_none());
        assert_eq!(
            body_json(&TimeContext::default(), &f, true, true)["reportAllowedDomains"],
            json!(["x.example"])
        );
    }

    #[test]
    fn sso_body_shape_refuses_unknown_fields_and_malformed_json() {
        let valid = Bytes::from(r#"{"issuer":"https://idp.example.com","clientId":"client-1"}"#);
        assert!(parse_body(&valid, &SSO_FIELDS, SSO_BODY_SHAPE).is_ok());

        // `SEC-65` D3: the new switch is an accepted field of a save.
        let with_trust = Bytes::from(r#"{"trustEmail":true}"#);
        assert!(parse_body(&with_trust, &SSO_FIELDS, SSO_BODY_SHAPE).is_ok());

        let unknown = Bytes::from(r#"{"issuer":"https://idp.example.com","extra":123}"#);
        let err = parse_body(&unknown, &SSO_FIELDS, SSO_BODY_SHAPE).unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(msg) if msg == SSO_BODY_SHAPE));

        let malformed = Bytes::from("not-json");
        let err = parse_body(&malformed, &SSO_FIELDS, SSO_BODY_SHAPE).unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(msg) if msg == SSO_BODY_SHAPE));
    }

    #[test]
    fn sso_boolean_field_accepts_bool_and_null_and_refuses_other() {
        let true_val = json!(true);
        let (val, changed) = boolean_field(Some(&true_val), None, JIT_REFUSED).unwrap();
        assert_eq!(val, Some(true));
        assert!(changed);

        let null_val = Value::Null;
        let (val, changed) = boolean_field(Some(&null_val), Some(true), JIT_REFUSED).unwrap();
        assert_eq!(val, None);
        assert!(changed);

        let bad_val = json!("not-a-bool");
        assert!(boolean_field(Some(&bad_val), None, JIT_REFUSED).is_err());
    }

    #[test]
    fn sso_role_map_field_validates_roles_and_refuses_unknown_roles() {
        let known = vec!["Platform Admin".to_owned(), "Analyst".to_owned()];
        let valid_rows = json!([{"group": "admins", "role": "Platform Admin"}]);
        let (val, changed) = role_map_field(Some(&valid_rows), None, &known).unwrap();
        assert!(val.is_some());
        assert!(changed);

        let unknown_role = json!([{"group": "admins", "role": "Superuser"}]);
        let err = role_map_field(Some(&unknown_role), None, &known).unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(msg) if msg.contains("Unknown role")));

        let missing_role = json!([{"group": "admins"}]);
        let err = role_map_field(Some(&missing_role), None, &known).unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(msg) if msg.contains("Each roleMap entry")));
    }

    #[test]
    fn sso_settings_json_formats_sources_and_can_edit() {
        let effective = EffectiveSso {
            issuer: Some("https://idp.example.com".to_owned()),
            issuer_source: Source::Console,
            client_id: Some("client-123".to_owned()),
            client_id_source: Source::Console,
            client_secret: lakehouse_core::secret::SecretValue::new("secret"),
            client_secret_set: true,
            client_secret_source: Source::Console,
            provider_name: "okta".to_owned(),
            provider_name_source: Source::Console,
            groups_claim: "groups".to_owned(),
            groups_claim_source: Source::Default,
            role_map: std::collections::HashMap::new(),
            role_map_rows: vec![crate::runtime_settings::RoleMapEntry {
                group: "admins".to_owned(),
                role: "Platform Admin".to_owned(),
            }],
            role_map_source: Source::Console,
            jit_provisioning: true,
            jit_provisioning_source: Source::Console,
            trust_email: false,
            trust_email_source: Source::Default,
            authorize_url: None,
            authorize_url_source: Source::Default,
            token_url: None,
            token_url_source: Source::Default,
            jwks_url: None,
            jwks_url_source: Source::Default,
            redirect_uri: None,
            redirect_uri_source: Source::Default,
            prompt: None,
            end_session_endpoint: None,
            prompt_source: Source::Default,
            clock_skew_seconds: 60,
        };

        let json_val = sso_settings_json(&effective, true, None);
        assert_eq!(json_val["issuer"]["value"], "https://idp.example.com");
        assert_eq!(json_val["issuer"]["source"], "console");
        assert_eq!(json_val["clientSecret"]["set"], true);
        assert_eq!(json_val["clientSecret"]["source"], "console");
        // `SEC-65` D3: the switch is reported like every other field, with
        // where its value came from.
        assert_eq!(json_val["trustEmail"]["value"], false);
        assert_eq!(json_val["trustEmail"]["source"], "default");
        assert_eq!(json_val["canEdit"], true);
        assert_eq!(json_val["ready"], true);
        assert_eq!(json_val["notReadyReason"], serde_json::Value::Null);

        let json_readonly = sso_settings_json(&effective, false, None);
        assert_eq!(json_readonly["canEdit"], false);

        // `ADM-12` D10: a connection that cannot be used says why.
        let not_ready = sso_settings_json(
            &effective,
            true,
            Some(crate::runtime_settings::SsoNotReady::NoPublicAddress.sentence()),
        );
        assert_eq!(not_ready["ready"], false);
        assert_eq!(
            not_ready["notReadyReason"],
            "Set CONSOLE_PUBLIC_URL to this deployment's public address: a sign-in has to return people here."
        );
    }
}
