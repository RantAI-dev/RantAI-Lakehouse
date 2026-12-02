-- AI-16: connector names become unique ignoring case, and a fixup makes
-- existing databases fit.
--
-- The case-sensitive `connector_name_unique` from `0013` let two rows whose
-- names differ only in case coexist; the assistant resolves a connector by
-- name ignoring case, so such a pair left it refusing with "Several
-- connectors have that name" — a name nobody can use, kept by data the
-- schema should never have held. This migration fixes existing data first,
-- deterministically, then enforces uniqueness on `lower(name)` (the same
-- shape `0132_usernames.sql` and `0112_upload_folders.sql` use):
--
-- For every `lower(name)` group holding more than one row, the OLDEST row
-- (by `created_at`, then `id`) keeps its name; every other row is renamed
-- to `<name> (<last 8 characters of its id>)`. Each rename is a targeted
-- `UPDATE … WHERE id = … AND name = <old>` — values taken from the catalog,
-- never string-interpolated — nothing is deleted, ids and references by id
-- are untouched, and every rename emits a `RAISE NOTICE` naming the id and
-- old → new name, so the run log shows what changed.
--
-- Known corner, accepted: a rename target `<name> (<id8>)` could in
-- principle equal another row's exact name, and the new index would then
-- fail this migration. No database this ran against held such a pair; a
-- failing migration reports the collision rather than hiding it.
--
-- Runs as the OWNER role in `lakehouse-db-migrate`. The runtime role
-- `lakehouse_app` needs no new grant: an index carries no DML privileges —
-- reads and writes stay table grants — and migrate's `ALTER DEFAULT
-- PRIVILEGES` already covers new schema objects (docs/OPERATIONS.md,
-- "Database roles", SEC-78).
DO $$
DECLARE
    duplicate RECORD;
    new_name TEXT;
BEGIN
    FOR duplicate IN
        SELECT id, name
        FROM (
            SELECT id,
                   name,
                   row_number() OVER (
                       PARTITION BY lower(name)
                       ORDER BY created_at, id
                   ) AS rank
            FROM connector
        ) ranked
        WHERE rank > 1
    LOOP
        new_name := duplicate.name || ' (' || right(duplicate.id, 8) || ')';
        UPDATE connector SET name = new_name
        WHERE id = duplicate.id AND name = duplicate.name;
        RAISE NOTICE 'renamed connector % (% -> %)', duplicate.id,
            duplicate.name, new_name;
    END LOOP;
END
$$;

CREATE UNIQUE INDEX connector_name_lower_unique ON connector (lower(name));
