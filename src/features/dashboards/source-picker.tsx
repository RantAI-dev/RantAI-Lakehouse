"use client"

import * as React from "react"
import { Code } from "lucide-react"

import { CertificationBadge, Pill } from "@/components/patterns/status-badge"
import {
  Combobox, ComboboxContent, ComboboxEmpty, ComboboxInput, ComboboxItem, ComboboxList,
} from "@/components/ui/combobox"
import { governedPairLabels } from "@/features/catalog/governed-tags"
import { decodeSourceChoice, encodeSourceChoice } from "@/lib/chart-source"
import { formatLocaleNumber } from "@/lib/format"
import { martRowsText } from "./mart-marks"
import { NEW_SQL_CHOICE } from "@/lib/sql-source-draft"
import type { SqlSource } from "@/services/contracts/dashboards"
import type { Mart } from "./mart-marks"

/**
 * The chart builder's Data source picker (`BI-82`, QA `LH-BI-58-01`): a
 * Searchable combobox over Gold marts, SQL sources and "Write custom SQL…".
 * Typing filters the long mart list, ArrowDown/ArrowUp move the highlight,
 * Enter picks it, and the input keeps the chosen source's readable name.
 *
 * The list is the source of truth for display labels; the encoded value
 * (`mart:<name>` / `sql:<id>` / `__new_sql__`) is what the builder stores.
 */
type SourceOption = {
  value: string
  label: string
  kind: "mart" | "sql" | "new"
  mart?: Mart
  sql?: SqlSource
}

function matchesOption(option: SourceOption, query: string): boolean {
  const words = query.trim().toLowerCase().split(/\s+/).filter(Boolean)
  if (words.length === 0) return true
  const haystack = `${option.label} ${option.value} ${option.kind}`.toLowerCase()
  return words.every((word) => haystack.includes(word))
}

