/**
 * What the console knows about a business app's tables that its form must hold to
 * (`SRC-64`, `SRC-65`). Both are copies of rules owned elsewhere;
 * `saas-tables.test.ts` compares each with its owner.
 */

/**
 * The shape of a `ServiceNow` table name: `_TABLE_NAME` in the loader
 * (`dagster/dispar_orchestrate/saas/vendors/servicenow.py`). The API refuses any
 * other name at save with 422, so the form says so first. Whether the table
 * exists is not checked.
 */
const SERVICENOW_TABLE_NAME = /^[a-z][a-z0-9_]{0,79}$/

/** The same sentence as the API's (`SERVICENOW_TABLE_RULE` in `ingest_spec.rs`). */
export const SERVICENOW_TABLE_RULE =
  "A ServiceNow table name starts with a lowercase letter and holds only lowercase letters, digits and '_', at most 80 characters."

/** Why `name` cannot be a table of this vendor, or `null`. */
export function saasTableNameProblem(vendor: string, name: string): string | null {
  return vendor === "servicenow" && !SERVICENOW_TABLE_NAME.test(name) ? SERVICENOW_TABLE_RULE : null
}

/**
 * The vendors that filter every object by one column (`CURSOR_FIELD` in
 * `dagster/dispar_orchestrate/saas/vendors/<vendor>.py`). The loader refuses an
 * incremental load by any other column (`adapters/saas.py`, `build_source`), so
 * the form sets it and does not let it be typed (QA `SN-F4`). `HubSpot`,
 * `Zendesk` and `GA4` name the column per object, which the console is not told.
 */
export const SAAS_VENDOR_CURSORS: Readonly<Record<string, string>> = {
  confluence: "modified_at",
  dynamics365: "modifiedon",
  netsuite: "modified_at",
  salesforce: "SystemModstamp",
  servicenow: "sys_updated_on",
  sharepoint: "modified_at",
}
