# Operations

This document covers running the backend stack locally with `docker
compose`, backing up/restoring Postgres, and the operational traps in this
codebase worth knowing about before you run it against real data.

## Dockerfile note: `rust/Dockerfile`

`docker-compose.yml` builds `lakehouse-api` from `rust/Dockerfile`. This
file used to fork into two competing versions — a committed
`rust/Dockerfile` pinned to `rust:1.85-slim` that never copied
`rust/migrations/` into the build context, and a separate
`rust/Dockerfile.api` that fixed the same clean-clone build problem —
they have since been converged onto this single file, and
`Dockerfile.api` is gone.

The old committed `rust/Dockerfile` broke a clean-clone build two ways:
`Cargo.lock` requires a toolchain matching the `rust-version` floor (see
the `rust-toolchain.toml` `channel` pin, which is what the workspace
actually builds with), and `sqlx::migrate!
("../../migrations")` in `lakehouse-store/src/lib.rs` embeds the
migrations directory at *compile* time, so it must exist in the build
context or `cargo build` fails outright. The current `rust/Dockerfile`
pins `rust:1.99.1-slim` to match `rust-toolchain.toml`, copies
`migrations/` into the build context before the build step, installs
`sqlx-cli`, and the image's `entrypoint.api.sh` passes its arguments to
the `lakehouse-api` binary. The entrypoint does **not** apply migrations
any more (`SEC-78`): the one-shot `lakehouse-db-migrate` service runs the
same image with the binary's `migrate` subcommand before the API starts —
see "Database roles" below.

## Local stack: what's in `docker-compose.yml`

```
scripts/compose.sh up --build
```

brings up the stack below. `scripts/compose.sh` is `docker compose` with
`GIT_SHA` set from the checkout: the API and the Dagster images must be
built with the same `GIT_SHA`, or the pipeline page cannot show op source
(`pipeline_source.rs::check_commit` refuses rather than show a file that
may not be the code that ran). A plain `docker compose` works, but builds
with `GIT_SHA=unknown`.

The stack:

| Service | Image | Purpose |
| --- | --- | --- |
| `postgres` | `postgres:16` | OLTP store (identity, governance, pipelines, connectors, alerts, ...) |
| `lakehouse-db-migrate` | built from `rust/Dockerfile` | One-shot: the same image as `lakehouse-api`, run with `command: ["migrate"]` — applies the schema migrations and creates the console's runtime role `lakehouse_app` with the OWNER's credentials, then exits; `lakehouse-api` starts only after it succeeded (`SEC-78`, see "Database roles" below) |
| `clickhouse` | `clickhouse/clickhouse-server:26.8` | Analytics store (catalog, overview, governance, dashboards, ...); also the Iceberg query engine once `DataLakeCatalog` is wired up in P1b |
| `lakehouse-api` | built from `rust/Dockerfile` | the axum API, port 8080 |
| `console` | built from `Dockerfile.frontend` | the Next.js console, port 3000 (REL-2 S1-T2) — waits for `lakehouse-api` to report healthy, and proxies `/api/*` to it |
| `rustfs` | `rustfs/rustfs:1.0.0-rc.4` | S3-compatible object store for the lakehouse warehouse (P1 infrastructure; not yet wired into `lakehouse-api`) |
| `rustfs-bucket-init` | `amazon/aws-cli:2.36.34` | One-shot: creates the warehouse bucket via the plain S3 API (`s3api create-bucket`) — never RustFS's admin API |
| `lakekeeper-db-init` | `postgres:16` | One-shot: creates Lakekeeper's own database on the existing `postgres` service |
| `lakekeeper-migrate` | `quay.io/lakekeeper/catalog:v0.13.3` | One-shot: Lakekeeper's own `migrate` subcommand against its database |
| `lakekeeper` | `quay.io/lakekeeper/catalog:v0.13.3` | Iceberg REST catalog (Rust, Apache-2.0); the only path for Iceberg writes — no path-based `IcebergS3` tables |
| `lakekeeper-warehouse-init` | `alpine:3.20` | One-shot (P1b): bootstraps the Lakekeeper server (`/management/v1/bootstrap`) and creates the `LAKEKEEPER_WAREHOUSE` warehouse against the RustFS bucket, with `sts-enabled: true` — required for Lakekeeper to vend real S3 credentials on `X-Iceberg-Access-Delegation: vended-credentials`; authenticates as the `admin` principal under R1 (see `docker-compose.yml`'s comment on this service and `lakehouse-iceberg::catalog`'s module doc) |
| `openfga-db-init` / `openfga-migrate` / `openfga` | `openfga/openfga:v1.8` | R1: Lakekeeper's authorization backend — own Postgres database, `openfga migrate` schema, `openfga run` (HTTP :8080, gRPC :8081). Distroless (no shell/curl), so it has no `healthcheck:` of its own — see `openfga-ready`, next |
| `openfga-ready` | `curlimages/curl:8.10.1` | R1: one-shot that polls `openfga`'s `/healthz` from a real shell image (see above) — everything downstream depends on THIS completing, not on `openfga` reporting healthy |
| `oidc-mock` | built from `ops/oidc-mock` | R1: mock OIDC discovery/JWKS/token issuer — Lakekeeper's only generic authentication mechanism is OIDC bearer tokens, and this stack has no other identity provider. Mints one long-lived token per principal at boot; **not a production identity provider** — see ADR 0011 |
| `lakekeeper-authz-init` (+ `-seaweedfs`) | `alpine:3.20` | R1: one-shot — self-registers every non-admin principal with Lakekeeper, then grants each the warehouse-scoped relations it needs (`docker-compose.yml`'s comment on this service has the full table; ADR 0011 has the rationale) |

Both data stores have healthchecks; `lakehouse-api` waits for both to
report healthy (`depends_on: condition: service_healthy`) before starting,
and since `SEC-78` it also waits for `lakehouse-db-migrate` to complete —
the migrations and the bootstrap-admin seed both need Postgres, and the
migrate run has to have finished before the API checks the schema it is
supposed to find. This is a start-order convenience, not a hard runtime
dependency — see "Postgres: unreachable is loud, a mismatched schema
refuses to start," below.

`lakehouse-api` carries a healthcheck of its own (`/health`, liveness), and
the `console` waits for it — so the console starts after the API can
answer. The API does not apply migrations any more (`SEC-78`), so nothing
starts while a migration is still running; the one-shot
`lakehouse-db-migrate` does that before the API starts. The console's
`/api/*` proxy target is baked into its image at build time
(`RUST_API_URL`, the `lakehouse-api` service's address on the compose
network); `CONSOLE_INTERNAL_URL` is the address the OTHER way round (the
console as the PDF renderer reaches it). It defaults to
`http://console:3000` (`REL-18`), so dashboard PDFs work without setting
anything; `RENDER_TOKEN_SECRET` is the one PDF setting a fresh install
still needs, and `sh ops/init-env.sh` generates it.

`rustfs`, `lakekeeper`, and their bootstrap jobs are **still not called
from any `lakehouse-api` route as of P6** — see the module map in
`docs/ARCHITECTURE.md`. The console surfaces Bronze by reading
`bronze_meta.*`/ClickHouse's `DataLakeCatalog`, not `lakehouse-iceberg`
directly. Neither RustFS nor Lakekeeper failing affects `lakehouse-api`'s
own boot or its Postgres/ClickHouse-backed routes.

`g1-test-runner`, `g3a-test-runner`, `g3-maintenance-test-runner`, and
`g4-test-runner` (plus their one-shot `*-source-init` companions) are CI
gate harnesses, not part of the running product — each proves one gate
(G1/G3a/G3/G4) from a clean stack and is invoked explicitly by name (`docker
compose run --rm <name>`), never by a plain `docker compose up`. See
`docs/plans/*-RESULT.md` for what each gate measured.

### ClickHouse 24.8 → 26.3 → 26.8: what changed and what was verified

Bumped to 26.3 because Iceberg reads via ClickHouse's `DataLakeCatalog`
need `clickhouse-server >= 26.2` (for `allow_database_iceberg`), then to
**26.8 LTS**, which materially changes what the Iceberg write and
maintenance paths can do — see
[`docs/plans/CLICKHOUSE-26.8-REMEASUREMENT.md`](plans/CLICKHOUSE-26.8-REMEASUREMENT.md)
for every finding re-run on 26.8, including the one that BREAKS the P4
maintenance job as originally written (`expire_snapshots` is now refused
for catalog-backed tables). Verified clean on the 26.3 bump, and the same
checks still hold on 26.8:

- All 7 `demo/clickhouse/*.sql` files (`01_databases.sql` through
  `07_meta.sql`) apply without error against a fresh 26.3 container —
  `clickhouse-client --multiquery < demo/clickhouse/NN_*.sql` for each,
  exit code 0, no DDL/DML syntax breakage across the version jump.
- The documented password-less local-dev login
  (`CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1` + empty `CLICKHOUSE_PASSWORD`)
  still works over the HTTP interface in 26.3 — `curl --user "default:"`
  against a **freshly created** container returns `200`. (During
  verification, a botched `docker restart` left a stale server process
  holding the listening ports while a second process failed to bind
  alongside it — that stale process gave misleading `REQUIRED_PASSWORD`
  errors that had nothing to do with the version bump. Recreating the
  container cleanly resolved it. If you ever see `REQUIRED_PASSWORD` with
  an empty `CH_PASSWORD` locally, recreate the container — `docker compose
  up -d --force-recreate clickhouse` — rather than `docker restart`.)
- `SET allow_database_iceberg = 1` is accepted (`allow_database_iceberg`
  is present in `system.settings` in 26.3).
- `cargo test --all-features` (see below) passes unchanged — no test in
  the workspace runs a live ClickHouse via testcontainers;
  `lakehouse-api`'s route tests point `CH_URL` at a dead upstream on
  purpose (`rust/crates/lakehouse-api/tests/common/mod.rs`), so response-
  shape assertions are exercised against fixtures/mocks, not a real
  server, and were unaffected by the bump.

Create `.env` first (`docker compose` auto-loads `.env` from the project
root) with `sh ops/init-env.sh`, which copies `.env.example` and fills the
secrets with generated values (see "No default credentials" below), then set
`AUTH_BOOTSTRAP_EMAIL`. Every non-secret variable has a safe local default.

### No default credentials (`SEC-18`)

`docker-compose.yml` carries no credential. These variables are must-set
(`${X:?}`): `docker compose` of any kind stops with a message naming the
variable while one is empty, whatever profile is active:

| Variable | What it is |
| --- | --- |
| `LAKEHOUSE_DB_DAGSTER_PASSWORD` | Dagster's instance database role (`lakehouse_dagster`) password (`SEC-78`). `dagster-db-init` sets it on every start, so a rotation applies on the next `up` of the `dagster` profile. Not the owner's, and not the console's |
| `POSTGRES_PASSWORD` | PostgreSQL password: the database OWNER's password. The `postgres` image itself reads it when the data directory is first created; after that it reaches only the operator-side services — `lakehouse-db-migrate` (the migrations and the console role's setup run with it), Lakekeeper's and OpenFGA's own services (init, migrate and runtime — they dial their own databases), the three Dagster services (Dagster's own instance database), the backup job and the gate runners. It is not in `lakehouse-api`'s connection string any more (`SEC-78`) |
| `LAKEHOUSE_DB_APP_PASSWORD` | the console's runtime database role's (`lakehouse_app`) password (`SEC-78`) — see "Database roles" below |
| `LAKEHOUSE_DB_SOURCE_READER_PASSWORD` | the password of the source role `lakehouse_source_reader` (`SEC-84`; `SELECT` and `REFERENCES` on the source schemas, no write and no `CREATE`), held by Dagster's code location and by the seeded connector. Not the owner's, and not the console's |
| `RUSTFS_ACCESS_KEY` / `RUSTFS_SECRET_KEY` | RustFS root key pair |
| `LAKEKEEPER_ENCRYPTION_KEY` | Encrypts what Lakekeeper stores in its own schema |

`CONNECTOR_PG_PASSWORD` falls back to `LAKEHOUSE_DB_SOURCE_READER_PASSWORD`
(the source role's — a connector that dials the console's own
database does so as `lakehouse_source_reader`, not as the owner and not as
the runtime role, `SEC-84`) and `CONNECTOR_S3_ACCESS_KEY` /
`_SECRET_KEY` fall back to the RustFS keys, never to a literal. `SEAWEEDFS_ACCESS_KEY` /
`SEAWEEDFS_SECRET_KEY` are used only by `--profile seaweedfs`; compose
interpolates the whole file whatever profiles are active, so `${X:?}` there
would stop a default `up` that never starts SeaweedFS. They default to
empty and `seaweedfs-iam-init` (which the whole profile waits on) exits 1
while either is empty. `AUTH_BOOTSTRAP_PASSWORD` empty means no admin is
seeded. `.env.example` holds none of these values, so copying it as it is
does not start the stack; `sh ops/init-env.sh` writes a `.env` with generated
values (mode 600, refuses to overwrite an existing `.env`, prints variable
names only). Anything that runs `docker compose` without a `.env` (a CI job,
a gate, `docker compose --profile '*' config --quiet`) must export these
variables first; the CI jobs write CI-only throwaway values.

**Upgrading an install that relied on the old defaults.** Its data was
created with the old values, so keep them first and rotate on purpose:

1. Before pulling this change, put the values the stack runs with into
   `.env`: `POSTGRES_PASSWORD=lakehouse`, `RUSTFS_ACCESS_KEY=rustfsadmin`,
   `RUSTFS_SECRET_KEY=rustfsadmin`,
   `LAKEKEEPER_ENCRYPTION_KEY=this-is-not-a-secure-key-change-me` (and the
   SeaweedFS pair `seaweedfsadmin` if you use that profile). Do not run
   `ops/init-env.sh` over an existing stack: new values do not match the
   existing volumes (PostgreSQL reads its password only when the data
   directory is first created; a new Lakekeeper key cannot decrypt what is
   stored).
2. `docker compose up -d` as before. Nothing is recreated with a new value.
3. Rotate afterwards, one at a time: change the PostgreSQL role password
   inside the database (`ALTER ROLE ... PASSWORD`) and then `.env`; for the
   object store, change the key in RustFS and `.env` together; the
   Lakekeeper encryption key is not rotated in place (re-register the
   warehouse storage credentials after changing it). Rotation is not done
   by this change.

### RustFS: failure mode

RustFS is the default self-hosted S3-compatible object store (MinIO is
explicitly not a supported target). If it's down: the `rustfs-bucket-init`
one-shot job fails and the warehouse bucket is never created (surfaces as
a non-zero exit / crash-loop on that container, visible in `docker compose
ps`); once P1b wires up `lakehouse-iceberg`, Iceberg reads/writes fail
closed with connection errors from the `object_store` client. It does not
affect `lakehouse-api`'s own boot — nothing in this phase makes RustFS a
hard startup dependency for the API.

### Lakekeeper: failure mode

If Lakekeeper is down: its own REST endpoints (`/catalog/v1/*`,
`/management/v1/*`) are unreachable, so once P1b wires up
`lakehouse-iceberg`, every Iceberg catalog operation (create table, commit
snapshot, list tables) and any ClickHouse `DataLakeCatalog` database
pointed at it fail closed. It does not affect `lakehouse-api`'s own boot
or its existing Postgres/ClickHouse-backed routes, which have no
dependency on Lakekeeper in this phase.

### OpenFGA: failure mode

OpenFGA is Lakekeeper's authorization-relation store (ADR 0011) — core,
not profile-gated. If it's down (or `openfga-migrate`/`openfga-ready`
never complete): `lakekeeper-migrate` cannot write Lakekeeper's own
authorization model into the store and fails outright, so `lakekeeper`
itself never becomes healthy (it depends on `openfga-ready`, not just
`openfga` reporting started) and nothing downstream of it — every
`lakekeeper-*-init` job, every Bronze writer, ClickHouse's and Trino's
Iceberg read/write paths — starts either. This is a hard, visible failure
at bring-up, not a degraded mode: a plain `docker compose up` will not
finish coming up with OpenFGA down. Once the stack IS up, OpenFGA going
down mid-run makes every *new* authorization check Lakekeeper performs
fail (existing, already-open connections and already-cached decisions are
unaffected until Lakekeeper needs to check again).

`openfga` publishes no host port by default (PR #33 review, blocker 2) —
it has no authentication of its own, and its Management-API-shaped grant
interface is meant to be reached through Lakekeeper's own
`/management/v1/permissions/...`, not directly. If you need to inspect it
directly for debugging, use `docker compose exec` or attach a one-off
container to the compose network rather than republishing
`OPENFGA_HTTP_HOST_PORT`/`OPENFGA_GRPC_HOST_PORT`.

### oidc-mock: failure mode

`ops/oidc-mock` is the mock OIDC issuer every principal in this stack
authenticates through (ADR 0011) — also core, not profile-gated. If it's
down: `lakekeeper` never becomes healthy (it depends on `oidc-mock`
reporting healthy, since `LAKEKEEPER__OPENID_PROVIDER_URI` points at it
and Lakekeeper needs its discovery/JWKS documents to validate any bearer
token at all), so the same downstream failure as OpenFGA-down applies.
Once up, if `oidc-mock` goes down mid-run: every pre-minted token already
on the `lakehouse_oidc_tokens` volume keeps working (Lakekeeper validates
signatures against JWKS it already fetched; nothing re-fetches per
request), but ClickHouse's `oauth_server_uri` calls to `/token` start
failing, which breaks ClickHouse's `DataLakeCatalog` Iceberg read path the
next time it needs a fresh token — this is the one caller in this build
that actually depends on `oidc-mock` staying up, not just having started
once (see ADR 0011's "what a real IdP swap has to account for" for why
this is a real gap, not just a mock-specific one).

`oidc-mock` publishes no host port by default (PR #33 review, blockers 1
and 2) — it holds the private key that everything else's token
verification trusts, and (before this review) its `/token` endpoint could
mint an admin-bypass token for anyone who could reach it with no
credential. Reach it via `docker compose exec` or a container on the
compose network for debugging, not by republishing `OIDC_MOCK_HOST_PORT`.

#### oidc-mock: token lifetime

The tokens the mock pre-mints live on the `lakehouse_oidc_tokens` volume,
and that volume is PERSISTENT: they survive a container restart and every
deploy. They are therefore **replaced** when they get close to expiring —
`mint_tokens` re-mints a principal whose token has expired or that expires
within `TOKEN_REFRESH_MARGIN_SECONDS` (7 days), and a background thread
runs that check hourly. A replaced token is not revoked: the old one stays
valid until its own `exp`, and the `sub` claim (the identity Lakekeeper's
grants were given to) never changes.

This is what the volume did NOT do: a token volume that is only ever
written when it is first created keeps the tokens it minted that day, and
they expire on their own `exp` with nothing replacing them. On the staging
VM that expiry was **2026-12-05 07:04 UTC**, and the one-shot init jobs
that read `admin.jwt` off the volume (`lakekeeper-warehouse-init`,
`lakekeeper-authz-init`) would have failed from that moment on — `admin`
is the one principal the on-demand `/token` endpoint refuses to mint, so
there was no way to renew it without touching the volume by hand.

If the mock is replaced with a real IdP, none of this applies — see ADR
0011's "what a real IdP swap has to account for".

### SeaweedFS (opt-in, P2 — storage-compatibility matrix only)

`seaweedfs`, `seaweedfs-bucket-init`, and
`lakekeeper-warehouse-init-seaweedfs` are the P2 proof that the RustFS
dependency is a genuine boundary, not an assumption: the exact same G1
integration suite runs against SeaweedFS by env/config change only, no
code diff (`docs/STORAGE-COMPATIBILITY.md`). None of these three services
start on a plain `docker compose up` — they exist purely so the matrix can
be re-run; RustFS remains the default target for every other profile
(`dagster`, `trino`). **Failure mode:** if SeaweedFS is down while its
services are the active target, the same failure shape as RustFS applies —
`seaweedfs-bucket-init` fails to create the warehouse bucket, and any
Iceberg client pointed at it (currently only the G2 test runner; no
`lakehouse-api` route uses either object store directly as of P6) gets
connection errors from `object_store`. It does not affect
`lakehouse-api`'s own boot.

### Trino-as-cron (opt-in, `trino` profile — P4, ADR 0009)

`trino` (a single-node coordinator with exactly one catalog, `iceberg`,
pointed at the same Lakekeeper/RustFS-or-SeaweedFS backend every other
Bronze consumer uses) and `trino-maintenance-cron` (a loop running `ALTER
TABLE iceberg.bronze."<table>" EXECUTE optimize` against every Bronze table
on a `TRINO_CRON_INTERVAL_SECONDS` cadence, default 6h). Added because
measurement showed **zero working in-engine small-file compaction exists
on ClickHouse 26.3** — `remove_orphan_files` doesn't exist for Iceberg
tables and `OPTIMIZE` fails at runtime with an HTTP 403 against a
catalog-registered table (`docs/plans/G3-RESULT.md`). Neither service
starts on a plain `docker compose up`; both are behind the `trino` profile,
matching every other opt-in profile in this stack (`dagster`, `seaweedfs`).
**Failure mode:** if `trino`/`trino-maintenance-cron` are down (or the
`trino` profile is simply never enabled), Bronze small-file compaction does
not happen at all — files accumulate unbounded from CDC/dlt writes, and
query planning time over Bronze degrades (measured ~15-20x at a 20-file/
partition synthetic load vs. a 1-file/partition control). This is a real
operational requirement, not a nicety, for any deployment taking CDC-rate
or dlt-batch writes into Bronze at meaningful volume — see ADR 0009. It
does not affect `lakehouse-api`'s own boot or any of its existing routes;
`dagster/dispar_orchestrate/maintenance.py`'s snapshot expiry chain
(default 7-day retention floor, OPS-1) requires Trino because ClickHouse 26.8
refuses `expire_snapshots` on catalog-backed tables. If the `trino` profile is
down or unconfigured, snapshot expiry logs a warning and skips cleanly, leaving
snapshots unexpired without failing the maintenance job.

### Change capture: Kafka and Kafka Connect (opt-in, `cdc` profile — `SRC-4`, ADR 0016)

`kafka` (one KRaft broker) and `kafka-connect` (Debezium's distribution, one
worker for every change-capture connector), both pinned by tag and digest, with
no published ports: Kafka Connect's REST API can start any connector class and
has no authentication, so it is reachable only inside the compose network. Start
them with `--profile cdc` and set in `.env`:

- `KAFKA_CONNECT_URL=http://kafka-connect:8083` (the API is the worker's only
  client: it creates, pauses, resumes and deletes a connector when a person
  saves, pauses, resumes or deletes it in the console);
- `CDC_KAFKA_BOOTSTRAP=kafka:9092` (the Dagster applier reads the topics and
  writes Bronze).

`MySQL`, `SQL Server` and `Oracle` connectors also keep a schema-history topic on the
broker, so the API needs `CDC_KAFKA_BOOTSTRAP` too (compose passes it to both).
An `Oracle CDC` source needs `ARCHIVELOG` (a restart of the database), minimal
supplemental logging and a common user with Debezium's documented LogMiner grants;
the connection test lists what is missing, with the commands. Archived redo logs must
be kept as long as a stopped connector may need to catch up. Oracle's JDBC driver is
in the pinned `kafka-connect` image: nothing is downloaded. The Oracle setup checks
are read by the orchestrator over an **unencrypted** session limited to the data
dictionary (an owner-signed exception to `SEC-14`, 2026-10-31); the connector itself
requires Oracle native network encryption unless its TLS mode is "Disable". The
old `ORACLE_CDC_LOGMINER_ENABLED` setting is gone: nothing read it since slice 2.
Both unset means change capture is off: a change-capture connector answers
`supported: false` and nothing is started. The source password never appears in
a connector's JSON: `lakehouse-api` writes it to `/run/cdc-secrets/<connector id>`
on the `lakehouse_cdc_secrets` volume (tmpfs, memory only, read-only in
`kafka-connect`) and the connector names the file. After a restart of the stack
the volume is empty and the API rewrites every file at start and on every
provisioning call. Needs `postgres` with `wal_level=logical` (the compose
default). **Failure modes:** if `kafka-connect` is down, capture stops while the
source's replication slot keeps pinning WAL at its last `restart_lsn` (R5), which
is why slot lag and WAL retention are first-class metrics
(`dagster/dispar_orchestrate/replication_metrics.py`, `GET
/api/governance/replication`, System status > "Live change capture",
`/health#change-capture`); if the applier is
down, changes wait in the topics, which the broker keeps 7 days
(`KAFKA_LOG_RETENTION_HOURS`), then are gone, and a connector deleted in the
console leaves its topics to that retention. The two services use about
1.2 GiB together (`docs/plans/SRC-4-RESULT.md`). The fixed `debezium-server` demo
pipeline that this replaces is gone, with `ops/debezium/` and the
`debezium-properties` route. A deployment upgraded from it keeps the Lakekeeper
`debezium` principal and its warehouse grant (nothing removes them); once no
older stack uses them they can be revoked by hand.

**MongoDB change capture (`SRC-4` slice 5).** Needs a MongoDB **replica set** (change streams do not exist on a
standalone server) and a user with the `read` role on the captured database; sharded clusters are not supported.
Nothing to add to the stack: the same `kafka-connect` worker runs it (the MongoDB connector ships in its image).
The connector takes one host, which must be a member of the replica set that change streams can be read from; the
connection string is built from it and the replica set name, always with `directConnection=true`, and holds no
password. The worker needs the source's CA in its trust store for `verify-ca`, `verify-full` and also `require`.
The connection test and the collection list run in the orchestrator (`dagster-code-location` must reach the host).

**Lag and its alert (`SRC-4` slice 4).** The Dagster sensor `cdc_apply_sensor` posts every
change-capture connector's per-table backlog to the API every 30 seconds (paused and failed
connectors too), and the applier posts the source time of the last change it applied after each
batch (`POST /api/connectors/{id}/capture/observations`, the `INGEST_SERVICE_TOKEN` identity). The
API turns those into the lag the connector's Change capture tab shows and sends the
`connector_lag` alert (limit per connector, 1 to 1440 minutes, default 15, set with `PUT
/api/connectors/{id}/lag-limit` or on the tab). Add an alert rule of kind `connector_lag` (Alerts)
or nobody is told. **Failure mode:** with the orchestrator down nothing posts, so no lag alert
fires and the tab reads "Not known since <time>" after two minutes; monitor the code location
itself. A connector a person paused is not evaluated: an alert already open stays open until the
connector is resumed and its lag is evaluated again.

