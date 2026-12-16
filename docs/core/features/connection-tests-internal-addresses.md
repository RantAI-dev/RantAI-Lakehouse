# Connection tests cannot reach internal addresses

Backlog `SEC-15`. Spec: [`../specs/sec-15.md`](../specs/sec-15.md).
Plan: `docs/superpowers/plans/2026-10-08-sec-15-probe-internal-addresses.md`.

## What the user can rely on

A connection test, a table discovery or the clean-up of a deleted connector
never dials an address inside the installation's own network unless the
operator has said that it may, and never tells the caller which address a
name resolved to.

## Decisions

The product owner asked on 2026-10-08 for the Phase 0 security items to be
fixed as their specs say. The spec's Target table is taken as signed. The
choices below are the planner's, where the spec leaves room.

| # | Decision | Choice | From |
| --- | --- | --- | --- |
| 1 | Default | Internal addresses are blocked when `CONNECTOR_PROBE_ALLOW_INTERNAL_HOSTS` is unset, in compose as in the code. Allowing them is an explicit setting, documented, with `CONNECTOR_PROBE_ALLOWED_CIDRS` as the narrower choice. | spec |
| 2 | Redirects | The REST test does not follow redirects. A redirect answer is reported as one, with a fixed message. | spec offers either; this is the simpler to prove |
| 3 | Pinning | The check returns the address it approved and the dial uses that address. A name is resolved once per dial. | spec |
| 4 | Which dials | Every dial the API makes to a connector's target: test, discovery, and the clean-up on delete. | spec names tests and delete; discovery shares the code |
| 5 | A dialer that cannot be pinned | If a client library gives no way to dial a chosen address, that connector type's test is refused with a fixed message while the block is on, rather than dialled unpinned. | planner |
| 6 | Messages | Fixed sentences. No resolved address, no resolver or driver text. The caller's own host name may be repeated back. | spec |
| 7 | Delete when the target is refused | The delete is refused with a fixed message; `force=true` still removes the row without dialling, as it does today when the clean-up fails. | planner |

## Limits

- An installation whose sources are on a private network must set the
  allow-list (or the allow-all switch) before any connection test works.
  The seeded demo connectors point at services inside the compose network,
  so on a fresh install their tests are refused until the operator opts in.
- With an address allowed, "connection refused" and "timed out" still differ
  in a test result, so a person who may test connectors can tell an open
  port from a closed one on that network. The spec's Target table does not
  cover it.
- A name that resolves to several addresses is refused if any is blocked;
  otherwise the first address the system ranks first is dialled and the
  others are not tried.
- The REST and S3 tests do not use a system proxy: a proxy would resolve the
  name itself and defeat the pin.
- The REST test calls the first endpoint the connector declares, with its credential, through the same pinned dial; a 401 or 403 says the source refused the credential. A connector with no declared endpoint is tested against its base URL only, and the result says so (`SRC-49`).
- The orchestrator's own dials are a separate guard with its own settings
  and are not changed here.
- TLS and what a server is sent are `SEC-14`.

## Acceptance checklist (product owner, on a running console)

- [x] Every Target row of the spec works as written (Pass 2026-10-23, product owner)
- [x] On a fresh compose install, a test against `127.0.0.1` is refused (Pass 2026-10-23, product owner)
- [x] A REST test against a public URL that redirects to `169.254.169.254` is refused (Pass 2026-10-23, product owner)
- [x] The refusal names no address (Pass 2026-10-23, product owner)
- [x] With the allow-list set to the source's network, the same test runs (Pass 2026-10-23, product owner)
- [x] Deleting a change-capture connector whose target is internal is refused, and `force=true` removes it (Pass 2026-10-23, product owner)
- [x] A user without the permission is refused (Pass 2026-10-23, product owner)

**Acceptor** (not the Owner): product owner (held in the base) **Date:** 2026-10-23 **Build:** main 0e5498d2

Exceptions, each with an owner and a date: none.

## QA-1 decisions (product owner, 2026-11-02)

- These forms all count as internal and are refused: IPv6 loopback, link-local (`fe80::/10`, `169.254.0.0/16`, including the cloud metadata address `169.254.169.254`), IPv4 written in decimal or octal, IPv4-mapped IPv6, and `localhost` or any name that resolves to an internal address.
- When a page states a rule but not its exact message, QA checks that the action is refused (or shown) and that the message names the rule. The wording itself is not tested. Defaults the planner wrote on a page count as decided unless the owner changes them.
