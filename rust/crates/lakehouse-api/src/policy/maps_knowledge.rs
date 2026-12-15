//! Compile-time entries for the `maps_knowledge` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const MAPS_KNOWLEDGE_ENTRIES: [(&str, &str, Policy); 9] = [
    // ── Uploaded maps (`BI-16` part C2b, plan D5): a map is visible to
    //    everyone who can make charts, so reading is `RequiresAuth`; only
    //    `settings:write` uploads, renames or deletes one. ──────────────────
    ("GET",  "/api/maps",                    Policy::RequiresAuth),
    ("POST", "/api/maps",                    Policy::RequiresPermission("settings:write")),
    ("GET",  "/api/maps/{id}/geojson",       Policy::RequiresAuth),
    ("PATCH", "/api/maps/{id}",              Policy::RequiresPermission("settings:write")),
    ("DELETE", "/api/maps/{id}",             Policy::RequiresPermission("settings:write")),

    // ── Knowledge: no seeded resource — auth only. ───────────────────────
    ("GET",  "/api/knowledge/sources",       Policy::RequiresAuth),
    ("POST", "/api/knowledge/sources",       Policy::RequiresAuth),
    ("GET",  "/api/knowledge/vector-jobs",   Policy::RequiresAuth),
    ("POST", "/api/knowledge/vector-jobs",   Policy::RequiresAuth),
];
