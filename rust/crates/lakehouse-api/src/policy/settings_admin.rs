//! Compile-time entries for the `settings_admin` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const SETTINGS_ADMIN_ENTRIES: [(&str, &str, Policy); 23] = [
    // ── Reporting settings (`BI-9`, `routes::settings`). Reading is auth-only:
    //    the console needs the zone and the first day to label every date
    //    axis, whoever is viewing. Changing them moves every date on every
    //    dashboard, so it is its own permission, `settings:write`, introduced
    //    by the same rules as `identity:*` and `storage:restore` above: no
    //    seed grant, so only a `*:*` holder (Platform Admin) has it until an
    //    operator grants it to a role; see
    //    `settings_write_needs_no_seed_change_and_no_seeded_role_has_it`. ────
    ("GET",    "/api/settings/reporting",     Policy::RequiresAuth),
    ("PUT",    "/api/settings/reporting",     Policy::RequiresPermission("settings:write")),
    // ── Email settings (`ADM-7`, `routes::settings`). Reading needs
    //    `settings:write` too, unlike the reporting settings above: a mail
    //    server's name, the account's user name and the console's public
    //    address are the deployment's own, not everybody's (plan D4). The
    //    test email goes to the caller's own address and nothing else
    //    (plan D10), so it is the same permission. ──────────────────────────
    ("GET",    "/api/settings/email",         Policy::RequiresPermission("settings:write")),
    ("PUT",    "/api/settings/email",         Policy::RequiresPermission("settings:write")),
    ("POST",   "/api/settings/email/test",   Policy::RequiresPermission("settings:write")),
    // ── The deployment's feature list (`ADM-6`, `routes::settings`): which
    //    features are set up and what is missing for the ones that are not.
    //    It names the deployment's own settings, so it needs the same
    //    permission as the email screen (plan D4). ────────────────────────
    ("GET",    "/api/settings/deployment",    Policy::RequiresPermission("settings:write")),
    // ── Sign-in limits (`ADM-8`, `routes::settings`): the failed-login
    //    limit, the window, the lockout, the retention and the longest life
    //    of a signed embed link. They are the deployment's own, so reading
    //    them needs the same permission as changing them (plan D4). ──────────
    ("GET",    "/api/settings/sign-in",      Policy::RequiresPermission("settings:write")),
    ("PUT",    "/api/settings/sign-in",      Policy::RequiresPermission("settings:write")),
    // ── The assistant's provider (`ADM-9`, `routes::settings`): the address,
    //    the model and the key. A provider address and a key are the
    //    deployment's own, so reading them needs `settings:write` too
    //    (plan D4); the test request is the same permission. ────────────────
    ("GET",    "/api/settings/assistant",    Policy::RequiresPermission("settings:write")),
    ("PUT",    "/api/settings/assistant",    Policy::RequiresPermission("settings:write")),
    ("POST",   "/api/settings/assistant/test", Policy::RequiresPermission("settings:write")),
    // ── The workspace's name, logo, dark-mode logo and icon (`ADM-2`,
    //    `routes::settings`). The public side of them is `GET /api/branding`
    //    in the Public block above; reading the admin view, saving, removing
    //    a picture and resetting all need `settings:write`. ─────────────────
    ("GET",    "/api/settings/general",      Policy::RequiresPermission("settings:write")),
    ("PUT",    "/api/settings/general",      Policy::RequiresPermission("settings:write")),
    ("DELETE", "/api/settings/general",      Policy::RequiresPermission("settings:write")),
    ("PUT",    "/api/settings/general/images/{kind}", Policy::RequiresPermission("settings:write")),
    ("DELETE", "/api/settings/general/images/{kind}", Policy::RequiresPermission("settings:write")),
    // ── Single sign-on (`ADM-12`, `routes::settings`): issuer, client ID,
    //    client secret, provider name, groups claim, role map, and JIT.
    //    Reading needs `settings:write` (plan D5); saving and testing also
    //    require unrestricted administrator access (`*:*`). ──────────────
    ("GET",    "/api/settings/sso",          Policy::RequiresPermission("settings:write")),
    ("PUT",    "/api/settings/sso",          Policy::RequiresPermission("settings:write")),
    ("POST",   "/api/settings/sso/test",     Policy::RequiresPermission("settings:write")),
    ("GET",    "/api/settings/sso/test/{id}", Policy::RequiresPermission("settings:write")),
    // ── Query limits (`BI-5`, `routes::query_limits`): anyone signed in reads
    //    the limits that apply to them; changing them is `settings:write`. ──
    ("GET",    "/api/settings/limits",        Policy::RequiresAuth),
    // Stop: any login, because the route only ever ends the caller's own run.
    ("POST",   "/api/query/cancel",           Policy::RequiresAuth),
    ("PUT",    "/api/settings/limits",        Policy::RequiresPermission("settings:write")),
];
