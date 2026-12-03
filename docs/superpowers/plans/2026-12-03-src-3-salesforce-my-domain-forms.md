# SRC-3: Salesforce accepts the My Domain forms of Developer Edition, sandbox and scratch orgs

Backlog: `SRC-3` (Feature, In Acceptance). Found in its QA round on 2026-12-03
(kit row `SF-F1`): a Salesforce connector cannot be created for a Developer
Edition org, the account the acceptance checklist names (decision 11).

Base: `origin/main` at `7b0010c7d`. Branch: `fix/src-3-salesforce-my-domain-forms`.
Planner and reviewer: Claude Opus. Developer: a separate non-Opus agent.

## The defect

Salesforce's account rule is `AccountRule::Label`, one DNS label
(`rust/crates/lakehouse-store/src/saas_vendors.rs:369`). Orgs with enhanced
domains put an edition word between the My Domain name and
`.my.salesforce.com`:

| Org | Host |
|---|---|
| Production | `<name>.my.salesforce.com` |
| Developer Edition | `<name>-dev-ed.develop.my.salesforce.com` |
| Sandbox | `<name>--<sandbox>.sandbox.my.salesforce.com` |
| Scratch org | `<name>.scratch.my.salesforce.com` |
| Demo org | `<name>.demo.my.salesforce.com` |
| Patch org | `<name>.patch.my.salesforce.com` |
| Trailhead Playground | `<name>.trailblaze.my.salesforce.com` |

Measured on 2026-12-03 with a real Developer Edition org:
`orgfarm-…-dev-ed.develop.my.salesforce.com` resolves, and the same name
without `.develop` does not resolve. So the console's message "This is not in the
form Salesforce uses." refuses the only address that org has, and dropping the
word is no workaround. The other rows of the table come from Salesforce's
"My Domain URL Formats" help article
(<https://help.salesforce.com/s/articleView?id=sf.domain_name_url_formats.htm>);
only `develop` is proven with a real org, the rest is *not verified*.

## Decisions (made; the developer does not change them)

1. **A new account rule, used by Salesforce only.** The kind is
   `label_or_edition`, carrying `editions: [...]`. It accepts `<label>` or
   `<label>.<edition>`, where `<label>` passes the existing label rule and
   `<edition>` is **exactly** one entry of the list. The match ignores ASCII case,
   and the stored account is lower-cased, as `Label` does. Nothing else is
   accepted: no second dot, no other word, no empty part. `Label` stays as it is
   for ServiceNow, Zendesk and Confluence.
2. **Editions:** `develop`, `sandbox`, `scratch`, `demo`, `patch`, `trailblaze`.
   They are fixed literals in the vendor table, so the posture is unchanged: the
   person still chooses only a label, and the host stays under
   `.my.salesforce.com` (SEC posture of `SRC-41` D13: the account is judged,
   never rewritten).
3. **The account label text stays** "My Domain name (the part before
   .my.salesforce.com)". It is already right for these orgs
   (`acme-dev-ed.develop` is the part before `.my.salesforce.com`).
4. **No change to sign-in or to the session.** The `instance_url` rule
   (`adopt_suffixes` `.salesforce.com` / `.force.com`,
   `dagster/dispar_orchestrate/saas/vendors/salesforce.py:68`) already accepts
   these hosts. No migration is needed: the vendor table is code, and connectors
   store the account string.

## Anchors (verified at `7b0010c7d`)

- Rust rule enum: `rust/crates/lakehouse-store/src/saas_vendors.rs:32-57`;
  `is_label` at `:190`; `validate_account` at `:245`; the Salesforce row at
  `:365-380`. Tests: the fixture equality test `:662`, and `sample()` at `:650`.
- Fixture (source of truth): `ops/fixtures/saas_vendors.json`, Salesforce
  `"account": {"kind": "label"}` at line 9.
- TypeScript copy: `src/lib/connectors/saas-vendors.ts`. The `SaasAccountRule`
  type is at `:15-17`, the Salesforce row at `:49-72`, `isLabel` at `:386`, and
  `accountFits` at `:448` (an exhaustive `switch` with a `never` default). The
  test is `src/lib/connectors/saas-vendors.test.ts`; it compares with the fixture
  and checks the `saasAccountProblem` message at `:75`.
- Python copy: `dagster/dispar_orchestrate/saas/vendors/__init__.py`. `_TABLE`
  (Salesforce at `:36-48`) is a literal copy of the fixture; `_is_label` is at
  about `:313`, and `_validate_account` at about `:345`. Tests:
  `dagster/dispar_orchestrate/test_saas_vendors.py` (fixture equality) and
  `test_saas_salesforce.py`.
- Feature page: `docs/core/features/business-app-connectors.md` (limits and
  decisions).

## Tasks (one commit each, in order)

0. **Plan.** Commit this file as it stands, with the message
   `SRC-3 docs(plan): Salesforce My Domain forms`.
1. **Fixture and Rust.**
   - Add `AccountRule::LabelOrEdition { editions: &'static [&'static str] }`, with
     a doc comment that gives the reason (this plan, kit row `SF-F1`) and the
     Salesforce help URL. It serializes as
     `{"kind":"label_or_edition","editions":[...]}`.
   - Handle it in `validate_account`, lower-casing the result.
   - Switch the Salesforce row to it, and update the fixture to match.
   - Tests (full-sentence names):
     - Accepted: `acme`, `Acme-Dev-Ed.Develop` (giving `acme-dev-ed.develop`),
       `acme--uat.sandbox`, `acme.scratch`, `acme.trailblaze`.
     - The rendered API base for `acme-dev-ed.develop` is
       `https://acme-dev-ed.develop.my.salesforce.com`.
     - Refused: `acme.develop.develop`, `acme.evil`, `acme.com`, `evil.com`,
       `.develop`, `acme.`, `acme.develop.`, `-acme.develop`,
       `acme.develop/x`, `acme.develop:443`, `acme develop`, `acme.dévelop`.
     - ServiceNow, Zendesk and Confluence still refuse `acme.develop`.

   **Check:**
   ```bash
   cd rust && cargo fmt --check && cargo clippy -p lakehouse-store --all-targets -- -D warnings && cargo test -p lakehouse-store saas_vendors
   ```
