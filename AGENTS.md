# Working in this repository (agents and humans)

The full code standard is `docs/CODE-STANDARD.md`. Read it before writing
code. This file is the short form an agent must hold in context at all times.

## What this repo is

RantAI Lakehouse: a Next.js console (`src/`), a Rust API workspace
(`rust/crates/*`, axum + sqlx + iceberg), a Dagster code location
(`dagster/dispar_orchestrate`), acceptance gates (`ops/g*`), and a
`docker-compose.yml` that is also the deployment template. Design decisions
are in `docs/adr/`, phases/gates/risks in
`docs/plans/LAKEHOUSE-FOUNDATION-PLAN.md`, measurements in
`docs/plans/*-RESULT.md`. Product documents are in `docs/core/`: `PRODUCT.md`
(what the product is, has, lacks, and what is next), `BACKLOG.md`, one spec
per backlog task in `docs/core/specs/` (target numbers against the best
competitor), and one page per feature in `docs/core/features/`. A planner or reviewer taking over
reads `docs/core/HANDOFF.md` for the current state.

## Who plans, who writes, who reviews

Feature work in this repo is split across two agents, and the split is a
rule, not a preference:

- **Planner and reviewer: Claude Opus.** It researches, decides, writes the
  plan, reviews the result, and opens and merges the pull request. It does
  **not** write product code (`src/`,
  `rust/`, `dagster/`, `ops/`, `docker-compose.yml`, migrations). It may
  write plans, ADRs, this file, and review notes.
- **Developer: a different agent** (any non-Opus coding agent). It writes
  all product code and tests, and it does **not** change the plan's scope
  or decisions. If the plan is wrong against the code, it stops and reports
  the mismatch instead of improvising.
  - **Exception for console design work** (product owner, 2026-11-04): a
    task that revamps screens, merges pages or creates new UI is built by
    an **Opus developer agent** — a separate session from the planner, with
    the same developer rules. Removing UI and small fixes stay with the
    other agents. The planner still plans and reviews; it never builds
    the slice it reviews.

The reason is independence: an author reviewing its own diff confirms its
own assumptions. Keeping the roles in separate agents is what makes the
review worth having.

The loop, per feature:

0. **Ready.** The feature has a backlog ID, a spec in `docs/core/specs/`
   (its target numbers), and a page in `docs/core/features/` (what the user
   can do, decisions, limits, acceptance checklist). The planner may draft
   both; the product owner signs the decisions, including every number the
   spec marks *(proposed)*. The plan builds to the spec's targets; a target
   that cannot be met is reported, not quietly lowered.
1. **Plan.** The planner writes `docs/superpowers/plans/YYYY-MM-DD-<slug>.md`:
   decisions already made, anchors (`file:line`, verified at a named
   commit), numbered tasks each with its acceptance check, PR slicing, and
   what is out of scope.
2. **Build.** The developer works on a feature branch off the named base,
   one task per commit, in plan order. Each commit runs only the
   scoped checks for what it touched ("Keep build time down" below); the
   full verification block runs once, in the foreground, before handoff.
3. **Hand off.** The developer appends a "Handoff" entry to the plan file
   per PR slice: commits, the exact commands run with their counts, and
   anything skipped or *not verified* with the reason (rule 7).
4. **Review.** The planner reviews the diff against the plan and this file,
   and writes findings into the plan under "Review", tagged `BLOCKER` or
   `SHOULD-FIX`. It re-runs the verification itself; it does not trust the
   handoff's "green".
5. **Fix.** The developer fixes findings and cites them at the fix site
   (rule 13). Steps 4–5 repeat until there is no open `BLOCKER`.
