"use client"

import * as React from "react"
import { useRouter } from "next/navigation"
import { FormPage } from "@/components/patterns/form-page"
import { SelectField } from "@/components/patterns/select-field"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { useAuth } from "@/features/auth/auth-provider"
import { useServiceAction } from "@/hooks/use-service"
import { notifyError, withNotify } from "@/lib/notify"
import type { Severity } from "@/lib/status"
import { governanceService } from "@/services"
import { SEVERITY_OPTIONS } from "./data-quality-columns"
import { CheckFields, ThresholdForms } from "./quality-check-fields"
import { EMPTY_FORM, KINDS, ruleThreshold, type RuleForm } from "./quality-checks"
import { BlocksPublishField } from "./quality-rule-edit-dialog"
import { TablePicker, useTableCatalog, useTableColumns } from "./table-picker"

/**
 * `/governance/data-quality/rules/new` (`WEB-7` D2): the add-rule form,
 * moved out of the `CreateSheet` side panel onto its own page, with every
 * field it had.
 *
 * `DATA-14 (F7)` is unchanged: a check is picked by default, so the
 * threshold is always one the API can run; the typed form stays for what a
 * picker cannot say. `DATA-14 (AC1)` is unchanged too: the new rule is run
 * once straight away, so a check that already fails opens its incident at
 * once, and the rule stays whatever that run says.
 */
export function QualityRuleCreatePage() {
  const router = useRouter()
  const backHref = "/governance/data-quality"
  const { hasPermission } = useAuth()
  const [name, setName] = React.useState("")
  const [asset, setAsset] = React.useState("")
  const [formDimension, setFormDimension] = React.useState("")
  const [threshold, setThreshold] = React.useState("")
  const [typedThreshold, setTypedThreshold] = React.useState(false)
  const [checkForm, setCheckForm] = React.useState<RuleForm>(EMPTY_FORM)
  const builtThreshold = ruleThreshold(checkForm)
  const finalThreshold = typedThreshold ? threshold.trim() : (builtThreshold ?? "")
  // QA LH-GOV-7-05 finding 3 (GOV-24): the dimension is not something the
  // person has to supply — a picked check carries its own — so it is shown as
  // the field's default, not a starred required input. The typed threshold
  // has no check to take it from, so there it stays empty and the form's
  // canSubmit still asks for one.
  const defaultDimension = typedThreshold ? "" : KINDS[checkForm.kind].dimension
  const finalDimension = formDimension.trim() || defaultDimension
  const [severity, setSeverity] = React.useState<Severity>("medium")
  // BLD-17 P11: off by default, so no new rule starts blocking a pipeline.
  const [blocksPublish, setBlocksPublish] = React.useState(false)
  // WEB-8 D8: the table is picked from the catalog, and its columns come
  // from that table's own schema — so the check's column field is a list
  // too, instead of the free text it had while the table was typed.
  const catalog = useTableCatalog()
  const ruleColumns = useTableColumns(catalog.idOf(asset), asset)

  const create = useServiceAction(
    withNotify(
      {
        success: "Quality rule created",
        error: "Failed to create quality rule",
      },
      (signal, input: Parameters<typeof governanceService.createQualityRule>[0]) =>
        governanceService.createQualityRule(input, signal)
    )
  )

  async function handleCreate() {
    const result = await create.run({
      name: name.trim(),
      asset: asset.trim(),
      dimension: finalDimension,
      threshold: finalThreshold,
      severity,
      // Sent only when on: off is the API's default, and an API before
      // BLD-17 S1 is then sent nothing it does not know.
      ...(blocksPublish ? { blocksPublish: true } : {}),
    })
    if (!result) return
    // QA LH-DATA-14-04 (GOV-10): running a rule by hand needs
    // `governance:write`, the same permission the Run button follows.
    if (hasPermission("governance:write") && result.evaluable !== false) {
      try {
        await governanceService.runQualityRule(result.id)
      } catch (err) {
        notifyError("The rule was added, but its first run failed", err)
      }
    }
    router.push(backHref)
  }

  return (
    <FormPage
      title="Add Quality Rule"
      description="Define a quality check with dimension, threshold, and severity."
      backHref={backHref}
      backLabel="Back to Data Quality"
      submitLabel="Add rule"
      submittingLabel="Creating…"
      canSubmit={Boolean(name.trim() && asset.trim() && finalDimension && finalThreshold)}
      submitting={create.status === "pending"}
      error={create.status === "error" ? create.error.message : null}
      onSubmit={() => void handleCreate()}
      onCancel={() => router.push(backHref)}
    >
      <div className="space-y-1.5">
        <Label htmlFor="qr-name" required>Name</Label>
        <Input id="qr-name" aria-required value={name} onChange={(e) => setName(e.target.value)} />
      </div>
      <TablePicker id="qr-asset" label="Asset" value={asset} onChange={setAsset} catalog={catalog} required />
      {typedThreshold ? (
        <div className="space-y-1.5">
          <Label htmlFor="qr-threshold" required>Threshold</Label>
          {/* UX-1-R10: the star on a custom threshold/dimension must be
              matched by required semantics on the input. */}
          <Input
            id="qr-threshold"
            aria-required
            className="font-mono"
            value={threshold}
            onChange={(e) => setThreshold(e.target.value)}
            placeholder="email not null >= 99%"
          />
          <p className="text-xs text-muted-foreground">
            To be runnable, write it as one of: <ThresholdForms />. Name the asset as
            silver.table, serving.table or bronze.table.
          </p>
        </div>
      ) : (
        <div className="grid gap-3">
          <CheckFields
            form={checkForm}
            onChange={(patch) => setCheckForm((f) => ({ ...f, ...patch }))}
            columns={ruleColumns.state === "ready" ? ruleColumns.columns : null}
            // QA LH-WEB-13-01 (WEB-20) finding 3: a picked Asset keeps the
            // Column field a picker while its columns are read, and says why
            // when they cannot be, instead of silently becoming free text.
            columnsLoading={ruleColumns.state === "loading"}
            columnsNote={ruleColumns.state === "unavailable" ? ruleColumns.note : null}
            idPrefix="qr"
          />
          <p className="text-xs text-muted-foreground">
            {builtThreshold ? (
              <>
                Threshold: <span className="font-mono text-foreground">{builtThreshold}</span>
              </>
            ) : (
              "Fill in the check to see its threshold."
            )}
          </p>
        </div>
      )}
      <Button
        type="button"
        variant="link"
        size="sm"
        className="self-start px-0"
        onClick={() => setTypedThreshold((t) => !t)}
      >
        {typedThreshold ? "Pick a check instead" : "Write the threshold myself"}
      </Button>
      <div className="space-y-1.5">
        <Label htmlFor="qr-dim">Dimension</Label>
        <Input
          id="qr-dim"
          value={finalDimension}
          onChange={(e) => setFormDimension(e.target.value)}
          placeholder="completeness"
        />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="qr-severity">Severity</Label>
        <SelectField
          id="qr-severity"
          className="w-full"
          value={severity}
          options={SEVERITY_OPTIONS}
          onValueChange={(next) => setSeverity(next as Severity)}
        />
      </div>
      <BlocksPublishField id="qr-blocks-publish" checked={blocksPublish} onChange={setBlocksPublish} />
    </FormPage>
  )
}
