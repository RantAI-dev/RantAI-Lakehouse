import { describe, expect, it } from "bun:test"
import type { ReportSubscription } from "@/services/contracts/reports"
import { formatDateTime } from "@/lib/format"
import {
  activeRecipientCount,
  clock,
  deliveryRecipientCount,
  describeAttachments,
  describeDigestSchedule,
  describeNotSent,
  describeSchedule,
  describeStatus,
  NOT_SENT_EMAIL,
  ordinal,
} from "./report-words"

describe("describeSchedule", () => {
  it("puts every kind in words with its time zone", () => {
    const zone = "Asia/Jakarta"
    expect(describeSchedule({ kind: "hourly", minute: 5 }, zone)).toBe("Every hour at 05 minutes past (Asia/Jakarta)")
    expect(describeSchedule({ kind: "daily", hour: 8, minute: 0 }, zone)).toBe("Every day at 08:00 (Asia/Jakarta)")
    expect(describeSchedule({ kind: "weekly", weekday: 1, hour: 8, minute: 0 }, zone)).toBe("Every Monday at 08:00 (Asia/Jakarta)")
    expect(describeSchedule({ kind: "weekly", weekday: 7, hour: 18, minute: 30 }, "UTC")).toBe("Every Sunday at 18:30 (UTC)")
    expect(describeSchedule({ kind: "monthly", monthDay: 1, hour: 9, minute: 15 }, zone)).toBe("On the 1st of every month at 09:15 (Asia/Jakarta)")
    expect(describeSchedule({ kind: "monthly", monthDay: "last", hour: 23, minute: 30 }, zone)).toBe("On the last day of every month at 23:30 (Asia/Jakarta)")
    expect(describeSchedule(null, zone)).toBe("Schedule unknown")
  })
  it("writes ordinals, with the teens as th", () => {
    expect([1, 2, 3, 4, 11, 12, 13, 21, 22, 23, 28].map(ordinal)).toEqual(["1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "22nd", "23rd", "28th"])
    expect(clock(7, 5)).toBe("07:05")
  })
})

const base: ReportSubscription = {
  id: "s1", board: "b", ownerId: "u", schedule: null, timeZone: "UTC",
  attachments: { pdf: { paper: "a4", orientation: "portrait" }, charts: [{ chart: "c1", format: "xlsx" }, { chart: "c2", format: "csv" }] },
  filters: null, params: null, grain: null, skipWhenEmpty: false, paused: false, pausedReason: null,
  consecutiveFailures: 0, nextRunAt: "", createdAt: "", recipients: [],
}

describe("describeAttachments and describeStatus", () => {
  it("counts what is attached", () => {
    expect(describeAttachments(base.attachments)).toBe("PDF and 2 chart files")
    expect(describeAttachments({ pdf: null, charts: [{ chart: "c", format: "csv" }] })).toBe("1 chart file")
    expect(describeAttachments({ charts: [] })).toBe("Nothing attached")
  })
  it("says paused with the reason, else the last send with its reason", () => {
    expect(describeStatus(base)).toBe("Not sent yet")
    expect(describeStatus({ ...base, paused: true, pausedReason: "Paused after 5 failed sends in a row." })).toBe("Paused. Paused after 5 failed sends in a row.")
    const failed = { id: "d", startedAt: "", finishedAt: "", status: "failed", origin: "schedule", recipientCount: 0, reason: "The PDF took too long to make." }
    expect(describeStatus({ ...base, lastDelivery: failed })).toBe("Failed. The PDF took too long to make.")
    expect(describeStatus({ ...base, paused: true, pausedReason: "Paused after 5 failed sends in a row.", lastDelivery: failed }))
      .toBe("Paused. Paused after 5 failed sends in a row. Last failed send: The PDF took too long to make.")
    expect(describeStatus({ ...base, lastDelivery: { ...failed, status: "sent", reason: null } })).toBe("Sent")
  })
})

describe("describeNotSent", () => {
  // RFC 3339, the shape the API writes for `lastAttemptAt`.
  const lastAttemptAt = "2026-11-12T04:15:00Z"
  const notSent = { cause: "email_not_set_up", lastAttemptAt }

  it("describeNotSent says the cause, and the time when there was an attempt", () => {
    expect(NOT_SENT_EMAIL).toBe("Not sent: e-mail is not set up on this installation.")
    expect(describeNotSent({ ...base, notSent })).toBe(`${NOT_SENT_EMAIL} Last attempt: ${formatDateTime(lastAttemptAt)}.`)
    expect(describeNotSent({ ...base, notSent: { cause: "email_not_set_up", lastAttemptAt: null } })).toBe(NOT_SENT_EMAIL)
  })

  it("describeNotSent says nothing for a subscription that can be sent or for a cause it does not know", () => {
    expect(describeNotSent(base)).toBeNull()
    expect(describeNotSent({ ...base, notSent: null })).toBeNull()
    expect(describeNotSent({ ...base, notSent: { cause: "something_new", lastAttemptAt } })).toBeNull()
  })
})

describe("activeRecipientCount and deliveryRecipientCount (RPT-4, LH-RPT-1-06)", () => {
  it("counts active console users and outside addresses, and falls back when a failed delivery recorded zero", () => {
    const recipients = [
      { userId: "u1", name: "Active", email: "a@company.example", active: true },
      { userId: "u2", name: "Gone", email: "g@company.example", active: false },
      { email: "press@partner.example" },
    ]
    expect(activeRecipientCount({ recipients })).toBe(2)
    expect(deliveryRecipientCount({ recipientCount: 0 }, { recipients })).toBe(2)
    expect(deliveryRecipientCount({ recipientCount: 1 }, { recipients })).toBe(1)
    expect(deliveryRecipientCount({ recipientCount: 0 }, { recipients: [] })).toBe(0)
  })
})

describe("describeDigestSchedule", () => {
  it("is one short line with the time and the zone", () => {
    expect(describeDigestSchedule({ kind: "weekly", weekday: 1, hour: 8, minute: 0 }, "UTC")).toBe("Mondays · 08:00 UTC")
    expect(describeDigestSchedule({ kind: "daily", hour: 18, minute: 30 }, "UTC")).toBe("Daily · 18:30 UTC")
    expect(describeDigestSchedule({ kind: "monthly", monthDay: 1, hour: 9, minute: 0 }, "UTC")).toBe("Monthly on the 1st · 09:00 UTC")
    expect(describeDigestSchedule({ kind: "monthly", monthDay: "last", hour: 9, minute: 0 }, "UTC")).toBe("Last day of the month · 09:00 UTC")
    expect(describeDigestSchedule({ kind: "hourly", minute: 5 }, "UTC")).toBe("Hourly · :05")
  })
  it("says what a digest saved before schedules does", () => {
    expect(describeDigestSchedule(undefined, undefined)).toBe("Daily · 08:00 (report time zone)")
  })
  it("names the Jakarta zone WIB or by its offset, never blank", () => {
    expect(describeDigestSchedule({ kind: "weekly", weekday: 1, hour: 8, minute: 0 }, "Asia/Jakarta")).toMatch(/^Mondays · 08:00 (WIB|UTC\+7)$/)
  })
})
