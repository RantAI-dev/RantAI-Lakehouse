/**
 * Files a user uploads from the console, and the load of each one into a raw
 * table. Mirrors the routes under `/api/uploads`
 * (`rust/crates/lakehouse-api/src/routes/uploads.rs`), plan T10 of
 * `docs/superpowers/plans/2026-10-02-upload-file.md`, decisions in ADR 0014.
 *
 * Every error the API answers is `{ "error": "<sentence>" }` and the sentence
 * is written for the person reading it; the client carries it into a
 * `ServiceError` unchanged and the screens show it as it is.
 */

/**
 * `receiving` (a chunked upload whose pieces are still arriving: it cannot be
 * previewed or loaded yet), `uploaded` (stored, never loaded), `ingesting` (a
 * load is running), `ingested` (loaded) or `failed`. Widened with `| string` because the Rust
 * field is a plain `String` (`lakehouse_store::uploads::Upload::status`), so
 * the client stays honest about a value a later version might add.
 */
export type UploadStatus = "receiving" | "uploaded" | "ingesting" | "ingested" | "failed" | string

/**
 * A column's type (`DATA-18`, decision 2): the six a person chooses among, and
 * `float`, which only a file that carries one (Parquet) starts with, shown as
 * "Floating point (from the file)" (decision 10). Mirrors Rust `ColumnType`
 * (`lakehouse-api/src/upload_types.rs`).
 */
export type UploadColumnType = "text" | "integer" | "decimal" | "boolean" | "date" | "timestamp" | "float"

/** How a date is read: ISO `2026-10-16`, day first `16/10/2026`, or month first `10/16/2026`. */
export type UploadDateFormat = "iso" | "dmy" | "mdy"

/**
 * One column of a load as a person confirmed it (`columns` of the ingest body and
 * of the check). `source` is the file's own name for it, for display; the load
 * matches columns by position. `dateFormat` is required for `date` and
 * `timestamp` and refused for the others; `timezone` is required for `timestamp`
 * (whether its values carry a zone and are stored as instants in UTC) and
 * refused for the others.
 */
export type UploadColumnSpec = {
  source: string
  name: string
  type: UploadColumnType
  dateFormat?: UploadDateFormat
  timezone?: boolean
}

/** A column of a preview: a spec, what the guess said, and the question a date may need. */
export type UploadPreviewColumn = UploadColumnSpec & {
  /** The type the guess (or the file's own type) gave; `type` differs when the table decides. */
  guessedType: UploadColumnType
  /** Every sampled value could be read day first or month first: Load stays off until `dateFormat` is chosen. */
  askDateOrder: boolean
}

/** What the guess found wrong with the values of a column list: all counted, the first 100 listed (decision 6). */
export type UploadBadValues = {
  count: number
  byColumn: { column: string; count: number }[]
  rows: { row: number; column: string; value: string }[]
}

/** `POST /api/uploads/{id}/check`'s response: how many rows were read, and the values that do not fit. */
export type UploadCheck = UploadBadValues & { sampledRows: number }

/** What to do with a value that does not fit: `stop` the load (pre-selected) or load it as empty (`null`). */
export type UploadOnBadValue = "null" | "stop"

/**
 * What a load does with the rows a table already holds: `replace` swaps them
 * for the file's, `append` adds the file's after them. Mirrors Rust
 * `LoadMode` in `lakehouse-store/src/uploads.rs` (an upload has these two;
 * a connector's `incremental` does not apply to a file).
 */
export type UploadLoadMode = "replace" | "append"

/** The two encodings a delimited text file may be read as. */
export type UploadEncoding = "utf-8" | "utf-16"

/**
 * How a file is read: the three settings a load is told. Mirrors Rust
 * `Reading` (`lakehouse-api/src/upload_parse.rs`) field for field.
 *
 * - `delimiter` is one character, and a tab is the tab character itself
 *   (`"\t"`), never the two characters `\` and `t`.
 * - `headerRow` is the ZERO-BASED index of the record that holds the column
 *   names, counting every record the file has above the data (report lines
 *   and blank ones included). The screens show it from 1; the conversion
 *   lives in `@/lib/uploads` (`headerRowDisplay`, `headerRowFromDisplay`) and
 *   nowhere else.
 */
export type UploadParseOptions = {
  encoding: UploadEncoding
  delimiter: string
  headerRow: number
  /**
   * For an Excel workbook: the sheet read. Sent to the preview and the load
   * to choose a sheet, and recorded by the API on a workbook's load (so a
   * retry sends it back). Never set for a text file. A workbook is always read
   * as UTF-8 with commas, so `encoding` and `delimiter` mean nothing for it.
   */
  sheet?: string
}

