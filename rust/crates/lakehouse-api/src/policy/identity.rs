//! Compile-time entries for the `identity` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const IDENTITY_ENTRIES: [(&str, &str, Policy); 21] = [
    // ── Identity (Phase 2 directory): permission-gated (D1 fix). Reads
    //    require `identity:read`, mutations (create user/role/tenant/
    //    service-identity — the last of which can mint a `*:*` role and
    //    attach it to a caller) require `identity:write`. Only Platform
    //    Admin's `*:*` grants either today; see the module doc comment. ───
    ("GET",  "/api/identity/users",                  Policy::RequiresPermission("identity:read")),
    ("POST", "/api/identity/users",                  Policy::RequiresPermission("identity:write")),
    ("PATCH", "/api/identity/users/{id}",         Policy::RequiresPermission("identity:write")),
    ("PUT",  "/api/identity/users/{id}/tenants/{tenant_id}", Policy::RequiresPermission("identity:write")),
    // ADM-4 D2: the counterpart of the PUT above — taking a user out of
    // a tenant. Same permission, because it is the same act of
    // administration on the same table; the "who may" rule (an
    // unrestricted caller, or a member of that tenant) lives in the
    // handler, exactly as the add's does.
    ("DELETE", "/api/identity/users/{id}/tenants/{tenant_id}", Policy::RequiresPermission("identity:write")),
    // ADM-4 D1: replacing a user's role set. Same permission as every
    // other identity write: the route's own guard (only an unrestricted
    // caller may change an unrestricted user, or grant a role that holds
    // `*:*`) is in the handler, next to the escalation rules it shares
    // with the reset route.
    ("PUT",  "/api/identity/users/{id}/roles",      Policy::RequiresPermission("identity:write")),
    // ADM-4 D3: switching a user off and back on again. Same permission
    // as every other identity write — the handler adds the escalation
    // rule on top (D5): only an unrestricted caller may switch an
    // unrestricted user off or on.
    ("POST", "/api/identity/users/{id}/deactivate", Policy::RequiresPermission("identity:write")),
    ("POST", "/api/identity/users/{id}/reactivate", Policy::RequiresPermission("identity:write")),
    // ADM-3 D2: an admin password reset is a credential write, so it
    // reuses `identity:write` exactly the way every other write-side
    // identity route does (AGENTS.md rule 4: no new permission token
    // minted for a route that already has a well-grounded one). The
    // handler adds the escalation rule on top (D3): only an unrestricted
    // `"*:*"` caller may reset a user who holds `"*:*"`.
    ("POST", "/api/identity/users/{id}/reset-password", Policy::RequiresPermission("identity:write")),
    ("GET",  "/api/identity/permissions",            Policy::RequiresPermission("identity:read")),
    ("GET",  "/api/identity/roles",                  Policy::RequiresPermission("identity:read")),
    ("POST", "/api/identity/roles",                  Policy::RequiresPermission("identity:write")),
    // WEB-3 S3a-D2: editing or removing a role is exactly the privilege
    // bundle write `POST` above is, so it takes `identity:write`, not a new
    // token (AGENTS.md rule 4).
    ("PUT",  "/api/identity/roles/{id}",             Policy::RequiresPermission("identity:write")),
    ("DELETE", "/api/identity/roles/{id}",           Policy::RequiresPermission("identity:write")),
    // GOV-7 D7: a role's read access per schema and table. Reading it is the
    // role form's own read (`identity:read`); changing it takes access away
    // from everybody who holds the role, so it is the same privilege bundle
    // write as `PUT` above — no new permission token (rule 4).
    ("GET",  "/api/identity/roles/{id}/table-access", Policy::RequiresPermission("identity:read")),
    ("PUT",  "/api/identity/roles/{id}/table-access", Policy::RequiresPermission("identity:write")),
    ("GET",  "/api/identity/tenants",                Policy::RequiresPermission("identity:read")),
    ("POST", "/api/identity/tenants",                Policy::RequiresPermission("identity:write")),
    ("GET",  "/api/identity/service-identities",     Policy::RequiresPermission("identity:read")),
    ("POST", "/api/identity/service-identities",     Policy::RequiresPermission("identity:write")),
    // Rotation is a write-side
    // identity-domain operation — reuses `identity:write` exactly the same
    // way every other service-identity write does above, per AGENTS.md rule
    // 4 (no new permission token minted for a route that already has a
    // well-grounded one).
    ("POST", "/api/identity/service-identities/{id}/rotate", Policy::RequiresPermission("identity:write")),
];
