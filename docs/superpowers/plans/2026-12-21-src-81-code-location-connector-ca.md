# SRC-81: the orchestrator trusts the configured connector CA

Plan date: 2026-12-21. Base: `origin/main` at `ea041b580`.
Backlog: `SRC-81` (this plan adds the row). QA case: `LH-SRC-11-05`
(wrong password fails at once, no retry, every SQL source).

## Finding (staging, 2026-12-21)

A wrong-password run against SQL Server through Dagster retries with
`unreachable` (attempts at 1/5/15 min) instead of failing at once with
`sign_in_refused`, while the API connection test against the same
connector reaches authentication in ~130 ms. The other four SQL
sources (PostgreSQL, MySQL, MariaDB, Oracle) behave correctly in runs.

Root cause, proven by in-container diagnostics on staging:

- The Dagster MSSQL adapter dials ODBC with `Encrypt=yes;
  TrustServerCertificate=no` (`dagster/dispar_orchestrate/adapters/sql.py`,
  `_mssql_connection_string`), so Microsoft ODBC Driver 18 verifies
  the server certificate against the OpenSSL default trust store of
  the `dagster-code-location` container.
- That container never receives the configured connector CA bundle:
  only `lakehouse-api` mounts `lakehouse_postgres_ca` at
  `/run/certs/postgres` (`docker-compose.yml:955`, near
  `CONNECTOR_TLS_CA_FILE` at `:632`). The gate G6 override already
  patches exactly this for its fixture (`ops/g6/docker-compose.g6.override.yml:65-99`:
  `SSL_CERT_FILE` + read-only mount on `dagster-code-location`) and
  its comment says a real deployment was assumed to dial public-CA
  certificates. Private-CA SQL Server certificates therefore fail
  verification in runs, the failure classifies as `unreachable`
  (transient), and the run retries — the behaviour `LH-SRC-11-05`
  forbids for a wrong password (`connector-operations` decision 2).
- Appending the API bundle to the code-location system store made
  the same run fail at once with `sign_in_refused` (run
  `82fccccd`, 2026-12-21), which proves the fix direction. That
  append is diagnostic only; it dies with the container.
- Compounding it: `postgres-cert-init` ends with `cp -f /tls/ca.crt
  /ca/ca.crt` (`docker-compose.yml:67`), overwriting operator-appended
  certificates in the bundle volume on every deploy. Appended private
  CAs on staging were indeed gone by the next retest (bundle went
  4 certs on 2026-12-01 to 2 on 2026-12-21).

## Decisions already made

1. The orchestrator must trust the **same** configured CA as the API
   (`SEC-14` part B posture: one configured bundle,
   `CONNECTOR_TLS_CA_FILE`), combined with the system roots — never
   instead of them, and never via `TrustServerCertificate=yes`.
2. Mechanism mirrors the G6 gate pattern, generalized: an init
   container builds a combined bundle (system bundle + stack CA +
   operator-appended configured CA), mounted read-only into
   `dagster-code-location` with `SSL_CERT_FILE` pointing at it.
   OpenSSL consumers in that container (ODBC Driver 18, Python
   `ssl`) then verify private-CA and public-CA servers alike.
   `requests`/certifi consumers are unaffected (own bundle).
3. `postgres-cert-init` stops overwriting the operator file:
   the stack CA goes to a durable `stack-ca.crt`; `ca.crt` is seeded
   from it only when absent, so appended operator certs survive
   redeploys. The API's `CONNECTOR_TLS_CA_FILE` semantics are
   unchanged (same file, same seeding on a fresh volume).
4. Scope is `dagster-code-location` only: run execution happens
   there (multiprocess executor). `dagster-daemon` sensors do not
   dial SQL sources over ODBC. The API already trusts the bundle
   plus webpki/native roots (`connector_probe.rs` `apply_mssql_tls`).

## Anchors (verified at `ea041b580`)