/** One sheet of an uploaded workbook. */
export type UploadSheet = {
  name: string
  /** `false` for a hidden sheet; it can still be chosen. */
  visible: boolean
}

/**
 * The sheets of an uploaded Excel workbook (`.xls`, `.xlsx`), in workbook
 * order. Mirrors Rust `WorkbookInfo` (`lakehouse-api/src/upload_workbook.rs`).
 */
export type UploadWorkbook = {
  sheets: UploadSheet[]
  /** The first visible sheet: the one read when none is chosen. */
  defaultSheet: string
}

/** One column of an uploaded Parquet file: its name and the type the file declares for it ("int64", "decimal(10,2)", "timestamp (us, UTC)"). */
export type UploadParquetColumn = {
  name: string
  /** What the file said, shown as "was: ..."; the table's column is text whatever this is. */
  type: string
}

/**
 * What the footer of an uploaded Parquet file says: its columns in file order
 * and the number of rows it states. Mirrors Rust `ParquetInfo`
 * (`lakehouse-api/src/upload_parquet.rs`). `rows` is the file's own count, not
 * a measurement of the data.
 */
export type UploadParquet = {
  columns: UploadParquetColumn[]
  rows: number
}

/**
 * One uploaded file, as `GET /api/uploads` and `GET /api/uploads/{id}`
 * return it. The API never sends the object key, the tenant, the content
 * type or the checksum (review finding B3); an upload belongs to the
 * caller's tenant and the console only ever sees its own.
 */
export type Upload = {
  /** Opaque id, generated by the API. */
  id: string
  /** The browser-reported name, for display only. */
  originalFilename: string
  sizeBytes: number
  /** Display name of whoever uploaded it. */
  uploadedBy: string
  status: UploadStatus
  /**
   * The size the client announced when it opened a chunked upload. Present only
   * on a `receiving` upload or one that arrived in pieces (`sizeBytes` is `0`
   * until the pieces are assembled).
   */
  declaredSize?: number
  /** ISO 8601, UTC. When the bytes were stored. */
  createdAt: string
  /** ISO 8601, UTC. When the row last changed state; for a load, the time it was claimed. */
  updatedAt: string
  /** What the last load was told to use. Absent until a load was requested. */
  parseOptions?: UploadParseOptions
  /** The column list the last load was told; absent for a load with no list (every column text). */
  columns?: UploadColumnSpec[]
  /** What the last load did with a value that does not fit; set when `columns` is. */
  onBadValue?: UploadOnBadValue
  /** The values the last load found that did not fit its column's type; absent when none. */
  badValues?: UploadBadValues
  /** The raw table the last load targeted. */
  bronzeTable?: string
  loadMode?: UploadLoadMode | string
  /**
   * The row count the load reported. ABSENT MEANS NOT MEASURED (still
   * loading, failed, or the writer reported no total), and is never `0`:
   * a screen must read it as "Not measured", not as an empty table.
   */
  rows?: number
  /** The orchestrator run of the last load. */
  runId?: string
  /**
   * Why the last load failed, when `status` is `failed`. One of the API's
   * fixed sentences: a reason `file_ingest_job` records
   * (`ops/fixtures/upload_load_failure_reasons.json`), or one the API wrote
   * itself when a load never started or recorded nothing. Never exception
   * text (review finding B6).
   */
  error?: string
  /**
   * The catalog slug of the loaded table (its name with `_` as `-`), the
   * `<assetId>` of `/data/assets/<assetId>`. Present only when `status` is
   * `ingested`.
   */
  assetId?: string
  /**
   * `DATA-17` slice 5: the id of the upload this file was loaded WITH, when its last load
   * took several files into one table. Set on every file of the load but the first (the
   * one that has the run and the row count); absent for a file that loaded alone and for
   * the first file itself. A file loaded with others has no `rows` of its own.
   */
  loadedWith?: string
  /**
   * `DATA-35`: the folder the file sits in on the Uploaded files tab; absent is "No folder". A
   * grouping only: it changes nothing about the file's table.
   */
  folderId?: string
}

/**
 * One folder of the Uploaded files tab (`GET /api/uploads/folders`). Mirrors Rust
 * `UploadFolder` (`lakehouse-store/src/upload_folders.rs`). The counts are of what is
 * DIRECTLY in the folder, counted by the server; a folder is deleted only when both are 0
 * (`DATA-35` decision 8).
 */
