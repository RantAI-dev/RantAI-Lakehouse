import { describe, expect, test } from "bun:test"
import { decimalsFor, formatCompactNumber, formatNumber } from "./chart-axis"
import { cellContent } from "./cell-format"
import { formatAxisValue, formatCompactCurrency, formatDateValue, formatFromHint, formatValue, withMetricFormats } from "./value-format"

describe("formatValue", () => {
  test("a compact rupiah amount in id-ID reads Rp 1,23 M", () => {
    const fmt = { style: "compact", currency: "IDR", decimals: 2 } as const
    expect(formatValue(1234567.891, fmt, "id-ID")).toBe("Rp 1,23 M")
  })

  test("a compact dollar amount in en-US reads $1.23 M", () => {
    const fmt = { style: "compact", currency: "USD", decimals: 2 } as const
    expect(formatValue(1234567.891, fmt, "en-US")).toBe("$1.23 M")
  })

  test("a currency written in full follows the locale and the display", () => {
    expect(formatValue(1234.5, { style: "currency", currency: "USD" }, "en-US")).toBe("$1,234.50")
    expect(formatValue(1234.5, { style: "currency", currency: "USD", currencyDisplay: "code" }, "en-US")).toBe("USD 1,234.50")
    expect(formatValue(1234, { style: "currency", currency: "IDR", decimals: 0 }, "id-ID")).toBe("Rp 1.234")
  })

  // QA LH-BI-1-06 (BI-55, D12): the English number locale has no symbol for
  // IDR, so the console asks Intl for its narrow symbol, which is "Rp".
  // BI-80 (QA LH-BI-17-01): a compact Rupiah amount keeps Indonesian decimal
  // punctuation even in the English locale ("Rp 3,01 M", not "Rp 3.01 M").
  test("a rupiah amount reads Rp in the English number locale too", () => {
    expect(formatValue(1234567.891, { style: "compact", currency: "IDR", decimals: 2 }, "en-US")).toBe("Rp 1,23 M")
    expect(formatValue(-1234567.891, { style: "compact", currency: "IDR", decimals: 2 }, "en-US")).toBe("-Rp 1,23 M")
    expect(formatValue(1234, { style: "currency", currency: "IDR", decimals: 0 }, "en-US")).toBe("Rp 1,234")
  })

  test("compact IDR keeps Indonesian decimal separators and the configured decimal count (BI-80)", () => {
    expect(formatValue(3_010_000, { style: "compact", currency: "IDR", decimals: 2 }, "en-US")).toBe("Rp 3,01 M")
    expect(formatValue(1_200_000, { style: "compact", currency: "IDR", decimals: 2 }, "en-US")).toBe("Rp 1,20 M")
    expect(formatValue(3_010_000, { style: "compact", currency: "IDR", decimals: 1 }, "id-ID")).toBe("Rp 3,0 M")
    // Other currencies keep the deployment locale's own separators.
    expect(formatValue(1_200_000, { style: "compact", currency: "USD", decimals: 2 }, "en-US")).toBe("$1.20 M")
    expect(formatValue(1_200_000, { style: "compact", currency: "USD", decimals: 2 }, "id-ID")).toBe("US$1,20 M")
  })

  test("a rupiah amount shown as its code still reads IDR, and other currencies keep their symbol", () => {
    const code = { style: "currency", currency: "IDR", decimals: 0, currencyDisplay: "code" } as const
    expect(formatValue(1234, code, "en-US")).toBe("IDR 1,234")
    expect(formatValue(1234.5, { style: "currency", currency: "USD", decimals: 2 }, "en-US")).toBe("$1,234.50")
    expect(formatValue(1234.5, { style: "currency", currency: "USD", decimals: 2 }, "id-ID")).toBe("US$1.234,50")
    expect(formatValue(1234.5, { style: "currency", currency: "SGD", decimals: 2 }, "en-US")).toBe("SGD 1,234.50")
  })

  test("a percent multiplies by 100", () => {
    expect(formatValue(0.125, { style: "percent", decimals: 1 })).toBe("12.5%")
    expect(formatValue(0.5, { style: "percent", decimals: 0 })).toBe("50%")
  })

  test("a number that already holds a percentage uses number with a suffix", () => {
    expect(formatValue(12.5, { style: "number", decimals: 1, suffix: "%" })).toBe("12.5%")
  })

  test("scientific notation", () => {
    expect(formatValue(1234567, { style: "scientific", decimals: 2 })).toBe("1.23E6")
  })

  test("prefix and suffix are written around the number as given", () => {
    expect(formatValue(5, { style: "number", prefix: "~ ", suffix: " pcs" })).toBe("~ 5 pcs")
  })

  test("thousands off removes the separator, thousands on follows the locale", () => {
    expect(formatValue(1234567.5, { style: "number", decimals: 1, thousands: false })).toBe("1234567.5")
    expect(formatValue(1234567.5, { style: "number", decimals: 1 }, "id-ID")).toBe("1.234.567,5")
  })

  test("compact uses K, M, B and T in every locale", () => {
    expect(formatValue(1200, { style: "compact" }, "id-ID")).toBe("1,2 K")
    expect(formatValue(3.4e9, { style: "compact" })).toBe("3.4 B")
    expect(formatValue(2e12, { style: "compact" })).toBe("2 T")
    expect(formatValue(999, { style: "compact" })).toBe("999")
    expect(formatValue(-1500, { style: "compact" })).toBe("-1.5 K")
  })

  test("ten decimals are kept and a value that is not finite is returned as text", () => {
    expect(formatValue(1 / 3, { style: "number", decimals: 10 })).toBe("0.3333333333")
    expect(formatValue(Number.NaN, { style: "number" })).toBe("NaN")
  })

  test("auto, and no format at all, give what the console showed before", () => {
    for (const v of [0, 7, 1234, 1234567, 0.236]) {
      const d = decimalsFor([v])
      expect(formatValue(v, undefined, "en-US", d)).toBe(formatNumber(v, d))
      expect(formatValue(v, { style: "auto" }, "en-US", d)).toBe(formatNumber(v, d))
    }
  })
})

