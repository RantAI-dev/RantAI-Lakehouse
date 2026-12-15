# Connector passwords cannot be stolen by re-pointing a connector

Backlog `SEC-14`. Spec: [`../specs/sec-14.md`](../specs/sec-14.md).
Plan: `docs/superpowers/plans/2026-10-08-sec-14-connector-repoint.md`.

## What the user can rely on

Changing where a connector points never sends its stored password to the
new place. To point a connector somewhere else, the person changing it
gives the credentials again in the same step.

The first save of a connector's ingest spec follows the same rule (`SEC-86`).
For a credentialed connector on `sql`, `cdc` (PostgreSQL or MySQL), `sftp`
or `rest`, the first save must name the host the connector was created with
(for `rest`, the origin of its base URL), or bring its credentials. A first
save that names another host gets the same 409 as a re-point.

## Decisions

The product owner asked on 2026-10-08 for the Phase 0 security items to be
fixed as their specs say. The spec's Target table is taken as signed, and
the plan's proposed decisions are taken as proposed on that instruction;
any of them can still be changed before the part that implements it merges.

| # | Decision | Choice |
| --- | --- | --- |
| D1 | What counts as re-pointing | A change to the connector's target identity: the fields in the plan's section 3 (for a database: driver, host, port, database). |
| D2 | Without credentials | Refused with 409 and a fixed message; nothing is written and nothing is dialled. |
| D3 | Which credentials | Every slot the connector has after the change. |
| D4 | Changing `host` through the general edit route | Follows the same rule. Not in the spec's table; added because it is the same path. |
| D5 | PostgreSQL TLS | `require` at least. When a CA file is configured: `verify-full` for the connection test (its own client checks the name while dialling the approved address); `verify-ca` for discovery and deprovisioning, whose library can check a name only against the address it dials, which `SEC-15` pins to the approved IP. Amended by the product owner, 2026-10-16. |
| D6 | Where the CA comes from | One setting, `CONNECTOR_TLS_CA_FILE`, for PostgreSQL and SQL Server. |
| D7 | The compose PostgreSQL | Gets TLS, and the API is given its CA. |
| D8 | No clear-text authentication | The connection test uses a small client of its own that accepts SCRAM-SHA-256 only. |
| D9 | MySQL | Not in this item. |
| D10 | The orchestrator's own connections | Not in this item; the re-point rule covers what they are given. |

## Limits

- A connector whose password may already have been captured is not
  repaired by this: its password has to be changed at the source.
- With `require` and no CA configured, the connection is encrypted but
  the server's identity is not checked.
- The first-save check of `SEC-86` does not cover every adapter. These keep
  today's free first save:
  - `kafka` brokers, `cdc` MongoDB seeds and the `mongodb` adapter: a dial can
    name several entries, and the console stores only the first in `host`.
  - A `rest` connector's OAuth `tokenUrl` and `revocationUrl` hosts: they are
    free text and may live on another origin by design.
  - `files` with protocol `s3`, `sheets` and `saas`: their stored `host` is a
    bucket, a spreadsheet id or an account, not an endpoint.
- For `sql`, `cdc` (PostgreSQL, MySQL) and `sftp`, a first save of a
  credentialed connector is pinned to the created host. When the connector was
  created with `host:port` (the API and gate shape), the port is pinned too: a
  first save to another port needs its credentials. When the connector was
  created with a bare host (the console shape), only the host is pinned, so a
  first save to the same host on another port is accepted without credentials.
  The credential then goes to the same machine on that other port, not to a
  host the caller chooses. This is a Medium (`ingest_spec.rs:1105-1129`),
  accepted under `SEC-86`; the console stores no port, so the console flow is
  the limited one.
- For `rest`, a first save of a credentialed connector is pinned to the
  origin of the created host. When the connector was created with `host:port`
  (the API and gate shape), the scheme comes from the dial's `baseUrl`, and
  the port is pinned: a first save to another port needs its credentials. When
  the connector was created with the console's full `baseUrl`, the origin must
  match exactly. With a bare stored host the scheme comes from the dial, so a
  first save can move `https://h` to `http://h` on the same host (the default
  port of the chosen scheme). That is accepted without credentials, and it is
  a limit, accepted under `SEC-86`.
- A connector created before migration `0033` has no adapter, and its `host`
  is stored as `user@host:port/db`. Its first ingest-spec save needs its
  credentials.
- Suggested follow-up: an explicit stored target list at create, so that every
  adapter can be pinned.

## Acceptance checklist (product owner, on a running console)

- [x] Every Target row of the spec works as written
- [x] Re-pointing the seeded connector without new credentials returns 409
- [x] With new credentials in the same step, the change is saved and the test runs against the new place
- [x] Editing a connector's host in the console asks for the credentials again
- [x] A test against a server that asks for clear-text password authentication never sends the password
- [x] A user without the permission is refused

Accepted by the product owner on 2026-11-02 (build not recorded by the acceptor).