export type UploadFolder = {
  id: string
  /** The folder this one sits in; `null` at the top level. */
  parentId: string | null
  name: string
  fileCount: number
  childCount: number
  createdBy?: string
  /** ISO 8601, UTC. */
  createdAt: string
  /** ISO 8601, UTC. When it was last renamed or moved. */
  updatedAt: string
}

/**
 * What narrows `GET /api/uploads` before the newest-100 window is cut (`DATA-35`).
 * Left out, the list is every upload of the tenant.
 */
export type UploadListFilter = {
  /** A folder id, or `"none"` for the files in no folder. */
  folderId?: string
  /** Text a file name or a table name contains, case-insensitively. */
  q?: string
  /**
   * Exactly this raw table name: the uploads loaded into it, newest first
   * (`DATA-47`). An exact match, not the contains-match `q` is, and narrowed
   * before the window is cut — so an upload into an older table is still found.
   */
  table?: string
}

/**
 * `POST /api/uploads`'s response (201): the new upload and, when the caller's
 * tenant already holds the same bytes, the earlier upload as `duplicateOf`.
 * A duplicate is reported and never refused: the same file legitimately
 * arrives twice, and loading it again with `append` doubles its rows.
 */
export type CreateUploadResponse = Upload & {
  duplicateOf?: Upload
  /** Present when the file is an Excel workbook: its sheets. */
  workbook?: UploadWorkbook
  /** Present when the file is a Parquet file: its columns with their declared types. */
  parquet?: UploadParquet
}

/**
 * `POST /api/uploads/sessions`'s response (201): the new `receiving` upload and
 * the shape of the pieces to send (`DATA-17`). Every piece but the last is
 * exactly `partSize` bytes; pieces are numbered `1..=partCount`.
 */
export type UploadSession = {
  upload: Upload
  partSize: number
  partCount: number
}

/** `GET /api/uploads/{id}/parts`: the numbers of the pieces the API holds, ascending, so a client that lost its connection sends only the rest. */
export type UploadParts = {
  received: number[]
  partSize: number
  partCount: number
}

/** `PUT /api/uploads/{id}/parts/{n}`'s response: the piece the API stored. */
export type UploadPartReceipt = {
  partNumber: number
  sizeBytes: number
}

/**
 * What a JSON, JSON Lines, Avro, gzip or zip file is read as (`DATA-17` slice 4).
 * Mirrors Rust `LayoutView` (`routes/uploads.rs`). `format` is `delimited`, `json`,
 * `jsonl` or `avro`; `compression` is `none`, `gzip` or `zip`.
 */
export type UploadLayout = {
  format: "delimited" | "json" | "jsonl" | "avro" | string
  compression: "none" | "gzip" | "zip" | string
}

/** One file of a zip archive. Mirrors Rust `ArchiveFileView`. */
export type UploadArchiveFile = {
  name: string
  /** Its size once unpacked, as the archive declares it. */
  sizeBytes: number
  /** How many columns its header, keys or fields give. */
  columns: number
  /** Whether it has the first file's columns, whatever their order. A load needs every file to. */
  matchesFirst: boolean
}

/** The files of a zip archive, in the archive's order. */
export type UploadArchive = { files: UploadArchiveFile[] }

/**
 * `GET /api/uploads/{id}/preview`: what the first bytes of the file contain.
 * Never the size of the file: a preview does not count what it did not read.
 */
