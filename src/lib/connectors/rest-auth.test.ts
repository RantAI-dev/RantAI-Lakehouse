import { describe, expect, test } from "bun:test"
import { apiKeyHeaderProblem } from "./rest-auth"

const dial = (header: string) => ({
  baseUrl: "https://api.example.com",
  auth: { type: "api_key", header },
  pagination: { type: "none" },
  endpoints: [{ path: "/v1/items" }],
})

describe("apiKeyHeaderProblem (QA LH-SEC-15-02, SEC-99)", () => {
  test("holds Next for the empty header name the form starts with", () => {
    expect(apiKeyHeaderProblem("rest", dial(""))).toBe(
      "Header name is required: name the header your API expects, such as X-API-Key."
    )
    // The placeholder is only an example: no value means no header.
    expect(apiKeyHeaderProblem("rest", { ...dial(""), auth: { type: "api_key" } })).not.toBeNull()
  })

  test("accepts an HTTP token, including the placeholder's own text once typed", () => {
    for (const header of ["X-API-Key", "authorization", "x.api-key_1", "!#$%&'*+-.^_`|~"]) {
      expect(apiKeyHeaderProblem("rest", dial(header))).toBeNull()
    }
  })

  test("refuses a name with a space or a non-token character, naming no key", () => {
    // A whitespace-only name is not empty, so it is the shape problem, not
    // the required one; either way Next stays disabled.
    expect(apiKeyHeaderProblem("rest", dial(" "))).not.toBeNull()
    for (const header of ["X API Key", "X-API-Key:", "héader", "a".repeat(257)]) {
      const problem = apiKeyHeaderProblem("rest", dial(header))
      expect(problem).not.toBeNull()
      expect(problem).not.toContain(header)
    }
  })

  test("says nothing for another adapter or another auth type", () => {
    expect(apiKeyHeaderProblem("sql", dial(""))).toBeNull()
    expect(apiKeyHeaderProblem(null, null)).toBeNull()
    for (const type of ["bearer", "basic", "oauth2_client_credentials"] as const) {
      expect(apiKeyHeaderProblem("rest", { ...dial(""), auth: { type } })).toBeNull()
    }
  })
})
