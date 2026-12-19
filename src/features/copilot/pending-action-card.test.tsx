import { cleanup, render, screen } from "@testing-library/react"
import { afterEach, describe, expect, it } from "bun:test"
import { PendingActionCard } from "./pending-action-card"
import type { ToolStep } from "./tool-step"

afterEach(cleanup)

describe("the confirmation card for set_pipeline_target_lag (AI-50)", () => {
  const step: ToolStep = {
    tool: "set_pipeline_target_lag",
    args: { pipeline: "qa_evan_p2", targetLag: { kind: "lag", minutes: 10 } },
    ok: true,
    result: {
      needs_confirmation: true,
      tool: "set_pipeline_target_lag",
      args: { pipeline: "qa_evan_p2", targetLag: { kind: "lag", minutes: 10 } },
      summary: "Sets pipeline qa_evan_p2 to stay at most 10 minutes behind its inputs.",
    },
  }

  it("shows the plain-words summary and never the internal fallback text", () => {
    const { container } = render(
      <PendingActionCard
        step={step}
        messageIndex={0}
        stepIndex={0}
        confirming={false}
        onConfirm={() => {}}
        onCancel={() => {}}
      />,
    )
    expect(screen.getByText("Action requires confirmation")).toBeTruthy()
    expect(
      screen.getByText("Sets pipeline qa_evan_p2 to stay at most 10 minutes behind its inputs."),
    ).toBeTruthy()
    expect(container.textContent).not.toContain("is ready")
    expect(container.textContent).not.toContain("Confirm button")
    expect(container.textContent).not.toContain("Approvals")
    expect(screen.getByRole("button", { name: "Confirm" })).toBeTruthy()
    expect(screen.getByRole("button", { name: "Cancel" })).toBeTruthy()
  })
})

describe("the confirmation card for a report schedule (AI-44)", () => {
  it("shows the server's summary with the default time and no stale Approvals address", () => {
    const { container } = render(
      <PendingActionCard
        step={{
          tool: "create_report_subscription",
          args: { board: "b1", schedule: { kind: "weekly", weekday: 1 }, pdf: true },
          ok: true,
          result: {
            needs_confirmation: true,
            tool: "create_report_subscription",
            args: { board: "b1", schedule: { kind: "weekly", weekday: 1 }, pdf: true },
            summary: "Schedules dashboard b1 as a report every Monday at 08:00 (the report time zone), by email to you alone.",
          },
        }}
        messageIndex={0}
        stepIndex={0}
        confirming={false}
        onConfirm={() => {}}
        onCancel={() => {}}
      />,
    )
    expect(
      screen.getByText(
        "Schedules dashboard b1 as a report every Monday at 08:00 (the report time zone), by email to you alone.",
      ),
    ).toBeTruthy()
    expect(container.textContent).not.toContain("not valid")
    expect(container.textContent).not.toContain("/agents/approvals")
  })
})
