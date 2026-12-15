"use client"

import { SelectField } from "@/components/patterns/select-field"
import { Input } from "@/components/ui/input"
import { RequiredMarker } from "@/components/ui/required"
import { Label } from "@/components/ui/label"
import { Textarea } from "@/components/ui/textarea"
import {
  KINDS,
  MAX_ACCEPTED_VALUES,
  THRESHOLD_EXAMPLES,
  type DurationUnit,
  type Kind,
  type NullUnit,
  type RuleForm,
  type Stat,
} from "./quality-checks"

const KIND_OPTIONS = (Object.keys(KINDS) as Kind[]).map((k) => ({
  value: k,
  label: KINDS[k].label,
}))

const NULL_UNIT_OPTIONS = [
  { value: "percent", label: "% of rows" },
  { value: "count", label: "rows" },
]

const DURATION_UNIT_OPTIONS = [
  { value: "m", label: "minutes" },
  { value: "h", label: "hours" },
  { value: "d", label: "days" },
]

const STAT_OPTIONS = [
  { value: "min", label: "Minimum" },
  { value: "max", label: "Maximum" },
  { value: "avg", label: "Average" },
]

/**
 * The picker for one quality check: which check, the column it reads, and
 * the numbers it takes. Shared by the asset's Quality tab and the Data
 * Quality page (`DATA-14`, F7), so both offer every check the API runs.
 *
 * `columns` is the table's column names where the table is known; `null`
 * where it is not, and the column is typed instead. QA LH-WEB-13-01 (WEB-20)
 * finding 3: `columnsLoading` is the read of a table already picked, which is
 * not the same as knowing nothing — the field stays a picker (waiting) rather
 * than looking like a free text box for a moment. `columnsNote` is the reason
 * a table the person picked has no list, so the typed fallback says why.
 *
 * UX-1-R10: the fields already carry required stars; their controls now carry
 * matching `aria-required` (UX-1-R10). The bounds fieldset is deliberately a
 * group — at least one bound, but neither input required on its own.
 */