6. **PR and merge.** The planner, as reviewer, opens the pull request from
   the developer's branch and merges it once there is no open `BLOCKER`
   and the PR adds no failing check: every check that passes on `main`
   passes on the PR. A check already red on `main` does not block a PR
   that did not cause it, but the reviewer names it in the review and it
   must have a backlog item (`docs/core/BACKLOG.md`). A PR that touches
   dependencies must not merge with a dependency check red. The developer never opens or merges a PR. Nobody
   pushes to `main` directly or force-pushes it; `main` only moves through
   a merged PR.
   After merging, the reviewer sets the item's **Status**, **PR** and
   Shipped date in `BACKLOG.md` (a Feature becomes In Acceptance, never
   Released, until the owner's checklist passes; a Task becomes Done) and
   updates the base row to match. The base mirrors the repo; it is never the only place a
   status, PR or module changes.
7. **Done.** Merged is not Done. The product owner runs the acceptance
   checklist on the feature page, and the planner updates
   `docs/core/PRODUCT.md` and `docs/core/BACKLOG.md`.

**Assistant parity (product owner, 2026-10-07).** Dashboards are built
through the assistant, not by drag and drop, so a BI feature is not
complete until the assistant can use it. Every BI feature's plan names the
assistant change that goes with it: the tool and its schema (regenerate
`tests/fixtures/tool_schemas.json`), what the dashboard page sends as
context, and the standard request set (`AI-15`). The AI team reviews that
part of the plan and of the diff. This covers the assistant's work for
dashboards only (backlog `AI-1` to `AI-15`); the AI team plans the
assistant's other work itself.

**Blocked by** (was "Waits for"). A backlog item that cannot start until
another merges says so in its text: **Blocked by `BI-9`**, or for one part,
**Blocked by `QS-5` (variables part)**. Nobody starts it (or that part)
before the blocker is merged; the planner checks this before writing its
plan. `docs/core/BACKLOG.md` lists both directions under Dependencies.

## Five principles

1. **Say why, at the code.** Module docs, migration headers, compose blocks
   explain the invariant, the security posture, the ADR/finding. Body
   comments justify decisions; they never restate the next line.
2. **Never fabricate.** Unsupported → `supported: false` with an honest
   message. Skipped → recorded with the reason. No invented metrics, counts,
   latencies, or successes. Gaps are written down where the reader looks.
3. **Fail closed.** Unclassified route → 500, unset run token → 401, missing
   required secret → compose refuses to start, non-allowlisted `secretRef` →
   `NotAllowed`.
4. **Upstream error text never reaches a response.** Classify
   (`classify_sqlx_error`, `StoreError` → `"database error"`) before
   surfacing.
5. **Measured, not assumed.** Budgets and version claims cite a
   `docs/plans/*-RESULT.md`; a falsified claim is corrected by name.

Comments and commit messages are in English. Going around a choke point
(`apiFetch`, `POLICY_TABLE`, `ApiJson`, `_assert_or_create_schema`, the
allowlisted resolver) is allowed only with a comment at the site saying why.
Upstream error text never reaches a response (SEC-11, closed): the
"fourteen Phase-1 handlers" gap is gone, and `lakehouse-clickhouse` has no
`From<ChError> for ApiError` any more, so a `?` on a `ChError` in a route does
not compile. Report an upstream error with `upstream_error` (the raw text to
the log under a reference id, a fixed message and the id to the caller);
`tests/sec11_guard.rs` fails when a route line puts an error's own text in a
response, and an allowlist entry there needs a reason.

## Vocabulary you will see and must use correctly

`P0–P6` phases · `G1–G4` gates · `R1–R11` risk register · `D1–D4` security
fixes (CHANGELOG) · `ADR NNNN` · `P5 review fix (BLOCKER|SHOULD-FIX)` /
`PR #NN review` provenance tags at a fix site.

## Non-negotiables by language

- **Rust:** no `unwrap`/`expect` outside `#[cfg(test)]`; `?` / `let … else` /
  `ok_or_else`; every `Result` fn has `# Errors`; product names backticked
  (`doc_markdown` is enforced, never allowed); `#[allow(.., reason = "…")]`
  with a checkable reason; secrets in `SecretValue` (no `Serialize`, no
  `Debug` leak, `.expose_secret()`); dialers use the allowlisted resolver and
  `resolve_checked`; handlers return `ApiResult<ApiJson<T>>`; every route in
  `POLICY_TABLE` and asserted both ways in a per-feature file under
  `tests/route_auth/`; new features add entries in `src/policy/<feature>.rs`
  and `src/routes/<feature>_routes.rs`; `tests/fixtures/route_policy_snapshot.txt`
  pins the route/policy surface byte-for-byte; SQL values bound, `format!`
  only for constant identifiers; migrations `NNNN_*.sql`
  with a why-header, never edited once applied, targeted `UPDATE … AND col =
  '<old>'`; booleans parsed with `== "true"`.
- **TypeScript:** contracts → clients → `services/index.ts` → features →
  `app/` pages, one direction; features import `@/services` only; `type` for
  data, `interface` for `XxxService`; camelCase mirrors serde; `| string`
  widening; all fetches via `apiFetch`; `useService`/`useServiceAction` for
  state; kebab-case files, `"use client"` first line; no new mocks — remove
  consumers instead of optional-ing fields.
- **Python:** narrative module docstring, `from __future__ import annotations`,
  frozen dataclass `from_env()`, `requests` with `timeout=` +
  `raise_for_status()`, `Failure` for config/auth vs `skipped_verbs` for
  degraded, `_sql_string_literal` and server-controlled identifiers only,
  `EXPECTED_SCHEMAS` is the single schema owner, schedules
  `default_status=RUNNING` with the reason, test names are full sentences,
  no network in unit tests.
- **Compose/shell:** `${X:-}` for dev defaults, `${X:?}` for must-set, never
  a default token; unique YAML keys; `$$` escaping; `jq -n --arg` for JSON;
  init containers `restart: "no"`, idempotent, and polling for real
  readiness (Postgres restarts after `pg_isready` first succeeds); own proxy
  container to publish a port, never `network_mode: service:` + `ports:`.

## Rules learned the hard way (each one happened here)

1. Verify a claim against the signature before writing it in a comment.
2. Never weaken a test, lint, allowlist, `:?`, or threshold to get green; if
   a test is wrong, fix it and say why in the commit.
3. Never remove a security exception without proving the literal is gone
   from history.
4. Grep for the existing helper before writing one; duplicated guards are a
   finding.
5. No default credentials in compose or `.env.example`.
6. Tests must compile and pass against *this branch's* code, not a later
   branch's fields.
7. "Green" means you ran it, in the foreground, from a fresh build, and can
   quote the command and the counts. Otherwise write *not verified*.
8. Compose changes are proven by `docker compose up` on the affected profile
   from a clean project, not by `config`.
9. Resolve merge conflicts hunk by hunk; never `--theirs`/`--ours` a file
   both sides changed; recompile afterwards.
10. A fix lands on the branch that owns the code (stack: p0 → p1 → p2 → p3 →
    p4 → p5 → p6 → r1 → hardening-guards → gold-export → compose-fixes), then
    the branches above are rebased.
11. Never commit `__pycache__/`, `*.pyc`, `dagster/build/`, `*.egg-info/`,
    `rust/target/`. `git status` before every commit.
12. No secrets, real hostnames/IPs/ports, or client names in code, docs, or
    commit messages.
13. Cite the finding (`P5 review fix`, `PR #35 blocker 2`, `R10`, `D4`) at
    the fix site and in the commit body.
14. Prefer "unsupported, honestly" over "works, approximately."
15. Don't yield to wait on a background job you have to report on.

## Keep build time down

A full Rust workspace build is the slowest thing in this repo. Do not pay
for it on every step.

- **Only build what changed.** A commit that touches no Rust runs no cargo
  command at all. The same goes for TypeScript, Python and compose: run the
  checks for the languages the commit touched, nothing else.
- **Per commit, Rust is scoped to the crate.** `cargo fmt --check`, then
  `cargo clippy -p <crate> --all-targets -- -D warnings` and
  `cargo test -p <crate>` (add a test-name filter while iterating). Use
  `cargo check -p <crate>` for a fast compile check between edits.
- **The full workspace run happens once per PR slice**, by the developer
  just before the handoff, and once more by the reviewer before merge. CI
  runs it again on the PR. That is three full runs per PR, not one per
  commit.
- **CI's `test` job is `cargo nextest run --workspace`, in six partitions**
  (`REL-20`; six since `OPS-CI-FAST`, measured on PR #724: three partitions
  took 1,704s / 1,382s / 1,674s each): the single `cargo test --workspace`
  became six parallel nextest partitions plus `cargo test --doc`. Local
  developers may keep `cargo test`; only the CI command changed.
- **Integration tests are one binary per crate** (`OPS-32`): `lakehouse-api`,
  `lakehouse-store` and `lakehouse-auth` build `tests/it.rs`, which declares
  every test file as a module. Run one file with
  `cargo test -p lakehouse-api --test it route_auth::` (or
  `cargo nextest run -p lakehouse-api --test it -E 'test(/^route_auth::/)'`);
  `--test <file>` works only for `hostile_uploads`, `identity_password` and
  `parity`, which stay separate. A new test file gets a `mod <name>;` line in
  `tests/it.rs` (and `use crate::common;` instead of `mod common;`), or the
  `Repo lints` job fails.
- **Batch Rust work.** Plans order tasks so the Rust changes sit together,
  and a migration lands in the same sitting as the code that uses it
  (`sqlx::test` embeds migrations at compile time, so each migration edit
  forces a rebuild).
- **Never wipe the cache to get green.** No `cargo clean`, no per-worktree
  `target/`; use the shared `CARGO_TARGET_DIR`.

This changes how often the checks run, not what they are. Nothing is merged
without the full block below having passed on the final commit, and rule 7
still applies: a handoff quotes the commands and counts it actually ran, and
says *not verified* for anything it did not.

## Verification before handoff and before merge

Run the lines for the languages the PR touched, on its final commit:

```bash
cd rust && cargo fmt --check && cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo test --workspace
bun run typecheck && bun run lint && bun run test
python3 ops/lint/check_intra_package_imports.py && python3 ops/lint/check_bare_iceberg_count.py
(cd dagster && python -m pytest dispar_orchestrate -q)
docker compose --profile '*' config --quiet   # plus a real `up` for compose edits
# SEC-18: compose has no default credentials, so `config` needs
# POSTGRES_PASSWORD, RUSTFS_ACCESS_KEY, RUSTFS_SECRET_KEY and
# LAKEKEEPER_ENCRYPTION_KEY set: run `sh ops/init-env.sh` once (it writes a
# local .env and refuses to overwrite one), or export throwaway values.
git status                                    # nothing generated staged
```

Build settings that matter on this machine: use the shared
`CARGO_TARGET_DIR` rather than a per-worktree `target/` (disk), and remember
`sqlx::test` embeds migrations at compile time — rebuild after editing one.