export function SourcePicker({
  id,
  value,
  onChange,
  marts,
  sqlSources,
  canWriteSql = false,
  placeholder = "Pick a mart or SQL source",
  required = false,
}: {
  readonly id: string
  readonly value: string
  readonly onChange: (next: string) => void
  readonly marts: readonly Mart[]
  readonly sqlSources: readonly SqlSource[]
  readonly canWriteSql?: boolean
  readonly placeholder?: string
  readonly required?: boolean
}) {
  const options = React.useMemo<SourceOption[]>(() => {
    const list: SourceOption[] = [
      ...marts.map((mart) => ({
        value: encodeSourceChoice({ kind: "mart", name: mart.name }),
        label: mart.name,
        kind: "mart" as const,
        mart,
      })),
      ...sqlSources.map((sql) => ({
        value: encodeSourceChoice({ kind: "sql", id: sql.id }),
        label: `SQL · ${sql.title}`,
        kind: "sql" as const,
        sql,
      })),
    ]
    if (canWriteSql) list.push({ value: NEW_SQL_CHOICE, label: "Write custom SQL…", kind: "new" })
    // A saved source missing from the loaded lists stays visible and selectable
    // back rather than disappearing from the field.
    if (value && !list.some((o) => o.value === value)) {
      if (value === NEW_SQL_CHOICE) {
        list.push({ value, label: "Write custom SQL…", kind: "new" })
      } else {
        const decoded = decodeSourceChoice(value)
        if (decoded?.kind === "mart") list.push({ value, label: `${decoded.name} (not listed)`, kind: "mart" })
        else if (decoded?.kind === "sql") list.push({ value, label: `SQL · ${decoded.id} (not listed)`, kind: "sql" })
        else list.push({ value, label: value, kind: "mart" })
      }
    }
    return list
  }, [marts, sqlSources, canWriteSql, value])

  const selected = options.find((o) => o.value === value) ?? null
  const selectedLabel = selected?.label ?? ""
  // The text in the field, which may be a partial search rather than a source.
  const [draft, setDraft] = React.useState(selectedLabel)
  React.useEffect(() => setDraft(selectedLabel), [selectedLabel])
  // A click in the field opens the list (QA `LH-BI-58-01`): the picker is for
  // browsing and typing, not a closed select that hides a long mart list.
  const [open, setOpen] = React.useState(false)

  const commitTyped = () => {
    const typed = draft.trim()
    if (!typed) {
      setDraft(selectedLabel)
      return
    }
    if (typed.toLowerCase() === selectedLabel.toLowerCase()) {
      setDraft(selectedLabel)
      return
    }
    const exact = options.find(
      (o) => o.label.toLowerCase() === typed.toLowerCase() || o.value.toLowerCase() === typed.toLowerCase()
    )
    if (exact) {
      if (exact.value !== value) onChange(exact.value)
      setDraft(exact.label)
      return
    }
    setDraft(selectedLabel)
  }

  const filter = (option: SourceOption, query: string) => {
    const q = query.trim().toLowerCase()
    // Showing the held source when the field is focused (or its arrow is
    // clicked) must list every source, not only the exact held one.
    if (!q || q === selectedLabel.toLowerCase()) return true
    return matchesOption(option, q)
  }

  return (
    <Combobox
      items={options}
      value={selected}
      open={open}
      onOpenChange={setOpen}
      onValueChange={(next) => {
        if (!next) return
        if (next.value !== value) onChange(next.value)
        setDraft(next.label)
        setOpen(false)
      }}
      inputValue={draft}
      onInputValueChange={(next) => setDraft(typeof next === "string" ? next : "")}
      filter={filter}
      itemToStringLabel={(option) => option.label}
      isItemEqualToValue={(a, b) => a.value === b.value}
      autoHighlight
    >
      <ComboboxInput
        id={id}
        className="w-full"
        placeholder={placeholder}
        autoComplete="off"
        aria-required={required || undefined}
        data-placeholder={value ? undefined : ""}
        onClick={(e) => {
          setOpen(true)
          // Clicking the held source selects its name so typing searches for
          // another source instead of appending to the old one.
          e.currentTarget.select()
        }}
        onFocus={(e) => e.currentTarget.select()}
        onBlur={commitTyped}
        onKeyDown={(e) => {
          if (e.key !== "Enter") return
          const typed = draft.trim().toLowerCase()
          const exact = options.find(
            (o) => o.label.toLowerCase() === typed || o.value.toLowerCase() === typed
          )
          if (exact && exact.value !== value) {
            e.preventDefault()
            onChange(exact.value)
            setDraft(exact.label)
          }
        }}
      />
      <ComboboxContent>
        <ComboboxEmpty>No mart or SQL source matches.</ComboboxEmpty>
        <ComboboxList>
          {(option: SourceOption) => (
            <ComboboxItem key={option.value} value={option}>
              {option.kind === "mart" && option.mart ? (
                <span className="flex min-w-0 flex-1 flex-wrap items-center gap-1.5">
                  <span className="min-w-0 truncate">
                    {option.mart.name} · {martRowsText(option.mart, formatLocaleNumber)}
                  </span>
                  <CertificationBadge certification={option.mart.certification} />
                  {governedPairLabels(option.mart.governedTags).map((pair) => (
                    <Pill key={`governed:${pair}`} tone="info" className="text-[10px]">
                      {pair}
                    </Pill>
                  ))}
                  {(option.mart.tags ?? []).map((tag) => (
                    <Pill key={tag} tone="neutral" className="text-[10px]">
                      {tag}
                    </Pill>
                  ))}
                </span>
              ) : option.kind === "sql" && option.sql ? (
                <span className="flex min-w-0 flex-1 items-center gap-1.5">
                  <span className="min-w-0 flex-1 truncate">{option.sql.title}</span>
                  <span className="shrink-0 rounded bg-muted px-1 text-[10px] font-medium text-muted-foreground">SQL</span>
                </span>
              ) : (
                <span className="flex min-w-0 flex-1 items-center gap-1.5">
                  <Code className="size-4" aria-hidden /> Write custom SQL…
                </span>
              )}
            </ComboboxItem>
          )}
        </ComboboxList>
      </ComboboxContent>
    </Combobox>
  )
}
