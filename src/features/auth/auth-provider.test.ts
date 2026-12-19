import { strict as assert } from "node:assert"
import { test } from "node:test"
import { canBuildAssistant, isPublicPath, isTokenOnlyPath } from "./auth-provider"

// WEB-5 D11: the landing page moved to its own site (`site/`); the console
// has no `/landing` route, so the path is no longer public.
test("isPublicPath no longer treats the moved landing page as public", () => {
  assert.equal(isPublicPath("/landing"), false)
  assert.equal(isPublicPath("/landing/"), false)
})

test("isPublicPath does not treat a lookalike prefix as public", () => {
  assert.equal(isPublicPath("/landingpage"), false)
  assert.equal(isPublicPath("/"), false)
  assert.equal(isPublicPath("/tables"), false)
})

test("isPublicPath keeps the three existing public surfaces public", () => {
  for (const path of ["/login", "/public/dashboard/abc", "/embed/chart"]) {
    assert.equal(isPublicPath(path), true, path)
  }
})

test("isPublicPath lets the PDF print view render without a session (BI-1)", () => {
  assert.equal(isPublicPath("/render/dashboard/some.token"), true)
  assert.equal(isPublicPath("/renderer"), false)
})

test("canBuildAssistant needs assistant:use and at least one write permission the write tools need (AI-49)", () => {
  const grants = (...held: string[]) => (permission: string) => held.includes(permission)
  // A read-only role, even with assistant:use and query/catalog reads, stays in Ask.
  assert.equal(canBuildAssistant(grants("assistant:use", "query:read", "catalog:read", "pipeline:read")), false)
  assert.equal(canBuildAssistant(grants("assistant:use", "query:read", "dashboard:read")), false)
  // assistant:use alone is not enough either.
  assert.equal(canBuildAssistant(grants("assistant:use")), false)
  // Without assistant:use no write permission opens Build.
  assert.equal(canBuildAssistant(grants("dashboard:write", "pipeline:write")), false)
  // Any one of the assistant's write permissions opens Build.
  for (const write of [
    "dashboard:write",
    "metric:write",
    "pipeline:write",
    "alert:write",
    "connector:manage",
    "workload:cancel",
    "policy:write",
    "governance:write",
  ]) {
    assert.equal(canBuildAssistant(grants("assistant:use", write)), true, write)
  }
})

test("isTokenOnlyPath skips the session probe on public/embed/render surfaces but not login", () => {
  for (const path of ["/public/dashboard/tok", "/embed/signed/jwt", "/embed/dashboard/tok", "/render/dashboard/tok"]) {
    assert.equal(isTokenOnlyPath(path), true, path)
  }
  for (const path of ["/login", "/", "/dashboards/b", "/landing"]) {
    assert.equal(isTokenOnlyPath(path), false, path)
  }
})
