import { describe, expect, test } from "bun:test"
import { connectionReviewItems } from "./connector-review"

describe("connectionReviewItems for a REST connector (QA LH-SEC-15-02, SEC-99)", () => {
  test("includes the api_key header name so a header-only edit shows a change", () => {
    const items = connectionReviewItems("rest", {
      baseUrl: "https://api.example.com",
      auth: { type: "api_key", header: "X-API-Key" },
      pagination: { type: "none" },
      endpoints: [{ path: "/v1/items" }],
    })
    expect(items).toContainEqual({ label: "API key header", value: "X-API-Key" })
  })

  test("includes each endpoint's records path so a records-path-only edit shows a change (SRC-79)", () => {
    const items = connectionReviewItems("rest", {
      baseUrl: "https://api.example.com",
      auth: { type: "api_key", header: "X-API-Key" },
      pagination: { type: "none" },
      endpoints: [{ path: "/v1/items", recordsPath: "data.records" }],
    })
    expect(items).toContainEqual({ label: "Records path", value: "/v1/items: data.records" })
  })

  test("keeps the Records path item when empty so clearing it still shows as a change", () => {
    const items = connectionReviewItems("rest", {
      baseUrl: "https://api.example.com",
      auth: { type: "api_key", header: "X-API-Key" },
      pagination: { type: "none" },
      endpoints: [{ path: "/v1/items", recordsPath: null }],
    })
    expect(items).toContainEqual({ label: "Records path", value: "" })
  })

  test("adds no header item for an auth type that has no header", () => {
    for (const type of ["bearer", "basic", "oauth2_client_credentials"] as const) {
      const items = connectionReviewItems("rest", {
        baseUrl: "https://api.example.com",
        auth: { type },
        pagination: { type: "none" },
        endpoints: [],
      })
      expect(items.some((item) => item.label === "API key header")).toBe(false)
    }
  })

  test("never carries a secret: the dial has no key field, only the header's name", () => {
    const items = connectionReviewItems("rest", {
      baseUrl: "https://api.example.com",
      auth: { type: "api_key", header: "X-API-Key" },
      pagination: { type: "none" },
      endpoints: [],
    })
    const rendered = items.map((item) => String(item.value)).join("\n")
    expect(rendered).toContain("X-API-Key")
    expect(rendered).not.toMatch(/secret|apiKey|token/i)
  })
})
