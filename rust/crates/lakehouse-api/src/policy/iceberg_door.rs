//! Compile-time entries for the `iceberg_door` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const ICEBERG_DOOR_ENTRIES: [(&str, &str, Policy); 16] = [
    // ── The door for outside readers (DATA-5, ADR 0016) ──────────────────
    // The API serves the read side of the Iceberg REST catalog under
    // `/api/iceberg/v1`, for a service identity holding `iceberg:read`
    // (D1). The scope is a plain `resource:action` token, parsed exactly
    // like a role's permissions (`lakehouse_auth::service_token`), so no
    // new permission mechanism was needed.
    //
    // The exact `(method, path)` entries below name the method each
    // route SERVES (the plan's route table, D2). The `*` entries beside
    // them classify the SAME path for every other method, which is what
    // lets a write be refused by the door itself — with the Iceberg error
    // shape, 403 — instead of by this table's deny-by-default 500. The
    // door answers a refused method in the Iceberg shape on purpose: a
    // 405 is not a shape the Iceberg clients this door exists for read.
    //
    // `*` is the ONLY wildcard in this table, and it names only the door's
    // own paths. Every other route must name its method exactly, because
    // an unclassified `(method, path)` pair is a hard 500
    // (`route_policy_unclassified`) and that deny-by-default is the point
    // of this file — see [`policy_for`].
    ("GET",  "/api/iceberg/v1/config",                                            Policy::RequiresPermission("iceberg:read")),
    ("GET",  "/api/iceberg/v1/{prefix}/namespaces",                               Policy::RequiresPermission("iceberg:read")),
    ("GET",  "/api/iceberg/v1/{prefix}/namespaces/{namespace}",                    Policy::RequiresPermission("iceberg:read")),
    ("HEAD", "/api/iceberg/v1/{prefix}/namespaces/{namespace}",                    Policy::RequiresPermission("iceberg:read")),
    ("GET",  "/api/iceberg/v1/{prefix}/namespaces/{namespace}/tables",             Policy::RequiresPermission("iceberg:read")),
    ("GET",  "/api/iceberg/v1/{prefix}/namespaces/{namespace}/tables/{table}",     Policy::RequiresPermission("iceberg:read")),
    ("HEAD", "/api/iceberg/v1/{prefix}/namespaces/{namespace}/tables/{table}",     Policy::RequiresPermission("iceberg:read")),
    ("GET",  "/api/iceberg/v1/{prefix}/namespaces/{namespace}/tables/{table}/credentials", Policy::RequiresPermission("iceberg:read")),
    // The catch-all: every other method or path under `/api/iceberg` is
    // refused by the door with the Iceberg error shape (D2), so a write
    // never reaches Lakekeeper.
    ("GET",  "/api/iceberg/{*rest}",                                              Policy::RequiresPermission("iceberg:read")),
    ("*",    "/api/iceberg/v1/config",                                            Policy::RequiresPermission("iceberg:read")),
    ("*",    "/api/iceberg/v1/{prefix}/namespaces",                               Policy::RequiresPermission("iceberg:read")),
    ("*",    "/api/iceberg/v1/{prefix}/namespaces/{namespace}",                    Policy::RequiresPermission("iceberg:read")),
    ("*",    "/api/iceberg/v1/{prefix}/namespaces/{namespace}/tables",             Policy::RequiresPermission("iceberg:read")),
    ("*",    "/api/iceberg/v1/{prefix}/namespaces/{namespace}/tables/{table}",     Policy::RequiresPermission("iceberg:read")),
    ("*",    "/api/iceberg/v1/{prefix}/namespaces/{namespace}/tables/{table}/credentials", Policy::RequiresPermission("iceberg:read")),
    ("*",    "/api/iceberg/{*rest}",                                              Policy::RequiresPermission("iceberg:read")),
];