**DNS gotcha found during verification:** on a host whose own
`/etc/resolv.conf` carries a DNS search domain (VPN/corporate DNS,
Tailscale MagicDNS, etc.), that suffix leaks into every container's
`resolv.conf`, including `lakekeeper`'s. Lakekeeper's Rust DNS resolver
does not fall back to the bare name the way glibc-based images (e.g. the
`postgres:16` image used by `lakekeeper-db-init`/`lakekeeper-migrate`) do,
so `postgres` gets expanded to `postgres.<search-suffix>`, NXDOMAINs, and
the `lakekeeper` container exits immediately with `error communicating
with database: failed to lookup address information: Temporary failure in
name resolution` — then restart-loops. `docker-compose.yml` sets
`dns_search: ["."]` on the `lakekeeper` service specifically to prevent
search-domain expansion; this was reproduced and confirmed as the fix
during P1a verification.

### Dagster (opt-in, P3)

Behind the `dagster` compose profile — never starts on a plain `docker
compose up`. Brings up `dagster-db-init` (one-shot: creates Dagster's own
`dagster` database on the existing `postgres` service), `dagster-code-location`
(a gRPC server serving `dispar_orchestrate.definitions`, built from
`dagster/Dockerfile` — see ADR 0005), `dagster-webserver` (GraphQL API +
UI, container port `3000`), and `dagster-daemon` (schedules/sensors/run
queueing).

**How many steps the code location runs at once**
(`DAGSTER_MULTIPROCESS_EXECUTOR_MAX_CONCURRENT`, compose default `2`). The
code location's multiprocess executor defaults to the CPU count of the machine
(`multiprocessing.cpu_count()`), and every step it runs is a spawned Python
process of its own (~235 MB RSS). On the 8-vCPU staging VM that was eight
steps at once: the container was measured at 1012 MiB and 268% CPU while
`bronze_maintenance_job` fanned out over its 513 bronze tables — and a deploy
running `cargo build --release` on the same 8 cores starved next to it until
the build stalled. Two keeps every table in the fan-out and bounds the
footprint; the host cannot give the VM more RAM (the Proxmox host is at 96% of
its 62 GiB), so the bound comes from here. Raise it in `.env` on a machine
with more cores to spare.

**The Dagster UI is published on the host's loopback only**
(`127.0.0.1:${DAGSTER_WEBSERVER_HOST_PORT:-3001}:3000`, REL-2 S4b review
round 4, D23). Its UI has no sign-in: anyone who can reach the port can
launch runs. Nothing outside the compose network needs it — the API and
the jobs reach the GraphQL API in-network, at
`http://dagster-webserver:3000/graphql` — and the default port `3001`
keeps it clear of the console's `3000`. An operator reaches the UI
through an SSH tunnel:

```bash
ssh -L 3001:127.0.0.1:3001 <host>   # then open http://127.0.0.1:3001
```

Put `DAGSTER_URL` in `.env` — do **not** rely on prefixing it onto a single
command:

```bash
# .env
DAGSTER_URL=http://dagster-webserver:3000/graphql
```
```bash
scripts/compose.sh --profile dagster up -d --build \
  lakehouse-api dagster-code-location dagster-webserver dagster-daemon
```

