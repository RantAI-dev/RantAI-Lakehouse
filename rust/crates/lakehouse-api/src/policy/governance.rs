//! Compile-time entries for the `governance` block of `super::POLICY_TABLE`.
//! Joined in original order by `super::joined`.

use super::Policy;

#[rustfmt::skip]
pub(crate) const GOVERNANCE_ENTRIES: [(&str, &str, Policy); 35] = [
    // ── Governance: seeded `policy:*` / `lineage:read`. `{kind}` (quality,
    //    classification, audit, residency) has the same fan-out problem as
    //    ops — auth only for that one. ────────────────────────────────────
    ("GET",  "/api/governance/lineage",   Policy::RequiresPermission("lineage:read")),
    // GOV-1 part B: the audit trail's search, one event and export. Each is its
    // own route with `audit:read` and nothing else, so `governance:read`,
    // which every role holds, opens none of them (feature page Decision 9).
    // The actor list beside them is a read of the trail too — the audit
    // page's person filter offers it — so it needs `audit:read` and no
    // `identity:read` (`GOV-1` acceptance follow-up, D2).
    ("GET",  "/api/governance/audit/events", Policy::RequiresPermission("audit:read")),
    ("GET",  "/api/governance/audit/events/{id}", Policy::RequiresPermission("audit:read")),
    ("GET",  "/api/governance/audit/export.csv", Policy::RequiresPermission("audit:read")),
    ("GET",  "/api/governance/audit/actors", Policy::RequiresPermission("audit:read")),
    // DATA-13: column-level lineage reads the same records' lineage, so the
    // same permission; charts and dashboards in the answer are listed only
    // to `dashboard:read` inside the handler.
    ("GET",  "/api/governance/lineage/columns", Policy::RequiresPermission("lineage:read")),
    // BI-14 (D5, owner decision Q6): the charts that read a table, and (D1)
    // where one chart comes from. Both read the lineage graph, so they need
    // `lineage:read`, not `dashboard:read`: a dashboard viewer sees no lineage.
    ("GET",  "/api/governance/lineage/used-by", Policy::RequiresPermission("lineage:read")),
    ("GET",  "/api/dashboard/charts/{id}/lineage", Policy::RequiresPermission("lineage:read")),
    // WS3 item 17: surfaces per-connector ingest history, the same
    // audience as the base `/api/connectors` routes above.
    ("GET",  "/api/governance/ingest-runs", Policy::RequiresPermission("connector:manage")),
    // WEB-8 S2 T8 (D8): the row filter grammar (functions and operators) the
    // console offers as a help line. `policy:read`, the same grant that lists
    // the policies it authors: it describes authoring, not any stored data.
    ("GET",  "/api/governance/row-filter-grammar", Policy::RequiresPermission("policy:read")),
    ("GET",  "/api/governance/policies",  Policy::RequiresPermission("policy:read")),
    ("POST", "/api/governance/policies",  Policy::RequiresPermission("policy:write")),
    // WS7 item A5: only someone who could actually save the policy may
    // preview its effect.
    ("POST", "/api/governance/policies/preview", Policy::RequiresPermission("policy:write")),
    // Enforcing, stopping or removing a policy is as much authoring it as
    // creating it is.
    ("PUT", "/api/governance/policies/{id}/status", Policy::RequiresPermission("policy:write")),
    ("DELETE", "/api/governance/policies/{id}", Policy::RequiresPermission("policy:write")),
    // WS5 item E1 (Y6): per-table freshness SLA. `governance:write` is the
    // existing grant `0030_table_maintenance_policy.sql` already gives the
    // `Governance Admin` role (not re-granted here) — same permission the
    // Iceberg maintenance write above uses.
    ("GET",  "/api/governance/sla",       Policy::RequiresPermission("policy:read")),
    ("PUT",  "/api/governance/sla",       Policy::RequiresPermission("governance:write")),
    // Taking a target or a classification back is the same decision as
    // setting one.
    ("DELETE", "/api/governance/sla/{table}", Policy::RequiresPermission("governance:write")),
    ("DELETE", "/api/governance/classification/{id}", Policy::RequiresPermission("governance:write")),
    // DATA-12 part 2: governed tag keys. Reading the list is `catalog:read`
    // because an editor with `catalog:write` needs it to render the value
    // pickers and a definition is not sensitive; defining, changing and
    // removing a key is a governance act, like a mark (decision 1).
    ("GET",  "/api/governance/tag-keys",        Policy::RequiresPermission("catalog:read")),
    ("POST", "/api/governance/tag-keys",        Policy::RequiresPermission("governance:write")),
    ("PUT",  "/api/governance/tag-keys/{key}",  Policy::RequiresPermission("governance:write")),
    ("DELETE", "/api/governance/tag-keys/{key}", Policy::RequiresPermission("governance:write")),
    // DATA-14 (F2): quality incidents. Listing them is open to any login
    // like the rule list; resolving one is a governance decision, like
    // editing or deleting a rule.
    ("GET",  "/api/governance/quality/incidents", Policy::RequiresAuth),
    ("POST", "/api/governance/quality/incidents/{id}/resolve", Policy::RequiresPermission("governance:write")),
    // DATA-14 (F3): per-table schedules. Reading is open to any login like
    // the rule list; setting one changes when real checks (and their
    // incidents and alerts) run, so it is a governance decision.
    ("GET",  "/api/governance/quality/schedules", Policy::RequiresAuth),
    ("PUT",  "/api/governance/quality/schedules/{asset}", Policy::RequiresPermission("governance:write")),
    // WEB-3 S3a-D3: resetting a schedule is the same governance write as
    // setting one.
    ("DELETE", "/api/governance/quality/schedules/{asset}", Policy::RequiresPermission("governance:write")),
    // DATA-14 (F5): a table's learned-or-learning state; open to any login
    // like the quality list it is shown beside.
    ("GET",  "/api/governance/quality/learning/{asset}", Policy::RequiresAuth),
    // DATA-14 (F7): a rule's run history; the rule list it belongs to is open to
    // any login, and the history shows what that list shows (a verdict).
    ("GET",  "/api/governance/quality/{id}/runs", Policy::RequiresAuth),
    // Running a rule by hand is a governance action like editing one
    // (GOV-10, decision DEC-17; QA LH-DATA-14-04 showed a viewer running a
    // rule at 200). It took `query:read` before. The scheduled and on-load
    // checks call `quality::evaluate` without this route, so they are not
    // affected.
    ("POST", "/api/governance/quality/{id}/run", Policy::RequiresPermission("governance:write")),
    // Rewriting or removing a rule is a governance decision, like setting an SLA.
    ("PUT", "/api/governance/quality/{id}", Policy::RequiresPermission("governance:write")),
    ("DELETE", "/api/governance/quality/{id}", Policy::RequiresPermission("governance:write")),
    // SEC-23 (F1), ADM-13 (D5): reading rules, audit logs and maintenance
    // requires `governance:read`; adding a rule (quality, classification,
    // residency) takes `governance:write` — the grant that rewriting or
    // removing the same rule already takes above.
    ("GET",  "/api/governance/{kind}",    Policy::RequiresPermission("governance:read")),
    ("POST", "/api/governance/{kind}",    Policy::RequiresPermission("governance:write")),
];