2. **TypeScript copy.**
   - Add the kind to `SaasAccountRule` and a `case` to `accountFits`, matching the
     same examples.
   - Update the Salesforce row.
   - Add the same accepted and refused cases to `saas-vendors.test.ts`.

   **Check:**
   ```bash
   bun run typecheck && bun run lint && bun test src/lib/connectors/saas-vendors.test.ts src/features/connectors/connector-create-page.test.tsx
   ```
3. **Python copy.**
   - Update `_TABLE` and `_validate_account`.
   - Add the same cases to `test_saas_salesforce.py` (or `test_saas_vendors.py`).

   **Check:**
   ```bash
   cd dagster && python -m pytest dispar_orchestrate/test_saas_vendors.py dispar_orchestrate/test_saas_salesforce.py -q
   ```
   Use the venv `~/.cache/rantai-dagster-venv`.
4. **Feature page.** Add one line under the limits or decisions of
   `business-app-connectors.md`:
   - Salesforce takes the My Domain name with its edition word (`develop`,
     `sandbox`, `scratch`, `demo`, `patch`, `trailblaze`).
   - Only `develop` is proven on a real org.
   - Kit row `SF-F1`.

## Out of scope

- A shared fixture of valid and near-miss accounts across Rust, TS and Python:
  that is `SRC-31`.
- Any other vendor's account rule.
- Salesforce's other QA rows; the tester runs those after deploy.
- Changes to the OAuth flow.

## Build limits on this machine

- Use `CARGO_TARGET_DIR=/home/hv/.cache/lakehouse-qa-target` and
  `CARGO_BUILD_JOBS=4`. Never `cargo clean`.
- 11 GB RAM: run one cargo command at a time.
- Before quoting a clippy result, run `touch rust/crates/lakehouse-store/src/*.rs`,
  because the target directory is shared.
- If a test fails only in the checkout because `.env` leaks `CONNECTOR_*`
  variables, say so and rerun from a scratch copy; do not weaken the test.
- The full workspace run is *not verified* locally when the VM cannot hold it.
  CI runs it on the PR; the handoff says which was run.

## Handoff

Base `origin/main` at `7b0010c7d` (no drift; anchors matched). Branch `fix/src-3-salesforce-my-domain-forms`.

Commits:
- `4e501043c` task 0, plan
- `1157a4e2a` task 1, fixture and Rust
- `9b14f3ce1` task 2, TypeScript copy
- `a96cd77ea` task 3, Python copy
- `8a633b1fb` task 4, feature page

Commands run (foreground, each on its task's commit):
- Task 1: `cd rust && cargo fmt --check` (clean after `rustfmt --edition 2024` on the one file), then, after `touch rust/crates/lakehouse-store/src/*.rs`, `cargo clippy -p lakehouse-store --all-targets -- -D warnings` (finished, no warnings), then `cargo test -p lakehouse-store saas_vendors`: 18 passed, 0 failed. `AccountRule::` is used only in `saas_vendors.rs`.
- Task 2: `bun install --frozen-lockfile` first (node_modules was missing), then `bun run typecheck` (no errors), `bun run lint` (0 errors, 13 warnings, none in files touched), `bun test src/lib/connectors/saas-vendors.test.ts src/features/connectors/connector-create-page.test.tsx`: 25 passed, 0 failed.
- Task 3: `cd dagster && ~/.cache/rantai-dagster-venv/bin/python -m pytest dispar_orchestrate/test_saas_vendors.py dispar_orchestrate/test_saas_salesforce.py -q`: 264 passed, 0 failed.
- Task 4: docs only, no check.

Not verified: the full workspace runs (`cargo clippy/test --workspace`, full `bun run test`, full dagster suite, compose); CI runs them. Edition words other than `develop` are not proven on a real org (per the plan).

## Review

Round 1 (planner, 2026-12-03, head `524101c01`): no `BLOCKER`, no `SHOULD-FIX`.

- The rule is the same in all three copies. It splits on the first dot, the first part
  must pass the label rule, and the rest must equal one listed word after ASCII
  lower-casing (Python guards `isascii()` before `.lower()`). A second dot, an unknown
  word, a port, a path, a space and a non-ASCII letter are all refused, and each case is
  tested in Rust, TypeScript and Python.
- `Label` is unchanged, and ServiceNow, Zendesk and Confluence are tested to still refuse
  `acme.develop`.
- `AccountRule` is matched only in `saas_vendors.rs`; no other consumer branches on the
  account kind.
- The session's `instance_url` rule (`.salesforce.com`) already covers the new hosts.

Re-run by the reviewer on `524101c01`:
- `cargo fmt --check`: clean.
- `cargo clippy -p lakehouse-store --all-targets -- -D warnings`, after `touch`: clean
  (2m 09s).
- `cargo test -p lakehouse-store saas_vendors`: 18 passed.
- `bun test` on the two files: 25 passed.
- `bun run typecheck`: clean.
- `pytest` on `test_saas_vendors.py`, `test_saas_salesforce.py` and `test_saas_session.py`:
  308 passed.

Not verified locally: the full workspace runs; CI runs them on the PR.
