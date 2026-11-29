//! Compile-time entries for the `auth` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const AUTH_ENTRIES: [(&str, &str, Policy); 5] = [
    // ── Auth domain (this task) ──────────────────────────────────────────
    ("POST", "/api/auth/logout",                  Policy::RequiresAuth),
    ("GET",  "/api/auth/me",                      Policy::RequiresAuth),
    ("POST", "/api/auth/change-password",         Policy::RequiresAuth),
    // Route-level `Policy::RequiresAuth` is coarse —
    // every authenticated caller may list their own sessions. The
    // `identity:sessions:manage` split (own vs. every live session in
    // the deployment) lives in `routes::auth::sessions` itself: it lists
    // only the caller's own sessions unless the caller holds
    // `identity:sessions:manage`; see `routes::auth::SessionsDecision`.
    ("GET",  "/api/auth/sessions",                Policy::RequiresAuth),
    // Revoke a single live session by id. Same floor
    // as the list route — every authenticated caller may hit this, and
    // the admin-vs-own split (`identity:sessions:manage` holders revoke
    // any session; everyone else revokes only their own) lives inside
    // `routes::auth::revoke_session`, mirroring `SessionsDecision` on
    // the list side. The 404 body for "this session id belongs to
    // someone else" and "this session id does not exist" is identical —
    // see the route's doc comment for why the route is not an
    // enumeration oracle.
    ("DELETE", "/api/auth/sessions/{id}",          Policy::RequiresAuth),
];
