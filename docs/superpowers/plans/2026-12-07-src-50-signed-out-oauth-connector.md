# SRC-50: a signed-out OAuth connector says so

Backlog: `SRC-50` (Task, Data, P2). Source: QA `LH-SRC-12-06`, retest on
staging 2026-12-07, build `staging b345be63`, findings F1 and F2.
Base: `origin/main` at `b345be63b`. Branch: `fix/src-50-signed-out-oauth-connector`.

## What QA saw

On a Google Analytics 4 connector (OAuth authorization code), the tester
pressed **Sign out**. The panel correctly said "Not signed in" and "Signed
out. The provider was told to revoke the token." Then:

- **F1.** **Run now** was still enabled. The run started, failed after 12 s
  with "The source refused the sign-in", and the sign-in panel then said
  "The provider refused this connector's sign-in on its last run. Sign in
  again." with a red "The provider refused the last run" badge. The provider
  refused nothing: there was no token to send, because the connector had been
  signed out.
- **F2.** After signing out, the header still read **Healthy**, and the
  Credential fact still read "Stored by lakehouse, encrypted".

## Decisions (planner, made; the developer does not change them)

1. **The API refuses to start a run of a signed-out connector.**
   `POST /api/connectors/{id}/ingest/run` on a connector whose
   `dial.auth.type` is `oauth2_authorization_code` and which has no stored
   refresh token answers **409** with the fixed message
   `This connector is not signed in. Sign in on the connector page, then run it.`
   (fail closed; principle 3). The check reuses the existing helper that the
   sign-in status endpoint uses (`refresh_token_of` in
   `routes/connector_oauth.rs:224`, `signed_in` at `:217`) — make it
   `pub(crate)` or add one `pub(crate) async fn is_signed_in(...)` next to it;
   do not write a second token lookup (rule 4). The check runs before any
   run row is created, so a refused request leaves no failed run behind.
2. **A run that still finds no refresh token is classified
   `not_signed_in`, not `sign_in_refused`.** Scheduled runs and a run started
   in the window between check and sign-out still reach the orchestrator.
   `dagster/dispar_orchestrate/ingest_factory.py:478-494`
   (`_resolve_object_secrets`, the `oauth2_authorization_code` branch) today
   raises `rest_adapter.OAuthSignInRefused`. It raises a new
   `rest_adapter.OAuthNotSignedIn` instead, which `ingest_errors` classifies
   as the new class `not_signed_in` (not retried), message
   `the connector is not signed in`. `OAuthSignInRefused` stays for a token
   the provider actually refuses (HTTP 400/401/403 at the token address).
   - Rust: add `NotSignedIn` to the error-class enum in
     `lakehouse-store/src/connector_run.rs` (`:174`, word `:202`, sentence
     `:232`: "the connector is not signed in"). Check whether any migration
     constrains the stored word (`CHECK` on the error-class column); if one
     does, a new migration widens it (never edit an applied one). If none
     does, say so in the handoff.
   - TypeScript: add `"not_signed_in"` to both unions in
     `src/services/contracts/connectors.ts` (`:871`, `:1053`) and the label
     `not_signed_in: "The connector is not signed in"` next to
     `sign_in_refused` in `connector-ingest-panel.tsx:1399`.
   - `useSignInRefused` (`connector-oauth-panel.tsx:51-58`) keeps matching
     `sign_in_refused` only, so a not-signed-in run no longer shows "The
     provider refused the last run".
3. **The console does not offer Run now while signed out.** In
   `connector-ingest-panel.tsx`, the `blockedReason` chain (`:948-956`) gains,
   for an OAuth-authorization-code connector whose sign-in status says
   `signedIn: false`, the reason `Sign in on the connector page before running.`
   The sign-in status comes from the same service call the sign-in panel
   already uses (`ConnectorOAuthPanel`); after Sign in / Sign out the panel's
   `onChanged` already reloads the page state, so the Run now state follows.
   Do not add a new endpoint.
4. **The header stops saying the credential is stored and healthy when it is
   not.** In `connector-detail-page.tsx`:
   - The Credential fact (`credentialFact`, `:68-82`) of an OAuth
     authorization-code connector that is signed out reads
     `Not signed in: no token is stored`.
   - The header health badge (`<HealthBadge>` at `:360`) of such a connector
     shows a warning badge `Not signed in` in place of the health from the
     last connection test. The API's stored health is not changed; this is a
     display of what the page already knows (the sign-in status).
   - While the sign-in status is loading, both keep today's display (no
     flicker to a claim the page may take back; cf. `CredentialState`
     `unknown`).

## Tasks

Do them in this order, one commit each, title starting `SRC-50`.

