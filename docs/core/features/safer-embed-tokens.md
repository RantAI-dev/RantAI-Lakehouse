# Safer embed tokens

| | |
| --- | --- |
| Module | Dashboards (embedding) |
| Backlog | `SEC-12` |
| Status | Released (accepted 2026-12-13) |
| Plan | `docs/superpowers/plans/2026-10-10-sec-12-safer-embed-tokens.md` |

## Problem

A signed embed lets a customer's site show a dashboard to people who never
sign in. The customer's server signs a token with a shared secret
(`EMBED_SECRET`) and the embed page presents it. Today:

- a token's expiry is optional, so a token copied from a page source works forever;
- nothing can withdraw a token, or all tokens of a dashboard, short of changing the secret for every dashboard at once;
- when `EMBED_SECRET` is unset the API invents a secret and stores it as plain text in `console.app_kv`;
- the embed pages can be framed by any site.

## What the user can do when this is done

1. Rely on every embed token expiring: a token must say when it was issued and when it expires, and may live at most 24 hours (an administrator can lower or raise the limit).
2. Withdraw all embed tokens of a dashboard with one action in the Share dialog; they stop working within a minute.
3. Withdraw one token by pasting it, when the token carries an id.
4. List, per dashboard, the sites allowed to show its embed; any other site that frames it gets a blank frame.
5. See plainly, in the Share dialog, when signed embedding is unavailable because no secret is configured.

## Not included

- Public links (`/public/dashboard/…`): their expiry and password are `BI-19`.
- Single-chart embeds, themes, editable filters in embeds: `BI-26`.
- Rotating `EMBED_SECRET` with an overlap period.
- An embedding SDK (decided against).

## Asking the assistant

The assistant can switch embedding on (`enable_embed`, after approval), set
each filter's embed mode (`set_embed_filter_modes`, after approval) and
withdraw every token of a dashboard (`withdraw_embed_tokens`, after a confirm)
(`BI-26` slice 2). It still never signs a token and never sees one or the
secret: the customer's server signs it, and the copyable snippet is in
Share > Embed (`features/embedding.md`, Asking the assistant).

## Decisions

| # | Decision | Default | Signed |
| --- | --- | --- | --- |
| 1 | A token must carry `exp` and `iat`; lifetime (`exp − iat`) at most the configured maximum, default 24 hours | Spec *(proposed)* | Owner, 2026-10-10 |
| 2 | Tokens without them are refused at once after the upgrade; no grace setting | — | Owner, 2026-10-10 |
| 3 | Revocation takes effect within one minute | Spec *(proposed)* | Owner, 2026-10-10 |
| 4 | `EMBED_SECRET` must be set for signed embedding to exist. Unset: signed embedding is unavailable and says so; the rest of the product runs. No secret is generated or stored any more | — | Owner, 2026-10-10 |
| 5 | A dashboard whose list of allowed sites is empty cannot be framed at all | — | Owner, 2026-10-10 |
| 6 | "Withdraw all" needs to know when a token was issued, which is why `iat` is required (decision 1). "Withdraw one" needs a token id (`jti`), which stays optional: a token without one can only be withdrawn with all the others | Planner | Owner to confirm at QA |
| 7 | A clock difference of up to 60 seconds between the customer's server and ours is tolerated | Planner | Owner to confirm at QA |
| 8 | Withdrawals and the allowed-sites list are kept apart from the dashboard row, in an append-only table read by aggregation (latest "withdraw all" instant, union of withdrawn ids, newest list of sites). Kept on the dashboard row, a save of the dashboard that read it before a withdrawal wrote the old state back and the withdrawn token worked again (PR #105 review) | Planner | 2026-10-15 |

## Limits to tell a customer

- **Breaking on upgrade.** Embed tokens without `iat` and `exp`, or living longer than the limit, stop working. Sign a fresh token per page view or per session.
- **Breaking on upgrade.** An embed stops rendering until the dashboard's owner lists the embedding site in the Share dialog.
- **Breaking on upgrade.** A deployment that relied on the generated secret must set `EMBED_SECRET`; until then signed embeds are unavailable.
- **Upgrade order.** Stop the old API instances before starting this build. An old instance still writes withdrawals to the dashboard row, which this build no longer reads, and the one-time copy of that row runs when the new build starts: a withdrawal an old instance writes after the copy is never copied, and the token it withdrew works again.
- Withdrawing all tokens also withdraws ones issued seconds before; tokens issued afterwards work.
- The framing rule is enforced by the viewer's browser. It stops another site from showing the embed; it is not a substitute for the token.

## Acceptance checklist

| # | Do this | Expect | Result |
| --- | --- | --- | --- |
| 1 | `SEC-12-AC1`: open an embed with a token that has no `exp`, then one with no `iat`, then one living 25 hours | Each refused with the fixed message; no data | Pass 2026-11-20 (`LH-SEC-12-01`) |
| 2 | Open an embed with a valid one-hour token | Renders | Pass 2026-11-07 (`LH-SEC-12-02`) |
| 3 | `SEC-12-AC2`: press "Withdraw all embed tokens" in the Share dialog, reload the embed with the same token | Refused within a minute; a token signed afterwards works | Pass 2026-11-07 (`LH-SEC-12-04`) |
| 4 | Withdraw one token that carries a `jti` by pasting it | That token is refused; another token for the same dashboard still works | Pass 2026-11-07 (`LH-SEC-12-05`) |
| 5 | Paste a token without a `jti` to withdraw it | Told it has no id and can only be withdrawn with all the others | Pass 2026-11-20 (`LH-SEC-12-06`) |
| 6 | `SEC-12-AC3`: frame the embed page from a site not on the dashboard's list | The frame is blank (blocked by the browser) | Pass 2026-12-11 (`LH-SEC-12-07`) |
| 7 | Add that site to the list and reload | Renders | Pass 2026-12-11 (`LH-SEC-12-07`) |
| 8 | Unset `EMBED_SECRET` and restart (operator) | The API starts; the Share dialog says signed embedding is not configured; the embed endpoint answers with the fixed "not configured" message | Pass 2026-11-20 (`LH-SEC-12-09`) |
| 9 | `SEC-12-AC4`: as a role without `dashboard:write`, try to withdraw tokens or edit the allowed sites | Refused with the usual permission message | Pass 2026-11-08 (`LH-SEC-12-10`) |
| 10 | Open a public link (`/public/dashboard/…`) | Unchanged | Pass 2026-11-08 (`LH-SEC-12-11`) |

**Accepted by:** the product owner **Date:** 2026-12-13 **Build:** staging v0.2.1 (last case run on `dbdf42587`)

Exceptions, each with an owner and a date: none.

## After acceptance

- [x] `PRODUCT.md` section 2 and 3 updated
- [x] `BACKLOG.md` item moved to Released; follow-ups added
- [ ] `CHANGELOG.md` entry a customer can read

## QA-1 decisions (product owner, 2026-11-02)

- The 60-second clock tolerance is confirmed: a token that expired 30 seconds ago still renders, one that expired five minutes ago is refused.
- When a page states a rule but not its exact message, QA checks that the action is refused (or shown) and that the message names the rule. The wording itself is not tested. Defaults the planner wrote on a page count as decided unless the owner changes them.
