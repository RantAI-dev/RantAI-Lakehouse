# Every listed connector can be created, tested and edited

| | |
| --- | --- |
| Module | Data (Sources) |
| Backlog | `SRC-6` |
| Spec | `docs/core/specs/src-6.md` (no *(proposed)* numbers; the decisions below are about behaviour) |
| Status | Released (accepted 2026-10-23). Decisions signed 2026-10-08; merged in #101 on 2026-10-12, CI green |
| Plan | `docs/superpowers/plans/2026-10-08-src-6-broken-connectors.md` |

## Problem

Three connector types in the picker cannot be used as shown. An object-storage
connector made in the wizard always fails its test, so its keys can never be
changed. An Oracle connector's test always reads as failed, so its password
change is refused. Google Sheets is listed as supported and moves no data.
The Sources page header promises SaaS and federation, which do not exist.
Found by reading the code on 2026-10-08; evidence is in the plan, section 2.

## What the user can do when this is done

1. Create an S3-compatible object-storage connector in the wizard, with an
   endpoint, and see its test pass.
2. Change that connector's access key and secret key; a wrong pair is refused
   and the old pair keeps working.
3. Change an Oracle connector's password. It is saved, and the console says it
   was saved without being tested.
4. Test an Oracle, MongoDB, Kafka or SFTP connector and read "cannot be tested
   from the console", not "failed" and not a list of other products.
5. See Google Sheets in the picker as not available, with the reason, and not
   be able to pick it.
6. Read a Sources page header that names only what exists.

## Not included

- A live connection test for batch MongoDB, Kafka and SFTP. These connect
  from the orchestrator, not from the API; a test that runs there is new work
  (`SRC-5`). Oracle has had one since `SRC-4`: Test runs it on the orchestrator.
- Testing public AWS S3 with no endpoint set (Decision 3).
- Making Google Sheets work.
- Table discovery for these types: `SRC-13`. Gate tests for them: `SRC-9`.
- New connector types: `SRC-3`, built later in #216; the eight business-app
  types it makes supported are tested from the console (a real call to the
  vendor, or "not testable" with the reason), see
  `business-app-connectors.md`.

## Asking the assistant

Not part of the dashboards assistant. The assistant's "test connector" tool
calls the same test, so it gives the same answers. The AI team reviews that the
tool schema snapshot is unchanged.

## Decisions

All seven defaults signed by the product owner on 2026-10-08 ("run everything as proposed").

