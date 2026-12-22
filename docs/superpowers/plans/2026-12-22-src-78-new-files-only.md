# SRC-78: object storage and SFTP load only new or changed files

Backlog: `SRC-78` (Task, P3). QA: `LH-SRC-6-47` (SFTP, Fail Major),
`LH-SRC-6-52` (object storage, Fail Major; its pattern part is fixed by
`SRC-47`, #909).
Base: `origin/main` at `49ac9b023`. Planner/reviewer: Opus. Developer: a
non-Opus agent. **Status: draft. Every decision below is *(proposed)* until
the product owner signs it; nobody builds before that.**

## The problem

The `files` (S3-compatible) and `sftp` adapters read each source object as
one exact key or path (`adapters/files.py:130`, `adapters/sftp.py:168`; a
pattern is refused at save since `SRC-47`). Each run reads every named
object again, whatever the load mode:

- `replace` / `replace_dedup` rewrite the table from all of it;
- `append` appends every row again, so a second run duplicates the table.

The QA cases add a file (or rewrite one) and expect the second run to load
only what is new. Today there is no way to name "the files in this folder"
and no record of which files were loaded.

## Decisions *(proposed)*

- **D1. A folder object.** A source object whose name ends in `/` means
  "every `.csv` file directly under this prefix (S3) or directory (SFTP)",
  not recursive. It loads into one target like any object. Names with `*`,
  `?` or `[` stay refused (`SRC-47`).
- **D2. A new load mode, `new_files`** ("Load new and changed files"),
  offered only for a folder object of `files` and `sftp`. Each run lists the
  folder, loads the rows of each file that is new or changed since the last
  successful load into that target, and appends them. A file is "changed"
  when its fingerprint changes: S3 `ETag` + size; SFTP `st_mtime` + size.
  `replace`, `replace_dedup` and `history` stay available for a folder and
  read every listed file. Plain `append` is not offered for a folder (it
  would duplicate every run).
- **D3. A changed file is appended again.** Its earlier rows stay; the mode
  note says so in one sentence. Merging on a key (`incremental_dedup` over
  files) is follow-up work, not this task.
- **D4. Deleted files.** Rows of a file removed from the folder stay in
  Bronze; the mode note says so.
- **D5. Every row names its file.** Each row of a folder object gets
  `_source_file` (the key or path) and `_source_file_fingerprint`, so a
  user can find and remove a file's rows. These are reserved names, like
  `SRC-10`'s history columns.
- **D6. Where the manifest lives.** A new `lake.bronze_meta.file_manifest`
  table (`ReplacingMergeTree ORDER BY (connector_id, target, file)`), owned
  by `bronze_catalog.py` the way `bronze_meta.ingest_offset` is
  (`bronze_catalog.py:843`): `file`, `fingerprint`, `size`, `rows`,
  `run_id`, `loaded_at`. Written **after** the load of that file's rows
  commits, so a run that dies between the two loads the file again on the
  next run (at-least-once, the same promise Kafka makes; stated in the
  mode note). A table replaced by `replace` clears its manifest rows.
- **D7. Bounds.** At most 1,000 files per run (the rest wait for the next
  run, oldest first, and the run log says how many wait); the existing
  256 MiB per-file cap (`files.py:67`) applies to each file. A folder that
  lists more than 100,000 entries fails the run with a fixed class, not a
  partial read.
- **D8. What a run with no new file does.** Succeeds with 0 rows; the run
  log line says "no new or changed files".

## Anchors (verified at `49ac9b023`)

- `dagster/dispar_orchestrate/adapters/files.py:97` `build_source`; `:76`
  `_default_get_object` (`s3fs`); `:67` `_MAX_OBJECT_BYTES`.
- `dagster/dispar_orchestrate/adapters/sftp.py:147` `build_source`.
- `dagster/dispar_orchestrate/bronze_catalog.py:843` the `ingest_offset`
  pattern to copy for the manifest; `EXPECTED_SCHEMAS` owns the schema.
- `rust/crates/lakehouse-store/src/ingest_spec.rs:2278`
  `validate_load_modes`; `:1875` `LoadMode`; `:2413`
  `validate_exact_object_names` (must accept a trailing `/` for D1).
- `src/features/connectors/connector-ingest-panel.tsx:203` `loadModesFor`
  (files/SFTP today: `replace`, `append`, `replace_dedup`, `history`).
- Feature pages: `docs/core/features/connectors-that-work.md`,
  `docs/core/features/load-modes.md`.

## Tasks (in build order; Rust together, per AGENTS "Keep build time down")

1. **Rust: the mode and the folder name.** `LoadMode::NewFiles`
   (`new_files`); `validate_load_modes` refuses it outside a `files`/`sftp`
   folder object and refuses `append` on a folder object (fixed messages);
   `validate_exact_object_names` accepts one trailing `/`. *Check:* unit
   tests for each refusal and acceptance.
2. **Python: list a folder.** `files.py` lists the prefix with `s3fs`
   (`fs.ls(..., detail=True)`, `ETag`, `size`), `sftp.py` with
   `sftp.listdir_attr` (`st_mtime`, `st_size`); both keep only `.csv`
   directly under the folder, sorted by name; D7 bounds. *Check:* unit
   tests with fake filesystems, no network.
3. **Python: the manifest.** `_FILE_MANIFEST_SCHEMA` in `bronze_catalog.py`
   with `record_loaded_file` / `loaded_files`; `EXPECTED_SCHEMAS` updated.
   *Check:* tests like `test_bronze_catalog.py`'s offset tests.
4. **Python: the `new_files` run.** In `ingest_factory.py`, for a
   `new_files` object: list, drop files whose fingerprint is in the
   manifest, load the rest file by file with D5 columns, record each file
   after its commit (D6), log D7/D8 lines. `replace` on a folder clears
   the manifest rows. *Check:* tests: second run with one added file loads
   only it; a changed file is appended again; a run that fails after the
   load but before the record loads the file again; no new file → 0 rows.
5. **Console.** `loadModesFor` offers `new_files` for a folder object of
   `files`/`sftp` and not `append`; mode label "Load new and changed
   files"; the mode note states D3, D4, D6 in three short sentences;
   "Add by name" explains a trailing `/`. *Check:* panel tests.
6. **Docs.** Feature pages: the mode, its limits (D3, D4, at-least-once,
   D7), and checklist rows for `LH-SRC-6-47` / `LH-SRC-6-52`.

## PR slicing

One PR (tasks 1–6). The developer runs the scoped checks per commit;
builds and the full block run on GitHub CI (owner: no cargo or Next builds
on the dev VM). The G6 ingest matrix (files, APIs, streams) gate must pass.

## Out of scope

Recursive folders; formats other than CSV; merging a changed file's rows
on a key; deleting rows of a removed file; GCS/Azure.

## Acceptance (QA, staging)

`LH-SRC-6-47` (SFTP) and `LH-SRC-6-52` (object storage): a folder object in
"Load new and changed files"; first run loads all files; add one file of 5
rows and rewrite one; the second run loads 5 rows plus the rewritten file's
rows, and the run log names the 2 files.

## Handoff

## Review