1. **Rust: `NotSignedIn` class + 409 on run request.**
   Files: `lakehouse-store/src/connector_run.rs`,
   `lakehouse-api/src/routes/connector_oauth.rs` (helper visibility),
   `lakehouse-api/src/routes/connectors.rs` (`ingest_run_request`, `:4033`),
   any migration (only if a constraint exists).
   Acceptance: an integration test in `lakehouse-api` (`tests/it.rs`
   module) creates an OAuth-authorization-code connector with no refresh
   token, posts `/ingest/run`, gets 409 with exactly the message above, and
   no run row exists afterwards; the same connector with a stored refresh
   token is not refused by this check. Unit test: `NotSignedIn` word and
   sentence round-trip. A connector that is not OAuth is unaffected.
   Checks: `cargo fmt --check`, `cargo clippy -p lakehouse-store -p
   lakehouse-api --all-targets -- -D warnings`, the new tests.
2. **Dagster: `OAuthNotSignedIn` → `not_signed_in`.**
   Files: `adapters/rest.py` (new exception, docstring says why it is not
   `OAuthSignInRefused`), `ingest_factory.py` (`:494`), `ingest_errors.py`
   (constant, message, classification, not retried), and `discover.py` only
   if its classification of the same exception needs the same word (check
   `:197`; a discovery against a signed-out connector should also say not
   signed in — if discovery has its own class list, add it there too).
   Acceptance: unit tests (full-sentence names, no network): a missing
   secondary ref on an `oauth2_authorization_code` connector raises
   `OAuthNotSignedIn`; `classify` gives `not_signed_in`, not retried; a
   provider 400 at the token address still gives `sign_in_refused`.
   Checks: `(cd dagster && python -m pytest dispar_orchestrate -q)`.
3. **Console: contracts, label, Run now, header.**
   Files: `src/services/contracts/connectors.ts`,
   `src/features/connectors/connector-ingest-panel.tsx`,
   `src/features/connectors/connector-oauth-panel.tsx` (only if needed to
   expose the status), `src/features/connectors/connector-detail-page.tsx`,
   and their tests.
   Acceptance (tests): signed-out OAuth connector → Run now disabled with
   the reason text; signed-in → enabled; non-OAuth connector unchanged;
   header shows `Not signed in` badge and the credential fact above when
   signed out, today's values when signed in or while loading; a run with
   `errorClass: "not_signed_in"` shows "The connector is not signed in" and
   does not raise the "provider refused" badge.
   Checks: `bun run typecheck && bun run lint && bun run test` (scoped runs
   while iterating are fine; the full block runs once before handoff).
4. **Docs.** `docs/core/features/credentials-done-properly.md`: one line
   under Limits or Decisions saying a signed-out connector cannot be run and
   says "Not signed in". No other docs.

## Out of scope

- The "Waiting for the provider…" text that stays on the sign-in panel after
  a refused sign-in until the page reloads (`LH-SRC-12-09`, Low) — separate.
- The raw `{"error":"unauthorized"}` when the OAuth callback is opened on
  another origin than the one signed in to — separate.
- `SF-F2` (parallel table steps and rotating refresh tokens) — separate.
- Changing how health is computed or stored in the API.

## Verification before handoff

The block in `AGENTS.md` for Rust, TypeScript and Python, on the final
commit, in the foreground, quoting the commands and counts. Use the shared
`CARGO_TARGET_DIR`; run Rust tests from a scratch copy if `.env` leaks
`CONNECTOR_*` variables into a state test.

## Handoff

### Handoff (developer, 2026-12-07)

Commits (on `fix/src-50-signed-out-oauth-connector`, base `4e80aee79`):
- `15e87e9f9` SRC-50 fix(api): a signed-out OAuth connector's run request is refused with 409
- `317660223` SRC-50 fix(dagster): a run that finds no refresh token is not_signed_in
- `5d67eb394` SRC-50 fix(console): a signed-out OAuth connector says so and cannot be run
- `2f29a4691` SRC-50 docs: a signed-out connector cannot be run

Migration: YES, `0165_connector_run_attempt_not_signed_in_class.sql`. `0072`
constrains `connector_run_attempt.error_class` with `connector_run_attempt_class_check`
(widened once by `0097`); the new word would be rejected without DROP+ADD.