| # | Decision | Default | Signed |
| --- | --- | --- | --- |
| 1 | Oracle test. The spec says "the test reports the real result". The API has no Oracle client and no pure-Rust one exists. | The test answers "cannot be tested from the console"; a password change is saved and marked not tested. A live test from the orchestrator becomes a new backlog item. | 2026-10-08 |
| 2 | MongoDB, Kafka and SFTP have the same test gap and are not in the spec's Target table. | Same answer as Oracle, in this work. The spec gains a row. | 2026-10-08 |
| 3 | Object storage with no endpoint (public AWS S3). | Not tested; the console says to set an endpoint to test. Keys are saved and marked not tested. | 2026-10-08 |
| 4 | The object-storage form offers "SFTP" as a protocol, which never loads data (SFTP is its own connector type). | Remove the option from the form. | 2026-10-08 |
| 5 | Google Sheets in the picker. | Dimmed tile that cannot be picked, with the reason on it. Sheets connectors that already exist stay, and their test keeps answering "not supported". | 2026-10-08 |
| 6 | Sources page header text. | "Databases, change capture, object storage, files, REST APIs and message topics. Data enters the platform here before processing." | 2026-10-08 |
| 7 | Order against the security fixes. `SEC-15` (PR #82) and `SEC-14` (PR #85) rewrite the same two Rust files. | The console and Sheets part is built now. The test and credential part is built after #82 and #85 merge. | 2026-10-08 |

## Limits to tell a customer

- Batch MongoDB, Kafka and SFTP connectors cannot be tested from the
  console. A wrong credential shows on the first load, not on save. (Oracle
  can, since `SRC-4`.)
- A Kafka connector keeps its place in the topic in two records: the broker's
  (the consumer group's offset) and the platform's own (`bronze_meta.ingest_offset`,
  written after every loaded batch). When the broker has lost the group's offset
  (Kafka drops an idle group's offsets after its retention, and a re-created
  broker drops them all) the next run commits the platform's record back to the
  group before it reads, so the topic is not loaded a second time
  (`SRC-58`, QA `LH-SRC-6-43`). The broker's offset wins when it has one, and
  the platform's record is then not read. The record counts only for the same
  group ID and the same topic: a new group ID reads the topic from its start
  again, on purpose, and so does a topic that was deleted and made again. A
  group ID that is put back after another group has loaded does not resume
  either, because the record holds one group per topic. If the platform's store
  cannot be read when the broker has lost the offset, the run fails and is
  retried; it never starts from the beginning of the topic. Delivery stays
  at-least-once: a batch loaded just before a crash can load twice, and rows
  already doubled are not repaired.
- A MongoDB source must run MongoDB 4.4 or later: the driver (`pymongo`
  4.18, `SEC-52`) no longer supports 4.0 and 4.2.
- An SFTP source needs a server with SHA-2 key exchange and `rsa-sha2-*` or
  Ed25519 signatures, as OpenSSH 7.2 (2016) and later offer with their
  defaults: the client (`paramiko` 5.1) no longer accepts SHA-1 key exchange,
  `ssh-rsa` (SHA-1) signatures or DSA keys, so an older server is refused at
  connect instead of falling back to SHA-1.
- An object-storage connector is tested only when it has an endpoint.
- Google Sheets is not available.
- Object storage and SFTP read CSV only. A name ending in `/` is every `.csv`
  file directly in that folder, and can load only new and changed files
  (`SRC-78`, QA `LH-SRC-6-47` and `LH-SRC-6-52`): see "Folders of files" in
  `load-modes.md` for the limits and the checklist.
- Business-app connectors (`SRC-3`): the eight supported types are tested
  from the console against the vendor; Workday Reports and NetSuite appear as
  not available, with the reason that they wait for a test on a real account.

## Acceptance checklist

Run on a real deployment. Mark each Pass, Fail, or Not run with the reason.

| # | Do this | Expect | Result |
| --- | --- | --- | --- |
| 1 | Create an object-storage connector in the wizard: endpoint, bucket, access key, secret key | Created; the test shows connected | Pass 2026-10-23 (product owner) |
| 2 | Edit it; enter a wrong secret key; save | Refused with a plain message; the test still passes with the old keys | Pass 2026-10-23 (product owner) |
| 3 | Edit it; enter the right keys again; save | Saved and tested | Pass 2026-10-23 (product owner) |
| 4 | Create an object-storage connector with no endpoint | Created; the test says it cannot be tested without an endpoint | Pass 2026-10-23 (product owner) |
| 5 | Edit an Oracle connector; change the password; save | Saved; the page says it was not tested | Pass 2026-10-23 (product owner) |
| 6 | Press Test on an Oracle, a MongoDB, a Kafka and an SFTP connector | Each says it cannot be tested from the console; health does not turn red | Pass 2026-10-23 (product owner) |
| 7 | Open the connector picker | Google Sheets is dimmed, shows its reason, cannot be picked | Pass 2026-10-23 (product owner) |
| 8 | Open Sources | The header names business apps (since `SRC-3`) and does not mention federation | Pass 2026-10-23 (product owner), on main `0e5498d2`, where the header named neither SaaS nor federation; the business-app wording came with `SRC-3` after this run and is checked in its acceptance |
| 9 | As a user without `connector:manage`, try steps 1 and 5 | Refused | Pass 2026-10-23 (product owner) |
| 10 | Point an object-storage connector at an endpoint that is down; test | A plain failure message with no address or server text in it | Pass 2026-10-23 (product owner) |
| 11 | In the wizard, enter connection settings the product refuses (a business-app account that is not in the vendor's form, or a database at an internal address) and create | Refused with a sentence that names the field; no connector appears in the list | Not run |
| 12 | Create a Kafka connector with no authentication; open its page | The Credential fact reads "None: this connection authenticates with none" | Not run |

Pre-merge check, 2026-10-12, product owner, on a separate instance built from PR #101 at `f9d488f` (own database; the shared orchestrator, so no run could be started): the screens were reported as conforming ("QA sudah sesuai"). The instance afterwards held one object-storage connector made in the wizard with an endpoint, tested and healthy (rows 1, 7, 8). It held no Oracle connector, so rows 5 and 6 left no trace there. Rows 3, 9 and 10 were not in the check. This is not the acceptance run: the table above is filled on a real deployment.

**Accepted by:** product owner (held in the base) **Date:** 2026-10-23 **Build:** main 0e5498d2

Exceptions, each with an owner and a date:

## After acceptance

- [ ] `PRODUCT.md` section 2 and 3 updated
- [x] `BACKLOG.md` item moved to Done; follow-ups added
- [ ] `CHANGELOG.md` entry a customer can read
