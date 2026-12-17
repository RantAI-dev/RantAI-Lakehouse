import { readdirSync, readFileSync } from "node:fs"
import { join } from "node:path"
import { describe, expect, it } from "bun:test"
import { SAAS_VENDOR_CURSORS, SERVICENOW_TABLE_RULE, saasTableNameProblem } from "./saas-tables"

const root = join(import.meta.dir, "../../..")
const vendorsDir = join(root, "dagster/dispar_orchestrate/saas/vendors")
const read = (path: string) => readFileSync(path, "utf8")

describe("saas table rules (SRC-64, SRC-65)", () => {
  it("lists exactly the vendors whose module filters every object by one column", () => {
    const declared = Object.fromEntries(
      readdirSync(vendorsDir)
        .filter((file) => file.endsWith(".py"))
        .flatMap((file) => {
          const found = /^CURSOR_FIELD = "([^"]+)"$/m.exec(read(join(vendorsDir, file)))
          return found ? [[file.slice(0, -3), found[1]!]] : []
        })
    )
    expect(SAAS_VENDOR_CURSORS).toEqual(declared)
  })

  it("holds a ServiceNow table name to the loader's pattern and says the API's sentence", () => {
    expect(read(join(vendorsDir, "servicenow.py"))).toContain('_TABLE_NAME = re.compile(r"^[a-z][a-z0-9_]{0,79}$")')
    // The Rust constant is one sentence split over two lines with a `\` continuation.
    const rust = read(join(root, "rust/crates/lakehouse-store/src/ingest_spec.rs")).replace(/\\\n\s*/g, "")
    expect(rust).toContain(`pub const SERVICENOW_TABLE_RULE: &str = "${SERVICENOW_TABLE_RULE}";`)
    for (const good of ["incident", "u_asset_2", "a".repeat(80)]) {
      expect(saasTableNameProblem("servicenow", good)).toBeNull()
    }
    for (const bad of ["incident; drop", "../sys_user", "Incident", "a".repeat(81)]) {
      expect(saasTableNameProblem("servicenow", bad)).toBe(SERVICENOW_TABLE_RULE)
    }
    expect(saasTableNameProblem("zendesk", "Ticket Fields")).toBeNull()
  })
})