describe("formatAxisValue", () => {
  test("auto keeps the compact 1.2K of before", () => {
    for (const v of [5, 1200, 3_500_000, 2e9]) {
      expect(formatAxisValue(v, undefined)).toBe(formatCompactNumber(v, 0))
    }
  })

  test("a currency axis shortens large amounts and honours set decimals", () => {
    expect(formatAxisValue(2_500_000, { style: "currency", currency: "IDR" }, "id-ID")).toBe("Rp 2,5 M")
    expect(formatAxisValue(2_500_000, { style: "currency", currency: "IDR" }, "en-US")).toBe("Rp 2,5 M")
    expect(formatAxisValue(2_500_000, { style: "currency", currency: "IDR", decimals: 0 }, "id-ID")).toBe("Rp 2.500.000")
    expect(formatCompactCurrency(1500, { style: "compact", currency: "USD" })).toBe("$1.5 K")
  })
})

describe("a compact number that rounds up to a thousand of its own step", () => {
  test("999,950 is a million, not \"1,000 K\"", () => {
    expect(formatValue(999_950, { style: "compact" }, "en-US")).toBe("1 M")
    expect(formatValue(999_949, { style: "compact" }, "en-US")).toBe("999.9 K")
    // With two decimals it does not round up, so it stays in thousands.
    expect(formatValue(999_950, { style: "compact", decimals: 2 }, "en-US")).toBe("999.95 K")
    expect(formatValue(999_950, { style: "compact", currency: "IDR" }, "id-ID")).toBe("Rp 1,0 M")
  })
})

describe("formatDateValue", () => {
  test("auto returns the text as it came", () => {
    expect(formatDateValue("2026-10-15", undefined)).toBe("2026-10-15")
    expect(formatDateValue("not a date", { style: "long" })).toBe("not a date")
  })

  test("each style, in the report day and not the browser's", () => {
    expect(formatDateValue("2026-10-05", { style: "iso" })).toBe("2026-10-05")
    expect(formatDateValue("2026-10-05", { style: "medium" })).toBe("Oct 5, 2026")
    expect(formatDateValue("2026-10-05", { style: "long" })).toBe("October 5, 2026")
    expect(formatDateValue("2026-10-05", { style: "long", abbreviate: true })).toBe("Oct 5, 2026")
    expect(formatDateValue("2026-10-05", { style: "monthYear" })).toBe("October 2026")
    expect(formatDateValue("2026-10-05", { style: "short" })).toBe("10/05/26")
  })

  test("a timestamp takes 12- or 24-hour time", () => {
    expect(formatDateValue("2026-10-05 14:05:09", { style: "iso", hour12: false })).toBe("2026-10-05 14:05")
    expect(formatDateValue("2026-10-05 14:05:09", { style: "iso", hour12: true })).toBe("2026-10-05 2:05 PM")
  })

  test("a timestamp with no clock of its own follows the locale", () => {
    // The server's own doc says "absent follows the locale"; the console
    // forced 24-hour time (`PR #199 review M SHOULD-FIX BI-17 8`).
    expect(formatDateValue("2026-10-05 14:05:09", { style: "iso" })).toBe("2026-10-05 2:05 PM")
    expect(formatDateValue("2026-10-05 14:05:09", { style: "iso" }, "id-ID")).toBe("2026-10-05 14.05")
  })
})

