import { strict as assert } from "node:assert";
import { test } from "node:test";
import { contentSecurityPolicy, inlineScripts, scriptHash } from "./csp";

const CONTENT_SECURITY_POLICY = contentSecurityPolicy(["sha256-AAA="]);

const directives = Object.fromEntries(
  CONTENT_SECURITY_POLICY.split(";").map((d) => {
    const [name, ...values] = d.trim().split(/\s+/);
    return [name, values];
  }),
);

test("the CSP allows this origin and the two analytics hosts, nothing else (D18, WEB-24)", () => {
  const thirdPartyOrigins = [
    "https://www.rantai.dev",
    "https://static.cloudflareinsights.com",
    "https://cloudflareinsights.com",
  ];
  for (const values of Object.values(directives)) {
    for (const v of values) {
      assert.ok(
        /^'[a-z0-9-]+'$|^'sha256-[A-Za-z0-9+/=]+'$|^(data|blob):$/.test(v) || thirdPartyOrigins.includes(v),
        `unexpected source ${v}`,
      );
    }
  }
  assert.deepEqual(directives["script-src"], [
    "'self'",
    "https://www.rantai.dev",
    "https://static.cloudflareinsights.com",
    "'sha256-AAA='",
  ]);
  assert.ok(!directives["script-src"].includes("'unsafe-inline'"), "scripts are allowed by hash, not unsafe-inline");
  assert.deepEqual(directives["connect-src"], [
    "'self'",
    "https://www.rantai.dev",
    "https://cloudflareinsights.com",
  ]);
  for (const [name, values] of Object.entries(directives)) {
    if (name !== "script-src" && name !== "connect-src") assert.ok(!values.includes("https://www.rantai.dev"), `${name} must not allow the RantAI analytics host`);
    if (name !== "script-src") assert.ok(!values.includes("https://static.cloudflareinsights.com"), `${name} must not allow the Cloudflare analytics script host`);
    if (name !== "connect-src") assert.ok(!values.includes("https://cloudflareinsights.com"), `${name} must not allow the Cloudflare analytics collector host`);
  }
  assert.deepEqual(directives["default-src"], ["'self'"]);
  assert.deepEqual(directives["img-src"], ["'self'", "data:", "blob:"]);
  assert.deepEqual(directives["object-src"], ["'none'"]);
  assert.deepEqual(directives["form-action"], ["'none'"]);
});

test("the CSP allows Cloudflare Web Analytics in script-src and connect-src only (WEB-24, LH-WEB-5-04)", () => {
  assert.ok(directives["script-src"].includes("https://static.cloudflareinsights.com"));
  assert.ok(!directives["script-src"].includes("https://cloudflareinsights.com"));
  assert.ok(directives["connect-src"].includes("https://cloudflareinsights.com"));
  assert.ok(!directives["connect-src"].includes("https://static.cloudflareinsights.com"));
  for (const [name, values] of Object.entries(directives)) {
    if (name !== "script-src") assert.ok(!values.includes("https://static.cloudflareinsights.com"), `${name} must not allow the Cloudflare analytics script host`);
    if (name !== "connect-src") assert.ok(!values.includes("https://cloudflareinsights.com"), `${name} must not allow the Cloudflare analytics collector host`);
  }
  assert.deepEqual(directives["default-src"], ["'self'"]);
  assert.deepEqual(directives["object-src"], ["'none'"]);
  assert.equal(directives["frame-ancestors"], undefined);
});

test("the CSP has no directive a meta tag ignores", () => {
  for (const d of ["frame-ancestors", "report-uri", "report-to", "sandbox"]) assert.equal(directives[d], undefined, d);
  assert.ok(!CONTENT_SECURITY_POLICY.includes("unsafe-eval"));
});

test("scriptHash is the base64 SHA-256 of the exact text", () => {
  // echo -n 'abc' | openssl dgst -sha256 -binary | base64
  assert.equal(scriptHash("abc"), "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=");
});

test("inlineScripts finds executable inline scripts only", () => {
  const html =
    '<script src="/a.js"></script><script>self.x=1</script><script type="application/ld+json">{"a":1}</script>' +
    '<script id="b" async="">y()</script>';
  assert.deepEqual(inlineScripts(html), ["self.x=1", "y()"]);
});
