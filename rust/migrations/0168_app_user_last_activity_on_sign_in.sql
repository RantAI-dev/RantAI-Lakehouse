-- ADM-23 / QA LH-EXTRA-04: `app_user.last_activity_at` becomes a record of
-- an actual sign-in, not a creation timestamp.
--
-- ── Why ───────────────────────────────────────────────────────────────
--
-- `0001_init.sql` gave the column `NOT NULL DEFAULT now()`, and nothing in
-- the workspace ever moved it: no login, session or token use wrote it
-- (tracked as J18). The Users list could not serve such a value honestly —
-- a freshly invited account would read "active now" and a seeded one
-- "active forever" — so `lakehouse-store` serialised `lastActivity: null`
-- and the console showed "—" for every row.
--
-- `lakehouse-auth`'s `repository::load_principal_for_user` now moves the
-- column on a successful sign-in (and, throttled to once per five minutes,
-- on a request that carries a live session), so the column finally means
-- what its name says. The default and the NOT NULL belong to the old,
-- false meaning: an inserted row would claim activity at insert time before
-- anyone signed in.
--
-- The values already in the column were never activity — they are the
-- insert-time default applied to rows created by the invite route, the
-- bootstrap, and `0002_seed_identity.sql`'s fixture offsets. Clearing them
-- starts the column honest: "no sign-in recorded yet" is NULL, and the next
-- real sign-in writes the first true value.
ALTER TABLE app_user
    ALTER COLUMN last_activity_at DROP DEFAULT,
    ALTER COLUMN last_activity_at DROP NOT NULL;

UPDATE app_user SET last_activity_at = NULL;
