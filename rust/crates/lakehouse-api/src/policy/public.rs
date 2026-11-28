//! Compile-time entries for the `public` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const PUBLIC_ENTRIES: [(&str, &str, Policy); 19] = [
    // ── Public: the ONLY nineteen routes in the whole service. (Was "six" —
    // corrected when the seventh was added, since Task A5's
    // `/api/auth/oidc/callback` had already made the old count stale; the
    // eighth is `POST /api/embed/frame`, SEC-12; the ninth is
    // `POST /api/render/data`, BI-1; the tenth and the eleventh are
    // `POST /api/embed/values` (BI-26) and
    // `POST /api/public/dashboard/{token}/unlock` (BI-19 part A); the twelfth
    // and the thirteenth are the public link's and the embed's map boundary
    // route, `PR #246 review BLOCKER 1`; the fourteenth is the readiness
    // probe, REL-2 decision D7; the fifteenth is the password rules, ADM-11
    // D4; the sixteenth and the seventeenth are the workspace's name and
    // pictures, ADM-2 decision 5; the eighteenth and the nineteenth are the
    // print view's map and image routes, BI-36 and BI-42.) ────────────────
    ("GET",  "/health",                          Policy::Public),
    // REL-2 (D7): the readiness probe an installer or an updater waits on.
    // Public because it answers only whether this stack is ready — three
    // words ("ok"/"failed") and this build's version — and grants nothing.
    // It never carries upstream text (AGENTS.md rule 4), so there is
    // nothing in it to authenticate.
    ("GET",  "/health/ready",                    Policy::Public),
    ("POST", "/api/embed/data",                   Policy::Public),
    // BI-1 (D3): the PDF's print view has no session; its data route is
    // authenticated by the signed render token in the body, and reads as the
    // person the token names (never as the embed viewer role).
    ("POST", "/api/render/data",                  Policy::Public),
    // BI-42 (plan D6b): one image card's picture for the print view, fetched by
    // the API because the PDF renderer may open only the console. Public
    // because the render token is the credential; only an address saved on an
    // image card of the token's board, on a listed site, is ever fetched.
    ("GET",  "/api/render/image",                 Policy::Public),
    // BI-36: an uploaded map's boundary for the print view, behind the same
    // render token; a map no chart on the token's board draws on is a 404.
    ("POST", "/api/render/maps/{id}/geojson",     Policy::Public),
    // SEC-12: the console's `proxy.ts` asks which sites may frame an embed
    // page, with the token the page was opened with. Public because the
    // token is the credential; it answers only an origin list, and the same
    // empty list for a token that is invalid.
    ("POST", "/api/embed/frame",                  Policy::Public),
    // BI-26 (D5): the values of an editable filter's dropdown. Public because the
    // signed token is the credential; it answers only for a column that is
    // editable for that token, as the fixed viewer role, with the token's
    // locked values applied.
    ("POST", "/api/embed/values",                 Policy::Public),
    ("GET",  "/api/public/dashboard/{token}",     Policy::Public),
    // BI-19 part A (D4): trade a public link's password for a ticket. Public
    // because the visitor has no account; the token and the password are the
    // credentials, five wrong tries lock the link for 15 minutes, and a locked
    // link, a wrong password and a made-up token all fail alike.
    ("POST", "/api/public/dashboard/{token}/unlock", Policy::Public),
    // PR #246 review BLOCKER 1: the boundary file of a map a chart on the
    // board draws on. Public because the token is the credential, exactly as
    // for the board's data above: a token that is not a board, and a map no
    // chart on that board uses, are both a 404.
    ("GET",  "/api/public/dashboard/{token}/maps/{id}/geojson", Policy::Public),
    ("POST", "/api/embed/maps/{id}/geojson",      Policy::Public),
    ("POST", "/api/auth/login",                   Policy::Public),
    ("GET",  "/api/auth/password-rules",          Policy::Public),
    // Unauthenticated by necessity — the sign-in page shows the workspace's
    // name and logo before any session exists. It exposes the name and each
    // picture's type and version only (`routes::settings::get_branding`),
    // never who saved them or when, and no other settings row.
    ("GET",  "/api/branding",                     Policy::Public),
    // Unauthenticated by necessity — the same page loads the pictures the
    // answer above points to. It serves one stored picture of a fixed kind
    // (`logo`, `logo-dark` or `icon`): a kind outside that list is a 400 and
    // a kind inside it that was never set is a 404 (`routes::settings`).
    // The picture is an inert file: `nosniff`, a sandboxing CSP and
    // `inline`. Nothing else is reachable through it.
    ("GET",  "/api/branding/images/{kind}",       Policy::Public),
    // Redirect-only, grants nothing — it only ever
    // 302s to a fixed, config-sourced IdP URL and sets a single-use flow
    // cookie. Mirrors `/api/auth/login`'s existing `Policy::Public`.
    ("GET",  "/api/auth/oidc/start",              Policy::Public),
    // Unauthenticated by necessity — the caller has no
    // session at this point in the login flow. Every verification gap
    // (missing/expired flow cookie, `state` mismatch, failed token
    // exchange, failed id-token verification) fails closed to 401 inside
    // the handler itself; this route grants nothing on its own, same as
    // `/api/auth/oidc/start` above.
    ("GET",  "/api/auth/oidc/callback",           Policy::Public),
    // Unauthenticated by necessity — the login page
    // calls this before any session exists to decide whether to render an
    // SSO button. It exposes only a boolean and an operator-chosen label
    // (`OIDC_PROVIDER_NAME`), never a secret or the issuer/client id
    // `AuthState::oidc`/`Config` also carry — see `auth::providers`'s own
    // doc comment.
    ("GET",  "/api/auth/providers",               Policy::Public),
];