describe("cellContent with a locale and a currency code", () => {
  test("a currency column with no code stays Indonesian rupiah, whatever the locale", () => {
    expect(cellContent(1234, { format: "currency" }, "en-US")).toEqual(cellContent(1234, { format: "currency" }))
  })

  test("a currency column with a code follows the locale", () => {
    expect(cellContent(1234.5, { format: "currency", currency: "USD", decimals: 2 }, "en-US")).toEqual({
      kind: "text",
      text: "$1,234.50",
    })
  })

  test("a number column follows the locale and ten decimals are allowed", () => {
    expect(cellContent(1234.5, { format: "number" }, "id-ID")).toEqual({ kind: "text", text: "1.234,5" })
    expect(cellContent(0.5, { format: "number", decimals: 10 })).toEqual({ kind: "text", text: "0.5000000000" })
  })
})

describe("a metric's format hint", () => {
  test("only a hint that is exactly a style is read", () => {
    expect(formatFromHint("Percent")).toEqual({ style: "percent" })
    expect(formatFromHint("compact")).toEqual({ style: "compact" })
    expect(formatFromHint("currency")).toBeUndefined()
    expect(formatFromHint(undefined)).toBeUndefined()
  })

  test("it is the lowest default: below the chart's format and a per-value one", () => {
    const hints = { rate: "percent", total: "compact", odd: "whatever" }
    expect(withMetricFormats(undefined, hints)?.valueFormats).toEqual({ rate: { style: "percent" }, total: { style: "compact" } })
    expect(withMetricFormats({ valueFormats: { rate: { style: "number" } } }, hints)?.valueFormats?.rate).toEqual({ style: "number" })
    const own = { format: { style: "scientific" } } as const
    expect(withMetricFormats(own, hints)).toBe(own)
    const none = { colors: { palette: "muted" } }
    expect(withMetricFormats(none, undefined)).toBe(none)
  })
})

describe("a year column (BI-64)", () => {
  test("a year prints without a separator in a year column, in any case", () => {
    for (const name of ["year", "Tahun", "YR", "order_year", "birth_TAHUN"]) {
      expect(cellContent(2020, undefined, "en-US", name)).toEqual({ kind: "text", text: "2020" })
    }
    expect(formatValue(2020, undefined, "en-US", 0, "tahun")).toBe("2020")
  })
  test("the same number in another column keeps its separator", () => {
    expect(cellContent(2020, undefined, "en-US", "visitors")).toEqual({ kind: "text", text: "2,020" })
    expect(cellContent(2020, undefined, "en-US", "yearly_total")).toEqual({ kind: "text", text: "2,020" })
    expect(formatValue(2020, undefined, "en-US", 0, "visitors")).toBe("2,020")
  })
  test("only an integer from 1000 to 9999 counts as a year", () => {
    expect(cellContent(999, undefined, "en-US", "year")).toEqual({ kind: "text", text: "999" })
    expect(cellContent(12345, undefined, "en-US", "year")).toEqual({ kind: "text", text: "12,345" })
    expect(cellContent(2020.5, undefined, "en-US", "year")).toEqual({ kind: "text", text: "2,020.5" })
  })
  test("an explicit thousands setting wins", () => {
    expect(formatValue(2020, { thousands: true }, "en-US", 0, "year")).toBe("2,020")
    expect(formatValue(2020, { style: "number", thousands: true }, "en-US", 0, "year")).toBe("2,020")
    expect(formatValue(2020, { style: "number" }, "en-US", 0, "year")).toBe("2020")
  })
})
