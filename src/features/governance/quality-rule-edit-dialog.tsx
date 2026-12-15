"use client"

import * as React from "react"
import { SelectField } from "@/components/patterns/select-field"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { useServiceAction } from "@/hooks/use-service"
import { notifySuccess } from "@/lib/notify"
import { SEVERITY_LABEL, type Severity } from "@/lib/status"
import { governanceService } from "@/services"
import type { QualityRule, UpdateQualityRuleInput } from "@/services/contracts/governance"
import { ThresholdForms } from "./quality-check-fields"
import { TablePicker, useTableCatalog } from "./table-picker"

/** What the dialog needs of a rule — a list row and an asset's check both have it. */
export type EditableRule = {
  id: string
  name: string
  asset: string
  threshold: string
  severity: string
  /**
   * BLD-17 P11: whether the rule stops a pipeline from publishing its
   * table. `undefined` when the caller does not know it (an asset's check,
   * or an API before BLD-17 S1): the switch is then not shown and nothing
   * is sent, so a save keeps what is stored instead of turning it off.
   */
  blocksPublish?: boolean
}

const isSeverity = (s: string): s is Severity => s in SEVERITY_LABEL

/**
 * The rewrite the form describes, or `null` while it leaves the table or
 * the threshold empty, or changes nothing. BLD-17: `blocksPublish` is sent
 * only when the form changed it, so a rule whose value the caller does not
 * know keeps the stored one (the API keeps it when it is absent).
 */
export function ruleRewrite(
  rule: EditableRule,
  form: { asset: string; threshold: string; severity: Severity; blocksPublish?: boolean }
): UpdateQualityRuleInput | null {
  const [asset, threshold] = [form.asset.trim(), form.threshold.trim()]
  if (!asset || !threshold) return null
  const blocksChanged =
    rule.blocksPublish !== undefined && form.blocksPublish !== undefined && form.blocksPublish !== rule.blocksPublish
  if (asset === rule.asset && threshold === rule.threshold && form.severity === rule.severity && !blocksChanged) {
    return null
  }
  return blocksChanged
    ? { asset, threshold, severity: form.severity, blocksPublish: form.blocksPublish }
    : { asset, threshold, severity: form.severity }
}

/**
 * BLD-17 P11, P12: the switch that makes a rule stop pipelines from
 * publishing its table, with what it does. The API refuses it on a Bronze
 * table or a threshold the evaluator cannot read, and the form shows that
 * refusal as its error.
 */
export function BlocksPublishField({
  id,
  checked,
  onChange,
}: {
  id: string
  checked: boolean
  onChange: (on: boolean) => void
}) {
  const label = "Stop pipelines from publishing this table when this check fails"
  return (
    <div className="flex items-center justify-between gap-3 rounded-lg border border-border px-3 py-2">
      <div>
        <Label htmlFor={id}>{label}</Label>
        <p className="text-xs text-muted-foreground">
          A pipeline run that writes this table checks the rule on the new rows first; when it fails, the table
          keeps its last version. A warning does not stop it.
        </p>
      </div>
      <Switch id={id} checked={checked} onCheckedChange={onChange} aria-label={label} />
    </div>
  )
}

/**
 * Rewrites an authored quality rule in place — the table it checks, its
 * threshold, its severity — which is how a rule the evaluator cannot read
 * becomes one it can. The name stays: it is what the rule is known by.
 */
export function EditRuleDialog({
  rule,
  onClose,
  onSaved,
}: {
  rule: EditableRule
  onClose: () => void
  /** The rule as it now reads, with whether it can be run. */
  onSaved: (rule: QualityRule) => void
}) {
  const [asset, setAsset] = React.useState(rule.asset)
  const [threshold, setThreshold] = React.useState(rule.threshold)
  const [severity, setSeverity] = React.useState<Severity>(
    isSeverity(rule.severity) ? rule.severity : "medium"
  )
  const [blocksPublish, setBlocksPublish] = React.useState(rule.blocksPublish ?? false)
  // WEB-8 D8: the table is picked from the catalog, with the rule's own
  // table shown even if the catalog no longer lists it.
  const catalog = useTableCatalog()
  const save = useServiceAction((signal, input: UpdateQualityRuleInput) =>
    governanceService.updateQualityRule(rule.id, input, signal)
  )
  const rewrite = ruleRewrite(rule, { asset, threshold, severity, blocksPublish })
  // DATA-14 (F2): the results stay in the rule's history, but they describe
  // what it checked before, so a different check shows none yet.
  const clearsResults =
    asset.trim() !== rule.asset || threshold.trim() !== rule.threshold

  async function submit() {
    if (!rewrite) return
    const saved = await save.run(rewrite)
    if (saved === null) return
    notifySuccess(
      saved.evaluable === false
        ? "Rule saved — it still can't be run as written"
        : "Rule saved"
    )
    onSaved(saved)
  }

  return (
    <Dialog open onOpenChange={(next) => (next ? undefined : onClose())}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>Edit quality rule</DialogTitle>
          <DialogDescription>
            What <span className="font-mono">{rule.name}</span> checks, and how much a failure
            matters.
          </DialogDescription>
        </DialogHeader>
        <div className="grid gap-3">
          {/* UX-4: table and threshold are required while severity is not,
              so the stars stay; three inputs are too few for a legend. */}
          <TablePicker
            id="edit-rule-asset"
            label="Table"
            value={asset}
            onChange={setAsset}
            catalog={catalog}
            required
          />
          <div className="grid gap-1.5">
            <Label htmlFor="edit-rule-threshold" required>Threshold</Label>
            <Input
              id="edit-rule-threshold"
              aria-required
              className="font-mono"
              value={threshold}
              onChange={(e) => setThreshold(e.target.value)}
              placeholder="email not null >= 95%"
            />
            <p className="text-xs text-muted-foreground">
              To be runnable, write it as one of: <ThresholdForms />. Name the table as
              silver.table, serving.table or bronze.table.
            </p>
          </div>
          <div className="grid gap-1.5">
            <Label htmlFor="edit-rule-severity">Severity</Label>
            <SelectField
              id="edit-rule-severity"
              className="w-full"
              value={severity}
              options={(Object.keys(SEVERITY_LABEL) as Severity[]).map((s) => ({
                value: s,
                label: SEVERITY_LABEL[s],
              }))}
              onValueChange={(next) => setSeverity(next as Severity)}
            />
          </div>
          {rule.blocksPublish !== undefined ? (
            <BlocksPublishField id="edit-rule-blocks-publish" checked={blocksPublish} onChange={setBlocksPublish} />
          ) : null}
          {clearsResults ? (
            <p className="text-xs text-muted-foreground">
              The results recorded for this rule are kept in its history, but they describe what
              it checked before. It reads &quot;not run yet&quot; until it runs again.
            </p>
          ) : null}
          {save.error ? <p className="text-sm text-destructive">{save.error.message}</p> : null}
        </div>
        <DialogFooter>
          <DialogClose render={<Button variant="ghost" size="sm" />}>Cancel</DialogClose>
          <Button
            size="sm"
            onClick={() => void submit()}
            disabled={!rewrite || save.status === "pending"}
          >
            {save.status === "pending" ? "Saving…" : "Save rule"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
