-- BLD-17 (BLD-1 part 3): publish a step as its own table, and say what a run
-- does when the columns change.
--
-- A pipeline used to write exactly one table, its last step's result, so a
-- cleaned intermediate table two pipelines needed was built twice. `published`
-- holds the steps this pipeline also writes as tables of their own (D1/D2 of
-- the plan: a list of `{step, zone, table}`), and `published_tables` holds
-- their `"<zone>.<table>"` locations — the form every reader that matches
-- tables asks for, the way `input_tables` serves inputs. Both are derived in
-- ONE place in the store (`definition_columns`), so they cannot describe
-- different sets.
--
-- `on_column_change` is P9's per-pipeline choice for every table the pipeline
-- writes: `fail` (any added, removed or retyped column stops the run), `add`
-- (added is fine, removed or retyped stops the run) or `replace` (the table
-- takes whatever the last step returns). Every row that exists before this
-- migration gets `replace`, which is exactly how it runs today (P10,
-- `BLD-1-AC9`), so deploying this migration changes no pipeline's behaviour;
-- only a new pipeline starts on `add`. The CHECK is the storage backstop for
-- the route's 400 (`onColumnChange must be fail, add or replace`).
--
-- `quality_rule.blocks_publish` is P11's "Stop pipelines from publishing this
-- table when this check fails". It defaults to false so no existing rule
-- starts blocking a publish that used to go through; only a failed verdict
-- blocks, and a rule whose threshold the evaluator cannot read cannot be
-- marked blocking (refused at the route).
--
-- No index: the tables are small and every reader is tenant- or id-scoped.
-- The one cross-pipeline reader (BLD-20's claim) scans under an advisory lock
-- and matches `target`/`published_tables` for a single normalized key.

ALTER TABLE pipeline_definition
    ADD COLUMN published JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN published_tables TEXT[] NOT NULL DEFAULT '{}',
    ADD COLUMN on_column_change TEXT NOT NULL DEFAULT 'replace'
        CONSTRAINT pipeline_definition_on_column_change_check
        CHECK (on_column_change IN ('fail', 'add', 'replace'));

ALTER TABLE quality_rule
    ADD COLUMN blocks_publish BOOLEAN NOT NULL DEFAULT false;