export function CheckFields({
  form,
  onChange,
  columns,
  columnsLoading = false,
  columnsNote = null,
  idPrefix = "rule",
  note,
}: {
  form: RuleForm
  onChange: (patch: Partial<RuleForm>) => void
  columns: string[] | null
  /** The picked table's columns are being read: the field waits as a picker, not as free text. */
  columnsLoading?: boolean
  /** Why a picked table has no column list, shown with the typed fallback. */
  columnsNote?: string | null
  idPrefix?: string
  /** Shown under the fields of the check being built, e.g. a Bronze caveat. */
  note?: (kind: Kind) => React.ReactNode
}) {
  const id = (name: string) => `${idPrefix}-${name}`
  // UX-1-R4: neither bound is required on its own — either one satisfies
  // the range check. Mark the group, not both inputs.
  const bounds = (
    <fieldset className="grid gap-3 sm:grid-cols-2" aria-describedby={`${idPrefix}-bounds-help`}>
      <legend className="flex items-center gap-1.5 text-sm font-medium sm:col-span-2">
        Bounds <RequiredMarker />
        <span className="text-xs font-normal text-muted-foreground">— at least one</span>
      </legend>
      <p id={`${idPrefix}-bounds-help`} className="text-xs text-muted-foreground sm:col-span-2">
        At least one bound is required; leave the other blank for no bound.
      </p>
      <div className="grid gap-1.5">
        <Label htmlFor={id("min")}>Minimum</Label>
        <Input
          id={id("min")}
          inputMode="decimal"
          value={form.min}
          onChange={(e) => onChange({ min: e.target.value })}
          placeholder="no lower bound"
        />
      </div>
      <div className="grid gap-1.5">
        <Label htmlFor={id("max")}>Maximum</Label>
        <Input
          id={id("max")}
          inputMode="decimal"
          value={form.max}
          onChange={(e) => onChange({ max: e.target.value })}
          placeholder="no upper bound"
        />
      </div>
    </fieldset>
  )

  return (
    <>
      <div className="grid gap-1.5">
        <Label htmlFor={id("kind")}>Check</Label>
        <SelectField
          id={id("kind")}
          className="w-full"
          value={form.kind}
          options={KIND_OPTIONS}
          onValueChange={(next) => onChange({ kind: next as Kind })}
        />
      </div>
      {KINDS[form.kind].column ? (
        <div className="grid gap-1.5">
          <Label htmlFor={id("column")} required>Column</Label>
          {columns ? (
            <SelectField
              id={id("column")}
              className="w-full"
              /* WEB-9 S1 review R1-S1 (D2a): a new rule's column starts as
                 `""`, so without this the trigger is an empty box that says
                 nothing about what to pick. */
              placeholder="Pick a column"
              aria-required
              value={form.column}
              options={[
                /* WEB-8 D8: a column the rule already names that this table
                   does not have is still shown, so opening the picker cannot
                   replace it with whatever sorts first. */
                ...(form.column !== "" && !columns.includes(form.column)
                  ? [{ value: form.column, label: `${form.column} (not in this table)` }]
                  : []),
                ...columns.map((c) => ({ value: c, label: c })),
              ]}
              onValueChange={(next) => onChange({ column: next })}
            />
          ) : columnsLoading ? (
            /* QA LH-WEB-13-01 (WEB-20) finding 3: the picked table's columns
               are on their way. A picker that says so, never a free text box
               that would read as "this table has no columns". */
            <SelectField
              id={id("column")}
              className="w-full"
              placeholder="Reading this table's columns…"
              aria-required
              disabled
              value=""
              options={[]}
              onValueChange={() => undefined}
            />
          ) : (
            <>
              <Input
                id={id("column")}
                aria-required
                className="font-mono"
                value={form.column}
                onChange={(e) => onChange({ column: e.target.value })}
                placeholder="email"
                aria-describedby={columnsNote ? id("column-note") : undefined}
              />
              {columnsNote ? (
                <p id={id("column-note")} className="text-xs text-muted-foreground">
                  {columnsNote}
                </p>
              ) : null}
            </>
          )}
        </div>
      ) : null}
      {note?.(form.kind)}
      {form.kind === "rows" ? (
        <div className="grid gap-1.5">
          <Label htmlFor={id("rows")} required>Minimum rows</Label>
          <Input
            id={id("rows")}
            aria-required
            inputMode="numeric"
            value={form.rows}
            onChange={(e) => onChange({ rows: e.target.value })}
          />
        </div>
      ) : null}
      {form.kind === "not-null" ? (
        <div className="grid gap-1.5">
          <Label htmlFor={id("percent")} required>Rows that must have a value (%)</Label>
          <Input
            id={id("percent")}
            aria-required
            inputMode="decimal"
            value={form.percent}
            onChange={(e) => onChange({ percent: e.target.value })}
          />
        </div>
      ) : null}
      {form.kind === "nulls" ? (
        <div className="grid gap-3 sm:grid-cols-2">
          <div className="grid gap-1.5">
            <Label htmlFor={id("amount")}>At most</Label>
            <Input
              id={id("amount")}
              inputMode="decimal"
              value={form.amount}
              onChange={(e) => onChange({ amount: e.target.value })}
            />
          </div>
          <div className="grid gap-1.5">
            <Label htmlFor={id("null-unit")}>Counted as</Label>
            <SelectField
              id={id("null-unit")}
              className="w-full"
              value={form.nullUnit}
              options={NULL_UNIT_OPTIONS}
              onValueChange={(next) => onChange({ nullUnit: next as NullUnit })}
            />
          </div>
        </div>
      ) : null}
      {form.kind === "duplicates" || form.kind === "distinct" ? (
        <div className="grid gap-1.5">
          <Label htmlFor={id("amount")}>
            {form.kind === "duplicates" ? "Most repeated values allowed" : "Fewest different values"}
          </Label>
          <Input
            id={id("amount")}
            inputMode="numeric"
            value={form.amount}
            onChange={(e) => onChange({ amount: e.target.value })}
          />
        </div>
      ) : null}
      {form.kind === "fresh" ? (
        <div className="grid gap-3 sm:grid-cols-2">
          <div className="grid gap-1.5">
            <Label htmlFor={id("amount")}>No older than</Label>
            <Input
              id={id("amount")}
              inputMode="numeric"
              value={form.amount}
              onChange={(e) => onChange({ amount: e.target.value })}
            />
          </div>
          <div className="grid gap-1.5">
            <Label htmlFor={id("duration-unit")}>Unit</Label>
            <SelectField
              id={id("duration-unit")}
              className="w-full"
              value={form.durationUnit}
              options={DURATION_UNIT_OPTIONS}
              onValueChange={(next) => onChange({ durationUnit: next as DurationUnit })}
            />
          </div>
        </div>
      ) : null}
      {form.kind === "accepted" ? (
        <div className="grid gap-1.5">
          <Label htmlFor={id("values")}>Accepted values, one per line</Label>
          <Textarea
            id={id("values")}
            rows={4}
            value={form.values}
            onChange={(e) => onChange({ values: e.target.value })}
          />
          <p className="text-xs text-muted-foreground">
            Up to {MAX_ACCEPTED_VALUES} values. Rows where the column is empty are not counted as
            outside the list.
          </p>
        </div>
      ) : null}
      {form.kind === "range" ? bounds : null}
      {form.kind === "stat" ? (
        <>
          <div className="grid gap-1.5">
            <Label htmlFor={id("stat")}>Statistic</Label>
            <SelectField
              id={id("stat")}
              className="w-full"
              value={form.stat}
              options={STAT_OPTIONS}
              onValueChange={(next) => onChange({ stat: next as Stat })}
            />
          </div>
          {bounds}
        </>
      ) : null}
    </>
  )
}

/** The forms a typed threshold can take, for the help under its field. */
export function ThresholdForms() {
  return (
    <>
      {THRESHOLD_EXAMPLES.map((example, i) => (
        <span key={example}>
          <span className="font-mono">{example}</span>
          {i < THRESHOLD_EXAMPLES.length - 1 ? ", " : ""}
        </span>
      ))}
    </>
  )
}