export type UploadPreview = {
  /**
   * What detection found. The delimiter and the header row are detected under
   * the settings in force, because a header guess means nothing under a
   * delimiter the user has just rejected.
   */
  detected: UploadParseOptions
  /** What is in force: the detected value unless the request overrode it. */
  using: UploadParseOptions
  /**
   * The header record's cells, untouched (not the names the table's columns
   * will get). EMPTY when the header row is past what was read, or is an
   * empty line: a screen must say so and not offer to go on.
   */
  columns: string[]
  /** At most 20 records below the header that are not blank, as parsed: a short or long record is not padded or cut. */
  rows: string[][]
  /** The file holds more than `rows` shows. */
  truncated: boolean
  /**
   * Present when the file is an Excel workbook: the sheet this preview shows
   * and the sheets there are. `detected` and `using` then read UTF-8 and a
   * comma, the fixed dialect the API converts a sheet to; only `headerRow`
   * is the person's to choose.
   */
  workbook?: UploadWorkbook & { sheet: string }
  /**
   * Present when the file is a Parquet file: each column's declared type and
   * the row count the file states. The preview then reads UTF-8 and a comma
   * (what the API converts the file to), the header is the file's own column
   * names (row 1), and none of the three settings is the person's to choose.
   */
  parquet?: UploadParquet
  /**
   * Present when the file is JSON, JSON Lines, Avro, gzip or zip: what it is read as. For
   * JSON and Avro `detected` and `using` read UTF-8 and a comma and the keys or fields are
   * the header, as for Parquet; a gzip or zip of delimited text keeps the three settings.
   */
  layout?: UploadLayout
  /** Present when the file is a zip: its files, and whether each has the first file's columns. */
  archive?: UploadArchive
  /** Every column with its name, starting type and date reading (`DATA-18`). */
  columnSpecs: UploadPreviewColumn[]
  /** How many data rows the guess read (at most 10,000, or 16 MiB). */
  sampledRows: number
  /** The names and types are those of the table the file will be added to, not a guess. */
  fromTable?: boolean
}

/** A column both files have, whose values in the other file do not fit the first file's type. */
export type UploadTypeConflict = {
  column: string
  /** The first file's type for it. */
  expected: UploadColumnType
  /** The type the other file's own values give. */
  found: UploadColumnType
}

/**
 * A file that cannot load into one table with the first one (`DATA-17` slice 5, decision 4):
 * the columns it lacks, the ones it adds, and the columns whose values do not fit the first
 * file's type. The names are those the load gives the columns, and their order does not matter.
 * Mirrors Rust `Mismatch` (`routes/uploads/group.rs`).
 */
export type UploadMismatch = {
  uploadId: string
  file: string
  missing: string[]
  extra: string[]
  typeConflicts: UploadTypeConflict[]
}

/** `POST /api/uploads/{id}/compare`'s response: the files that cannot load with the first, in the order asked; empty when all can. */
export type UploadCompare = { mismatches: UploadMismatch[] }

/**
 * The `POST /api/uploads/{id}/ingest` body. All of it is what the user
 * confirmed: the API loads with exactly these settings and guesses nothing.
 */
export type IngestUploadInput = UploadParseOptions & {
  /** A name the API's table rule accepts (`tableNameProblem` in `@/lib/uploads`). */
  bronzeTable: string
  /** `replace` when absent. */
  mode?: UploadLoadMode
  /** The columns as confirmed; with `onBadValue`. Left out, every column is loaded as text. */
  columns?: UploadColumnSpec[]
  /** Required with `columns`, refused without. */
  onBadValue?: UploadOnBadValue
  /**
   * `DATA-17` slice 5: the other files of a load of several files into this table (at most 9,
   * the upload in the path is the first). The API compares their columns with the first
   * file's again and refuses the load with the list when they differ.
   */
  alsoUploads?: string[]
  /**
   * `DATA-35`: the folder every file of the load is put in, which the table remembers.
   * Left out, the table's remembered folder applies (a re-upload joins it); `null` is
   * "no folder" on purpose. A folder of another tenant is refused (404).
   */
  folderId?: string | null
  /**
   * `BLD-37`: run the downstream pipelines after this load. Defaults to `true`
   * (the existing cascade); `false` carries the off choice as the
   * `lakehouse/run-downstream` tag on the load run so the orchestrator starts
   * no downstream pipeline for this upload only.
   */
  runDownstream?: boolean
}

/** `POST /api/uploads/{id}/ingest`'s response: the upload, now `ingesting`, and the run carrying the load out. */
export type IngestUploadResponse = {
  upload: Upload
  runId: string
}