- `dagster/dispar_orchestrate/adapters/sql.py` `_mssql_connection_string` (~line 172): `Encrypt=yes;TrustServerCertificate=no;HostNameInCertificate=<host>`.
- `rust/crates/lakehouse-api/src/connector_probe.rs` `apply_mssql_tls`: API probe trusts configured CA — the parity target.
- `docker-compose.yml:39-68` `postgres-cert-init` (ends `cp -f /tls/ca.crt /ca/ca.crt`).
- `docker-compose.yml:632` API `CONNECTOR_TLS_CA_FILE`; `:955` API-only mount of `lakehouse_postgres_ca`.
- `docker-compose.yml:2480` `dagster-code-location` (depends_on at 2506, volumes at 2511, environment at 2542).
- `docker-compose.yml:4609` volume declarations (`lakehouse_postgres_ca`).
- `ops/g6/docker-compose.g6.override.yml:65-99`: gate-only precedent (env + mount + bundle-init service).
- `docs/CONFIGURATION.md:114`: `CONNECTOR_TLS_CA_FILE` row.

## Tasks

1. **cert-init stops overwriting operator certs.** In
   `postgres-cert-init`: `cp -f /tls/ca.crt /ca/stack-ca.crt` always;
   seed `/ca/ca.crt` from `/tls/ca.crt` only if absent
   (`test -f /ca/ca.crt || cp ...`). Comments say why (operator
   appends must survive redeploys; the API bundle file is the
   operator-extensible configured CA). Acceptance: on a fresh volume
   both files exist with the stack CA; on a volume whose `ca.crt`
   has extra appended certs, a re-run leaves `ca.crt` byte-identical
   and `stack-ca.crt` current. (Reasoned + compose config check;
   staging retest is the live proof.)
2. **`connector-ca-init` service.** Same pinned `postgres:16.15`
   image as `postgres-cert-init` (its `/etc/ssl/certs/ca-certificates.crt`
   bundle path is certain; no new image pull). `restart: "no"`,
   `depends_on: postgres-cert-init (service_completed_successfully)`,
   volumes `lakehouse_postgres_ca:/postgres-ca:ro` and new volume
   `lakehouse_connector_ca:/out`; command concatenates system bundle,
   `/postgres-ca/stack-ca.crt`, and `/postgres-ca/ca.crt` if present
   into `/out/ca-bundle.crt` (duplicate stack cert when `ca.crt` was
   seeded from it is harmless; say so in a comment). Declare
   `lakehouse_connector_ca` with a why-comment beside
   `lakehouse_postgres_ca`.
3. **`dagster-code-location` wiring.** `depends_on:
   connector-ca-init (service_completed_successfully)`; volume
   `lakehouse_connector_ca:/run/certs/connector:ro`; environment
   `SSL_CERT_FILE: /run/certs/connector/ca-bundle.crt` with a
   why-comment citing SEC-14 part B, the G6 gate precedent, and
   `LH-SRC-11-05`. Confirm the G6 override still wins for its own
   `SSL_CERT_FILE` key under compose merge (it must; gate unchanged).
4. **Docs.** `docs/CONFIGURATION.md` `CONNECTOR_TLS_CA_FILE` row:
   the orchestrator honours the same bundle via the combined file
   built at deploy; to add a private CA, append its PEM to
   `lakehouse_postgres_ca/ca.crt` volume file (survives redeploys
   after task 1) and re-run `docker compose run --rm
   connector-ca-init`, then recreate `dagster-code-location`.
   One paragraph/row edit, no new sections.

## Verification (developer, scoped — compose only, no Rust/Python touched)

- `mkdir` scratch env not needed: export throwaway SEC-18 values
  inline (`POSTGRES_PASSWORD=x RUSTFS_ACCESS_KEY=x RUSTFS_SECRET_KEY=x
  LAKEKEEPER_ENCRYPTION_KEY=x` plus the other must-set vars compose
  names) and run
  `docker compose --profile '*' config --quiet` — must pass.