`lakehouse-api`'s own compose default is the in-network service name
(`http://dagster-webserver:3000/graphql`, `REL-19` review R1), so with the
`dagster` profile up the API reaches the webserver without any setting at
all. Without that profile the name does not resolve, so the same routes
still answer `503` — the degradation the API is built for (see the service
definition's comment).

**Why `.env` and not a one-off `VAR=… docker compose up`:** a later
`docker compose run` (for example the `g3a-test-runner`) re-creates
`lakehouse-api` as part of resolving its `depends_on` chain. A value that
existed only in the environment of the earlier `up` invocation is not
present for that re-creation, so the container comes back on compose's
default and every Dagster-backed route silently reverts to `503`. This was
observed as `GET /api/governance/audit` returning
`503 {"error":"Error: fetch failed"}` mid-way through an otherwise-passing
G3a run — the ingest itself succeeded, so the symptom appears only on the
routes that reach Dagster, not on the ones that read ClickHouse. (Back
then the default was the deliberately-unreachable
`http://dagster.invalid:13030/graphql` placeholder; since `REL-19` review
R1 it is the in-network name, so a re-creation finds the webserver again —
but an operator who points `DAGSTER_URL` somewhere else still needs the
line in `.env`.)

**Failure mode:** if `dagster-webserver`/`dagster-code-location` are down,
`lakehouse-dagster::DgClient` calls fail exactly the way they already do
when `DAGSTER_URL` points nowhere — `GET /api/pipelines` returns `503`,
`POST /api/pipelines/{id}/trigger` returns `503`. Nothing in this phase
makes Dagster a hard dependency for `lakehouse-api`'s own boot.

**The G3a acceptance test** (`ops/g3a/g3a_test.py`, `docs/plans/
LAKEHOUSE-FOUNDATION-PLAN.md` §3) runs inside the compose network via the
`g3a-test-runner` service, the same reason `g1-test-runner` does: the dlt
pipeline (`dagster/dispar_orchestrate/dlt_pipeline.py`) resolves
`rustfs`/`lakekeeper` by their compose-internal names, which only resolve
from inside this network.

```bash
# From a clean stack, project name your own scratch value:
DAGSTER_URL=http://dagster-webserver:3000/graphql \
  docker compose -p <project> --profile dagster up -d --build \
    lakehouse-api dagster-code-location dagster-webserver dagster-daemon \
    g3a-source-init
docker compose -p <project> --profile dagster run --rm g3a-test-runner
docker compose -p <project> down -v   # tear down when done
```

**`LAKEKEEPER_BASE_URI` gotcha, specific to dlt/pyiceberg (not just
ClickHouse's DNS quirk above).** pyiceberg's `RestCatalog` honors the
canonical catalog URI Lakekeeper reports in its own `/v1/config` response
(driven by `LAKEKEEPER__BASE_URI`) for every subsequent call, and so does
the Rust client `iceberg-catalog-rest` the API itself uses. Both defaults
are therefore the in-network name (`http://lakekeeper:8181`, `REL-19`
review R1): the clients of this stack all run inside the compose network,
and a client that is handed `http://localhost:8181` fails there — measured
on a running stack with only the advertised URI changed:
`GET /api/lakehouse/namespaces` answers 503 ("lakehouse catalog
unavailable") and `POST /api/gold/export/{mart}` answers 500 ("The catalog
request failed"), because the client switched to the advertised
`localhost:8181` (`error sending request for url
(http://localhost:8181/catalog/v1/.../namespaces)` in the API log). With the
in-network value: 200 and 200. A client on
the HOST (a `pyiceberg` run outside the network, the G1 test in its
host-side form) needs the host mapping instead: set
`LAKEKEEPER_BASE_URI=http://localhost:8181` in `.env` before
`docker compose up`. The same reasoning is why `.github/workflows/
ci.yml`'s jobs and `.env.staging` name the in-network value explicitly.

### Pipeline-failure alerts (plan 1e)

`dagster/dispar_orchestrate/pipeline_events.py`'s `run_failure_sensor`
fires on every failed run in this code location (including
`alerts_run_job`, `bronze_ingest_job`, etc.) and POSTs
`{"runId": "...", "jobName": "authored__<id>"}` to
`POST /api/pipelines/events/run-failed`. The handler resolves
`jobName` through the runnable-pipeline list, asks Dagster to confirm
`status == "FAILURE"`, dedupes by `(run_id, kind="failure")` in the new
`pipeline_run_event` table (migration `0049`), then evaluates
`pipeline_failure` alert rules — each scoped to one pipeline id or `*`.

**Both `lakehouse-api` and the Dagster code location must have
`PIPELINE_RUN_TOKEN` set to the same value.** Without it the sensor
posts nothing and no failure alert fires (degraded-honest: the sensor
logs through `context.log.info` instead). Without it on the API side
the orchestrator service identity is never seeded, and the handler
refuses the request as unauthorized. This is the same
`PIPELINE_RUN_TOKEN` gating `GET /api/pipelines/runnable` for
`authored_factory.py` (already required for the dagster profile).
`docker-compose.yml`'s `dagster` profile passes the same `${PIPELINE_RUN_TOKEN:?}`
to both services — leaving it unset in `.env` makes the stack refuse to start.

**Dedup guarantees** rest on the `(run_id, kind)` primary key in
`pipeline_run_event`: a sensor retry sees `false` from
`record_pipeline_run_event` and the handler short-circuits with
`{"matched": 0, "reason": "run already alerted; sensor retry ignored"}`,
so no rule fires twice. The same table is reused by the kinds plan 1f
adds (`slow`, `volume_drop`, `late`); `record_pipeline_run_event` is
the only writer for them.

### Pipeline SLA, Late, and Volume-drop alerts (plan 1f)

`dagster/dispar_orchestrate/pipeline_events.py`'s `run_status_sensor`
(filtered to `DagsterRunStatus.SUCCESS`, `default_status=RUNNING`,
named `pipeline_run_finished_sensor`) fires on every successful run
in this code location and POSTs the same `{"runId": ..., "jobName":
...}` shape to `POST /api/pipelines/events/run-finished`. The handler
resolves `jobName` through the runnable-pipeline list, asks Dagster
to confirm `status == "SUCCESS"` and to return the run's
`endTime`, dedupes by `(run_id, kind="slow")` / `(run_id,
kind="volume_drop")`, then computes:

* **slow** — `overDuration(run.duration_seconds, sla.max_duration_seconds)`.
  `None` when the SLA is unset or the run is still in flight; `true`
  only when the duration is strictly over `maxDurationSeconds`. Each
  pipeline's runs are exposed as `overDuration` on the run payload.
* **volume_drop** — for each completed run, look at the median
  `materialization_rows` across the previous 5+ completed runs of the
  same job. `None` when the prior sample is below 5 (the rule is
  `skipped`, never fired or silent). `true` when the current rows are
  strictly under half the median.

Each rule of kind `pipeline_slow` / `pipeline_volume_drop` with
`pipeline = <id>` (or `*` for the wildcard rule) is then evaluated,
with `record_pipeline_run_event` doing the same `(run_id, kind)`
dedupe as the failure alert above.

**Per-pipeline SLA** lives in the new `pipeline_sla` table (migration
`0050`), one row per `pipeline_id`, with optional
`max_duration_seconds` and `late_after_seconds`. The `PUT
/api/pipelines/{id}/sla` route is the only writer; `GET` returns the
row or `404` (so the UI can distinguish "no SLA yet" from a degraded
backend). Both fields are validated positive at the handler (the
database CHECK is defense in depth). Each pipeline row's payload
gains an `sla` block (the full record with `null` for unset
thresholds) and a `slaOk` flag derived from `overDuration` on the
latest run.

**Late pipeline alerts** are evaluated inside the `/api/alerts/run`
op (not the sensor path) because "now" depends on the clock at the
moment of evaluation, not at run time. For each `pipeline_late` rule
whose `pipeline` matches `pipeline_id`, the op loads the SLA's
`late_after_seconds` and the pipeline's last successful run time, and
fires `true` only when the gap is strictly over the threshold. With
no SLA or no last success, the rule is `unsupported` and is recorded
in the alerts run's per-rule output. Like the run-finished path,
`record_pipeline_run_event` dedupes by `(run_id, kind="late")` — but
"run id" here is a per-rule invariant for now (we always pass the
latest known run id), so dedupe is conservative; future work may
attach a clock-based key.

### Pipeline dependencies (plan 2a)

An authored pipeline can list upstreams in its `dependsOn` field on create
and update. Each entry must be an existing authored pipeline id or a
`Dagster` job name the orchestrator currently lists (for example
`ingest_job`); the list holds at most 10 entries. A self-reference or a
cycle across authored pipelines is refused with `400`, and the message
names the offending id. `Dagster` jobs are excluded from the cycle walk —
they declare no `dependsOn`, so they cannot close one.

Semantics are **ALL**, not any: the sensor fires after a `SUCCESS` run of
one upstream, but the downstream is requested only when *every* upstream
has a `SUCCESS` run that finished after the downstream's own most-recent
run started. A downstream whose latest run is `QUEUED` or `NOT_STARTED`
is NOT the same as "no run yet" -- the queued run is the previous chain
launch still in flight, so the sensor waits for it to actually start before
firing again (no double-launch). A downstream with NO run history yet
(first-ever chain tick) does fire on a fresh upstream success, but the
ALL check STILL runs -- an upstream that has never succeeded is
`SkipReason`-named, never silently bypassed. Each downstream gets a
run-status sensor named `authored__<id>_after`, `default_status=RUNNING`
so a chain never ships silently stopped, and its `run_key` is the SORTED
tuple of every upstream's latest SUCCESS run id
(`"authored-deps:run-a-1,run-b-1"`), so two ticks that see the same set
of upstream successes ask the daemon for the same downstream launch
exactly once (the daemon's own dedup keeps the second tick from
launching a second downstream run). A `paused` pipeline contributes NO
sensor; `routes::pipelines::authored_status` also stops the stored
sensor next to the schedule when pausing a chained pipeline, so the
chain truly goes quiet (Dagster keeps sensor state across a reload).

**Two upstreams are per table, not per job (DATA-19, BLD-4).** The
newest `SUCCESS` run of the job is the right freshness anchor for every
other upstream, but it is the wrong one for the two ingestion jobs,
because both load a Bronze table and are shared by every table they
touch:

- `file_ingest_job` loads ONE uploaded file into ONE table per run, so
  the anchor is the newest successful run whose config names the
  pipeline's own source table (DATA-19).
- `ingest_job` loads EVERY selected object of ONE connector in a run,
  and is the SAME job for every connector, so its run config names a
  connector and not any table. The anchor is the newest successful run
  that MATERIALIZED the pipeline's own source table -- the asset key
  each loaded object records inside its run (BLD-4).

So a load of a different table never fires such a pipeline, however
recent it is, and the `SkipReason` names the table it was waiting for.
Both upstreams are accepted only on a pipeline whose source is `bronze`
(`routes::authored_pipelines::validate_per_table_upstream`, one rule
run from create, update and restore): on any other source the chain
would be wired and could never fire, so it is refused at save time with
the job's own message, and a row stored before the rule waits with the
same reason. The window each walk reads is bounded
(`PER_TABLE_UPSTREAM_SCAN_LIMIT`, 20 materializations/runs), so a source
table that has not loaded in its last 20 materializations (`ingest_job`)
or runs (`file_ingest_job`) waits rather than anchoring on a run older than
that.

**Where the skip reason shows.** `GET /api/pipelines/{id}/schedule-ticks`
merges the pipeline's schedule ticks with the `authored__<id>_after`
sensor's ticks. Every tick carries `kind: "schedule"` or `kind: "sensor"`;
a sensor tick that did not launch carries the `SkipReason`, naming the
upstream that is still behind. This is the surface for "why hasn't my
downstream run."

**When it takes effect.** Editing `dependsOn` is picked up when the code
location reloads — the authored update asks the orchestrator to reload, and
the factory rebuilds the sensors from `GET /api/pipelines/runnable`. A
draft has no job and is not rebuilt; its chain arms when it goes `ready`.

**Editing the chain (PR #57 review F1.8).** A save that does NOT include
`dependsOn` keeps the stored chain (the write uses `COALESCE`); an
explicit `dependsOn: []` clears it. Pre-fix every save wrote `[]`,
erasing every author-wired upstream in one round trip. The route-level
pair (`routes::authored_pipelines::update`) proves both directions
against a real `sqlx::test` Postgres.

### Uploaded files (DATA-9, ADR 0014)

A person uploads a CSV or TSV file from the console (`/connectors/upload`);
the API stores it, and a Dagster run (`file_ingest_job`) loads it into a raw
Iceberg table. What that asks of the operator:

- **The files are kept and they grow the bucket.** Each original file is
  stored in the warehouse bucket (`LAKEHOUSE_WAREHOUSE_BUCKET`, default
  `lakehouse-warehouse`) under `uploads/<tenant id>/<upload id>`, with a short
  extension when the file name had one. It stays until someone deletes the
  upload from "Uploaded files"; deleting an upload removes the file and its
  entry, never the table it became. Nothing else removes them: there is no
  expiry and no quota, so storage grows with every upload (up to 50 MB each).
- **The API needs a storage credential, and nothing else.** On the compose
  stack the `lakehouse-api` service passes the three settings the upload
  store and the RustFS health probe read. You set two: `UPLOAD_S3_ACCESS_KEY`
  and `UPLOAD_S3_SECRET_KEY`, dedicated names that are never RustFS's own
  `RUSTFS_ACCESS_KEY`/`RUSTFS_SECRET_KEY` (ADR 0002 Addendum 2) and have no
  default. `CH_RUSTFS_S3_ENDPOINT` (default `http://rustfs:9000`),
  `RUSTFS_ACCESS_KEY_SECRET_REF` (default `env:UPLOAD_S3_ACCESS_KEY`) and
  `RUSTFS_SECRET_KEY_SECRET_REF` (default `env:UPLOAD_S3_SECRET_KEY`) only
  need setting to override those defaults. Left empty, `POST /api/uploads`
  answers 503 "Upload storage is not configured.", nothing is stored, and
  the RustFS health tile reads "unknown". The API container takes its
  endpoint from `CH_RUSTFS_S3_ENDPOINT`, not from the host-facing
  `RUSTFS_S3_ENDPOINT` of `.env`.
  Least privilege: the credential needs read, write and delete on the
  warehouse bucket's `uploads/` prefix and nothing else of the API's; where
  your store supports per-prefix policies, restrict it to that prefix, and
  otherwise to the warehouse bucket. The RustFS health probe lists the
  bucket root (`client.list_with_delimiter(None)`), so a credential limited
  to `uploads/` can store files but would show that tile as failing; that is
  the cost of the narrower grant, not a fault. Whether the pinned RustFS can mint
  such an identity is the open question `docs/CONFIGURATION.md` records
  under `CONNECTOR_S3_ACCESS_KEY`; for a throwaway local stack you may set the two
  to the same value as `RUSTFS_ACCESS_KEY`/`RUSTFS_SECRET_KEY`. A
  `docker compose up` with these settings was not run for this document.
- **`ICEBERG_QUERY_DB` must be set**, because a load into a table name that
  does not exist yet first asks ClickHouse whether the name is free. Compose
  defaults it to `icecat_api`. Unset, the load is refused with 503 "Uploads
  need ICEBERG_QUERY_DB to be set, so the API can check that a table name is
  free. Nothing was loaded."
- **The load needs the orchestrator.** `file_ingest_job` is registered in
  the code location (`dispar_orchestrate.definitions`), which runs under the
  `dagster` compose profile (see "Dagster (opt-in, P3)"). With the orchestrator
  down, "Load" answers 503 "The orchestrator could not be reached, so the load
  was not started." The job reads the stored file and writes the table
  with the settings the code location already has for Bronze ingest; uploads
  add no setting to `docker-compose.yml`, `.env.example` or `config.rs`
  (`git diff 98aaa64 -- docker-compose.yml .env.example
  rust/crates/lakehouse-api/src/config.rs` is empty on this branch).
- **A reverse proxy in front of the console must allow a request body of at
  least 51 MB** (the 50 MB file plus the multipart form around it; the API
  accepts 50 MiB + 1 MiB on this one route and keeps axum's 2 MB default on
  every other). `POST /api/uploads` has a five-minute request deadline, a
  bound for a slow link and not a measurement. A 50 MB upload through the
  console's `/api` rewrite and through a proxy was **not verified**.
- **Who can use it.** `connector:manage` on every upload route (Data Engineer,
  Platform Admin). No role was added or changed. In an install with several
  tenants, an upload and its table name belong to the uploader's tenant; the
  table appears in the shared catalog, which only the tenant that owns the
  catalog sees.

### Schema versions of Silver and Gold tables (ADR 0015)

A raw table's page shows its schema versions from its Iceberg metadata. The
analytics engine keeps only a table's current columns, so for a table in
`silver` or `serving` (the two databases the catalog serves) the API records
the versions itself, in a `ClickHouse` table it creates on first use:

- **`console.table_schema_version`** holds `table_key` (`<database>.<table>`),
  `version` (from 1), `columns` (a JSON array of `[name, type]` pairs in the
  table's column order) and `observed_at` (`DateTime64(3, 'UTC')`), as a
  `MergeTree` ordered by `(table_key, version)`. The DDL is owned by
  `rust/crates/lakehouse-api/src/routes/schema_versions.rs`, like
  `console.quality_run`; there is no `PostgreSQL` migration, and nothing
  prunes it. A row is added only when a table's ordered `(name, type)` list
  differs from the last one recorded for it.
- **When it is recorded.** One pass reads every table's columns in `silver`
  and in `serving` and compares them with the newest recorded list of each;
  it is two reads and, when something changed, one `INSERT`. A pass runs when the API starts, on `POST /api/alerts/run`
  (the orchestrator's `alerts_run_schedule`, every 15 minutes; the answer
  carries `schemaPassStarted`), and when the orchestrator reports a finished
  run (`POST /api/pipelines/events/run-finished`, from Dagster's
  `pipeline_run_finished_sensor`, which needs `PIPELINE_RUN_TOKEN`). **An
  install without the orchestrator records versions only at start-up**: a
  table that changes later is not noticed until the API restarts. One pass
  runs at a time; a start while one runs is refused, not queued.
- **A failed pass changes nothing.** If the engine is not reachable (it may
  not be yet when the API starts) the log line `schema versions: pass failed`
  says so and the next trigger tries again. An answer from the engine that is
  not a result (a `200` whose body is not `FORMAT JSON`, which `ClickHouse`
  can send before failing mid-stream) counts as a failed read, never as an
  empty store. The asset page reads the store only: a store that does not
  exist yet, or any failed read, shows as "No schema version recorded yet".
- **One API per engine is assumed.** One pass runs at a time within an API
  process, not across processes: two APIs against one engine could each
  record the same number for a table. The page folds two equal consecutive
  versions into one.
- **The page reads every version of a table, with no cap.** A table whose
  columns differ at every look adds one row per look. It is not capped on
  purpose: a cut list would label its oldest shown version "First recorded".
- **At most 2,000 tables are looked at per pass**, the first by name; when
  there are more, `schema versions: more tables than a pass looks at` is
  logged with how many were left out.
- **Limits to tell a customer.** Versions start the day this is deployed and
  the first one is dated by the console's first look at the table, not by
  the table's creation. A version's time is when the console saw the change,
  up to one trigger after it; two changes between two looks are recorded as
  one, and a change undone before the next look is not recorded. A renamed
  column reads as one dropped and one added. Only the definition is kept,
  not the rows. A table that is dropped records nothing, and its rows stay.
- **Who can see it.** The versions are a field of the asset detail
  (`GET /api/catalog/{id}`), behind that route's permission and tenant gate;
  no route was added.
- **What was run.** On the dev stack on 2026-10-05 (`ClickHouse` 26.8): the
  pass at start-up recorded one version for each of the seven tables in
  `silver` and `serving`; on a demo table an added column, a retyped plus a
  dropped column and a moved column each gave the next version, a look with
  nothing changed recorded nothing, and a column added before the
  orchestrator's 15-minute schedule was recorded at that schedule. Before
  that, the engine refused one statement the unit tests' fake engine had
  accepted (the aliases of the newest-version read, `Code: 184`), which is
  why that statement carries a test on its text. Not run: more than 2,000
  tables, two APIs against one engine, an install without the orchestrator.

### Connection tests and internal addresses (`SEC-15`)

A connector's **Test connection**, **Discover** and the clean-up that runs
when a change-capture connector is deleted dial the host the connector was
registered with. That host is chosen by whoever may manage connectors, so the
API refuses to dial an internal address unless the operator allows it:

- **A fresh install blocks every internal address.** That is loopback,
  RFC1918 (`10/8`, `172.16/12`, `192.168/16`), link-local (`169.254/16`,
  where cloud instance metadata lives), carrier-grade NAT (`100.64/10`),
  multicast, `0/8`, the reserved `240/4` block and their IPv6 counterparts,
  including IPv4 wrapped in an IPv6 address. A name is resolved once; if any
  address it resolves to is blocked the whole name is refused, and the
  address that was checked is the address that is dialled.
- **The seeded demo connectors are refused too.** `conn-pg-lakehouse` and
  `conn-s3-warehouse` point at `postgres:5432` and `http://rustfs:9000`
  inside the compose network, so on a fresh install their "Test" says "This
  address is internal and connection tests to it are blocked. Ask your
  operator if it should be allowed." That is the intended outcome, not a
  fault.
- **The refusal names no address and no setting** (`SEC-99`). The two
  settings below are written to the `lakehouse-api` log with the refused host
  and the address it resolved to, so an operator can act on it; a connector
  manager who cannot change them is not shown their names.
- **To allow a network**, set `CONNECTOR_PROBE_ALLOWED_CIDRS` to the networks
  the sources live on (comma-separated, e.g. `192.168.18.0/24`; a bare address
  is one host) and restart `lakehouse-api`. This can open private ranges and
  carrier-grade NAT, never loopback, link-local, multicast or `0/8`.
- **To allow every internal address** (a trusted development stack only), set
  `CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS=true`. Only the exact string `true`
  counts. It also opens loopback and link-local, so a connection test can then
  reach the API's own host and a cloud metadata service.
- **An existing `.env` keeps what it has.** `.env.example` used to set the
  variable to `true`; a `.env` copied from it still does. Check it.
- **Redirects are not followed** by the REST and S3 tests, and these two
  tests do not use a system proxy: a redirect is reported as one, with its
  HTTP status.
- **Deleting a change-capture connector** whose source is refused is a 409
  with a fixed message and the row stays; `?force=true` removes the row
  without dialling the source, and the replication slot and publication then
  have to be dropped by hand.
- The orchestrator's own dials are a separate guard with their own settings
  (`INGEST_ALLOW_INTERNAL_HOSTS`, `INGEST_ALLOWED_CIDRS`).
- **Not hidden by this:** with an address allowed, "connection refused" and
  "timed out" still differ in a test result, so a person who may test
  connectors can tell an open port from a closed one on that network.

The CI gates that save ingest specs aimed at compose-network fixtures set the
variable themselves, in their own override (`ops/g6/`), marked gate-only.

### Connector TLS and certificate verification (`SEC-14` part B)

Connector connection tests (`POST /api/connectors/{id}/test`), table discovery
(`POST /api/connectors/{id}/discover`), and CDC clean-up require TLS for
PostgreSQL and SQL Server dials:

- **PostgreSQL connection test (`pg_probe`):** Connection tests send an
  `SSLRequest` before the PostgreSQL startup packet. If the server declines TLS
  (responds `N`), the probe fails immediately without sending credentials. The
  probe only negotiates `SCRAM-SHA-256`; if the server requests clear-text
  (`AuthenticationCleartextPassword`) or MD5 (`AuthenticationMD5Password`)
  authentication, the probe refuses and terminates the connection without
  transmitting the password. Plain `SCRAM-SHA-256` without channel binding
  is used (`channel_binding=disable`); without a CA certificate configured,
  a relaying server performing a man-in-the-middle attack cannot be detected.
- **Certificate verification (`CONNECTOR_TLS_CA_FILE`):**
  - Unset or empty: PostgreSQL and SQL Server dials require encryption
    (`Require` / `EncryptionLevel::Required`) without checking the server
    certificate against a custom root CA.
  - Set to a PEM file path: the PostgreSQL connection test (`pg_probe`) verifies
    the server certificate and the host name (`verify-full`) against that bundle
    alone. The `sqlx` dials (table discovery, table listing, CDC clean-up)
    verify the chain only (`VerifyCa`): they dial the approved address rather
    than the name, so a name check could never pass; they trust the bundle
    plus the public webpki roots `sqlx` ships with. SQL Server dials verify the
    server certificate against that CA bundle via Tiberius's `trust_cert_ca`,
    which adds the CA to the native system roots (so SQL Server accepts either
    the configured CA or any public root, unlike the PostgreSQL connection
    test, which trusts only the configured CA bundle).
  - If `CONNECTOR_TLS_CA_FILE` is set to an unreadable or non-existent path,
    or contains no valid PEM certificates, `lakehouse-api` fails fast at startup
    with an error naming the variable.
- **Docker Compose:** The default `docker-compose.yml` includes a one-shot
  `postgres-cert-init` service that generates a local CA and server certificate
  (SAN `DNS:postgres`) into the named volume `lakehouse_postgres_tls`. The
  bundled `postgres` container runs with `ssl=on`. `lakehouse-api` mounts this
  CA at `/run/certs/postgres/ca.crt` and defaults
  `CONNECTOR_TLS_CA_FILE=/run/certs/postgres/ca.crt`, allowing the seeded
  `conn-pg-lakehouse` connector test to pass over `verify-full`.
- **Operators with external databases:**
  - Because `docker-compose.yml` defaults `CONNECTOR_TLS_CA_FILE` to
    `/run/certs/postgres/ca.crt` if unset or empty via `${CONNECTOR_TLS_CA_FILE:-/run/certs/postgres/ca.crt}`,
    it cannot be cleared to empty in `.env`.
  - To connect to external databases using custom internal CAs or public system
    roots alongside the bundled PostgreSQL, create a combined CA bundle containing
    the bundled CA (`/run/certs/postgres/ca.crt`) plus your corporate internal CA
    or system root certificates. Mount the combined bundle into the `lakehouse-api`
    container and set `CONNECTOR_TLS_CA_FILE` to its mounted path.

### Connector credentials at rest (`SRC-12`, ADR 0002 addendum 5)

A credential typed in the console is stored on the `connector_secrets`
volume encrypted with AES-256-GCM. The key is `CONNECTOR_SECRETS_KEY`: 32
random bytes, base64. The API and the orchestrator both need it, and
compose refuses to start either without it.

- **Make one, once:** `openssl rand -base64 32`. Keep it with the
  installation's other secrets. **Losing it loses every typed credential**:
  they cannot be decrypted and have to be entered again.
- **First start with a key on an older install:** the API encrypts every
  plain credential file at start-up and removes the plain copies. Until the
  API has done so, the orchestrator refuses a plain file instead of reading
  it.
- **Changing the key:**
  1. Set the new key as `CONNECTOR_SECRETS_KEY` and the current one as
     `CONNECTOR_SECRETS_KEY_PREVIOUS`.
  2. Run `docker compose run --rm lakehouse-api rotate-secrets-key` while
     nobody is saving a credential. It re-encrypts every stored credential
     with the new key and lists any file it could not.
  3. Remove `CONNECTOR_SECRETS_KEY_PREVIOUS` and restart the API and the
     orchestrator. The old key no longer opens anything.
- Credentials given as an environment variable or an operator's file are
  not encrypted by the product; they are the operator's to protect.

### Alert webhooks and internal addresses (`SEC-10`)

An alert or digest sends its message to a webhook URL a user typed, so the
sender applies the same address policy as the connector tests above:

- **Internal addresses are refused.** Loopback, RFC1918, link-local (cloud
  metadata), carrier-grade NAT, multicast, `0/8`, the reserved block and their
  IPv6 forms, including IPv4 wrapped in IPv6. The host is resolved once; if
  any address it resolves to is blocked the whole name is refused, and the
  request goes to the address that was checked. A rule is checked when it is
  saved (a 400 with "webhook address is not allowed") and again at every send,
  because a name can resolve differently later.
- **Redirects are not followed.** A webhook that answers with a redirect is a
  failed delivery ("webhook redirect not followed"); give the final URL. The
  sender also ignores a system proxy (a proxy resolves the name itself, which
  defeats the check) and gives up after 10 seconds (it had no limit before).
- **To allow an internal tool** (an on-premises chat or incident server), set
  `WEBHOOK_ALLOWED_CIDRS` to its network or address (comma-separated, e.g.
  `10.1.0.0/16`; a bare address is one host) and restart `lakehouse-api`. It
  is separate from `CONNECTOR_PROBE_ALLOWED_CIDRS`, has no allow-everything
  form, and never opens loopback, link-local, multicast or `0/8`. A malformed
  entry stops the API at start.
- **Failed deliveries carry a fixed reason**, never the HTTP library's text:
  "webhook address is not allowed", "webhook host could not be resolved",
  "webhook redirect not followed", "webhook HTTP <status>", "webhook request
  timed out", "webhook connection failed", "webhook request failed". Delivery
  records written before this change may hold the old library text; they are
  not rewritten.
- **Email (`SMTP`) is a separate item** and unchanged.

### Signed dashboard embeds (`SEC-12`)

A customer's server signs a short-lived token and the embed page presents it.
What the operator needs to know:

- **`EMBED_SECRET` is the only source of the signing secret.** The API no
  longer generates one and keeps it in `console.app_kv`. Unset or empty: signed
  embedding is unavailable (`POST /api/embed/data` answers `503` "embedding is
  not configured", the Share dialog says so, and no sample token is offered),
  and the rest of the product runs. Set it to a long random value and sign with
  the same value. **An old `embed_secret` row in `console.app_kv` is no longer
  read. Remove it** (`ALTER TABLE console.app_kv DELETE WHERE k = 'embed_secret'`
  in `ClickHouse`); the API does not delete it for you. A deployment that relied
  on the generated secret must read it once from that row and set `EMBED_SECRET`
  to it, or issue new tokens with a new secret.
- **`EMBED_TOKEN_MAX_LIFETIME_SECONDS`** (default `86400`) is the longest
  `exp - iat` a token may have. It must be a positive whole number; anything
  else stops the API at start. The Share dialog shows the value in force.
- **Signing a token.** HS256, with these claims (placeholder values):

  ```json
  {
    "resource": { "dashboard": "b_0123abcd" },
    "params": { "region": "North" },
    "iat": 1800000000,
    "exp": 1800000600,
    "jti": "7d1e8f3a-0000-0000-0000-000000000000"
  }
  ```

  `iat` and `exp` are required numbers in Unix seconds; `exp - iat` must not
  exceed the limit; `iat` may be at most 60 seconds ahead of the API's clock and
  `exp` at most 60 seconds behind it. `jti` is optional (1 to 128 characters of
  `A-Za-z0-9._-`) and is what makes one token withdrawable. `params` are filters
  the viewer cannot change. Any other claim is ignored. A token that fails any
  check is refused with the one message "embed token is invalid or expired".
- **Withdrawing.** In the Share dialog (needs `dashboard:write`): "Withdraw all
  embed tokens" refuses every token of that dashboard issued at or before that
  moment; "Withdraw one token" takes a pasted token and refuses its `jti` for
  that dashboard until the token could not be accepted anyway. Both are read
  from the dashboard on every request, with no cache, so they apply to the next
  request. Withdraw all uses the API server's clock against the token's `iat`:
  a token minted by a clock more than a moment ahead of the API's survives it
  until it expires, which the lifetime limit bounds.
- **Framing.** Each dashboard lists the sites allowed to show its embed pages
  (Share dialog; at most 20; `https://host[:port]`, or `http://localhost[:port]`
  for development; no wildcards). The console's `proxy.ts` asks the API
  (`POST /api/embed/frame`, which needs no sign-in and answers only the lists)
  and sends `Content-Security-Policy: frame-ancestors <sites>`, or
  `frame-ancestors 'none'` when the list is empty, the token is not good, or
  the API cannot be reached within 3 seconds. The console reads the API address
  from `RUST_API_URL` **at run time** for this call (the image defaults it to
  `http://localhost:8080`; a deployment must pass `-e RUST_API_URL=...`, as the
  staging deploy does). If it points where nothing listens, every embed page is
  sent as `frame-ancestors 'none'` and no embed renders. The rule is enforced by the
  viewer's browser; it does not replace the token. Every other console page
  sends `frame-ancestors 'none'` (`SEC-47`, the next section).

### The console's Content-Security-Policy (`SEC-47`)

Every console page is served with a `Content-Security-Policy`, so the browser
— not only the page's own code — refuses an inline script, a script from
another origin, an `object`, a moved `base`, and an image or frame from
anywhere but the sites an administrator allows. A redirect from an allowed
site to another one is refused by the browser as well. The policy is enforced,
not report-only.

- **What it says.** `default-src 'self'`; scripts run only with the request's
  own nonce and `'strict-dynamic'`; `object-src 'none'`; `base-uri 'self'`;
  `form-action 'self'`; `connect-src 'self'`; `font-src 'self' data:`. A
  console page sends `frame-ancestors 'none'`; an embed page sends its
  dashboard's list (the `SEC-12` bullet above). `style-src 'unsafe-inline'` is
  a stated exception: React, Radix and ECharts write inline `style` attributes
  and style elements, which a nonce cannot cover. It allows styles, never
  script. `next dev` also adds `'unsafe-eval'` and the HMR websocket; a
  production build has neither.
- **The sites images and web pages may come from** are the content sites in
  Admin > Settings (`BI-16` part B). A console page asks `GET
  /api/settings/reporting` with the visitor's own cookie and reuses the answer
  for 60 seconds, per console process; an embed page asks `POST
  /api/embed/frame`, which answers the sites of *that dashboard's* image and
  web cards only, never the whole deployment list. Both fail closed: an API
  that cannot be reached within 3 seconds, a `401`, a `500` or an answer of the
  wrong shape leaves `img-src 'self' data: blob:` and `frame-src 'none'`, and
  the page still loads (its own scripts, styles and fonts are local). A site
  added in Admin > Settings takes effect within a minute. Both calls read
  `RUST_API_URL` **at run time**, as the framing call does; pointed at nothing,
  console pages have no external image or frame but still work.
- **Every page renders per request.** A nonce is per request, so no console
  page is prerendered or cached by a CDN: `src/app/layout.tsx` sets
  `dynamic = "force-dynamic"`. Cache static assets if you need to; do not cache
  the HTML.
- **A reverse proxy in front of the console must not drop the header.** The
  console sets it itself; a proxy that strips or rewrites unknown
  `Content-Security-Policy` headers leaves the console with no script at all.
  A deployment that sets its own policy in front of the console's must keep
  that header's nonce (or replace the whole policy knowingly).
- **Known limits.** There is no `report-uri`: a refused request is visible only
  in the browser's console. A public link (`/public/dashboard/<token>`) is
  opened without a session, so it is served without the content sites: its
  image and web cards are refused by the browser (an image card then says it
  could not be loaded, a web card stays blank). Only the console and the embed
  pages load them.

### Connector credentials from a secret manager (`SRC-12`, ADR 0002 addendum 6)

Instead of typing a password, a connector can reference a secret in the
installation's secret manager. One manager per installation:

- `SECRET_MANAGER` = `vault`, `aws`, `gcp` or `azure`, plus that manager's
  sign-in for the API and the orchestrator (`docs/CONFIGURATION.md` lists
  each: Vault address and token or AppRole; AWS region and role or keys; a
  Google service-account file, mounted into both services, or the
  platform identity; Azure tenant and client, or a managed identity).
- **`SECRET_MANAGER_ALLOWED_PREFIXES` is required for references to work.**
  It lists the paths connectors may reference, for example
  `vault:secret/lakehouse/{tenant}/`; `{tenant}` is the connector's tenant.
  With a manager set and no prefixes, every reference is refused. Give the
  product's manager identity a policy no wider than these prefixes.
- A reference is read at every test and every run, never cached: changing
  the secret in the manager takes effect at the next run, and a manager
  that cannot be reached fails that run with a fixed message.
- `CONNECTOR_TYPED_CREDENTIALS=false` hides the "type a credential" option
  when every credential should come from the manager.

### OAuth sign-in for REST connectors (`SRC-12`, ADR 0002 addendum 7)

- Set `CONNECTOR_OAUTH_REDIRECT_URI` to the console's address of the
  product's callback (the connector form shows the path to append). Register
  exactly that address in the provider's app settings.
- The provider's token and revocation addresses must be `https`.
  `CONNECTOR_OAUTH_ALLOW_HTTP` is for tests only; never set it in a real
  installation.
- When a provider refuses a refresh (the user's access was withdrawn, the
  app's secret changed), the connector's runs fail with "sign in again"
  until someone with `connector:manage` signs in again from the connector
  page.

### What's deliberately NOT in the stack

- **The Next.js frontend.** Its Dockerfile is untracked, ad hoc work in
  progress on this branch and does not exist in a clean clone — building a
  competing one here would fork that effort. Run it directly instead:
  ```bash
  bun install
  RUST_API_URL=http://localhost:8080 bun --bun next dev
  ```
  against the backend stack `docker compose up` brought up.
- **Dagster, by default.** Heavy (webserver + daemon + a code-location
  container) and out of scope for the *default* local dev loop — a plain
  `docker compose up` still doesn't start it, and pipeline trigger/run-
  status routes still return `503` without it. **P3 adds it behind an
  opt-in `dagster` compose profile** (mirroring how P2 gated `seaweedfs`
  behind its own profile) — see "Dagster (opt-in, P3)" below and
  `docs/adr/0005-dagster-code-location-ownership-and-packaging.md`.
- **A real LLM.** Needs a paid API key. AI chat routes return `503` without
  `LLM_KEY` (or `MINIMAX_API_KEY`) set to a working key.

See "Features unavailable locally," below, for the full list and how to
turn each one on.

## Healthcheck: what `GET /health` actually checks

`GET /health` answers `200` with a JSON body — `{"status": "ok",
"database": "ok" | "unavailable", "version": "0.1.0"}` — and it is still a
**liveness plus application-database check**, not a full readiness probe
(`rust/crates/lakehouse-api/src/routes/mod.rs`, `async fn health`). It
does not dial ClickHouse, Dagster, Lakekeeper or the LLM: the status code
stays `200` whenever the process can answer at all, because a deployment
with no usable Postgres still serves every Phase 1 route (catalog,
overview, query, storage), and the ops gates (`ops/g*/`) and
`ops/ai_eval` poll this endpoint for a `200` to decide the API is up.

`version` is this build's version (`CARGO_PKG_VERSION`), added with the
readiness route below (REL-2 decision D7): the console compares it with
its own version and says so when the two differ.

`database` is what `OPS-4` added:

- `ok` — the start-up step connected, found the schema at this build's
  version (it reads the migration bookkeeping; the `lakehouse-db-migrate`
  service applied the migrations — `SEC-78`), and the role it connected
  as is neither a superuser nor a table owner.
- `unavailable` — no pool at all (`DATABASE_URL` did not parse), the
  database could not be reached, or the schema is not this build's
  version (a pending migration; the API refuses to start on one, so this
  answers only while the retry loop is still waiting). Phase 2
  routes (identity, auth, governance writes, pipelines, connectors,
  alerts, ...) are degraded; Phase 1 answers.

The value is the last answer the start-up step or its 60 s retry loop
gave, **not a live probe**. A database lost after boot keeps answering
`ok` until the process restarts: a per-request probe would have to be a
bounded `SELECT 1` on its own short timeout, and `/health` is polled by
the gates, so a probe that waits out a dead database's 30 s acquire
timeout would stall them. An operator diagnosing "the database died" has
to read the log (below), not only this endpoint.

## Readiness: `GET /health/ready`

`GET /health/ready` answers the other question — "can this stack serve
traffic?" — and it is the route an installer or an updater waits on (REL-2
decision D7). It answers `200` with

```json
{"ready": true, "version": "0.1.0",
 "checks": {"postgres": "ok", "clickhouse": "ok", "lakekeeper": "ok"}}
```

when all three hold, and `503` with **the same body shape** otherwise, so
a caller still learns which dependency is not ready:

- `postgres` — the database answers AND its schema is at this build's
  version: the highest applied migration equals the highest migration
  embedded in the binary. A database one migration behind (or ahead) is
  not ready for this build.
- `clickhouse` — `ClickHouse` answers `SELECT 1`.
- `lakekeeper` — the Iceberg REST catalog answers its config request
  (`GET {catalog}/v1/config`), the same call the catalog client makes
  when it connects.

Every check is only `"ok"` or `"failed"`. The reason a check failed is in
the log, never in the body: the route is public, so it must not carry
upstream text (AGENTS.md rule 4). Each check is bounded by 3 s, so the
answer does not wait on a dead dependency.

This section used to say there was no such route; `OPS-4` had extended
the one health route with the application-database state instead. REL-2
decision D7 adds the readiness probe next to it, and leaves `/health` as
the liveness probe the gates poll.

## Bootstrap admin: there is no default credential

`AUTH_BOOTSTRAP_EMAIL` / `AUTH_BOOTSTRAP_PASSWORD` seed exactly one admin
account, idempotently, on every boot (`main::bootstrap_admin`). **If you
don't set both, no account is created and there is no way to log in** —
this is deliberate (see the doc comment on `bootstrap_admin`): a
hardcoded fallback credential would be a standing backdoor. If you forget
to set them before first boot, set them now and restart the container —
the seed re-runs and succeeds (it only no-ops if that *specific* email is
already taken).

The created identity has `must_change_password = true`; the login
response includes `mustChangePassword: true` and the client is expected to
force a password change before continuing (see
`routes::auth::change_password`, which enforces this server-side, not
just as a UI hint).

## Adding a user without SSO

The bootstrap admin above is the only account the deployment creates by
itself. Every other account is created by an administrator, and since
ADM-3 every account created that way comes with a password — **no
identity provider is required**.

**In the console (the normal way).** Administration → Users → **Invite
User**: fill in the name, the username, the optional email (empty if the
user has none), the roles and the tenants. Choose the first password mode:

- **Generate**: the console requests a server-generated temporary password
  and shows it once in a dialog with a Copy button and the notice
  "Shown once. The user must change it at first sign-in."
- **Set it now**: the administrator provides the initial password upfront,
  meeting the password rules. No temporary password dialog is shown.

The administrator can also toggle "Must change password at first sign-in"
(checked by default).

**Password rules.** Any password set by an administrator or user must meet
the deployment rules (`GET /api/auth/password-rules`):
- Between 8 and 1024 characters.
- Must not equal the user's username or email (case-insensitive).

The temporary password (when generated):

- is generated by the **server**, from the operating system's random
  source — neither the administrator nor the person signing in chooses it;
- is shown **once**. The server keeps only the `Argon2id` hash, so it
  cannot be shown again, and it is never logged, never audited, and never
  listed on the Users page;
- forces a change at first sign-in (when `mustChangePassword` is set). The
  user signs in with it (using their username or email) and is taken to
  the change-password screen; every other page is refused until the password
  is changed.

**Updating username or email.** The row's **⋮** menu → **Edit username and email**:
update the username and/or email address. Leaving the email field empty clears
the user's email address.

**Resetting a lost password.** The row's **⋮** menu → **Reset password**.
The reset hands out a **new** temporary password, shows it once the same
way, and **ends every session that user holds** — including the one they
were using. The user signs in again with the new password and changes it.

**From the API.** Calls need a session that holds `identity:write` (Platform
Admin does):

```bash
# Sign in first, and keep the session cookie (accepts username or email).
curl -sS -X POST "$LAKEHOUSE_URL/api/auth/login" \
  -H 'content-type: application/json' \
  -d '{"identifier":"admin","password":"…"}' -c cookies.txt

# Invite with generated temporary password. The response carries `temporaryPassword` ONCE.
curl -sS -X POST "$LAKEHOUSE_URL/api/identity/users" \
  -H 'content-type: application/json' -b cookies.txt \
  -d '{"name":"Rina Wijaya","username":"rinaw","email":"rina@example.com","roles":["Analyst"],"tenants":[],"password":{"mode":"generate"},"mustChangePassword":true}'

# Invite with admin-set initial password (optional email omitted).
curl -sS -X POST "$LAKEHOUSE_URL/api/identity/users" \
  -H 'content-type: application/json' -b cookies.txt \
  -d '{"name":"Budi Santoso","username":"budi","roles":["Analyst"],"tenants":[],"password":{"mode":"set","value":"InitialPassword123!"},"mustChangePassword":true}'

# Rename / change email.
curl -sS -X PATCH "$LAKEHOUSE_URL/api/identity/users/<user-id>" \
  -H 'content-type: application/json' -b cookies.txt \
  -d '{"username":"rina.wijaya","email":null}'

# Reset. The response carries `temporaryPassword` ONCE.
curl -sS -X POST "$LAKEHOUSE_URL/api/identity/users/<user-id>/reset-password" \
  -H 'content-type: application/json' -b cookies.txt
```

Both writes are audited: one `identity.user.invite` row and one
`identity.user.password_reset` row, each naming the administrator who
acted and the user affected. Neither carries the password.

**Two rules worth knowing before you use the reset.**

- **The reset is not an escalation path.** Only an administrator holding
  the unrestricted `*:*` grant may reset the password of a user who holds
  `*:*`. Anyone else gets the same "not found" answer as for a user id
  that does not exist, so the answer never reveals which accounts exist.
- **Nobody may reset their own password this way.** That is what the
  change-password form on the user's own account is for: it asks for the
  old password first. A self-reset is refused with a 400 naming that
  route.

## QA on staging: one administrator per tester

QA shares one staging stack, so two testers sharing one account share one
identity in the audit log and one set of changes in the catalog. On 30 Nov two
sessions signed in as the **Bootstrap Admin** at the same time (back-to-back
logins, `pl-bld1-masked-*` pipelines, `connector.update`, `bronze_ingest_job`
and `bronze_maintenance_job` recorded as running with no completion, upload
create and delete in a row, `catalog.drop` then `catalog.restore`). Every admin
query against the bronze tables failed afterwards (ClickHouse and Trino both
answered 422 "does not exist"), the bronze picker dropped from 32 to 23 tables,
and a fixture that had just been ingested was listed as "Not in the catalog".
Nothing in the log said which session had done which part, so the
`catalog.drop`/`catalog.restore` could not be traced to one tester or one case
(`QA LH-EXTRA-13`). The catalog half
of that finding was a product defect, fixed by `DATA-67`, `DATA-68` and
`OPS-41`; this section is the process half.

**Each tester gets their own account.** The Bootstrap Admin is the
break-glass account, not a shared login:

- an operator invites one account per tester — Administration → Users →
  **Invite User** — with the roles the cases need (Platform Admin only for the
  cases that require it) and "Must change password at first sign-in" left on.
  The full flow, the password rules and the API equivalent are in "Adding a
  user without SSO" above;
- the tester signs in with their own account and the case's evidence names it,
  so the audit log can be read one tester at a time;
- nobody signs in as the Bootstrap Admin for a case that is not about the
  Bootstrap Admin itself. A case that is (first boot, the seed, a lost
  password) is run by one tester, alone, and the others are told;
- passwords are never written in a case, a chat or a ticket: see "Bootstrap
  admin: there is no default credential" above, and reset a lost one from
  the Users page.

**Each tester gets their own stack for a case that changes catalog state.**
Upload, drop, restore, connector edits and runs are not read-only: a second
session on the same stack observes them. The automated gates do not share
staging at all — every acceptance job in `ci.yml` starts its own compose
project (`-p g1ci`, `-p g2ci`, …) on a GitHub-hosted runner, and the only
workflows that run on the staging host are the deploy and the daily cache
prune. A manual case that needs an undisturbed stack waits for the running one
to finish, or runs on the tester's own machine (`scripts/compose.sh up
--build`), rather than assuming nobody else is looking.

## Changing what a user may do, and switching a user off

`app_user.status` has been in the schema since `0001_init.sql`, but
until ADM-4 nothing enforced it: an inactive user still signed in with a
password, kept working sessions, and signed in through single sign-on.
ADM-4 makes the column mean what it says, and adds the three changes an
administrator needs after the invite.

**In the console.** Administration → Users → the row's **⋮** menu:

- **Edit roles** replaces the user's **whole local role set**. The ticked
  roles are the roles the user holds; a role left unticked is a role they
  no longer hold. Roles mapped from the identity provider's groups
  (`OIDC_ROLE_MAP`) are not stored and are not touched — they are
  re-resolved from the provider's claims on every request, so the user
  keeps the union of the two, exactly as before.
- **Remove from tenant** takes the user out of one tenant. Their data,
  dashboards and audit history stay.
- **Deactivate** / **Reactivate** switches the user off and on again.

**From the API.** The same four calls, with the same permission
(`identity:write` — Platform Admin holds it):

```bash
# Replace a user's local role set. The list is the user's COMPLETE set.
curl -sS -X PUT "$LAKEHOUSE_URL/api/identity/users/<user-id>/roles" \
  -H 'content-type: application/json' -b cookies.txt \
  -d '{"roles":["Analyst"]}'

# Take a user out of a tenant.
curl -sS -X DELETE "$LAKEHOUSE_URL/api/identity/users/<user-id>/tenants/<tenant-id>" \
  -b cookies.txt

# Switch a user off, and back on again.
curl -sS -X POST "$LAKEHOUSE_URL/api/identity/users/<user-id>/deactivate" \
  -H 'content-type: application/json' -b cookies.txt
curl -sS -X POST "$LAKEHOUSE_URL/api/identity/users/<user-id>/reactivate" \
  -H 'content-type: application/json' -b cookies.txt
```

All four writes are audited: one `identity.user.roles.set` row (with the
old and the new role names), one `identity.user.tenant.remove` row, and
one `identity.user.deactivate` / `identity.user.reactivate` row, each
naming the administrator who acted and the user affected.

**Three rules worth knowing before you use them.**

- **They are not an escalation path.** Only an administrator holding the
  unrestricted `*:*` grant may change the roles of a user who holds
  `*:*`, grant a role that holds `*:*`, or switch an unrestricted user
  off or on. Anyone else gets the same "not found" answer as for a user
  id that does not exist, so the answer never reveals which accounts
  exist.
- **The deployment keeps an administrator.** A change that would leave no
  active user holding `*:*` is refused with a 409, in the same
  transaction as the change. Nobody may switch themselves off either.
- **Switching a user off ends every session they hold, at once.** It
  also refuses the account on every path: the password sign-in answers
  exactly as a wrong password does, an existing session cookie stops
  working, and single sign-on refuses them — and does **not** create a
  new account for them, so the identity provider cannot be used to walk
  around the deactivation. The user's data is untouched: deactivation is
  not deletion.

A user with no personal API token owns none to revoke: `service_credential`
belongs to `service_identity`, and a service identity is a separate
principal that no user route touches.

The bootstrap admin is **not** re-activated by a restart: it is seeded
only when an account with that email does not exist yet, so a bootstrap
admin an administrator deliberately switched off stays off.

## Set an agent's organisation

An agent works in one organisation. On an install with exactly one
organisation, the migration sets every agent to it. On an install with more
than one, each agent starts with no organisation, and an agent with no
organisation does not run: a scheduled run answers `409` with "this agent has
no organisation; set one before it runs", before any tool or model call.

Staging has 4 organisations and 12 agents. All 12 start with no organisation,
so each answers `409` until an operator sets its organisation.

Set it with `PUT /api/agents/employees/{id}/tenant`:

- The caller needs `identity:write` or the unrestricted `*:*` grant. Any other
  caller gets `403` with "changing an agent's organisation needs an
  administrator". An operator sees that `403` when the account lacks the grant;
  give the account `identity:write` or use an unrestricted account.
- The caller must belong to the agent's current organisation (if it has one)
  and to the target organisation, unless it is unrestricted (`*:*`). Any other
  caller gets `404`, and so does an unknown organisation id.
- The change is audited as `agent.tenant.set`, with the old and new
  organisation ids.

The response is the agent, with `tenantId` and `principalId`.

```bash
# Sign in first, and keep the session cookie (as in "Adding a user without SSO").
curl -sS -X POST "$LAKEHOUSE_URL/api/auth/login" \
  -H 'content-type: application/json' \
  -d '{"identifier":"<username>","password":"<password>"}' -c cookies.txt

# Set the organisation an agent works in. Needs identity:write or unrestricted (*:*).
curl -sS -X PUT "$LAKEHOUSE_URL/api/agents/employees/<agent-id>/tenant" \
  -H 'content-type: application/json' -b cookies.txt \
  -d '{"tenantId":"<tenant-uuid>"}'
```

After that, a scheduled run of the agent works in that organisation. A 409
from a scheduled run means the agent still has no organisation: set it, then
run again. A Dagster scheduled run shows the API's reason as its skip reason ("this agent has no organisation; set one before it runs").

## Roles and pages per role (ADM-13)

Under ADM-13, the console enforces per-role page gating: users only see navigation
links and pages their role permissions permit. Direct navigation to an unauthorized
page renders an access-denied state without issuing backend API requests.

### A user with no role sees no page after the upgrade

Until ADM-13, a signed-in user with no assigned role (such as a user authenticated
through SSO without a mapped group) could still open the assistant and read operational
status lists.

Because the console now gates pages fail-closed on permissions, **a user with no role sees
no page after the upgrade** and lands on an access-denied state. An administrator must assign
them at least one role (for example `Dashboard Viewer`, `Analyst`, or `Assistant only`) so they
can access the pages they need.

### Seeded roles and what the upgrade adds

The platform's seeded roles are defined in `0002_seed_identity.sql`:
- **Analyst**: `query:read, catalog:read, lineage:read`
- **Approver**: `agent:approve, policy:review`
- **Governance Admin**: `policy:*, residency:*, audit:read`
- **Data Engineer**: `pipeline:*, catalog:write, connector:manage`
- **Data Scientist**: `query:read, feature:write, notebook:run`
- **Platform Admin**: `*:*` (unrestricted administration)
- **Dashboard Viewer**: `dashboard:read` (read published dashboards only)

Migration `0133_pages_per_role.sql` introduces four new read permissions (`assistant:use`,
`ops:read`, `alert:read`, `governance:read`) and one new built-in role:

1. **The added role: Assistant only**
   - **ID:** `22222222-2222-4222-8222-000000000008`
   - **Permissions:** `assistant:ask,dashboard:read`
   - **Access:** Home (`/`), a conversation (`/copilot`, whose sidebar lists their chats), Dashboards (`/dashboards`), and the Copilot dock.
   - **Restrictions:** Operates in ask-only mode (`assistant:ask`). Can ask conversational questions and run read-only tools. Cannot perform write or mutate actions (`is_build = false`), cannot create charts or dashboards via tools, and cannot edit assets.

2. **Existing roles upgrade (`role` table):**
   Migration `0133_pages_per_role.sql` appends `,assistant:use,ops:read,alert:read,governance:read`
   to all existing roles in the `role` table that do not hold wildcard permissions (`*:*`) and are
   not `Dashboard Viewer` or `Assistant only`. This ensures existing roles retain access to pages
   they previously used:

| Role | Initial Permissions (`0002_seed_identity.sql`) | Added Permissions (`0133_pages_per_role.sql`) | Resulting Capabilities |
| --- | --- | --- | --- |
| `Analyst` | `query:read, catalog:read, lineage:read` | `assistant:use, ops:read, alert:read, governance:read` | Full Copilot, Query Studio, Catalog, Lineage, System status, Alerts, and Governance |
| `Approver` | `agent:approve, policy:review` | `assistant:use, ops:read, alert:read, governance:read` | Full Copilot, Approvals, System status, Alerts, and Governance |
| `Governance Admin` | `policy:*, residency:*, audit:read` | `assistant:use, ops:read, alert:read, governance:read` | Full Copilot, Policies, Data Quality, Audit, System status, Alerts |
| `Data Engineer` | `pipeline:*, catalog:write, connector:manage` | `assistant:use, ops:read, alert:read, governance:read` | Full Copilot, Pipelines, Sources, System status, Alerts, Governance |
| `Data Scientist` | `query:read, feature:write, notebook:run` | `assistant:use, ops:read, alert:read, governance:read` | Full Copilot, Query Studio, System status, Alerts, Governance |
| `Platform Admin` | `*:*` | *(None)* | Unrestricted `*:*` platform administration |
| `Dashboard Viewer` | `dashboard:read` | *(None)* | Retains `dashboard:read` only; assistant dock and operational pages hidden |

Any custom roles created before the upgrade similarly have `assistant:use,ops:read,alert:read,governance:read` appended unless they held `*:*` or already held one of the four.

Migration `0138_data_engineer_catalog_read.sql` adds `catalog:read` to the role named `Data Engineer` when it does not already hold it (or a wildcard that covers it), so the role that edits catalog entries can open the Catalog and a table's page (`GOV-11`). A renamed or custom role is not changed, and re-running the migration adds nothing.

### How to take the assistant away from a role

To revoke the AI Copilot assistant from any role, use **Administration → Roles**: edit the
role and uncheck both:

- `assistant:use` (Full interactive build and query assistant)
- `assistant:ask` (Read-only conversational analytics assistant)

**Effect on users with that role:**
- The Copilot dock and composer toggle disappear entirely.
- The Home (`/`) item is hidden in the sidebar, and a conversation (`/copilot`) shows "You don't have access".
- Visiting `/` automatically redirects to the first available page (e.g. `/dashboards`).
- Any direct API requests to `/api/ai/*` return `403 Forbidden`.

## Limiting a role to some schemas or tables (`GOV-7`)

Until `GOV-7`, a role that could read anything read every table. A role
can now be limited to whole schemas or to single tables, and the limit
holds everywhere data is read: Query Studio, dashboards, embeds and
public links, alerts, reports, authored pipelines, Gold export, the
assistant, the catalog and its search.

**In the console.** Administration → Roles → the row's **⋮** → **Edit
role** → *Tables this role can read*:

- **All tables** (the default) leaves the role as it was.
- **Only these** reads only what is ticked: a schema's **Whole schema**,
  or, with the schema opened, individual tables. A table a pipeline has
  not created yet is typed in as `schema.table`; the grant names it now
  and starts covering it when the table appears.
- **Save** writes the role, and writes its tables too only when the scope
  or the ticked grants changed while the page was open. They are two
  requests; if the second fails the page says the role was saved but its
  tables were not, and stays open. An untouched section — and one whose
  stored grants could not be loaded — sends no table-access request at all.
- A role holding `*:*` cannot be narrowed: the section is disabled and
  says why, and the API refuses the write with a 400 ("A role with full
  access cannot be narrowed"), so an administrator cannot lock everyone
  out by narrowing the role that administers the platform.
- The Roles list shows **All tables**, or how many schemas and single
  tables each role may read.

**Create role** offers the same *Tables this role can read* section
(`GOV-8`), so a role is narrowed as it is made instead of being opened a
second time. A new role starts on **All tables**. **Create** sends the role
first and its tables second, only when the section differs from All tables;
a role whose permissions include `*:*` has the section disabled, as on Edit
role, and sends no table-access request.

If that second request fails, the role exists and reads every table, and the
page opens the new role's Edit page with a notice saying the tables were not
saved. The draft is not carried over: pick the tables again there and
**Save**. The Create page offers no retry, because a second click would
create another role or be refused for the name. A role that was just created
is held by nobody, so nobody reads more than intended meanwhile.

**Masks and row filters on a role.** Edit role lists the column masks and
row filters that name the role, below the tables section, under *Masks and
row filters on this role*. The list is read-only and names each rule's
table (a link to its Access tab when the API resolved one), what it does and
its status, so a draft rule does not read as enforced. The rules are still
made, enforced, stopped and deleted on the table's **Access** tab; the list
needs the permission `policy:read` and sends no request without it. A rule
written as plain text is not listed: the engine skips it, so it names no
role in a form the console can match.

A **Bronze** table is listed by its registry table name under the schema
`bronze` (`bronze.orders`), which is the key the rule compares. A dataset
whose registry records no table name is not listed: nothing names a table
a grant could match, so it stays hidden from a role limited to these
tables, in that role's catalog lists and in its search.

**From the API.** `identity:read` reads a role's access, `identity:write`
changes it (Platform Admin holds both):

```bash
# What a role may read. An unnarrowed role answers {"scope":"all","grants":[]}.
curl -sS "$LAKEHOUSE_URL/api/identity/roles/<role-id>/table-access" \
  -b cookies.txt

# Limit a role to the finance schema and one serving table.
curl -sS -X PUT "$LAKEHOUSE_URL/api/identity/roles/<role-id>/table-access" \
  -H 'content-type: application/json' -b cookies.txt \
  -d '{"scope":"listed","grants":[{"schema":"finance","table":"*"},
        {"schema":"serving","table":"daily_sales"}]}'

# Back to every table. A scope of "all" stores no grants.
curl -sS -X PUT "$LAKEHOUSE_URL/api/identity/roles/<role-id>/table-access" \
  -H 'content-type: application/json' -b cookies.txt \
  -d '{"scope":"all","grants":[]}'
```

The `PUT` replaces the whole set, not a delta: a grant left out is a
grant the role no longer holds. Each name must be a plain identifier
(letters, digits and underscores, not starting with a digit), and `*` is
allowed only for the table part, meaning the whole schema. A name needs
no table behind it yet. The change is audited as
`identity.role.table_access.update`, naming the role and the scope and
grants before and after.

### Limits to tell a customer

- **The default is every table.** An upgrade changes nobody's access: a
  role nobody narrows reads every table, and so does a role created
  after it.
- **Several roles combine as a union**, and any one role on **All
  tables** means all tables for that person.
- **A table a person may not read is hidden entirely**, not shown as
  forbidden: it is missing from every list, and a query naming it answers
  the same "Table not found or not available to your organisation" as a
  table that does not exist. Opening its address directly answers the
  same 404.
- **Names are compared without regard to case**, as column masks are.
  `Finance.Orders` and `finance.orders` are one grant.
- **The check is one database read per request.** It is not cached. On
  the development measurement it cost about 3.4 ms at the median and 4.6
  to 5.1 ms at p95 per governed read (unoptimised test build, 10 roles
  and 200 grants); a release build was not measured.
- **A scheduled agent run acts as its agent.** It runs as the agent's own
  principal, in the agent's organisation, with the agent's read roles. An
  agent with no organisation does not run (409); see "Set an agent's
  organisation". A service identity reads what its scopes allow, and Dagster's
  own builds and its quality checks run as the system.
- **Narrowing Dashboard Viewer narrows every embed and public link**,
  because they read with that fixed role.
- **A temporary access grant gives a permission, not a table**
  (`DATA-15`). To give a narrowed person a table, add it to one of their
  roles.
- **A statement the server cannot resolve to concrete tables is refused**
  for a narrowed role. `SHOW TABLES` and `SHOW DATABASES` answer "This
  statement is not available to your organisation."; a `DESCRIBE` of a
  table the role may not read, and a statement that reads only
  `system.*` or `information_schema.*` tables, answer the same not-found
  as a query on a hidden table. Table functions (`s3`, `url`, `remote`,
  `file`, `iceberg`, …) are refused for every role, not only narrowed
  ones.

## Database roles (`SEC-78`)

The console does not connect to its own Postgres database as a superuser.
A superuser, or the owner of a table, can run
`ALTER TABLE audit_event DISABLE TRIGGER` or
`SET session_replication_role = replica` and change or delete the audit
trail that `0142_audit_event_append_only.sql` makes append-only in the
database itself. So the console runs as a second role that owns no table
and is not a superuser, and the role that applies the schema keeps the
owner's privileges:

| Role | Who holds its password | What it may do |
| --- | --- | --- |
| the owner (`POSTGRES_USER`, default `lakehouse`) | `POSTGRES_PASSWORD`, held by `lakehouse-db-migrate`, Lakekeeper's and OpenFGA's own services (init, migrate and runtime — they dial their own databases), the backup job and the gate runners | everything: it applies the migrations and sets the runtime role up |
| `lakehouse_app` | `LAKEHOUSE_DB_APP_PASSWORD`, held by `lakehouse-api` and the hand-made connectors that dial this database as this role | read and write the console's tables in `public` and `bronze_meta`; nothing more. Not held by `dagster-code-location` since `SEC-84` |
| `lakehouse_source_reader` | `LAKEHOUSE_DB_SOURCE_READER_PASSWORD`, held by `lakehouse-db-migrate` (which sets it on every run), `dagster-code-location` and the seeded `conn-pg-lakehouse` connector | `CONNECT` on the console's database, and `SELECT` and `REFERENCES` on the source schemas (`SOURCE_READER_SCHEMAS`, default `ingest_demo`); no write and no `CREATE`; no grant on `public` or `bronze_meta` (`SEC-84`) |
| `lakehouse_dagster` | `LAKEHOUSE_DB_DAGSTER_PASSWORD`, held by `dagster-db-init` (which sets it on every start), `dagster-code-location`, `dagster-webserver` and `dagster-daemon` | owns the `dagster` database and every object in it; nothing in the console's database (`SEC-78`, second change) |

The one-shot `lakehouse-db-migrate` service runs `lakehouse-api migrate`
with the owner's URL on every deploy, before `lakehouse-api` starts. It
applies the migrations, then sets `lakehouse_app` up idempotently:
`LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS`,
`CONNECT` on the database, `USAGE` on the `public` and `bronze_meta`
schemas, the table, sequence and function grants in those schemas, the
same grants as the owner's `ALTER DEFAULT PRIVILEGES` (so a table a later
migration creates is covered without another grant), and the built-in
`pg_monitor` role (read-only statistics — the queries that read this
database as a source need them, and they cannot switch a trigger off).

Two tables are narrower than those blanket grants, each matching what its
own trigger already enforces: `audit_event` (`0142`) is append-only, and
the role may `UPDATE` only its `run_id` and `approval_id` columns — that
is what clearing a link through the foreign keys' `ON DELETE SET NULL`
does; and `usage_rate` (`0148`) is append-only with no `UPDATE` at all.
The role's grants and the triggers say the same thing.

`lakehouse-api` connects as `lakehouse_app` (compose builds its
`DATABASE_URL` from it) and refuses to start otherwise. At start it reads
the migration bookkeeping and the role's attributes; if the schema is
behind this build, or the role it connected as is a superuser or owns any
table in `public` or `bronze_meta`, the process exits non-zero with

> The console's database role must not be a superuser or own the tables;
> see docs/OPERATIONS.md, 'Database roles'

A deployment that overrides `DATABASE_URL` back to the owner therefore
does not start (fail closed). A pending migration is refused too, with a
message naming the `lakehouse-db-migrate` service.

**Rotating the console's database password:** change
`LAKEHOUSE_DB_APP_PASSWORD` in `.env`, run the migrate service once
(`docker compose run --rm lakehouse-db-migrate` — it sets the role's
password on every run), then restart `lakehouse-api`. `ops/init-env.sh`
generates the role's password independently of `POSTGRES_PASSWORD`; keep
the two different — they belong to two different roles.

**Rotating the source reader's password:** change
`LAKEHOUSE_DB_SOURCE_READER_PASSWORD` in `.env`, run the migrate service once
(it sets the role's password on every run), then restart `dagster-code-location`
and `lakehouse-api`: the seeded connector dials the reader with
`CONNECTOR_PG_PASSWORD`, which falls back to this value. The code location
runs pipeline code, so it never holds the runtime role's password (`SEC-84`).

**Dagster's role** (`lakehouse_dagster`, `SEC-78`, second change) owns the
`dagster` database, and nothing in the console's database. The one-shot
`dagster-db-init` service creates the role and sets its password on every
`dagster` start, creates the database owned by the role if it is missing,
and hands an existing `dagster` database (one a superuser owns, from
before this change) and every object in it to the role. Objects are
re-owned one by one: `REASSIGN OWNED` would also move objects of the
console's database. To rotate Dagster's password: change
`LAKEHOUSE_DB_DAGSTER_PASSWORD` in `.env`, run `dagster-db-init` again, then
restart the three Dagster services.

**The migrate owner must be a superuser.** The migrate service sets the
console role's password inside a transaction with `log_statement` and
`log_min_error_statement` switched off, so the plain password is not written
to the server log. Those settings need a superuser. The owner is the image's
`POSTGRES_USER`, which is one. A managed Postgres whose owner is not a
superuser is not supported today: setup fails closed there, and the
`dagster-db-init` service does the same.

### What each job runs against this database

Every query a job runs against the console's database, and the grant of
`lakehouse_source_reader` (the role the code location and the seeded connector run as) that covers it:

| Job | What it runs against this database | Covered by |
| --- | --- | --- |
| `replication_slot_check_job` (`dagster/dispar_orchestrate/replication_metrics.py:349-355`) | one read of `pg_replication_slots` for the logical slots, plus `pg_wal_lsn_diff(pg_current_wal_lsn(), …)` | none: `lakehouse_source_reader` needs no extra role. The check reads `pg_replication_slots` and the WAL position with the reader's own privileges (`SEC-84`) |
| `cdc_apply_job` (`dagster/dispar_orchestrate/cdc_apply.py`) | nothing: it reads Kafka and the API over HTTP and writes Iceberg through Lakekeeper — logical replication lives on the connector's source database, not here | — |
| the maintenance job (`dagster/dispar_orchestrate/maintenance.py`) | nothing: it works on ClickHouse, Trino and Lakekeeper | — |
| the bronze ingest path (`dagster/dispar_orchestrate/dlt_pipeline.py:239-353`) | runs the dlt `sql_database` source, which reflects `information_schema` and reads the source table with `SELECT` | the schema and table grants |
| the seeded connector's probe and discovery (`rust/crates/lakehouse-api/src/routes/connectors.rs`, `rust/crates/lakehouse-api/src/connector_probe.rs`, `rust/crates/lakehouse-api/src/connector_discover.rs`) | the probe runs `SELECT 1`; discovery reads `information_schema` only | `CONNECT` and the schema grants |
| deprovisioning a CDC connector whose source is this database (`rust/crates/lakehouse-api/src/connector_deprovision.rs:332-447`) | drops the publication and the replication slot and terminates the backends consuming them | nothing, on purpose: it needs `REPLICATION`, publication ownership or `pg_signal_backend`, which the role has not — the limit below |

Known limits, stated so nobody has to find them in a failed job:

- A CDC connector whose SOURCE is the console's own database cannot be
  deprovisioned by the console — the last row of the table above names
  what it would need. No seeded connector does this today
  (`conn-pg-lakehouse` is `adapter='sql'`).
- `lakehouse_app`'s grants cover `public` and `bronze_meta` only. The
  source role `lakehouse_source_reader` gets `SELECT` and `REFERENCES` on
  the source schemas and no grant on `public` or `bronze_meta` (PUBLIC keeps
  its default `USAGE` on `public`, which is not a table right). A schema
  something else creates must be granted to the source role by whoever
  creates it: in this repository, the `g3a-source-init` gate fixture grants
  `lakehouse_app` and `lakehouse_source_reader` on `ingest_demo`, and the g6
  scale-test script grants both on `scale_10k`. A connector pointed at a
  schema nobody granted the source role sees no tables in it.

## Postgres: unreachable is loud, a mismatched schema refuses to start

`lakehouse_store::connect_lazy` never does network I/O at startup, so a
dead `DATABASE_URL` is still only discovered when something first uses
the pool. `OPS-4` keeps that degrade — the Phase 1 routes (catalog,
overview, query, storage) do not touch Postgres, and an unreachable
database must not take the whole console down — but makes it loud, and
draws one hard line:

- **The database is reachable but the schema is not this build's version**
  (a migration this build embeds is not recorded in `_sqlx_migrations`, or
  the bookkeeping table cannot be read): `lakehouse-api` **refuses to
  start** and exits non-zero, logging what is pending and the line
  `the application database is not at this build's schema version; run
  the lakehouse-db-migrate service before lakehouse-api`. Compose
  restarts it and it says the same thing every time. This is deliberate:
  before `OPS-4` the API started anyway, sqlx stopped at the first
  mismatch, and every newer route answered `500` while the process looked
  healthy (PRs #106 and #199). The API does not apply the migrations any
  more (`SEC-78`) — the fix for a real mismatch is to run the
  `lakehouse-db-migrate` service, not to restart until it works.
- **The database cannot be reached at all** (connection refused, a
  timeout, a closed pool): the API serves the Phase 1 routes and logs an
  `error!` at start and again every 60 s until a connection succeeds. The
  retry loop re-checks the schema the same read-only way, never applies a
  migration; if the database becomes reachable later with a schema that
  still does not match this build, the retry loop logs the same
  schema-mismatch line once and stops — a mismatch does not heal by
  waiting, and a background task cannot un-start a process that is
  already serving. `GET /health` reports `"database": "unavailable"`
  meanwhile (see "Healthcheck" above).
- **The role the API connected as is a superuser or owns a table**
  (`SEC-78`): the API refuses to start, non-zero exit, with the fixed
  sentence quoted under "Database roles" above. A superuser or a table
  owner can switch off the audit trail's append-only triggers, so the
  console never serves as one — a deployment that points `DATABASE_URL`
  back at the owner does not start, by design.
- **No pool at all** (`DATABASE_URL` is not a parsable Postgres URL):
  every Phase 2 route answers `503`, `/health` says the database is
  unavailable, and the log carries the reason.

**In practice this means:** watch `/health`'s `database` field and the
structured logs (`tracing::error!` on migration/retry/bootstrap
failures), not just process uptime. With a pool but an unreachable
database, a Phase 2 query fails as `500` with the fixed text
`database error` (the driver's own text stays in the log, never in the
response); with no pool at all it is `503`. The same applies to
ClickHouse-backed routes, which 503 the same way if ClickHouse is down —
the difference is only that in the local compose stack, ClickHouse *is*
wired into `depends_on: condition: service_healthy`, so this specific
failure mode is less likely to bite you locally than in a deployment that
skips that check.

## Email through an internal relay (SEC-56)

Alerts, digests, chart alerts, scheduled reports, comment mentions and
pipeline notifications all go out through one sender, and it talks to one
relay: `SMTP_HOST`, `SMTP_PORT`, `SMTP_SECURE`, `SMTP_USER`, `SMTP_PASS`,
`SMTP_FROM`. A relay whose certificate chains to a **private** CA (a
company CA, a service-mesh CA) used to be unreachable: the sender trusted
the built-in root store only, so the handshake failed and every send said
"the mail server could not be reached" — the same sentence as a wrong
host, and no clue about the file that is missing.

**The CA bundle.** `SMTP_CA_FILE` is the path, inside the API container, of
a PEM file with one or more CA certificates:

```bash
# the file goes into the host directory the API mounts, read-only
cp /path/to/your/ca.pem ops/smtp-ca/ca.pem
# and the API is told where to read it — the path INSIDE the container
SMTP_CA_FILE=/run/certs/smtp/ca.pem
```

Under Compose the mount is `${SMTP_CA_DIR:-./ops/smtp-ca}` at
`/run/certs/smtp`, so the default path above is the one the stack gives
you. The CAs are **added** to the built-in roots, never put in their
place: a deployment that trusts a private CA can still reach a public
relay. The file is read once, at start — replace it and restart the API.
A path that cannot be read, or that holds no PEM certificate, **stops the
API at start** with a message naming `SMTP_CA_FILE`; the API never
starts with a CA bundle it could not read.

**What the relay must look like.**

- The name on the relay's certificate must match `SMTP_HOST`. The
  hostname check stays on: there is no way to turn it off, and no way to
  accept a certificate that does not carry the name.
- Port **587** with `STARTTLS` (the default), or port **465** with
  `SMTP_SECURE=true` (implicit TLS). A relay **without** TLS is not
  supported: the connection is never plaintext, so `SMTP_PASS` is never
  sent in the clear.

**When a send fails.** The failure reasons are a closed set, and a failed
handshake has its own:

> a secure connection to the mail server could not be made

That is the reason stored on the alert and shown on the Alerts page (the
report runner says the same thing as "The email was not sent: a secure
connection to the mail server could not be made."). It means the TLS
handshake failed: the relay's certificate is not trusted — is
`SMTP_CA_FILE` the right file, and does it hold the CA that signed that
certificate? — or the name does not match — is `SMTP_HOST` the name on
the certificate? "The mail server could not be reached" still means the
relay could not be dialled at all.

## Setting the mail server from the console (`ADM-7`)

The mail server, its port, the security mode, the account and its password,
the `From` address and the console's public address can be set in the
console (**Settings → Email**) by a holder of `settings:write`. The next
alert, scheduled report or comment mention uses them, with no restart.

**The environment still wins.** A setting that is set in `.env` is used as
it is, and the console shows it read-only ("Set by the server"); a save
that sends it is refused with a 409 and nothing is written. So a team that
keeps its configuration in files keeps control: set the value in `.env` and
the console will not move it.

**The connection is one unit.** The mail server, its port, the security
mode, the account and the password belong together: they are how the API
logs in to the relay. When `.env` sets any one of `SMTP_HOST`, `SMTP_USER`
or `SMTP_PASS`, all five come from `.env` and the console shows them
read-only — so a password kept in files is never sent to a relay chosen in
the console. To move the connection to the console, remove all three from
`.env` and restart the API. `SMTP_FROM` and `CONSOLE_PUBLIC_URL` are
settings of their own and move one by one.

**To move a setting from the environment to the console:** remove it from
`.env` and restart the API. **To move it back:** put it in `.env` (and
restart), and clear it in the console — the console's value is ignored
while the environment's is set, so clearing it is optional but keeps the
two from disagreeing.

**The test email** goes to the administrator's own account address and to
nobody else: the request carries no address, so the button cannot be used
to send mail to a third party. At most one test email per person every ten
seconds; a second one is refused with a `Retry-After`. The answer is one of
a fixed set of sentences ("Sent to …", "Could not reach the mail server.",
"The mail server refused the user name or password.", "The secure
connection to the mail server failed.", "Email is not set up: the mail
server is missing.") — never the relay's own words.

**The saved password** is sealed with the installation key
(`CONNECTOR_SECRETS_KEY`) and never comes back: the screen says only
whether one is set, and the audit row (`settings.email.update`) names the
fields that changed, never a value.

**Several API processes.** A setting saved in the console reaches the other
processes within 30 seconds, not at once — each process re-reads the saved
row at most every 30 seconds. The process that saved sees its own change
immediately.

**What the console does not cover:** the CA bundle of a private relay
(`SMTP_CA_FILE`, read at start), the start-up secrets and the encryption
keys, and single sign-on. **Settings → Deployment** lists which features
are set up and what is missing for the ones that are not; it reports the
configuration, never whether the relay really answers — the test email
answers that.

## Setting the sign-in limits from the console (`ADM-8`)

The failed-login limit, the window it is counted in, the lockout, how long
sign-in records are kept and the longest life of a signed embed link can be
set in the console (**Settings → Sign-in**) by a holder of `settings:write`.
The next sign-in uses them, with no restart: a limit of 3 locks the fourth
wrong password.

**The environment still wins, one limit at a time.** A limit that is set in
`.env` is used as it is, and the console shows it read-only ("Set by the
server"); a save that sends it is refused with a 409 and nothing is written.
The other four limits are the console's to set.

**The ranges.** The console accepts 3 to 20 failed tries, a window and a
lockout of 60 to 86400 seconds, 7 to 3650 days of records and an embed link
of 300 to 86400 seconds. A value outside its range is refused with a
sentence that names the field, and nothing is written. `.env` is not bound
by those ranges: it may set a longer window or a shorter lockout.

**To move a limit from the environment to the console:** remove it from
`.env` and restart the API. **To move it back:** put it in `.env` (and
restart), and clear it in the console — the console's value is ignored
while the environment's is set.

## Giving the assistant its key from the console (`ADM-9`)

The provider address, the model and the API key can be set in the console
(**Settings → Assistant**) by a holder of `settings:write`. The next
message uses them, with no restart.

**The provider is one unit.** When `.env` holds a key — `LLM_KEY` or
`MINIMAX_API_KEY`, whatever `LLM_URL` and `LLM_MODEL` say — all three are
the environment's and the console shows them read-only; a save that sends
any of them is refused with a 409 and writes nothing. So a key kept in
files is never sent to an address chosen in the console. To move the
provider to the console, remove the key from `.env` and restart the API.

**Without a key, `LLM_URL` and `LLM_MODEL` answer for themselves.** A value
set in `.env` is used as it is and shown read-only, and a save that sends
that field is refused with a 409 — the console's saved value of it is
ignored while the environment's is set. To move the address or the model to
the console, remove that variable from `.env` and restart the API.

**The address the console sends** must be an `https://` address, and it must
not point inside the deployment's network: the same check the connector
dials use (`CONNECTOR_PROBE_ALLOWED_CIDRS`,
`CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS`) refuses an internal address, so an
administrator's account cannot make the API call a service inside it. The
environment's own address is not checked — an on-premises deployment may
point its assistant at a gateway inside its own network.

**The key** is sealed with the installation key (`CONNECTOR_SECRETS_KEY`)
and never comes back: the screen says only whether one is set, and the
audit row (`settings.assistant.update`) names the fields that changed,
never a value. The address cannot be cleared while a key is set: the key
would go to the deployment's default provider.

**The test button** makes one minimal request with the saved values and
answers with one of four fixed sentences ("The assistant answered.", "Could
not reach the provider.", "The provider refused the key.", "The provider
does not know that model.") — never the provider's own words.

**Several API processes.** A setting saved in the console reaches the other
processes within 30 seconds, not at once — each process re-reads the saved
row at most every 30 seconds. The process that saved sees its own change
immediately.

## Features unavailable in the local stack

| Feature | Needs | Symptom without it | To enable |
| --- | --- | --- | --- |
| Pipeline trigger / run status | Dagster | `503` from `/api/pipelines/*` | Bring up the `dagster` compose profile (see "Dagster (opt-in, P3)" above) and point `DAGSTER_URL`/`DAGSTER_REPO`/`DAGSTER_LOCATION` at it |
| AI chat (Copilot and Query Studio's Natural language box) | LLM API key | `503` from `/api/ai/*` | Set `LLM_URL`/`LLM_MODEL`/`LLM_KEY` (or `MINIMAX_API_KEY`) to a real OpenAI-compatible provider |
| Alert digests / threshold emails | SMTP | Alerts still evaluate; email delivery silently no-ops | Set `SMTP_HOST` (and friends) to a real SMTP relay; for a relay behind a private CA, set `SMTP_CA_FILE` as well (see "Email through an internal relay" above) |
| Scheduled reports by email (`RPT-1`) | SMTP, plus `RENDER_TOKEN_SECRET` for PDF attachments | A subscription can be saved but nothing is sent | Set `SMTP_HOST` (and friends) and `CONSOLE_PUBLIC_URL` (the link in the email) |
| Signed dashboard embeds | `EMBED_SECRET` | `POST /api/embed/data` answers `503` "embedding is not configured"; the Share dialog says so | Set `EMBED_SECRET` (see "Signed dashboard embeds (`SEC-12`)") |
| SSO / OIDC login | An OIDC provider | Local password auth only | Set in **Settings → Sign-in** (by a Platform Admin, no restart needed) or set `OIDC_ISSUER` + `OIDC_CLIENT_ID` in `.env` (and, for the browser flow, the four URLs) — see "Single sign-on (OIDC)" below and `rust/crates/lakehouse-auth/README.md` |

## Login throttling and session cleanup

`POST /api/auth/login` is throttled per identifier (username or email). After
`LOGIN_MAX_FAILURES` failures (default 5) inside a
`LOGIN_FAILURE_WINDOW_SECS` rolling window (default 900 s), that identifier is
locked out for `LOGIN_LOCKOUT_SECS` (default 300 s); every further attempt
gets `429` with a `Retry-After` header, regardless of whether the password
is right, and regardless of whether the account exists. A failed attempt
only counts when the password was actually rejected — a database error
mid-login renders as a 500 and does not count toward the lock.

There is deliberately no off switch: `LOGIN_MAX_FAILURES=0`, negative,
and unparseable values all fall back to the default (5), so an operator
cannot silence the throttle by typo. The same fallback applies to the
other two settings and to `AUTH_RETENTION_DAYS` — invalid values never
fail boot and never disable the feature.

Notes an operator should know:

- The throttle key is a SHA-256 of the trimmed, lower-cased identifier
  (username or email) — the API never stores raw credentials in `login_throttle`. The account lookup
  itself is case-sensitive (`WHERE u.email = $1`), so two spellings that
  differ only by case are different accounts but one throttle key.
- A successful login clears the failure count for that email, and a
  failure after a lock has expired starts the count fresh — one typo
  after a lockout ends does not immediately re-lock.
- The first (bootstrap) admin can be locked out like anyone else; see
  "Unlocking a lockout by hand" below.
- The counter lives in Postgres, so a horizontally-scaled deployment
  shares one limit per deployment, not per replica (rows are upserted
  atomically, so concurrent attempts all count).
- The console surfaces `429` as a lockout message with the wait time
  from `Retry-After`; nothing else on the login page changes.

### Unlocking a lockout by hand

A lockout clears itself after `LOGIN_LOCKOUT_SECS`. To clear one early,
delete the key's row (as the database owner, e.g. the `lakehouse` role):
the API's tables live unqualified in the app database's `public` schema
(migrations create them without a schema prefix and the pool sets no
`search_path` override).

```sql
DELETE FROM public.login_throttle
WHERE key_hash = encode(sha256(lower(trim(' ' from 'User@Example.Com'))::bytea), 'hex');
```

`lower(trim(...))` matches how the API derives the key for an ordinary
address (`throttle::key_for` — exact for the common case, though Rust's
`str::trim` strips all whitespace where SQL `trim(' ' …)` strips only
spaces, and `lower()` follows the database collation), and `sha256()` is
a built-in since Postgres 11 — no extension needed. Deleting the row
clears both the count and the lock; there is no separate "unlock" flag.

### Session cleanup background job

A task spawned at API boot purges, roughly hourly:

- auth sessions whose `expires_at` or `revoked_at` is more than
  `AUTH_RETENTION_DAYS` days old (default 30);
- service credentials revoked more than `AUTH_RETENTION_DAYS` days ago;
- `login_throttle` rows that are no longer locked AND whose failure
  window has passed — this one is NOT gated by `AUTH_RETENTION_DAYS`:
  such a row can never lock again (the next failure starts a fresh
  window), so it goes as soon as its window lapses, not 30 days later.

It logs purge counts at each run and skips a tick if the previous run
has not finished (`MissedTickBehavior::Skip`). It is best-effort, not a
guarantee:
nothing promises a session is gone within any particular bound. The job
only deletes — it does not rotate anything, and an ACTIVE (non-revoked)
service token never expires or gets cleaned up no matter how old it is;
rotation is a manual, operator-driven act.

## Trusted proxies: whose `X-Forwarded-For` the API reads (`SEC-75`)

`TRUSTED_PROXIES` names the proxies whose `X-Forwarded-For` the API may
read. A request from a peer that is not on the list IS the source, whatever
its header says; a request from a peer that is on the list takes the
right-most `X-Forwarded-For` entry that is not itself trusted. An empty list
trusts no header at all, so every request's source is the address of the
peer that sent it.

What to list:

- An edge proxy or load balancer that OVERWRITES `X-Forwarded-For` with the
  address it saw, and only such a proxy.
- That proxy's address or network. The API then takes the right-most
  `X-Forwarded-For` entry that is not itself trusted, which is the address
  that proxy saw.
- That proxy's compose service name. The name is resolved again every five
  minutes, because a compose network's addresses are not fixed and a
  recreated container comes back with another one.

An entry that is neither a network, nor an address, nor a service name stops
the API at start: a dropped entry would quietly stop trusting a proxy the
operator named, and every caller would then look like one source.

**The limit of the current deployment.** With the default empty
`TRUSTED_PROXIES`, the header is never read and every request through the
console has the console's address as its source. The per-source 429 is
therefore OFF: with one shared source, a limit would 429 everyone behind the
console. The client source counting and the audit compaction still run.

**Behind a listed edge proxy**, every path to the API must go through that
edge; a peer not on the list remains its own source. The edge must OVERWRITE
`X-Forwarded-For` with the address it saw, not append to it. The console's
`/api` rewrite keeps a client-supplied header unchanged (Next.js sets it
with `??=`), so a caller behind it could otherwise name its own source and
evade the limit. The console-side fix — the console setting the header from
its own peer, or a dedicated edge container — is `SEC-82`, not part of this
change. The API ignores a header whose peer is not trusted.

## Proposal: `GET /api/auth/providers` (not built)

**SSO is currently gated by a build-time flag, not a runtime one.** The
frontend can't read the Rust process's environment directly, so whether
the SSO login button shows up is controlled by `NEXT_PUBLIC_SSO_ENABLED`
at *Next.js build time* — it can't react to whether `OIDC_ISSUER` /
`OIDC_CLIENT_ID` are actually configured on the backend at runtime. That
means a deployment can build with SSO UI enabled but the backend
unconfigured (dead button), or the reverse (backend ready, but the UI
never shows it without a rebuild).

**Proposal:** add `GET /api/auth/providers`, unauthenticated, returning:

```json
{ "local": true, "oidc": { "enabled": true, "providerName": "okta" } }
```

derived directly from `AppState::auth.oidc.is_some()` (already computed at
startup from `OIDC_ISSUER`/`OIDC_CLIENT_ID` — see `state.rs`) and
`Config::oidc_provider_name`. The frontend would call this once (e.g. on
the login page mount, or server-side in the login route) instead of
reading a build-time env var, and show/hide the SSO button based on the
live response.

**Rationale:**
- Removes the "backend truth, frontend build flag" split — one source of
  truth, read at request time.
- Zero new attack surface: this endpoint answers "is SSO configured," not
  "here are the secrets" — no issuer secrets, client secrets, or JWKS
  contents belong in the response, only booleans/labels already meant to
  be public UI copy (the provider name shows up on the login button
  either way).
- Lets ops flip OIDC on/off (e.g. during an incident, or a provider
  migration) by restarting the Rust process with new env vars, without a
  frontend rebuild+redeploy.

**Not built in this phase** because it touches `routes/auth.rs` and
`routes/mod.rs` router wiring, which is out of scope here — left as a
proposal for whoever owns the auth surface next.

## Single sign-on (OIDC)

Browser sign-in is an authorization-code flow with PKCE, served by the API
(`GET /api/auth/oidc/start` → the provider → `GET /api/auth/oidc/callback`),
which sets the ordinary `lh_session` cookie the password login also sets.
`rust/crates/lakehouse-auth/README.md` is the reference for how a token is
verified and how groups map to roles; this section is the operator's side:
which settings go with which provider, and what each provider cannot do.

OIDC turns on only when **both** `OIDC_ISSUER` and `OIDC_CLIENT_ID` are set.
With either unset, `AuthState::oidc` stays `None` and the `oidc/*` routes
answer `503` rather than misbehaving — the same posture as every other
opt-in feature here. The browser flow reads three more settings the
resource-server path does not: `OIDC_AUTHORIZE_URL`, `OIDC_TOKEN_URL` and
`OIDC_REDIRECT_URI` (all read from the API's own config, never from the
request — that is what closes the open-redirect on `next`). A confidential
client also sets `OIDC_CLIENT_SECRET`.

| Setting | Required | Default | Notes |
| --- | --- | --- | --- |
| `OIDC_ISSUER` | to enable OIDC | unset | Compared byte-for-byte with the token's `iss`. |
| `OIDC_CLIENT_ID` | to enable OIDC | unset | Must appear in the token's `aud`. |
| `OIDC_AUTHORIZE_URL` | for the browser flow | unset | The provider's authorization endpoint; unset makes `oidc/start` `503`. |
| `OIDC_TOKEN_URL` | for the browser flow | unset | The provider's token endpoint. |
| `OIDC_REDIRECT_URI` | for the browser flow | unset | This deployment's callback: `<api-origin>/api/auth/oidc/callback`. Register the same value on the provider. |
| `OIDC_CLIENT_SECRET` | for a confidential client | unset | Sent only in the code exchange; never logged, redacted in `Config`'s `Debug`. |
| `OIDC_JWKS_URL` | no | discovery | The key set's address. Unset means it is read from the provider's discovery document (`{OIDC_ISSUER}/.well-known/openid-configuration`, its `jwks_uri`), on the first token check. Set it only when that document is unavailable or names a key set this deployment cannot reach; an explicit value wins and no discovery request is made. |
| `OIDC_PROVIDER_NAME` | no | `default` | Label behind `oidc:<name>` in `auth_identity.provider`. |
| `OIDC_GROUPS_CLAIM` | no | `groups` | Which token claim carries the caller's groups. |
| `OIDC_ROLE_MAP` | no | empty | `group=Role Name,...`; a group not named here is ignored. |
| `OIDC_JIT_PROVISIONING` | no | `false` | Exactly the string `true` (not `TRUE`/`1`/`yes`) creates an `app_user` on first sign-in. |
| `OIDC_TRUST_EMAIL` | no | `false` | Exactly the string `true` joins an existing account by email even when the token does not carry `email_verified: true` (`SEC-65`). Only for a provider that never sends the claim; check yours with the test sign-in. |
| `OIDC_CLOCK_SKEW_SECONDS` | no | `60` | Leeway on `exp`/`nbf`; an unparseable value falls back to `60` instead of failing boot. |
| `OIDC_POST_LOGOUT_REDIRECT_URI` | no | unset | Where the provider sends the browser back to after the sign-out ends the provider's session too. Must be registered with the provider as a valid post-logout redirect URI, or the provider refuses the logout. Unset (the default): the sign-out ends this deployment's session only. |
| `OIDC_PROMPT` | no | `login` | The `prompt` the browser sign-in sends the provider (`login`, `consent`, `select_account`). `login` makes the provider show its **login form** on every sign-in, so the person at the keyboard picks the account. `off` sends no prompt at all and the provider reuses the session it already holds for that browser — see "Sign out, then sign in again" below. An empty value is the default. |

**Sign out, then sign in again.** Two things have to end for the next
sign-in to be a fresh one, and this deployment ends both:

1. **This deployment's session.** The sign-out revokes it and clears the
   cookie (`routes/auth.rs`'s `logout`).
2. **The provider's session.** The provider holds one too, for that
   browser, and it is what a sign-in is answered from when the browser
   still has it — which is why "sign out, then sign in" used to land on
   whoever used that machine last. The sign-out therefore sends the browser
   to the provider's own logout address as well
   (`end_session_endpoint`, read from the provider's discovery document),
   and the provider ends its session and sends the browser back to
   `OIDC_POST_LOGOUT_REDIRECT_URI`. For a connection set in the
   environment, which reads no discovery document for its addresses, the
   sign-out reads it when it needs the logout address, waiting at most 5
   seconds; a provider that does not answer then keeps its own session,
   and this deployment's session ends regardless.

The second one needs that address registered with the provider as a valid
post-logout redirect URI (Keycloak: the client's **Valid post logout
redirect URIs**); without it the provider refuses the logout, so the
deployment does not send the browser there at all.

With the provider's session gone, the next sign-in shows the provider's
**login form** with the username field again — the account is the person's
choice, every time. `OIDC_PROMPT=login` (the default) makes the provider
ask again even when its session is still there; `OIDC_PROMPT=off` sends no
prompt at all and lets the provider reuse its own session, which is the
comfortable behaviour on a private machine and the surprising one on a
shared one. An empty value is the default, not an opt-out: compose always
passes the variable, so "empty" cannot mean "the operator said nothing".

**Where the signing keys come from.** With `OIDC_JWKS_URL` unset, the API
reads the provider's discovery document
(`{OIDC_ISSUER}/.well-known/openid-configuration`) and uses its `jwks_uri`
(`SEC-38`). The document is read on the first token check — not at start-up,
so an unreachable provider does not stop the API — and cached with the key
set for five minutes, or re-read the moment a token names a key id the cache
does not know. It is trusted only when its own `issuer` equals
`OIDC_ISSUER` exactly and `jwks_uri` is an absolute `https` URL (`http` only
under an `http` issuer, which is how the local test providers are reached);
otherwise every token is refused with the same generic 401 and a `warn` line
names the failed check. Set `OIDC_JWKS_URL` to skip discovery entirely, for
a provider that publishes no discovery document or one this deployment
cannot reach.

### Setting up single sign-on in Settings

Platform Admins can configure OIDC single sign-on directly from the console under **Settings → Sign-in** without restarting the API service. The configuration takes effect immediately upon saving.

**Set `CONSOLE_PUBLIC_URL` first.** A sign-in has to return the person to
this deployment, so the callback address is
`<CONSOLE_PUBLIC_URL>/api/auth/oidc/callback` (the API's own configuration,
never a request header). `OIDC_REDIRECT_URI` still wins when it is set. With
neither set, the connection cannot be used: **Settings → Sign-in** shows
`ready: false` with the sentence "Set CONSOLE_PUBLIC_URL …", and the sign-in
page shows no SSO button. Saving still works, so an administrator can fill the
form first and set the address afterwards.

**The addresses come from the provider's discovery document.** A connection
saved in Settings stores only the issuer, the client ID and the secret. The
authorize address, the token address and the key set are read from
`<issuer>/.well-known/openid-configuration` (`authorization_endpoint`,
`token_endpoint`, `jwks_uri`) the first time the connection is used, and cached
with the settings. Each of them must be an `https://` address outside this
deployment's network, checked the same way the issuer is; one that is not
leaves the connection "not ready" and nothing is sent to it. A value set in
`.env` (`OIDC_AUTHORIZE_URL`, `OIDC_TOKEN_URL`, `OIDC_JWKS_URL`,
`OIDC_REDIRECT_URI`) still wins per value and shows as "Set by the server".

The settings form provides:
- **Issuer URL**: The base URL of the OIDC provider (must be a valid `https://` endpoint).
- **Client ID**: The OIDC client identifier.
- **Client secret**: Stored securely as a sealed secret in the database and never returned over the wire; can be replaced or cleared.
- **Provider display name**: Optional friendly name shown on the sign-in button (defaults to `default`).
- **Groups claim**: The claim key in the ID token that carries groups (defaults to `groups`).
- **Just-in-time provisioning**: When enabled, creates local user accounts automatically upon first successful sign-in.
- **Trust this provider's emails**: Off by default. When on, a first sign-in joins an existing account by email even though the provider did not confirm the address (`SEC-65`, below). Read-only when `OIDC_TRUST_EMAIL` is set in the environment.
- **Role mapping**: Maps external IdP group names to local deployment roles (`admin`, `developer`, `viewer`, etc.).

#### Joining an existing account: a confirmed email is required

When single sign-on creates an account (just-in-time provisioning on) and
the token carries an email, the API joins it to an existing local account
with that address only when the provider confirmed the address: the ID
token must carry `email_verified: true` (backlog `SEC-65`; OpenID Connect
Core 1.0 section 5.1). A missing claim and `false` mean the same thing — not
confirmed — because a provider that lets people type any address would
otherwise let them sign in as an existing Lakehouse user, a Platform Admin
included.

- **Not confirmed, an account has that address:** the sign-in is refused.
  Nothing is created and the existing account's row is not changed. The
  person is sent back to the sign-in page with "Your identity provider did
  not confirm your email address, so this sign-in cannot be joined to your
  existing account. Ask an administrator.", and the Audit Log gains
  `auth.oidc.link_refused` (outcome `refused`) with the provider label and
  the subject — never the email.
- **Not confirmed, no account has that address:** a new account is created
  **without** the email. The unconfirmed address is not stored and is not
  used as the display name; the username falls back to
  `preferred_username`, else `sub@<provider>`.
- **Confirmed, an account has that address:** joined, exactly as before.
- **A deactivated account** answers as it did before this change (`ADM-4`):
  the generic credentials refusal, whether the email was confirmed or not.
- **Someone already joined** (an `auth_identity` row exists for this
  provider and subject) signs in as before; the rule only decides a *new*
  join, by email.

**Trusting a provider's emails (`OIDC_TRUST_EMAIL`, default off).** Some
providers do not send `email_verified`. This document does not claim which
ones: use **Test sign-in** (Settings → Sign-in), which shows `Email
verified: Yes`, `No` or `Not reported` for a real token from your provider.
If it is not `Yes` and those people must reach existing accounts, turn on
**Trust this provider's emails** in Settings → Sign-in, or set
`OIDC_TRUST_EMAIL=true` in `.env`. It is one switch for the deployment's one
provider, off by default; a value in the environment owns it and the console
shows it read-only. Turning it on says "whatever address this provider
reports is this person's address", so turn it on only for a provider whose
accounts you trust to hold the right one. Every change is recorded by the
existing `settings.sso.update` audit row, naming the field.

**On upgrade.** A first sign-in through single sign-on is no longer joined
to an existing account unless the provider confirms the email or the switch
is on. People already joined are unaffected. After the upgrade, check the
Audit Log for `auth.oidc.link_refused`.

**Testing sign-in.** The **Test sign-in** button tests the current draft settings before saving:
- It launches an authorization-code flow in a new browser window, using the draft's own discovery document for the authorize, token and key-set addresses — never the saved connection's.
- Upon completion, the IdP redirects back to the deployment's callback, which validates the token claims and role mapping without creating a user, session, or login audit row.
- A result card displays the returned subject, email, whether the provider verified that email, extracted groups, mapped roles and whether the groups claim was replaced by an overage marker, or any classified error (for example, "The provider refused the client ID or secret", or "The identity provider could not be reached").
- A run uses only the client secret sealed into it when it was created; it never falls back to `OIDC_CLIENT_SECRET`.

#### Environment variable precedence (`.env` wins)

Settings defined in the environment (`/opt/rantai-lakehouse/.env`) take precedence over values saved in the console:
- **Connection as a unit**: If `OIDC_ISSUER` or `OIDC_CLIENT_ID` is set in the environment, the connection parameters (`issuer`, `client ID`, `client secret`, `authorize URL`, `token URL`, `JWKS URL`, and `redirect URI`) are server-owned and become read-only in the console with the label "Set by the server". The server refuses updates to any server-owned field with HTTP 409 (`SET_BY_THE_SERVER`).
- **Individual settings**: `OIDC_PROVIDER_NAME`, `OIDC_GROUPS_CLAIM`, `OIDC_ROLE_MAP`, `OIDC_JIT_PROVISIONING` and `OIDC_TRUST_EMAIL` are server-owned only if their specific environment variable is set.

#### Internal IdP via `.env`

For security, the console restricts `Issuer URL` to public `https://` endpoints that resolve outside private network IP ranges (SSRF protection). If you run an internal or development identity provider (such as Keycloak inside the Docker compose network or a private IdP reachable only via HTTP or internal IP), configure it in `/opt/rantai-lakehouse/.env`:
- Set `OIDC_ISSUER` (and endpoints such as `OIDC_AUTHORIZE_URL`, `OIDC_TOKEN_URL`, and `OIDC_JWKS_URL`) in `.env`.
- Ensure `CONNECTOR_INTERNAL_HOSTS` includes the host name or IP of the internal IdP so the API's SSRF probe permits connections to it.

The staging deployment does exactly this — see "Keycloak on the staging deployment" below.

### Keycloak

Keycloak is the automated gate's provider: a real OIDC server, not the mock.
Its override (`ops/sso/docker-compose.keycloak.override.yml`, profile `sso`)
and the gate (`ops/g10/g10_sso_test.py`) run Keycloak **in the compose
network only** — no host port is published. `docs/plans/SEC-3-RESULT.md`
records the gate's measured result.

| Setting | Local gate value | Real Keycloak |
| --- | --- | --- |
| `OIDC_ISSUER` | `http://keycloak:8080/realms/lakehouse` | `https://<host>/realms/<realm>` |
| `OIDC_AUTHORIZE_URL` | `.../protocol/openid-connect/auth` | same path on the host |
| `OIDC_TOKEN_URL` | `.../protocol/openid-connect/token` | same path on the host |
| `OIDC_JWKS_URL` | `.../protocol/openid-connect/certs` | same path on the host |
| `OIDC_REDIRECT_URI` | `http://lakehouse-api:8080/api/auth/oidc/callback` | `<api-origin>/api/auth/oidc/callback` |
| `OIDC_GROUPS_CLAIM` | `groups` | `groups` |

Discovery lives at `/realms/<realm>/.well-known/openid-configuration`; the
four endpoints above are its `authorization_endpoint`, `token_endpoint` and
`jwks_uri`. Keycloak publishes groups through an `oidc-group-membership-mapper`
whose `full.path` is `true` by default (it then emits `/top/level1`, not
`top/level1`) — set it `false` for the plain name `OIDC_ROLE_MAP` expects, as
the gate's realm template does. (Keycloak docs: `securing-apps/oidc-layers`,
`admin-api/protocol-mappers`.)

To run the gate by hand, put throwaway values in `.env` for
`KEYCLOAK_ADMIN_PASSWORD`, `OIDC_CLIENT_SECRET`, `SSO_USER_A_PASSWORD` and
`SSO_USER_B_PASSWORD` (`ops/init-env.sh` writes a `.env` if you have none;
fill the empty `OIDC_CLIENT_SECRET=` line rather than adding a second), then:

```bash
docker compose -p sso -f docker-compose.yml \
  -f ops/sso/docker-compose.keycloak.override.yml --profile sso \
  up -d --build lakehouse-api keycloak
docker compose -p sso -f docker-compose.yml \
  -f ops/sso/docker-compose.keycloak.override.yml --profile sso \
  run --rm sso-test-runner
docker compose -p sso -f docker-compose.yml \
  -f ops/sso/docker-compose.keycloak.override.yml --profile sso down -v
```

#### Keycloak on the staging deployment

The staging deployment signs people in through its **own** Keycloak, started
by the same deploy that starts the rest of the stack:
`ops/sso/docker-compose.staging-keycloak.override.yml` (profile `sso`) adds
the provider, a one-shot database initialiser and a one-shot realm renderer
next to the base `docker-compose.yml`. It is a second override file on
purpose: the gate's own override (above) is a CI-only stack that publishes no
host port and runs `start-dev` with an in-container H2 database, and the two
contexts want opposite things.

The staging provider differs from the gate's in four ways, and each is a
decision, not an accident:

| | Gate (`ops/sso/docker-compose.keycloak.override.yml`) | Staging (`ops/sso/docker-compose.staging-keycloak.override.yml`) |
| --- | --- | --- |
| Address | `http://keycloak:8080`, in the compose network only | a published host port, so a browser can reach it |
| Database | in-container H2 (`start-dev`) | its own database on the `postgres` service (`start`) |
| Realm | `ops/sso/realm.template.json`, `ops/sso/render_realm.py` | `ops/sso/staging-realm.template.json`, `ops/sso/render_staging_realm.py` |
| Image | `quay.io/keycloak/keycloak:26.8.1` (pinned by digest) | the same image, the same pin |

**Where the address comes from.** It is this deployment's own address, so it
is not in the repository (`AGENTS.md` rule 12). The `staging` environment
carries two variables (Settings → Environments → staging → Configuration
variables):

| Variable | What it is |
| --- | --- |
| `SSO_PUBLIC_BASE_URL` | the address the browser reaches the provider on, e.g. `http://<host>:<port>` |
| `SSO_CONSOLE_URL` | the address of the console the browser comes back to; defaults to `SSO_PUBLIC_BASE_URL` |
| `SSO_REALM` | the realm's name; defaults to `lakehouse` |

The deploy workflow turns them into the whole connection and writes it into
`.env`:

| Setting | Value on staging |
| --- | --- |
| `OIDC_ISSUER` | `{SSO_PUBLIC_BASE_URL}/realms/{SSO_REALM}` |
| `OIDC_CLIENT_ID` | `lakehouse` |
| `OIDC_CLIENT_SECRET` | the `STAGING_OIDC_CLIENT_SECRET` repository secret |
| `OIDC_AUTHORIZE_URL` / `OIDC_TOKEN_URL` | `{OIDC_ISSUER}/protocol/openid-connect/{auth,token}` |
| `OIDC_JWKS_URL` | `{OIDC_ISSUER}/protocol/openid-connect/certs` (not `{issuer}/.well-known/jwks.json` — Keycloak publishes its keys here) |
| `OIDC_REDIRECT_URI` | `{SSO_CONSOLE_URL}/api/auth/oidc/callback` |
| `OIDC_PROVIDER_NAME` | `keycloak` |
| `OIDC_GROUPS_CLAIM` | `groups` |
| `OIDC_ROLE_MAP` | `analysts=Analyst,lakehouse-admins=Platform Admin` |
| `OIDC_JIT_PROVISIONING` | `true` |
| `OIDC_TRUST_EMAIL` | `false` |

The credentials — the provider's bootstrap admin password, the confidential
client's secret and the three test users' passwords — are repository secrets
named `STAGING_KEYCLOAK_ADMIN_PASSWORD`, `STAGING_OIDC_CLIENT_SECRET` and
`STAGING_SSO_USER_{A,B,C}_PASSWORD`. The secret the realm imports and the
secret the API sends are the same value; the realm renderer
(`ops/sso/render_staging_realm.py`) writes it into the realm file and fails
closed when it is missing.

**The callback returns to the console, not to the API.** The session cookie
is set on the origin the browser signed in on, so the callback address is
the console's own address; the console proxies `/api/*` to the API
(`next.config.ts`'s rewrites), so the API receives the callback on the same
origin the person came from. A callback pointing at the API's own address
would set the cookie on a different origin, and the sign-in would end at a
logged-out console.

**The login button is a build-time flag.** The console renders "Continue with
SSO" only when `NEXT_PUBLIC_SSO_ENABLED=true` was baked into the bundle
(`src/features/auth/login-page.tsx`), so the staging deploy builds the
frontend with that flag. Without it the backend is ready and the UI shows
nothing — a build-time split, not a runtime one; "SSO is gated by a
build-time flag" in `docs/KNOWN-LIMITATIONS.md` says why.

**The realm.** `ops/sso/staging-realm.template.json` holds the realm with
the client secret, the users' passwords and the callback address left empty;
the renderer fills them in before the provider starts. The realm has the
confidential client `lakehouse`, the groups `analysts` and
`lakehouse-admins`, and three users — one in `analysts`, one in
`lakehouse-admins`, one in no group (the case that must end with no
permissions at all). The groups reach the token as bare names because the
realm's mapper runs with `full.path=false`.

**Verifying it.** Sign in through the console and read `GET /api/auth/me`:
a user in `analysts` gets the Analyst role's permissions, a user in
`lakehouse-admins` gets the admin wildcard, and a user in no group gets
none. The provider's own admin console is at `{SSO_PUBLIC_BASE_URL}/admin`,
with the bootstrap admin from the repository secret.

**Limits, honestly.** The provider speaks plain HTTP on the office LAN
(`KC_HTTP_ENABLED`), because the staging deployment has no TLS terminator;
its issuer is therefore an `http://` address, which is exactly why the
connection lives in `.env` and not in the console's own SSO form (the form
refuses an issuer that is not `https://` or that resolves inside the
deployment's network). The provider's admin console is reachable from the
LAN. `--import-realm` only fills an **empty** realm, so a realm an
administrator has changed is not overwritten by a later deploy — but a
realm that is deleted is re-imported. Changing `SSO_PUBLIC_BASE_URL` breaks
every sign-in until the provider's own hostname, the issuer and the
registered callback move together, which is one deploy's work: change the
variable, redeploy, and the realm is imported into a fresh database.

**Rotating a credential needs two changes.** The imported realm is not
overwritten by a later deploy, so a new `STAGING_OIDC_CLIENT_SECRET` (or a
new test user's password) reaches the API but **not** the provider: the
client's secret in the provider's admin console has to be changed as well,
or the realm's database dropped so the next start imports it again. A
deployment whose secret and its realm disagree fails at the token exchange
("invalid_client"), not at the login form.

### Microsoft Entra ID

Register an application in the Entra admin center (App registrations → New
registration); note the **Application (client) ID** and **Directory (tenant)
ID**, and add a **Web** redirect URI equal to `OIDC_REDIRECT_URI`. Create a
client secret under Certificates & secrets. To carry groups, add the
**groups** optional claim (Token configuration → Add groups claim) to the ID
token. Entra's issuer and endpoints are per tenant:

| Setting | Value |
| --- | --- |
| `OIDC_ISSUER` | `https://login.microsoftonline.com/<tenant-id>/v2.0` |
| `OIDC_CLIENT_ID` | the application (client) id |
| `OIDC_CLIENT_SECRET` | the client secret value |
| `OIDC_AUTHORIZE_URL` | `https://login.microsoftonline.com/<tenant-id>/oauth2/v2.0/authorize` |
| `OIDC_TOKEN_URL` | `https://login.microsoftonline.com/<tenant-id>/oauth2/v2.0/token` |
| `OIDC_JWKS_URL` | optional — discovery names `https://login.microsoftonline.com/<tenant-id>/discovery/v2.0/keys`; set it only to skip discovery |
| `OIDC_REDIRECT_URI` | `<api-origin>/api/auth/oidc/callback` |
| `OIDC_GROUPS_CLAIM` | `groups` |

**Limits.** Entra's `groups` claim carries group **object ids** (GUIDs), not
names, so `OIDC_ROLE_MAP` keys are those GUIDs. When a user is in more groups
than the claim can hold, Entra replaces the claim with an overage marker
(`_claim_names`/`_claim_sources`, or `hasgroups` in the implicit flow) and
the group list must be fetched from Microsoft Graph instead — the console
does not follow that. `SEC-39` makes the case visible rather than silent:
the code flow this deployment uses carries `_claim_names`, so the sign-in
still succeeds, a `warn` line records the user and provider (never the
token or the claim source), and the console shows: "Your account is in more
groups than the sign-in token can list, so no group-based role was applied.
Ask an administrator to assign your role directly or to limit the groups
sent in the token." Following the Graph link to apply the mapped role
remains the full fix and is not built. (Microsoft docs:
<https://learn.microsoft.com/en-us/entra/identity-platform/access-token-claims-reference>,
the `groups` and overage claims.)

### Google

Create an OAuth client (Google Cloud console → APIs & Services →
Credentials → OAuth client ID, type **Web application**) and add the
authorized redirect URI equal to `OIDC_REDIRECT_URI`. Google publishes a
discovery document at
`https://accounts.google.com/.well-known/openid-configuration`, so
`OIDC_JWKS_URL` can stay unset; the value it names is shown below for an
operator who prefers to set it explicitly:

| Setting | Value |
| --- | --- |
| `OIDC_ISSUER` | `https://accounts.google.com` |
| `OIDC_CLIENT_ID` | the OAuth client id, ending `.apps.googleusercontent.com` |
| `OIDC_CLIENT_SECRET` | the client secret |
| `OIDC_AUTHORIZE_URL` | `https://accounts.google.com/o/oauth2/v2/auth` |
| `OIDC_TOKEN_URL` | `https://oauth2.googleapis.com/token` |
| `OIDC_JWKS_URL` | optional — `https://www.googleapis.com/oauth2/v3/certs` |
| `OIDC_REDIRECT_URI` | `<api-origin>/api/auth/oidc/callback` |
| `OIDC_GROUPS_CLAIM` | not usable — see below |

**Limit, stated honestly (D3):** Google's `id_token` carries no groups
claim, and there is no supported way to add one. So `OIDC_ROLE_MAP` cannot
map anything for Google: a Google sign-in gets whatever its local
`app_user_role` rows grant, and a JIT-provisioned account starts with none
until an administrator assigns a role. Group-based authorization on Google
is therefore not supported. (Google docs:
<https://developers.google.com/identity/openid-connect/reference>.)

## Postgres backup / restore

Scripts: `scripts/backup-postgres.sh`, `scripts/restore-postgres.sh`. Both
assume the `docker-compose.yml` `postgres` service is running and shell
out to it via `docker compose exec`.

### Backup

```bash
scripts/backup-postgres.sh [output-dir]   # default: ./backups
```

Runs `pg_dump -Fc` (custom format — compressed, supports selective
`pg_restore`) inside the `postgres` container and writes
`<db>-<UTC-timestamp>.dump` into the output directory (git-ignored;
`backups/` is not meant to be committed). Prunes dumps for that database
older than `RETENTION_DAYS` (default 14) after each run.

### Restore

```bash
scripts/restore-postgres.sh <dump-file> [target-db]
```

Restores via `pg_restore --clean --if-exists --no-owner`. **Always
restore into a scratch database first** (`[target-db]`) to verify a dump
before trusting it — restoring into the live database name is destructive
(`--clean` drops existing objects before recreating them). The script
creates `[target-db]` if it doesn't already exist.

### Retention and location

Backups land in `./backups/` by default (override with `BACKUP_DIR` or
the first positional argument). This directory is local to whatever host
runs the script — for anything beyond local dev, point `BACKUP_DIR` at
durable, off-host storage (a mounted volume synced elsewhere, object
storage, etc.) and run the backup script on a schedule (cron/systemd
timer/CI job), not just ad hoc. `RETENTION_DAYS` (default 14) controls how
long local dumps are kept before the backup script prunes them on its own
next run — it does not proactively delete on a timer by itself.

This procedure was tested end-to-end as part of this phase: a backup was
taken, a scratch database was restored from it, and the restore was
verified by querying the restored data. See the phase report for the
actual command transcript.

## Dedicated-bucket backup job (OPS-7 / WS5 item G2)

The script-based procedure above covers only `${POSTGRES_DB:-lakehouse}`
(the app database) and writes to local disk. `dagster/dispar_orchestrate/
backup_job.py`, run via the `backups` compose profile, covers the entire
Lakehouse state (OPS-7 D1):
1. **The four Postgres databases:** the application database (`lakehouse`),
   Lakekeeper's REST catalog metadata (`lakekeeper`), OpenFGA's authorization
   tuples (`openfga`), and Dagster's run storage/event logs (`dagster`).
2. **The warehouse object store bucket:** full incremental mirror of all
   Apache Iceberg data and metadata files (streaming via `s3fs`) into
   `<BACKUP_S3_BUCKET>/warehouse/`.
3. **ClickHouse databases:** all non-catalog, non-system databases (such as
   `lake`, holding change-capture offsets and ingest facts) backed up via
   native `BACKUP DATABASE <db> TO S3(...)` into
   `<BACKUP_S3_BUCKET>/clickhouse/<timestamp>/<db>/`.

All components land in an **S3-compatible bucket dedicated to backups**,
never inside the shared warehouse bucket.

**Why a dedicated bucket, not the warehouse bucket — security, not
preference.** One of the four databases is the identity database
(`app_user`/`auth_identity`, holding password and service-token hashes).
Writing that dump into the same bucket every warehouse-scoped credential
(every ingestion connector, every Iceberg reader) can already read would
turn compromise of ANY ONE of those credentials into compromise of every
user's password hash — a privilege-escalation path the warehouse bucket's
access domain was never meant to grant. `backup_job.py` therefore reads
its own `BACKUP_S3_*` endpoint, bucket, and credentials, entirely
separate from `RUSTFS_*`/`CONNECTOR_S3_*`. Furthermore, read access
to the warehouse bucket uses dedicated read-only credentials
(`BACKUP_WAREHOUSE_ACCESS_KEY` / `BACKUP_WAREHOUSE_SECRET_KEY`), ensuring
the backup process cannot mutate live warehouse data.

### Configure

Set in your `.env`:
- Target backup bucket: `BACKUP_S3_ENDPOINT`, `BACKUP_S3_BUCKET`,
  `BACKUP_S3_ACCESS_KEY`, `BACKUP_S3_SECRET_KEY` (and `_SECRET_REF` vars).
- Source warehouse credentials (read-only): `BACKUP_WAREHOUSE_ACCESS_KEY`,
  `BACKUP_WAREHOUSE_SECRET_KEY` (and `_SECRET_REF` vars).
- Source warehouse target: `BACKUP_WAREHOUSE_ENDPOINT` (default: `http://rustfs:9000`),
  `BACKUP_WAREHOUSE_BUCKET` (default: `lakehouse-warehouse`).
- ClickHouse connection: `CH_URL` (default: `http://clickhouse:8123`),
  `CH_USER` (default: `default`), `CH_PASSWORD` (if configured).
- Retention: `BACKUP_RETENTION_DAYS` (default `30`) controls retention pruning
  for database dumps and ClickHouse backups. Warehouse mirrored objects are
  never pruned by age (historical Iceberg snapshots may still reference them).

These must-set credential values are **required** (`${VAR:?}`, no default)
in `ops/backups/docker-compose.backups.override.yml`, added with `-f` only
when a backup runs. Placing them in the override file ensures `docker compose
--profile '*' config --quiet` continues to validate cleanly in checkouts that
do not run backups.

### Run

```bash
docker compose -f docker-compose.yml \
  -f ops/backups/docker-compose.backups.override.yml \
  --profile backups run --rm backup-job
```

Without the `-f ops/backups/...` override (or with any required variable
unset), this refuses to start — a `backups` profile enabled with no
bucket configured is a clear startup failure, never a silent write into
the wrong place, and never a silently-skipped backup reported as
successful. A failure in any component raises immediately (`dagster.Failure`)
and aborts the run.

**Scheduling:** this is not (yet) wired as an automatic in-process
Dagster job/schedule — see `backup_job.py`'s module doc for why (in
short: doing so safely would require threading these same bucket/DB
credentials into the always-on `dagster-code-location` service, which
would make every `dagster`-profile deployment require backup
configuration too). Run the command above from an external trigger (host
cron, a systemd timer, or a CI scheduled job) on whatever cadence your
retention policy assumes (nightly, matching `BACKUP_RETENTION_DAYS`'s
default 30-day window, is a reasonable starting point).

### Full restore procedure (`scripts/restore-from-backup.sh`)

A full recovery across all Lakehouse components is automated by
`scripts/restore-from-backup.sh`.

```bash
# Preview usage and options
scripts/restore-from-backup.sh --help

# Execute restore from a specific timestamp
scripts/restore-from-backup.sh 20261016T074234Z

# Force restore even if local data volumes are not empty
scripts/restore-from-backup.sh --force 20261016T074234Z
```

**Restoration order (OPS-7 E4):**
1. **Empty-volume safety check:** The script checks all compose data volumes
   (`postgres_data`, `rustfs_data`, `clickhouse_data`) and refuses to run
   if existing data is found unless `--force` is passed, preventing partial
   overwrite corruption.
2. **Step 1: PostgreSQL restore alone first:** Starts Postgres in isolation
   while other containers are down, drops and recreates the 4 databases
   (`lakehouse`, `lakekeeper`, `openfga`, `dagster`), and restores each
   from `s3://<BACKUP_S3_BUCKET>/<db>/<timestamp>.dump` via `pg_restore`.
   Restoring alone first guarantees that Lakekeeper and API initialization
   do not race with or destructively overwrite restored tables.
3. **Step 2: Warehouse bucket restore:** Starts RustFS (or object store) and
   syncs `s3://<BACKUP_S3_BUCKET>/warehouse/` back to
   `s3://<BACKUP_WAREHOUSE_BUCKET>/`.
4. **Step 3: ClickHouse restore:** Starts ClickHouse, discovers all backed-up
   databases under `s3://<BACKUP_S3_BUCKET>/clickhouse/<timestamp>/`, drops
   stale databases, and runs `RESTORE DATABASE <db> FROM S3(...)`.
5. **Step 4: Stack bring-up:** Starts the remaining services
   (`lakekeeper`, `openfga`, `lakehouse-api`, `dagster`) and waits for
   readiness.

**Verified Recovery Performance (OPS-7-AC3):**
Tested end-to-end in a timed recovery drill (`ops7drill`). Total restore
duration across all 4 Postgres databases, 9 Iceberg objects, and ClickHouse
state was **82 seconds** (94 seconds total to full API readiness). See
[docs/plans/OPS-7-RESULT.md](plans/OPS-7-RESULT.md) for the complete drill
report and component timing table.

## Local-disk backup (REL-2 S1-T4)

The bucket job above needs an S3-compatible bucket. An air-gapped host has
none, so there is a second target: the local disk. One command, no bucket,
no network.

### What one backup is

A directory `backups/<UTC timestamp>-<version>/` (the version is the
API's own, read from `GET /health`):

| Part | What it is |
| --- | --- |
| `postgres.dump` | `pg_dumpall` of the whole Postgres instance: the application database, Lakekeeper's, OpenFGA's, Dagster's, and the roles. |
| `clickhouse/<timestamp>/<db>/` | `ClickHouse`'s own `BACKUP DATABASE ... TO Disk('backups', ...)` output, per database. The disk is configured in `ops/backups/clickhouse/backups.xml` and mounted into the `clickhouse` service. |
| `connector-secrets.tar.gz` | The `lakehouse_connector_secrets` volume — every stored connector credential, **sealed**. Without it, a restored deployment has no working connector credential. |
| `env` | A copy of the deployment's `.env` — the generated secrets, including the key those credentials are sealed with. |
| `manifest.json` | Each part's size and SHA-256. |

The restore checks those checksums **before** it restores anything: a
backup that was cut short is refused, not restored as if it were whole.

**What it does not carry yet:** `release.json` and `state.json` (the
release manifest and the installed-version state) are part of the same
backup set in the plan, but they do not exist yet — REL-2 S2 publishes the
release manifest and S4 writes the state file. The backup script says so
in its output rather than pretending.

### Run

```bash
# One backup into ./backups/<timestamp>-<version>/
ops/backups/backup-local.sh

# Into another directory
ops/backups/backup-local.sh /mnt/backups

# A stack that is not named after its directory
COMPOSE_PROJECT=my-stack ops/backups/backup-local.sh
```

It needs Docker, `docker compose`, `curl`, `jq` and `sha256sum` on the
host — the PostgreSQL and ClickHouse clients are the ones in the running
containers, so the host needs no database client of its own.

### Restore

```bash
# The backup's checksums are checked first; nothing is written before they pass.
scripts/restore-from-backup.sh --local backups/20261031T090000Z-0.1.0

# Force it on top of volumes that are not empty
scripts/restore-from-backup.sh --force --local backups/20261031T090000Z-0.1.0
```

The order is: the empty-volume safety check (the same one the bucket
restore has), the manifest's checksums, Postgres, ClickHouse, the
connector secrets, the `.env` (the previous one is kept beside it as
`.env.before-restore-<timestamp>`), and the stack bring-up.

**The connector credentials only decrypt with the `.env` they were sealed
with.** A restore whose `.env` is not the one the backup carries leaves
every connector unreadable — which is why the `.env` is part of the backup
and why the restore puts it back.

**Measured** (REL-2 S1-T4's own drill, on a clean `-p rel2` project):
Postgres 8 s, ClickHouse 7 s, the connector secrets 1 s, the stack
bring-up 16 s — **32 s** in total, and the restored connector's credential
still decrypted: the API's own key-rotation command opened the restored
sealed file with the restored key and reported `1 already under the
current key, 0 failed`.

## Upgrade note: set `CATALOG_TENANT_ID` before deploying multi-tenant admin support

Migration `0042_tenant_provisioning.sql` and its route-level tenant scoping
make every tenant-scoped list fail closed. Two surfaces cannot be
filtered per tenant, because nothing in the schema associates them with one:

- **the catalog** — `bronze_meta.dataset_catalog` has six columns (`slug`,
  `title`, `description`, `tier`, `updated_at`, `table_name`) and no tenant or
  connector reference;
- **the `Dagster`-job half of `GET /api/pipelines`** — a code location is one
  per deployment, and migration `0042` adds `tenant_id` to `connector` and
  `pipeline_definition` only.

Rather than show every tenant the same shared list and call it scoped, both
are **refused** for any principal without the unrestricted (`*:*`) grant once
the deployment has more than one tenant. The same gate covers every statement
against the Silver and Gold tables as well: a shared table belongs to no
tenant, and only the tenant named here may read one. So with this setting
unset, a principal without `*:*` also loses **every** Silver and Gold query —
dashboards, Query Studio, the assistant, alerts and reports — to the fixed
"Table not found or not available to your organisation" 404. It is not just
two lists: the catalog, the job list and the shared warehouse all fail closed
together.

**What this means for an existing deployment.** `0002_seed_identity.sql` seeds
four tenants, and its users belong to several of them — so on upgrade,
Analysts, Data Engineers and Governance Admins lose the catalog, the job list
and every Silver and Gold query until you say who owns them. `lakehousectl
install` writes this setting as the group tenant on a fresh install, and
`lakehousectl update` fills it
when the line is empty — so a stack made or updated by the tool needs no hand
edit (`REL-10`). Set it by hand only on a stack not made by `lakehousectl`,
where a value is not already there:

```
CATALOG_TENANT_ID=<the id of the tenant that owns this deployment's shared catalog>
```

For a stack that still runs the seeded identities, that is the group tenant in
`0002_seed_identity.sql`. Members of that tenant then see both surfaces exactly
as before and their Silver and Gold queries work again; everyone else keeps
getting `{"supported": false, "reason": …}` for the two lists — which names
this setting — and the fixed table-not-available 404 for Silver and Gold.

A **single-tenant** deployment is unaffected — there is no other tenant's data
to leak into a shared list, so nothing is refused whether or not the setting is
present.

A malformed value fails startup rather than quietly disabling the check. With
the setting unset, the API logs one warning at boot naming it.

### Where the setting is described

`CATALOG_TENANT_ID` is one environment variable of the API service. It is
declared in `docker-compose.yml` with an empty default — an unset value
degrades to the documented refusal, not a boot failure — and listed in
`.env.example` with a comment that says the same thing as this section
and this page's "What the setting is for now" below. The API reads it
at startup (`Config::catalog_tenant_id`), and every route that answers
"may this caller read the shared catalog" asks the same question of it —
there is no second setting and no second rule.

### What the setting is for now (`SEC-50`)

The setting is no longer about two lists. Every statement that reads
the shared catalog passes one tenant gate, and the deployment's shared
catalog belongs to the tenant this setting names:

- **the authored pipelines** act as their own tenant
  (`pipeline_definition.tenant_id`), so a pipeline of tenant B can no
  longer read a `bronze.*` upload table that tenant A claimed;
- **the Gold export** is gated by whoever asked for it: a signed-in
  person acts as themselves, so their own tenant must own the shared
  catalog, while a service identity or the shared run token — the
  scheduled export, a manual trigger done as a service — has no user
  behind it and acts as the tenant that owns the shared catalog. The
  assistant's own tool is a **signed-in person's** call, so it is gated as
  that person, not as the catalog's tenant. A deployment with several
  tenants and no `CATALOG_TENANT_ID` **refuses the job-with-no-user
  export outright**, with a 422 that names this setting; a signed-in
  person of another tenant is refused too, but with the gate's own 404
  (the mart reads "not available to your organisation");
- **the dashboards** are gated as the person looking (`SEC-50` slice 2):
  the tiles, the drill-through rows, the downloaded CSV/chart files, the
  filter values and the SQL sources. A member of another tenant sees the
  refusal in each tile's own `error` slot — "Table not found or not
  available to your organisation: `serving.<mart>`" — and the mart is
  never queried;
- **the embeds** are read by nobody in particular, so they act as the
  deployment's catalog tenant: with several tenants and no
  `CATALOG_TENANT_ID`, every data tile carries the 422 that names this
  setting (`JOB_NEEDS_CATALOG_TENANT`'s sentence);
- **the public links** act as the tenant that made the link. A link made
  by a member of another tenant shows that member's refusals; a link whose
  creator has been removed from that tenant is refused; a link with no
  creator (`created_by` NULL, e.g. one copied from before `BI-19`) still
  works on a **one-tenant** deployment and is refused on a deployment with
  several;
- **the alerts and digests** are read as the catalog's tenant when the
  scheduler runs them, and a person who **saves** a mart or metric rule
  must be able to read what the rule reads (the save answers `SEC-20`'s
  404 otherwise, and nothing is written). A **chart alert** reads as the
  person who set it, and a **report** as its owner;
- **the PDF and chart-image (`format=png`) exports** act as the person the
  token names — their **first** tenant, because the token carries no
  `X-Tenant` — so an export made while working as another tenant can
  differ from the screen.

**What this means for an operator.** On a deployment with more than one
tenant, this setting is **required** for every path above to work at all:
without it there is no catalog tenant in the first place, so a job with
no user (the Gold export, the alert scheduler, an embed) is refused with
the 422 that names this setting, and a signed-in person reads the shared
catalog only if their own tenant is the one named here — through the
tenant gate a member of another tenant reads only the uploads their own
tenant claimed, and every dashboard, alert or report over `serving.*`
shows the gate's 404. With the setting set, the members of that tenant
read the shared catalog as before, and the other tenants read only their
own uploads. A **single-tenant** deployment is unaffected either way.

### How an authored pipeline gets its SQL (`BLD-1` part 1)

The orchestrator no longer builds a pipeline's statement. On a run it posts
neither SQL nor a body to `POST /api/pipelines/runnable/{id}/compile`, and
the API compiles the stored definition (its named inputs and steps) and
rewrites the result as the pipeline's author — the same masking and row
filters every other surface gets. The answer is
`{"sql": "...", "readsIceberg": <bool>}`; `readsIceberg` is true exactly
when an input is Bronze, and the orchestrator attaches
`allow_database_iceberg = 1` to every statement that reads it.

The answer says which of these it is, and the orchestrator treats all three
as final (no retry):

| Status | Meaning | Message |
| --- | --- | --- |
| 409 | no author, an author who is no longer active, or a pipeline with no tenant | a fixed sentence saying which |
| 404 | a table whose roles do not include it (`GOV-7`) — the same answer Query Studio gives | the SEC-20 sentence |
| 422 | the stored definition no longer compiles, or the rewrite refused it | starts with `inputs[i]: ` or `steps[i]: ` — the item at fault — then fixed text |

A 422 is also what a **save** or a **restore** answers for the same reasons,
with the same `inputs[i]`/`steps[i]` prefix, so a definition that could never
run is refused where a person can fix it. An outage at save keeps its own
status (a 503 or 500), never a 422.

`ICEBERG_QUERY_DB` must be set on `lakehouse-api`: compiling a Bronze input
names the catalog database through it, and a deployment without it refuses a
Bronze pipeline when it is saved. The orchestrator (`dagster-code-location`)
no longer needs the variable — it runs the statement the API returns and
attaches `allow_database_iceberg` from the answer's `readsIceberg`.

### Authored pipelines with no tenant (`SEC-50`)

Migration `0042_tenant_provisioning.sql` added `tenant_id` to
`pipeline_definition` and **backfilled nothing**: every pipeline created
before that migration has a NULL tenant, and so has every pipeline an
operator created without a tenant. `SEC-50` refuses such a pipeline — its
compile call (`POST /api/pipelines/runnable/{id}/compile`, the one the
orchestrator makes to get the SQL it runs) answers **409** with:

```
This pipeline belongs to no tenant. An administrator assigns one with PUT /api/pipelines/{id}/tenant.
```

A pipeline whose **author** holds the unrestricted (`*:*`) grant is
exempt: such an author reads every table anyway, so its pipeline is not
refused for a tenant it never had.

**How to find them.** `GET /api/pipelines` is scoped to the caller's own
tenant, so an unassigned pipeline is invisible there — that is the point
of the scoping, and it is also why the database is the place to look:

```sql
SELECT id, name, run_as FROM pipeline_definition WHERE tenant_id IS NULL;
```

One exception, so the sentence above is not read as "nobody can see them":
a Platform Admin (`*:*`) who belongs to no tenant of their own sees every
authored pipeline on that list, unassigned ones included (PR #281 review
round 2 NIT).

**How to assign one.** `PUT /api/pipelines/{id}/tenant` with the tenant's
id — the route requires the `identity:write` permission (PR #281 review
round 2 NIT):

```json
{ "tenantId": "11111111-1111-4111-8111-000000000001" }
```

The route answers 404 for an unknown pipeline id or an unknown tenant id
(the same status for both), and 204 on success.

## Gold export: growth and background merges

Every publish of a changed mart appends one full copy — an append-only
Iceberg table — and nothing expires old copies yet. Storage grows by one
copy per publish. Outside tools must select the latest export time
(`SELECT … WHERE _exported_at = (SELECT max(_exported_at) …)`) when
they read a published mart, or they will see every past copy.

`GOLD_EXPORT_MARTS` now defaults to empty: the console owns the mart list
through `GET /api/gold/publications`, and a fresh deployment publishes
only what is switched on there. Keep the env var as an operator override
for emergencies, not as the daily driver.

A background `MergeTree` merge can advance `max(modification_time)` on a
mart even when no data changed, causing one extra export. The error
direction is a spurious "changed" → one extra copy, never a missed one.
A merge-proof freshness signal tracks as backlog `DATA-10`.

A mart over the row cap (`GOLD_EXPORT_MAX_ROWS`, default 5,000,000) is
refused outright — the export names the mart and the cap in its error,
never silently truncating. Raise the cap only when you have measured the
memory pressure of a true full re-copy at the new size.

## Outside tools read published tables (DATA-5, ADR 0016)

A published Gold mart lives in the catalog's `gold` namespace, and until
DATA-5 nobody outside this deployment could read it: the catalog vends the
storage address `http://rustfs:9000`, which resolves only inside the
deployment. This section is how an OUTSIDE tool — a BI tool, a notebook,
DuckDB — reads a published mart, and how the console counts who does.

**The API is the only door.** The tool talks to the console's own
`/api/iceberg` — the read side of the Iceberg REST catalog — and the API
forwards each allowed call to the catalog under one read-only principal of
its own. The tool's own key never reaches the catalog, so a tool cannot
widen its own reach, and every read through the door is counted.

### 1. Publish the storage address

`OUTSIDE_S3_ENDPOINT` is the address an outside tool can REACH: the
RustFS (or S3) host and port, behind TLS, on the public side of the
deployment. It is empty by default, and empty means outside reading is
OFF — every door route answers 503 naming that setting, and the API
reports the read count as not measured, with the same reason. Never a
count of zero.

```bash
# .env, or the deployment's own configuration
OUTSIDE_S3_ENDPOINT=https://storage.example.com
```

Restart `lakehouse-api` afterwards. The API swaps the vended `s3.endpoint`
for this one in a table-load and a credentials response; the vended KEYS
stay the catalog's own short-lived, table-scoped ones.

Two addresses, two situations:

- A tool running OUTSIDE the deployment needs the published address
  (`https://storage.example.com`).
- A tool running INSIDE the deployment's network — the acceptance test is
  one — needs the in-network name. In the local compose stack that is
  `http://rustfs:9000` (or `http://localhost:9010`, the host port
  RustFS publishes, for a tool on the same machine as the browser).

### 2. Create the identity and get its key

An outside tool is a service identity with the `iceberg:read` scope. On
the console's **Administration → Service Identities** page: create one,
name it after the tool (`Finance DuckDB`), add the scope `iceberg:read`,
then press **Rotate**. The key is shown ONCE — copy it then. Rotating
again issues a fresh key and kills the old one immediately; deleting the
identity stops the tool as well, and its past reads stay listed under the
name it had.

The same two calls over HTTP (what the acceptance test does):

```bash
# Create the identity. Needs the `identity:write` permission.
curl -X POST "$CONSOLE/api/identity/service-identities" \
  -H "Content-Type: application/json" \
  -b cookies.txt \
  -d '{"name":"Finance DuckDB","scopes":["iceberg:read"],"environment":"production"}'

# Rotate it for the key. The key is in `secret`, and is never served again.
curl -X POST "$CONSOLE/api/identity/service-identities/<id>/rotate" -b cookies.txt
```

### 3. Point the tool at the door

**pyiceberg.** `load_catalog("rest", …)` builds pyiceberg's
`RestCatalog`:

```python
from pyiceberg.catalog import load_catalog

catalog = load_catalog(
    "rest",
    uri="https://console.example.com/api/iceberg",  # the DOOR, not the catalog
    token="<the key>",
    warehouse="default",                            # the warehouse's name
)
table = catalog.load_table(("gold", "gold_export_smoke"))
print(table.scan().to_arrow().num_rows)
```

Reading `gold.<table>` WITHOUT a filter counts every kept copy — the
table holds one full copy per publish and `DATA-2`'s trim keeps the
newest 7 — so a tool that just counts rows sees seven times the truth.
`DATA-6` added the latest-copy table for exactly that reader:
`gold.<table>_latest` always holds only the newest copy, so it needs no
filter:

```python
table = catalog.load_table(("gold", "gold_export_smoke_latest"))
print(table.scan().to_arrow().num_rows)  # one copy, no filter needed
```

**DuckDB.** The `iceberg` extension attaches the REST catalog as a
database:

```sql
INSTALL iceberg;
LOAD iceberg;

ATTACH 'lakehouse' AS cat (
    TYPE iceberg,
    URI 'https://console.example.com/api/iceberg',
    AUTHORIZATION_TYPE 'OAUTH2',
    TOKEN '<the key>'
);

SELECT count(*) FROM cat.gold.gold_export_smoke;
```

Both examples were run against this stack: pyiceberg read the published
table and was refused 403 on a write and on another namespace; DuckDB
read the published table.

Two things worth knowing about the door, because they surprise clients:

- The **warehouse** in the request is the deployment's own
  (`LAKEKEEPER_WAREHOUSE`, `default` in this stack). The door serves that
  one warehouse and replaces whatever the client asked for, so a client
  cannot reach another one by naming it.
- The door answers the client's config call with the warehouse's own
  prefix, which the client then uses in every path. That is why the
  client needs no Lakekeeper knowledge at all.

### 4. What the tool may read

- Only the `gold` namespace. Every other namespace, and every write, is
  refused 403 with the Iceberg error shape.
- Only a service identity may use the door. A browser session is refused:
  the count is per tool, and a session is not a tool.

### 5. The count

The count shows up in the console on a published table as "Readers (7
days)": each tool, its reads and its last read. A table nobody read says
"No reads in 7 days"; a deployment with outside reading off says "Not
measured" with the reason. The API behind it is
`GET /api/gold/export/{mart}/consumers`, which answers the same three
states: the list, an empty list with `supported: true` (measured, and
nobody read it), or `supported: false` with the reason.

The count is the API's own: one read per table load through the door. A
read that skips the door — internal storage keys, or the catalog's own
published port — is NOT counted. Those credentials are for internal
services only.

### Limits

- Only the catalog tenant's warehouse is served. Tenant warehouses are not.
- Tools pass the key as a bearer token. The OAuth2 client-credentials
  exchange is not offered.
- A tool that skips the door is not counted.
- Each publish of a changed mart appends a full copy, so a tool must
  select the latest export time (`_exported_at`) or it sees every past
  copy — see "Gold export: growth and background merges" above.
- The read history is kept for 90 days; the page shows 7.

## Staging: restart it by hand

A staging deploy (`deploy-staging.yml`, on every push to `main`) builds
`lakehouse-api`'s image in CI, loads it into the staging VM, and starts the
stack with that image. A restart you run yourself must start **the same
image**: the one-shot `lakehouse-db-migrate` applies the schema before the API
starts, and an API image older than that schema fails to migrate — the deploy
log says `migration N was previously applied but is missing in the resolved
migrations` and the API never comes up (`QA LH-EXTRA-11`).

The deploy therefore records the tag it ran in the staging `.env`
(`LAKEHOUSE_API_IMAGE=<image>`), which is the file `docker compose` reads in
that directory. Reuse it, do not type a tag of your own:

```bash
# In the deploy's checkout on the staging host (the deploy job's $GITHUB_WORKSPACE).
grep '^LAKEHOUSE_API_IMAGE=' .env      # the image the last deploy ran

scripts/compose.sh \
  -f docker-compose.yml \
  -f ops/sso/docker-compose.staging-keycloak.override.yml \
  --profile sso --profile seaweedfs --profile dagster --profile trino --profile cdc \
  up -d --no-build
```

`--no-build` is the point of the command: without it compose builds
`lakehouse-api` from the checkout — 22 minutes on a cold cache, the longest
successful deploy build — and tags a second image of its own, instead of
starting the one the deploy loaded. `scripts/compose.sh` is `docker compose`
with `GIT_SHA` taken from the checkout, the same wrapper the deploy uses.

- **Do not pass `-p`.** The project name is the directory's, and it is the one
  the deploy's containers run under; a `-p` of your own makes a second stack
  (new volumes, an empty database) next to the one you meant to restart.
- **One container, one tag.** If you restart only part of the stack, restart
  `lakehouse-api` and `lakehouse-db-migrate` together (`up -d --no-build
  lakehouse-api` starts the migrator too, through `depends_on`); a new API over
  an old schema is the failure above in the other direction.
- **Do not roll back by unsetting the variable.** `LAKEHOUSE_API_IMAGE=` (or
  deleting the line) puts compose back on its default,
  `rantai-lakehouse-api:local` — whatever that tag happens to point at, which
  is how staging broke the first time. To run another image, name it:
  `LAKEHOUSE_API_IMAGE=rantai-lakehouse-api:ci scripts/compose.sh … up -d
  --no-build`, and record it afterwards with
  `scripts/record-staging-api-image.sh <image>` so the next restart starts that
  one.
- **A deploy that failed before recording leaves no line.** The deploy rewrites
  `.env` from `.env.example` at its first step, so a run that died before the
  recording step leaves a `.env` without `LAKEHOUSE_API_IMAGE` while the
  previous containers still run. Ask this stack — not the host, which may run
  someone else's — and record the answer before restarting anything:

  ```bash
  # the same wrapper and files as the restart above; `ps -q` is this project only
  scripts/compose.sh \
    -f docker-compose.yml \
    -f ops/sso/docker-compose.staging-keycloak.override.yml \
    --profile sso --profile seaweedfs --profile dagster --profile trino --profile cdc \
    ps -q lakehouse-api |
    xargs -r docker inspect --format '{{.Config.Image}}'
  ```

  Then `scripts/record-staging-api-image.sh <that image>`.
- **A change reaches staging through a merge, not a restart.** `up -d` starts
  containers; it does not change which image they run. To deploy, merge to
  `main` (or run the workflow from the Actions tab).
- **CI never touches this stack.** Every acceptance job in `ci.yml` runs on a
  GitHub-hosted runner with a compose project of its own (`-p g1ci`, `-p g2ci`,
  …), so it cannot use the staging host's project name or its database. The
  only workflows that run on the staging runner are the deploy and the daily
  cache prune, and the prune runs no compose command at all.

## Releases: where a release comes from

A release is produced by the pipeline in `release.yml`, not by hand: the four images are
built and pushed, signed, and given a CycloneDX SBOM; the Compose file an operator
deploys is RENDERED from this repository's template with every image pinned by digest;
and one signed manifest, `release.json`, names the version, every image's digest, the
Compose file's checksum and the upgrade path. Everything an installer needs is checked
through that one file.

What that means for an operator:

- the Compose file in a release is NOT this repository's `docker-compose.yml`. It is the
  rendered one, and it names published images instead of building them;
- the images are signed, and the manifest is signed with the release key. The public key
  is `ops/release/release.pub`;
- the offline bundle holds the Compose file, the manifest, its signature, one image per
  file, the SBOMs and the checksums.

The pipeline itself, the key, the draft release and the one manual step after the first
release are documented in [CI.md](CI.md#release-pipeline). The tooling is in
`ops/release/`.

### The offline bundle is published in parts

GitHub refuses a release asset of 2 GiB or more, and the bundle holds every image the
release runs, so it is bigger than that (0.2.0's was 3,794,642,569 bytes — the run failed
with `size must be less than 2147483648`). The release therefore attaches the bundle in
parts and NOT the whole file (REL-7 D1):

```
rantai-lakehouse-<version>-linux-x86_64.tar.zst.part-00
rantai-lakehouse-<version>-linux-x86_64.tar.zst.part-01
…
```

Each part is at most 1900 MiB. Two checksums cover them: `SHA256SUMS` lists every part
beside the release's other assets, and the whole file's own checksum is still an asset,
`rantai-lakehouse-<version>-linux-x86_64.tar.zst.sha256` — the joined file must match it.
A part is checked before the parts are joined, and the joined file before it is unpacked,
so a damaged download is refused at the step that would otherwise install it.

**Join them in name order.** The parts are numbered with `-d` and padded to two digits
(`-a 2`), so the name order is the byte order:

```bash
version=0.2.0
gh release download "v$version"                 # every asset, so SHA256SUMS can be checked
bundle="rantai-lakehouse-$version-linux-x86_64.tar.zst"
sha256sum -c SHA256SUMS                         # every part, and the release's other files
cat "$bundle".part-* > "$bundle"                # name order: part-00, part-01, …
sha256sum -c "$bundle.sha256"                   # the joined file, as the release published it
mkdir -p bundle
tar --zstd -xf "$bundle" -C bundle
./bundle/lakehousectl install --bundle bundle   # the bundle carries the installer
```

A part that does not match is named by `sha256sum -c SHA256SUMS` before anything is
joined, so the failure says which download to repeat. Joining a set of parts that came
from two different releases fails the `.sha256` check instead: the joined file is not the
one the release published, and it is not unpacked.

That is one way to join, and the whole of it (REL-7 D2). `lakehousectl` changes nothing:
it still reads an UNPACKED bundle directory (`install --bundle <dir>`), so the join is
the operator's step and the tool never sees the parts.

## Air-gapped installation (no internet access)

This is the supported path when the deployment host has no route to the internet. It is
covered by backlog `OPS-2`; the end-to-end evidence is the two proofs in
`.github/workflows/release.yml` — REL-12 (#693) blocks root's `OUTPUT` traffic and proves a
`docker pull` of a bundle-less image fails, and REL-16 (#711) also blocks container egress
with `DOCKER-USER` and proves the stack still reaches `/health/ready`. The permanent
regression guards are `ops/release/test_ops2_airgap_completeness.py`: no starting service
installs a package or downloads from an external host, every image the rendered Compose
file runs is named by the signed manifest (and is therefore in the bundle), and the
installer's pre-flight stays local.

### On a connected staging machine: obtain the release

1. Download **every** asset, not just the joined bundle. `SHA256SUMS` names each part and
   the release's other files, so a missing asset is found before anything is joined.

   ```bash
   version=0.2.0
   mkdir -p release-assets && cd release-assets
   gh release download "v$version"     # gh must be signed in to the release repository
   ```

2. Check the parts and the other assets against `SHA256SUMS` before joining them. A part
   that does not match is named here, and only that download needs repeating.

   ```bash
   sha256sum -c SHA256SUMS
   ```

3. Join the parts **in name order** — they are padded to two digits, so the shell's
   lexical order is the byte order — and check the joined file against the release's own
   `.sha256` asset. A set of parts from two different releases fails this check.

   ```bash
   bundle="rantai-lakehouse-$version-linux-x86_64.tar.zst"
   cat "$bundle".part-* > "$bundle"
   sha256sum -c "$bundle.sha256"
   ```

4. Transfer the joined archive and its `.sha256` file to the air-gapped host by approved
   removable media. The parts are not needed there; the unpacked bundle is what the
   installer reads.

### Fresh install on the air-gapped host

The host needs Linux `x86_64`, Docker 24 or newer, Compose 2.24 or newer, 4 CPUs, 16 GiB
of memory, 50 GiB of free disk and free published ports. It also needs Docker's
**containerd image store**: after `docker load` the classic store registers no repo
digest, so the digest-pinned images the signed manifest names would not resolve. The
installer refuses a bundle install on the classic store and says how to switch it on.

```bash
mkdir -p bundle
tar --zstd -xf "rantai-lakehouse-$version-linux-x86_64.tar.zst" -C bundle
cd bundle && sha256sum -c SHA256SUMS && cd ..       # the bytes the release published
./bundle/lakehousectl verify --dir bundle            # signature, offline
./bundle/lakehousectl install --bundle bundle        # one command, no network
```

`verify` checks the manifest through the release key compiled into the binary; the
public half is in this repository at `ops/release/release.pub` for audit. No step above
asks a registry, a package mirror or a key server. `install --bundle` reads the release
from the directory, verifies the signature and the shipped files' checksums before
writing anything, runs the local pre-flight, and loads every image from the bundle with
`docker load` — the third-party images and the five this repository builds alike,
including `rantai-lakehouse-init`. That last image is why a first start needs no
package mirror: the init jobs no longer run `apk add` at start (REL-16, #711). The
installer also writes `.env` with generated secrets, so there is no file to edit by hand.
The copy of `lakehousectl` in the bundle is the tool to keep using: `lakehousectl self-update`
needs the network and does not work here.

### Updates and rollback, still offline

Transfer a newer release the same way (assets, `SHA256SUMS`, join, `.sha256`, transfer),
unpack it into a second directory, and point the tool at it:

```bash
./bundle/lakehousectl update --bundle /path/to/newer-bundle   # backup first, then switch
./bundle/lakehousectl status                                  # which release is running
./bundle/lakehousectl rollback                                # back to the previous release
```

`update --bundle` verifies and loads the new release entirely from that directory, takes
a local backup before stopping the stack, and rolls itself back automatically if the
stack is not ready within `--ready-timeout` seconds (600 by default). `rollback` reads
the previous release and its backup from local state; neither command reaches the
internet. The bundle carries the newer `lakehousectl` too, so an update does not need
`self-update`.

### Honest limits of an air-gapped deployment

- **Optional integrations that need a remote endpoint must point to an internal/on-prem
  service or stay off.** The console's assistant provider (`LLM_URL`/`LLM_KEY`), an
  external OIDC provider (its issuer, discovery document and JWKS must be reachable over
  HTTPS), external SMTP (`SMTP_HOST`), and cloud S3 backups (`BACKUP_S3_ENDPOINT`,
  `BACKUP_WAREHOUSE_ENDPOINT`) are all optional; with no on-prem endpoint for one, leave
  it unset and the stack starts without that feature. SAML is not supported at all. An
  internal SMTP relay's CA file is still read from inside the API container.
- **Profiles the release bundle does carry** (from `render_compose.py` over the real
  template, so this is the rendered list, not a guess): `dagster` (the installer enables
  it by default), `backups` (the `backup-job` service), `trino` (Trino and its maintenance
  cron; the host-port proxy sits behind `TRINO_PUBLISH_HOST_PORT`), `seaweedfs` (SeaweedFS
  and its bucket/IAM init jobs) and `cdc` (Kafka and Kafka Connect). Every image for all
  of them is in the bundle, so they can be switched on offline, and none of them pulls
  an image or installs a package at start.
- **Profiles the release bundle does not carry:** the gate and test profiles that
  `render_compose.py` drops (`test`, `g1`–`g10`, and the `g6-*` variants). Their harness
  images are not in the bundle and cannot be run on an air-gapped deployment — the
  acceptance gates belong to CI. The staging Keycloak SSO override
  (`ops/sso/docker-compose.staging-keycloak.override.yml`, profile `sso`) is a repository
  file, not a release asset; an internal identity provider must be deployed separately.
- One host, Linux `x86_64` only. An update stops the stack while it switches releases.

## Keeping the build machine's cargo target in bounds

Cargo never removes its own old build output, so the shared target directory
on the build machine grows until something else cleans it up. The sweep
script `ops/dev/cargo-target-sweep.sh` keeps it under a byte cap.

Run it with an optional `--dry-run` flag, a target directory and a cap:

```bash
ops/dev/cargo-target-sweep.sh --dry-run <target-dir> <cap>
ops/dev/cargo-target-sweep.sh <target-dir> <cap>
```

A cap is a size such as `60G`, `500M`, `5T`, `500K`, or a plain byte count.
While the directory is over the cap, the script deletes the oldest entries by
mtime. It looks only inside each profile's `deps`, `build` and `incremental`
subdirectories, for every profile such as `debug` and `release`, and inside
`tmp`. It deletes one file at a time in `deps` and `tmp`, and one whole
directory at a time in `build` and `incremental`. It never follows symlinks, never
deletes anything outside those subtrees, and never deletes the target
directory itself. One summary line records the size before, the size after
and the number of entries deleted, for the journal.

Run `--dry-run` first. It prints every entry it would delete and the size it
would reach, and deletes nothing. Use it to check the cap and the scope before
the timer starts deleting anything.

Pick the cap from the size of one cold workspace gate round, about 13 GB
(measured 2026-10-07). Four to five rounds is a sane starting point, so `60G`
is a reasonable first cap.

The script refuses to run while a `cargo` or `rustc` process is running. It
deletes nothing and exits before touching any file, because deleting objects
a live build may still need would break that build.

Exit codes:

| Code | Meaning |
| --- | --- |
| `0` | The directory was already under the cap, or the cap was reached. |
| `1` | Usage error, such as a missing directory or a bad cap. Nothing was deleted. |
| `75` | A `cargo` or `rustc` process is running, so the run was skipped. Nothing was deleted. |
| `2` | The cap could not be reached after deleting everything allowed. The final size is printed. |

Exit `75` is a skipped run, not a failure. It is the safe outcome when a build
overlaps the timer, so the service counts it as a success instead of reporting
a broken sweep every time that happens.

Two systemd templates sit beside the script. `ops/dev/cargo-target-sweep.service`
is a `Type=oneshot` service that runs the script with `Nice=19`, an idle I/O
class and `SuccessExitStatus=75`. `ops/dev/cargo-target-sweep.timer` runs it
daily with `Persistent=true` and a one-hour randomised delay. Fill in the
three placeholders before installing them:

- `@SCRIPT@` is where the sweep script is installed.
- `@TARGET_DIR@` is the shared cargo target directory to keep in bounds.
- `@CAP@` is the size cap, for example `60G`.

The templates bake in no machine path and no user name. Install them as a user
service or a system service, whichever fits the build machine. Installing them
is the operator's step on the build machine: the repository ships the
templates, not an installed timer.