export interface UploadService {
  /**
   * `GET /api/uploads`: the active tenant's uploads, newest first, at most 100. A bare array.
   * `filter` narrows it before the window is cut (`DATA-35`): a folder's files, the files in no
   * folder, or a search over file and table names.
   */
  list(signal?: AbortSignal, filter?: UploadListFilter): Promise<Upload[]>
  /** `GET /api/uploads/folders` (`DATA-35`): the tenant's folders, by name, each with its direct counts. */
  listFolders(signal?: AbortSignal): Promise<UploadFolder[]>
  /**
   * `POST /api/uploads/folders` (201): makes a folder under `parentId` (the top level when
   * absent). Refused with the API's sentence: name 1 to 100 characters (400), a fourth level
   * (400), a sibling of that name, compared without case (409), a parent of another tenant (404).
   */
  createFolder(input: { name: string; parentId?: string }, signal?: AbortSignal): Promise<UploadFolder>
  /**
   * `PATCH /api/uploads/folders/{id}`: renames a folder, moves it (`parentId: null` is the top
   * level), or both. A move into itself or into its own folders, or past the third level, is 400.
   */
  updateFolder(
    id: string,
    input: { name?: string; parentId?: string | null },
    signal?: AbortSignal
  ): Promise<UploadFolder>
  /** `DELETE /api/uploads/folders/{id}` (204). 409 while the folder holds a file or a folder. */
  deleteFolder(id: string, signal?: AbortSignal): Promise<void>
  /**
   * `POST /api/uploads/move`: puts the files in a folder (`null`: out of any). All of them are the
   * caller's tenant's or none moves (404). Answers how many were moved.
   */
  moveUploads(
    input: { uploadIds: string[]; folderId: string | null },
    signal?: AbortSignal
  ): Promise<{ moved: number }>
  /** `GET /api/uploads/{id}`: one upload; a loading one is settled by the API first. 404 outside the tenant. */
  get(id: string, signal?: AbortSignal): Promise<Upload>
  /**
   * `POST /api/uploads`: sends the file as a multipart form with one part
   * named `file`. The API refuses an empty file, one over 50 MB and one that
   * is neither delimited text, nor an `.xls` or `.xlsx` workbook that opens,
   * nor a `.parquet` file that opens and has only columns that can be text,
   * each with its own sentence.
   */
  create(file: File, signal?: AbortSignal): Promise<CreateUploadResponse>
  /**
   * `POST /api/uploads/sessions` (`DATA-17`): opens a chunked upload for a file
   * of `sizeBytes` bytes. Refused (400) for a size of 0 or above the limit,
   * each with the API's sentence.
   */
  createSession(
    input: { filename: string; sizeBytes: number },
    signal?: AbortSignal
  ): Promise<UploadSession>
  /**
   * `PUT /api/uploads/{id}/parts/{n}`: sends piece `number` (from 1) as raw
   * bytes. A piece sent again replaces the earlier copy, so a retry is safe.
   * A 429 carries `retryAfterSecs` on the `ServiceError`.
   */
  putPart(
    id: string,
    number: number,
    bytes: Blob,
    signal?: AbortSignal
  ): Promise<UploadPartReceipt>
  /** `GET /api/uploads/{id}/parts`: which pieces the API holds. 409 when the upload is no longer receiving. */
  listParts(id: string, signal?: AbortSignal): Promise<UploadParts>
  /**
   * `POST /api/uploads/{id}/complete`: assembles the pieces and checks the
   * file. The answer is `create`'s: the upload and, for a workbook or a
   * Parquet file, its facts, with `duplicateOf` when the tenant holds the same
   * file. 409 lists the pieces still missing.
   */
  complete(id: string, signal?: AbortSignal): Promise<CreateUploadResponse>
  /**
   * `GET /api/uploads/{id}/preview`. Each option given overrides detection;
   * one left out is detected. `headerRow` is zero-based. `sheet` chooses the
   * sheet of a workbook (its first visible one when left out).
   */
  preview(
    id: string,
    options?: Partial<UploadParseOptions> & { table?: string },
    signal?: AbortSignal
  ): Promise<UploadPreview>
  /**
   * `POST /api/uploads/{id}/check`: applies a column list to the sample and lists
   * the values that do not fit. Stores nothing. The reading is the one in force.
   */
  check(
    id: string,
    input: { options?: Partial<UploadParseOptions>; columns: UploadColumnSpec[] },
    signal?: AbortSignal
  ): Promise<UploadCheck>
  /**
   * `POST /api/uploads/{id}/compare` (`DATA-17` slice 5): which of `alsoUploads` cannot load
   * into one table with this upload. The reading and the column list are what the Check step has
   * so far, so the types the others must fit are the person's. Stores nothing.
   */
  compare(
    id: string,
    input: { alsoUploads: string[]; options?: Partial<UploadParseOptions>; columns?: UploadColumnSpec[] },
    signal?: AbortSignal
  ): Promise<UploadCompare>
  /** `POST /api/uploads/{id}/ingest`: starts the load. 409 for a table the upload may not load into. */
  ingest(id: string, input: IngestUploadInput, signal?: AbortSignal): Promise<IngestUploadResponse>
  /** `DELETE /api/uploads/{id}` (204): removes the file and its entry. Never the table. 409 while loading. */
  remove(id: string, signal?: AbortSignal): Promise<void>
}