Commands run (scoped; `CARGO_TARGET_DIR=/home/hv/.cache/lakehouse-qa-target`, `-j1`):
- `cargo fmt --check`: clean.
- `cargo clippy -j1 -p lakehouse-store -p lakehouse-api --all-targets -- -D warnings`: finished, no warnings.
- `cargo test -j1 -p lakehouse-api --test it connector_oauth_flow::`: 22 passed, 0 failed (includes the new `a_signed_out_connector_cannot_be_run_and_leaves_no_run_behind`: 409 with the exact sentence, no `connector_run` row, signed-in and bearer connectors pass the check).
- `cargo test -j1 -p lakehouse-store --test it connector_run::`: 13 passed, 0 failed (includes the new `NotSignedIn` store/word/sentence test).
- `bun test` per file: connector-detail-page 45 pass, connector-ingest-panel 100 pass, connector-oauth-panel 11 pass, ga4-ingest-panel 3 pass; 0 fail.
- `bun run typecheck`: 60 errors, none in `src/features/connectors` or `src/services`; all in files needing packages missing from the shared `node_modules` (e.g. `@tiptap/core`), not from this change. `bun run lint`: 0 errors, 13 warnings (none in touched files).
- Python venv `/home/hv/.cache/rantai-dagster-venv`, `pytest dispar_orchestrate -q`: first full run 2909 passed, 2 failed, 1 skipped (two tests that pinned the old class list and old exception; updated); the three affected files then re-run: 192 passed. The full suite was not re-run after that fix.

Not verified locally: the workspace-wide Rust run (`cargo clippy --workspace`, `cargo test --workspace`) and the full `bun run test` were not run locally; left to CI by owner decision 2026-12-07.

Deviations from the plan (for the reviewer):
1. `DiscoveryErrorClass` (`contracts/connectors.ts:871`) was NOT given `not_signed_in`: discovery never raised `OAuthSignInRefused` for a missing token (it resolves secrets through `secret_resolver.resolve_secrets`), its class list is closed on the API side (`0075` CHECK), and the union would claim a word the API cannot send. Only `AttemptErrorClass` has it.
2. `adapters/rest.py` `AuthSession` also raised `OAuthSignInRefused` for an empty refresh token; it now raises `OAuthNotSignedIn` too (same "no token sent" case); its test was renamed.
3. The 409 check sits in `launch_ingest` (after the `cdc` return, before the run-lock check), so the assistant's `run_ingest` is covered too.
4. Per-table refresh/clear in the console are also held back while signed out (they start a run the API now refuses).
5. The sign-in status reaches the page through a new `onSignedIn` callback on `ConnectorOAuthPanel`, not a second request.


### Handoff (fix round 1)

`PR #807 review B1`: `ops/g6/src12_oauth_test.py` step 8 now calls the new
`run_request_refused_when_signed_out` (POST `ingest/run` through
`matrix._post_ingest_run`, the request `ops.launch_run` sends; expects 409 with
exactly the SRC-50 sentence and an unchanged `GET .../runs` list, else
`OauthGateFailure`). `run_refused` stays for step 7. Docstring item 8 updated.
Other gates: `g6_saas_test.py` revoked cases (token refused by the mock, unit
level), `src11_connector_operations_test.py` and `g6_oracle_test.py` (wrong
password) are not signed-out authorization-code runs; no other change needed.
Run: `python3 -m py_compile ops/g6/src12_oauth_test.py` ok; `check_connector_gate_coverage.py`,
`check_gate_groups.py`, `check_intra_package_imports.py` ran (see commit). The gate itself
(needs the compose stack): *not verified locally*.

## Review

(planner appends here)

### Review round 1 (planner, 2026-12-07)

Read the diff `origin/main...HEAD` (22 files) against the plan and `AGENTS.md`.
No `BLOCKER`, no `SHOULD-FIX`.

- Decision 1: `require_signed_in` reuses `dial_info_of`, `app_of` and
  `refresh_token_of` (rule 4); placed in `launch_ingest`, so the assistant's
  run path is covered too (accepted deviation 3). Fixed text, 409, before any
  run row.
- Decision 2: `OAuthNotSignedIn` raised for a missing secondary ref and for an
  empty refresh token in `AuthSession` (accepted deviation 2);
  `OAuthSignInRefused` stays for a provider refusal. Migration `0165` re-adds
  `0097`'s exact list plus `not_signed_in` (checked: the constraint exists only
  in `0072`, `0097`, `0165`). Discovery left alone (accepted deviation 1: its
  class list is closed in `0075` and it never raised this for a missing token).
- Decisions 3 and 4: status passed up from `ConnectorOAuthPanel`
  (`onSignedIn`), no second request; `null` while loading keeps today's
  display. Per-table refresh/clear also blocked (accepted deviation 4).
- Verification by owner decision 2026-12-07: scoped checks local (handoff),
  workspace-wide Rust clippy/test and the full `bun run test` left to CI on
  the PR. Not verified locally by the reviewer either.