- `docker compose --profile '*' config` spot-check: code-location
  shows the new volume, env, and depends_on; G6 override still
  parses (`docker compose -f docker-compose.yml -f
  ops/g6/docker-compose.g6.override.yml --profile '*' config --quiet`
  may need the gate's own env; report exactly what ran).

## Out of scope

- MSSQL adapter connection string (correct as-is), API probe TLS
  (already parity), PostgreSQL probe bundle content on staging
  (environment certs, separate observation), `dagster-daemon`
  mounts, keycloak/SSO overrides.

## After merge (planner, staging)

Deploy, confirm `connector-ca-init` completed and the combined
bundle contains the staging QA CA (re-append to `lakehouse_postgres_ca/ca.crt`
+ rerun init if a cert-init overwrite predates this fix), recreate
code-location via the deploy, then re-run the MSSQL wrongpw
connector: expect attempt 1 `sign_in_refused`, no retry. Only then
write `LH-SRC-11-05` Pass to Lark (diff shown first).

## Handoff

Developer (Muse Code, `muse-ember-1.1`), 2026-12-21. Branch
`fix/src-81-code-location-ca`, off `origin/main` (`ea041b580`), on top
of the plan commit (`d87a3d04e`). One PR slice. Not pushed; no PR
opened.

### Commits

| Task | Commit | What |
|---|---|---|
| 1–4 | this commit (`SRC-81 fix(compose): the orchestrator trusts the configured connector CA`) | `postgres-cert-init` writes the durable `stack-ca.crt` always and seeds `ca.crt` only when absent; new `connector-ca-init` service builds the combined bundle into the new `lakehouse_connector_ca` volume; `dagster-code-location` gains the `connector-ca-init` dependency, the read-only `/run/certs/connector` mount and `SSL_CERT_FILE`; `docs/CONFIGURATION.md` `CONNECTOR_TLS_CA_FILE` row updated |

Files changed: `docker-compose.yml`, `docs/CONFIGURATION.md`, and this
plan file (this handoff only). No Rust, Python or TypeScript changes.

### Commands run (compose only, throwaway SEC-18 values inline, no `.env` written)

```
cd /home/hv/lakehouse-src81 && POSTGRES_PASSWORD=x RUSTFS_ACCESS_KEY=x RUSTFS_SECRET_KEY=x LAKEKEEPER_ENCRYPTION_KEY=x LAKEHOUSE_DB_APP_PASSWORD=x LAKEHOUSE_DB_DAGSTER_PASSWORD=x LAKEHOUSE_DB_SOURCE_READER_PASSWORD=x CONNECTOR_SECRETS_KEY=x docker compose --profile '*' config --quiet
# exit=0 (no output)
```

```
cd /home/hv/lakehouse-src81 && POSTGRES_PASSWORD=x RUSTFS_ACCESS_KEY=x RUSTFS_SECRET_KEY=x LAKEKEEPER_ENCRYPTION_KEY=x LAKEHOUSE_DB_APP_PASSWORD=x LAKEHOUSE_DB_DAGSTER_PASSWORD=x LAKEHOUSE_DB_SOURCE_READER_PASSWORD=x CONNECTOR_SECRETS_KEY=x docker compose --profile '*' config 2>/dev/null | grep -E "SSL_CERT_FILE|connector-ca-init|/run/certs/connector" | sort -u
# exit=0; lines: `connector-ca-init:` (twice: service + depends_on),
# `SSL_CERT_FILE: /run/certs/connector/ca-bundle.crt`,
# `target: /run/certs/connector`
```

A parsed-YAML spot-check of the same rendered config confirmed:
`dagster-code-location` depends on `connector-ca-init`
(`service_completed_successfully`), its volumes include
`lakehouse_connector_ca` at `/run/certs/connector` read-only,
`connector-ca-init` uses the pinned `postgres:16.15` digest image with
`restart: "no"`, depends on `postgres-cert-init`, mounts
`lakehouse_postgres_ca:/postgres-ca:ro` and
`lakehouse_connector_ca:/out`, and top-level `lakehouse_connector_ca`
is declared.

```
cd /home/hv/lakehouse-src81 && POSTGRES_PASSWORD=x RUSTFS_ACCESS_KEY=x RUSTFS_SECRET_KEY=x LAKEKEEPER_ENCRYPTION_KEY=x LAKEHOUSE_DB_APP_PASSWORD=x LAKEHOUSE_DB_DAGSTER_PASSWORD=x LAKEHOUSE_DB_SOURCE_READER_PASSWORD=x CONNECTOR_SECRETS_KEY=x MYSQL_ROOT_PASSWORD=x CONNECTOR_MYSQL_PASSWORD=x MSSQL_SA_PASSWORD=x MARIADB_G6_ROOT_PASSWORD=x CONNECTOR_MARIADB_PASSWORD=x MONGO_G6_ROOT_USER=x MONGO_G6_ROOT_PASSWORD=x SFTP_G6_PASSWORD=x docker compose -f docker-compose.yml -f ops/g6/docker-compose.g6.override.yml --profile '*' config --quiet
# exit=0 (no output): the G6 override still parses with this change
```

```
cd /home/hv/lakehouse-src81 && POSTGRES_PASSWORD=x RUSTFS_ACCESS_KEY=x RUSTFS_SECRET_KEY=x LAKEKEEPER_ENCRYPTION_KEY=x LAKEHOUSE_DB_APP_PASSWORD=x LAKEHOUSE_DB_DAGSTER_PASSWORD=x LAKEHOUSE_DB_SOURCE_READER_PASSWORD=x CONNECTOR_SECRETS_KEY=x MYSQL_ROOT_PASSWORD=x CONNECTOR_MYSQL_PASSWORD=x MSSQL_SA_PASSWORD=x MARIADB_G6_ROOT_PASSWORD=x CONNECTOR_MARIADB_PASSWORD=x MONGO_G6_ROOT_USER=x MONGO_G6_ROOT_PASSWORD=x SFTP_G6_PASSWORD=x docker compose -f docker-compose.yml -f ops/g6/docker-compose.g6.override.yml --profile '*' config 2>/dev/null | grep -A2 -B2 "SSL_CERT_FILE"
# exit=0; shows `SSL_CERT_FILE: /etc/mssql-tls/ca.crt` — the gate's own
# key still wins under compose merge, as task 3 requires
```

Shell syntax of both init commands (`/bin/sh -n` over the parsed YAML
`command[0]` for `postgres-cert-init` and `connector-ca-init`): both
exit 0.

Task 1/2 logic simulated locally in a temp dir with the exact shell
fragments from the compose file (fake stack/system certs): fresh
volume seeds both `stack-ca.crt` and `ca.crt`; after appending an
operator cert to `ca.crt` and bumping the stack CA, a re-run leaves
`ca.crt` byte-identical (sha256 unchanged) with `stack-ca.crt`
current; the bundle concatenation yields
`SYSTEM + stack-ca.crt + ca.crt`. All assertions passed.

### Not verified

- `docker compose up` of the affected profile (would build/pull the
  Dagster image stack): not run. Per the plan's Verification section
  this slice is proven by `config` checks; the live proof is the
  staging retest under "After merge" (attempt 1 `sign_in_refused`, no
  retry), which only the planner runs.
- `connector-ca-init` building a real bundle from the pinned
  `postgres:16.15` image's `/etc/ssl/certs/ca-certificates.crt`:
  *not verified* by execution; reasoned from the pinned image (the
  plan's task 2 premise) plus the local concatenation simulation.
- Rust, Python and TypeScript checks: not run, correctly — this slice
  touches none of them (scoped verification per the plan).
