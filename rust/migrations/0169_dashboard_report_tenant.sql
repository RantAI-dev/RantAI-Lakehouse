-- A dashboard report belongs to a tenant (`SEC-96`, QA `LH-ADM-18-04`).
--
-- WHY: `dashboard_report` (0145) had no tenant column, so every tenant of a
-- deployment read, edited and deleted every other tenant's reports — their
-- titles, their blocks and the charts those blocks name. A report is a
-- written page of one organisation's data questions, not a title to be
-- shared, and `GET/PUT/DELETE /api/dashboard/reports/{id}` by id reached a
-- report of another tenant in both directions (A→B and B→A).
--
-- The column is NULLABLE, and there is no backfill: a report written before
-- this migration belongs to no tenant, because nobody recorded which tenant
-- made it. Attributing those rows to a tenant would be a guess that decides
-- who may read a page of somebody's analysis, which is worse than the gap it
-- closes. The read rule settles them instead
-- (`lakehouse_store::dashboard_reports::ReportScope`): a report that records
-- no tenant is read by every tenant that may read its folder, the reach it
-- had before this column existed — never hidden from the tenant that made it.
-- Every report a request writes from now on records its tenant. This is NOT
-- the rule `0099_saved_query_tenant` uses for saved queries (the catalog's
-- tenant only): `PR #838 review 1 SHOULD-FIX 3` corrected this header to say
-- what the code does.
--
-- `ON DELETE SET NULL`, the same treatment the other tenant-scoped columns
-- get (`saved_query.tenant_id`, `dashboard_public_link.tenant_id`,
-- `file_upload.tenant_id`): a tenant that goes must not take the reports
-- with it, and the rows it leaves fall back to the no-tenant rule above.
ALTER TABLE dashboard_report
    ADD COLUMN IF NOT EXISTS tenant_id UUID REFERENCES tenant(id) ON DELETE SET NULL;

-- Every live read is "one tenant's live reports, newest first", so the
-- tenant comes first and the sort order follows it.
CREATE INDEX IF NOT EXISTS dashboard_report_tenant_live_idx
    ON dashboard_report (tenant_id, updated_at DESC) WHERE deleted_at IS NULL;
