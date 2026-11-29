//! Compile-time entries for the `query` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const QUERY_ENTRIES: [(&str, &str, Policy); 24] = [
    // ── Query: seeded Analyst permission `query:read`. ───────────────────
    ("POST", "/api/query/run",            Policy::RequiresPermission("query:read")),
    ("POST", "/api/query/estimate",       Policy::RequiresPermission("query:read")),
    ("GET",  "/api/query/saved",          Policy::RequiresPermission("query:read")),
    ("POST", "/api/query/saved",          Policy::RequiresPermission("query:read")),
    ("GET",  "/api/query/history",        Policy::RequiresPermission("query:read")),
    ("GET",  "/api/query/run/{id}/download", Policy::RequiresPermission("query:read")),
    ("GET",  "/api/query/scheduling",     Policy::RequiresPermission("query:read")),

    // ── Query: the saved-query surface (`QS-3`). ─────────────────────────
    //
    // The gate is `query:read` for every route: the level the caller
    // holds on the item (view, edit or manage) is the handler's business,
    // because it is decided by the one resolver in the store and not by
    // the permission set. A route that changes something needs `edit`,
    // a route that deletes, restores or manages needs `manage`; an item
    // the caller may not see is a 404, never a 403.
    ("GET",    "/api/query/saved/{id}",                    Policy::RequiresPermission("query:read")),
    ("PATCH",  "/api/query/saved/{id}",                    Policy::RequiresPermission("query:read")),
    ("DELETE", "/api/query/saved/{id}",                    Policy::RequiresPermission("query:read")),
    ("POST",   "/api/query/saved/{id}/duplicate",          Policy::RequiresPermission("query:read")),
    ("POST",   "/api/query/saved/{id}/restore",            Policy::RequiresPermission("query:read")),
    ("GET",    "/api/query/saved-trash",                   Policy::RequiresPermission("query:read")),
    ("GET",    "/api/query/saved/{id}/versions",           Policy::RequiresPermission("query:read")),
    ("POST",   "/api/query/saved/{id}/versions/{version}/revert",
                                                            Policy::RequiresPermission("query:read")),
    ("GET",    "/api/query/folders",                       Policy::RequiresPermission("query:read")),
    ("POST",   "/api/query/folders",                       Policy::RequiresPermission("query:read")),
    ("PATCH",  "/api/query/folders/{id}",                  Policy::RequiresPermission("query:read")),
    ("DELETE", "/api/query/folders/{id}",                  Policy::RequiresPermission("query:read")),

    // ── Query: the sharing surface (`QS-3`). ───────────────────────────
    //
    // The gate is `query:read` for every route, as it is for the rest
    // of the saved-query surface: the level the caller holds on the item
    // (view, edit or manage) is the handler's business, because it is
    // decided by the one resolver in the store and not by the permission
    // set. The two reads are not the same (`#416`): a query's list is
    // read at manage, because managing a query includes sharing it,
    // while a folder's list is read from edit up, because a person who
    // may save or move a query into a folder is told who that folder is
    // shared with before they do. Writing either list needs manage, and
    // a grantee that is not of the caller's organisation is refused
    // before anything is written.
    ("GET",    "/api/query/saved/{id}/access",             Policy::RequiresPermission("query:read")),
    ("PUT",    "/api/query/saved/{id}/access",             Policy::RequiresPermission("query:read")),
    ("GET",    "/api/query/folders/{id}/access",           Policy::RequiresPermission("query:read")),
    ("PUT",    "/api/query/folders/{id}/access",           Policy::RequiresPermission("query:read")),
    ("GET",    "/api/query/grantees",                      Policy::RequiresPermission("query:read")),
];
