import type { ChartKind } from "@/lib/dashboard-specs"
import type { TileLimit } from "./settings"

/**
 * Kontrak untuk halaman DAFTAR dashboard (`/dashboards/browse`) dan untuk
 * SQL sources / folders.
 *
 * Sengaja sempit. Kanvas dashboard (`/dashboards/[id]`) masih memanggil
 * `/api/dashboard/*` lewat `apiFetch` langsung untuk chart/layout/filter,
 * dan memindahkannya ke sini akan menyentuh berkas yang belum perlu
 * disentuh. Yang dibutuhkan lewat service ini: baca semua board, lalu
 * buat / rename / ubah deskripsi / duplikat / hapus satu board; SQL
 * sources (mirroring `lakehouse_bi::sources::{SqlSource, SourceColumn}`,
 * `rust/crates/lakehouse-bi/src/sources.rs`, dan route
 * `rust/crates/lakehouse-api/src/routes/dashboard_sources.rs`); dan
 * folders untuk mengelompokkan board & source.
 *
 * A SQL source is a saved read-only SELECT (usually a join across several
 * `serving` marts) a chart can read instead of one mart. Authoring needs the
 * `dashboard:sql` permission; listing needs `dashboard:read`.
 */
/** Tile position on the grid canvas (12 columns). Key = chartId. */
export type TileBox = {
  x: number; y: number; w: number; h: number;
  /** The tab this tile sits on (BI-18 part C). Absent: the first tab, or no tabs. */
  tab?: string;
};
/** A tab of a dashboard (BI-18 part C); `id` is stable across renames. Mirrors `lakehouse_bi::layout::Tab`. */
export type BoardTab = { id: string; title: string };
/** A tile in the phone layout: its place in the one column and its height in rows. */
export type PhoneTile = { id: string; h: number };
export type LayoutMap = Record<string, TileBox>;
export type Board = {
  id: string;
  name: string;
  /** Satu kalimat tujuan board, tampil di halaman daftar dashboard. */
  description?: string;
  /** Nama tampilan pembuat board. Kosong untuk board lama / tanpa login. */
  createdBy?: string;
  /** Folder this board is filed in; empty or null = no folder. */
  folderId?: string | null;
  /** The principal whose personal space holds this board (BI-18 part C, part 2); absent when it is shared. */
  ownerId?: string;
  layout?: LayoutMap;
  filters?: FilterDef[];
  /** BI-18 part C: absent when the dashboard has no tabs. */
  tabs?: BoardTab[];
  /** BI-18 part C: the order and heights of the tiles below 640 px, when an editor saved them. */
  phoneLayout?: PhoneTile[];
  /**
   * The auto-refresh an editor saved, in seconds (one of 60, 300, 600, 900,
   * 1800, 3600). Absent when none was saved; BI-18·B.
   */
  refreshSeconds?: number;
  /** BI-17 part A: the dashboard's own theme (`light` or `dark`) and font id; absent follows the console. */
  theme?: string;
  font?: string;
  createdAt?: string;
  /**
   * Kapan board terakhir ditulis.
   *
   * Nilainya sama dengan `createdAt`, dan itu disengaja: tabelnya
   * `ReplacingMergeTree(created_at)`, jadi `created_at` adalah kolom versi
   * yang ditulis ulang `now()` setiap kali board di-rename / layout
   * disimpan / filter diubah. Jadi sejak awal isinya memang "terakhir
   * diubah", cuma namanya saja "created". Di UI, labeli **"Updated"** —
   * jangan pernah "Created", karena itu klaim yang tidak benar.
   */
  updatedAt?: string;
  /** Jumlah tile di board ini; dihitung server, bukan kolom tersimpan. */
  chartCount?: number;
  /** `true` hanya untuk board bawaan (`default`) yang tidak bisa dihapus. */
  builtin?: boolean;
  publicToken?: string;
  embedEnabled?: boolean;
};

// `BI-29`: these shapes were in `clients/bi-store`, so the contract imported a
// client and 21 dashboard files imported the client. They live here now, and
// `@/services` exports them (`services/index.ts`).
/** How a dashboard filter compares its column; absent means `in`. Mirrors `FilterOp` in `lakehouse-bi`. */
export type FilterOp = "in" | "not_in" | "between" | "relative" | "contains" | "starts_with" | "ends_with" | "not_contains";
export type RelativeUnit = "day" | "week" | "month" | "quarter" | "year";
/** `next`: the `n` units starting tomorrow, today excluded (BI-18 round two). */
export type RelativeAnchor = "last" | "this" | "previous" | "next";
/** What a column holds, as far as filtering cares; derived server-side from its ClickHouse type. */
export type FilterKind = "number" | "date" | "datetime" | "text";
/**
 * Dashboard filter, applied to every tile whose data has the column. The
 * typed fields are optional so a filter saved before typed filters
 * (`{ column, values }`) is still valid and means `in`.
 */
export type FilterDef = {
  column: string;
  values: string[];
  op?: FilterOp;
  /** `between` bounds: a number, or a date as `YYYY-MM-DD`; either may be absent. */
  min?: string;
  max?: string;
  /** `relative`: `n` units ending today (`last`) or starting tomorrow (`next`), or this / the previous calendar unit. */
  unit?: RelativeUnit;
  n?: number;
  anchor?: RelativeAnchor;
  /** `contains` / `starts_with` / `ends_with` / `not_contains`, at most 200 characters. */
  text?: string;
  /** `between` leaves out `min` / `max` itself ("after", "before", "greater than", "less than"). Absent means inclusive. */
  minExclusive?: boolean;
  maxExclusive?: boolean;
  /** The filter cannot be removed in the console. Meaningful only on a board's saved default. */
  required?: boolean;
  /** BI-2: a reference to a saved segment of the chart's table, `{ column: "", values: [], segment }`; it stands for the segment's filters. */
  segment?: string;
  /** BI-18 part C: the ids of the tabs this filter applies to. Absent or empty: every tab. */
  tabs?: string[];
};
/** A column a filter can target, with how many tiles of the board have it. */
export type FilterField = { column: string; kind: FilterKind | string; tiles: number };
/** A filter an active tile could not honour, so the tile can say so. */
export type FilterSkip = { column: string; reason: "no_column" | "wrong_type" | string };

/**
 * What a click on a chart does instead of opening the drill menu (BI-18·B).
 * Mirrors `lakehouse_bi::click::ClickAction`. Absent = the drill menu, which
 * is what every chart saved before this existed does. The server checks the
 * shape and the URL rule only, not that the board, column or query exists.
 */
export type ChartClick =
  | { kind: "dashboard"; board: string; column: string }
  | { kind: "query"; id: string }
  | { kind: "url"; url: string };

/** Where a filter's value list is read from: a board's charts, one mart (with its joins) or a saved SQL source. */
export type FilterValuesScope =
  | { board: string }
  | { mart: string; joins?: unknown[] }
  | { sqlSource: string };

/** The values a filter can pick for one column. `truncated`: the list stopped at the server's cap. */
export type FilterValues = { values: string[]; truncated: boolean };

export type DashboardService = {
  /**
   * The values of `column` for a filter's value list (`GET /api/dashboard/values`),
   * narrowed by the `others` filters and by `search`. `BI-29` D7: the hook that
   * lists them reads through this, not through `apiFetch` of its own.
   */
  filterValues(
    input: { column: string; scope: FilterValuesScope; others: FilterDef[]; search: string },
    signal?: AbortSignal,
  ): Promise<FilterValues>
  /** Semua board, board bawaan (`default`) di urutan pertama. */
  listBoards(signal?: AbortSignal): Promise<Board[]>
  createBoard(input: CreateBoardInput, signal?: AbortSignal): Promise<Board>
  /** Salin sebuah board beserta seluruh chart-nya. */
  duplicateBoard(id: string, signal?: AbortSignal): Promise<Board>
  updateBoard(input: UpdateBoardInput, signal?: AbortSignal): Promise<void>
  deleteBoard(id: string, signal?: AbortSignal): Promise<void>
  /**
   * Save the tile layout of a dashboard (`PUT /api/dashboard/boards`). The
   * console's own write; it needs `dashboard:write`.
   */
  saveBoardLayout(id: string, layout: LayoutMap, signal?: AbortSignal): Promise<void>
  /**
   * Delete one saved chart card (`DELETE /api/dashboard/specs`). It needs
   * `dashboard:write`.
   */
  deleteChart(id: string, signal?: AbortSignal): Promise<void>
  /**
   * Save a chart from the builder's own high-level input
   * (`POST /api/dashboard/specs`), or change the stored chart `input.id`
   * names when `edit` is set (`PUT`). `WEB-7` D6 moved the builder's own
   * `fetch` here. Needs edit on the dashboard it lands on, or
   * `dashboard:write`; the server's refusal arrives as the error's message.
   *
   * Answers the saved chart's id (`BI-48`: a tile's Duplicate places the new
   * chart below the original), as `""` when the answer does not carry one.
   */
  saveChart(input: Record<string, unknown>, edit: boolean, signal?: AbortSignal): Promise<{ id: string }>
  /**
   * The marts a chart or an alert rule can be built on
   * (`GET /api/dashboard/fields`), by name. `WEB-7` D7 moved the alerts
   * page's own `fetch` here; only the names are returned, which is all the
   * rule form's picker needs.
   */
  listMarts(signal?: AbortSignal): Promise<{ name: string }[]>
  /**
   * The measures of the mart `mart` (`GET /api/dashboard/fields?mart=`) — the
   * columns an alert rule may watch. `WEB-7` D7.
   */
  listMartMeasures(mart: string, signal?: AbortSignal): Promise<string[]>
  /**
   * One stored chart's saved definition and the dashboard it sits on, read
   * from the chart list the console already calls
   * (`GET /api/dashboard/specs`), or `null` when nothing the caller may see
   * has that id. `WEB-7` D6: the Edit chart page loads the chart by id, so a
   * reload works.
   */
  getChart(id: string, signal?: AbortSignal): Promise<StoredChart | null>

  listSqlSources(signal?: AbortSignal): Promise<SqlSource[]>
  createSqlSource(input: SaveSqlSourceInput, signal?: AbortSignal): Promise<SqlSource>
  updateSqlSource(
    input: SaveSqlSourceInput & { id: string },
    signal?: AbortSignal
  ): Promise<SqlSource>
  deleteSqlSource(id: string, signal?: AbortSignal): Promise<void>
  /**
   * Run `sql` without saving it. With `chart` (the chart input the builder
   * sends to `/api/dashboard/specs/preview`, minus any mart or source id) the
   * answer also carries that chart drawn over this SQL.
   */
  previewSqlSource(
    sql: string,
    chart?: Record<string, unknown>,
    signal?: AbortSignal
  ): Promise<SqlSourcePreview>
  /**
   * `GET /api/dashboard/join-suggestions` (`BI-7`): candidate column pairs for
   * joining the mart `right` to the mart `left`, best first, and whether the
   * suggested pairs cover the right table's sorting key. Column metadata only.
   */
  joinSuggestions(left: string, right: string, signal?: AbortSignal): Promise<JoinSuggestions>
  listFolders(signal?: AbortSignal): Promise<DashboardFolder[]>
  createFolder(input: { name: string; parentId?: string }, signal?: AbortSignal): Promise<DashboardFolder>
  updateFolder(
    input: { id: string; name?: string; parentId?: string },
    signal?: AbortSignal
  ): Promise<DashboardFolder>
  /** 409 (as `invalid_request`) while the folder still holds anything. */
  deleteFolder(id: string, signal?: AbortSignal): Promise<void>
  /** `folderId` "" = root. */
  moveBoard(boardId: string, folderId: string, signal?: AbortSignal): Promise<void>

  /**
   * SEC-12. The board's signed-embedding state: whether it can sign at all,
   * a sample token, what has been withdrawn and which sites may frame it.
   * Needs `dashboard:read`.
   */
  getEmbedInfo(board: string, signal?: AbortSignal, chart?: string): Promise<EmbedInfo>
  /** `BI-26`: save each filter's embed mode. Needs `dashboard:write`. */
  setEmbedFilterModes(board: string, modes: Record<string, FilterMode>, signal?: AbortSignal): Promise<void>
  /** `BI-26`: the charts of a dashboard, for the chart picker of the embed section. */
  listBoardCharts(board: string, signal?: AbortSignal): Promise<BoardChart[]>
  /**
   * `BI-59` (decision P3): every stored chart the caller can see, reduced to
   * what a picture of its dashboard needs (which board, which kind, how
   * wide). One read of `GET /api/dashboard/specs` for the whole Dashboards
   * page; it runs no query.
   */
  listChartOutlines(signal?: AbortSignal): Promise<ChartOutline[]>
  /**
   * `BI-62` (decision D5): every stored chart the caller can see with its
   * title, kind and dashboard, for the report editor's picker and Charts tab
   * (grouped by dashboard, searched by title). One read of
   * `GET /api/dashboard/specs`; it runs no query.
   */
  listCharts(signal?: AbortSignal): Promise<(BoardChart & { board: string })[]>
  /** `BI-19` part A. Needs `dashboard:write`. */
  getPublicLink(board: string, signal?: AbortSignal): Promise<PublicLinkState>
  /** Make a link or change its expiry or password; refusals carry the server's sentence. */
  savePublicLink(input: PublicLinkInput, signal?: AbortSignal): Promise<PublicLink>
  /** End the link at once. */
  endPublicLink(board: string, signal?: AbortSignal): Promise<void>
  /**
   * `BI-19` part E: comments on a dashboard. Needs view on it; a dashboard the
   * caller cannot see answers like one that does not exist. Refusals arrive as
   * the server's sentence.
   */
  listComments(board: string, signal?: AbortSignal): Promise<CommentList>
  postComment(input: CommentInput, signal?: AbortSignal): Promise<DashboardComment>
  /** Author only. `mentions` omitted keeps the people already mentioned. */
  editComment(id: string, body: string, mentions?: string[], signal?: AbortSignal): Promise<DashboardComment>
  /** Author, or somebody who manages the dashboard. */
  deleteComment(id: string, signal?: AbortSignal): Promise<void>
  /** The @ picker: people who can see the dashboard (no addresses). */
  commentPeople(board: string, query: string, signal?: AbortSignal): Promise<CommentPerson[]>
  /**
   * `BI-19` part B: who has what on a dashboard or folder. Needs manage on the
   * item; anything else arrives as the server's sentence (403 for one the
   * caller can see and does not manage, 404 for one they cannot see).
   */
  getAccess(kind: AccessKind, id: string, signal?: AbortSignal): Promise<ItemAccess>
  /**
   * `BI-72`: whether a web-page card's site allows being shown inside a
   * dashboard. `false` when the site's own headers refuse the console, `true`
   * when they do not, `null` when the server could not tell (the site did not
   * answer, or the caller is not signed in, as on a public link): no claim.
   */
  frameCheck(url: string, signal?: AbortSignal): Promise<boolean | null>
  /** Replace the item's rules and its "only the people listed" mark. */
  saveAccess(input: ItemAccessInput, signal?: AbortSignal): Promise<ItemAccess>
  /** People and roles for the picker; at most 20 people. */
  findGrantees(query: string, signal?: AbortSignal): Promise<GranteeMatches>
  /** Who gains and who loses sight of a dashboard when it moves to `folderId` (`""` = root). */
  previewMove(board: string, folderId: string, signal?: AbortSignal): Promise<MoveEffect>
  /**
   * Replace the sites allowed to frame the board's embed pages. The server
   * validates and normalises them; a refusal arrives as `invalid_request`
   * carrying its message. Resolves to the list that was stored. Needs
   * `dashboard:write`.
   */
  setEmbedOrigins(board: string, origins: string[], signal?: AbortSignal): Promise<string[]>
  /**
   * Withdraw every signed embed token of the board issued so far. Resolves to
   * the instant (Unix seconds) stored. Needs `dashboard:write`.
   */
  revokeAllEmbedTokens(board: string, signal?: AbortSignal): Promise<number>
  /**
   * Withdraw one signed token, presented whole. Refused with the server's
   * message for a token that does not verify, is for another dashboard or
   * carries no `jti`. Resolves to the withdrawn `jti`. Needs `dashboard:write`.
   */
  revokeEmbedToken(board: string, token: string, signal?: AbortSignal): Promise<string>

  /**
   * BI-18 part C, part 2. The last versions of a dashboard, newest first
   * (`GET /api/dashboard/versions`). Needs `dashboard:read`. The built-in
   * dashboard keeps none.
   */
  listVersions(board: string, signal?: AbortSignal): Promise<VersionHistory>
  /**
   * Write a stored version back (`POST /api/dashboard/versions/revert`). Needs
   * `dashboard:write`. A version that no longer holds against today's rules is
   * refused with a sentence naming why; nothing is changed then.
   */
  revertToVersion(board: string, version: number, signal?: AbortSignal): Promise<RevertResult>
  /** Deleted dashboards and charts the caller may see (`GET /api/dashboard/trash`). */
  listTrash(signal?: AbortSignal): Promise<TrashList>
  /** Bring one back (`POST /api/dashboard/trash/restore`). Needs `dashboard:write`. */
  restoreFromTrash(kind: TrashKind, id: string, signal?: AbortSignal): Promise<RestoredItem>
  /** The caller's personal space, created on first use. Needs `dashboard:write`. */
  ensurePersonalSpace(signal?: AbortSignal): Promise<DashboardFolder>
  /** The caller's favourites and recent dashboards and charts. */
  shortcuts(signal?: AbortSignal): Promise<Shortcuts>
  setFavourite(kind: ItemKind, id: string, on: boolean, signal?: AbortSignal): Promise<void>
  /** Note that the caller opened an item (best effort). */
  touchRecent(kind: ItemKind, id: string, signal?: AbortSignal): Promise<void>
  /**
   * `GET /api/dashboard/charts/{id}/lineage` (`BI-14` plan D1): the path from a
   * chart to its sources. Needs `lineage:read`; without it the server answers
   * 403 and the call throws `permission_denied`. **Not on the server yet** (T2
   * of the BI-14 plan).
   */
  chartLineage(id: string, signal?: AbortSignal): Promise<ChartLineage>
  /** Dashboards and charts whose name contains `text`, across what the caller may read. */
  searchItems(text: string, signal?: AbortSignal): Promise<ShortcutItem[]>
}

/** What a favourite, a recent item, a search hit or a trash entry points at. */
export type ItemKind = "board" | "chart"
/** What the trash holds: dashboards, charts and (`BI-18` part D) reports. */
export type TrashKind = ItemKind | "report"

/** One version of a dashboard (`lakehouse_bi::versions::VersionEntry`). */
export type VersionEntry = {
  version: number
  /** Display name of whoever made the change. */
  author: string
  /** When, as the store formats it. */
  at: string
  /** What changed against the version before, in a few words. */
  summary: string
  charts: number
}

export type VersionHistory = { versions: VersionEntry[]; keep: number }

export type RevertResult = {
  restoredFrom: number
  /** The new version the revert wrote; `null` when the content was already that. */
  version: number | null
  /** Charts added since that moved to the trash. */
  chartsRemoved: number
  /** Titles of charts the version had that were in the trash: the revert took them out of it. */
  chartsRestored: string[]
  /** Titles of charts the version had that were removed from the trash for good: they could not come back. */
  chartsGone: string[]
  /** Titles of charts the version had that now sit on another dashboard: they are not on this one any more. */
  chartsMoved: string[]
}

/** `lakehouse_bi::trash::TrashItem`. */
export type TrashItem = {
  kind: TrashKind
  id: string
  name: string
  /** For a chart, the dashboard it was on. */
  board: string
  boardName: string
  /** For a chart: whether that dashboard is `live`, in the `trash` or `gone`. */
  boardState: "" | "live" | "trash" | "gone"
  deletedBy: string
  deletedAt: string
  expiresAt: string
  personal: boolean
}

export type TrashList = { items: TrashItem[]; retentionDays: number }

export type RestoredItem = {
  kind: TrashKind
  id: string
  /** For a dashboard, how many charts came back with it. */
  charts: number
  boardState: "" | "live" | "trash" | "gone"
}

/** A favourite, a recent item or a search hit (`lakehouse_bi::items::Entry`). */
export type ShortcutItem = {
  kind: ItemKind
  id: string
  name: string
  /** For a chart, the dashboard it is on. */
  board?: string
  boardName?: string
}

export type Shortcuts = { favourites: ShortcutItem[]; recent: ShortcutItem[] }

/**
 * `GET /api/dashboard/embed-info` (`embed_info_body`,
 * `rust/crates/lakehouse-api/src/routes/dashboard.rs`). When `supported` is
 * false either no secret is configured or the caller's live data access is
 * narrower than `Dashboard Viewer`: `reason` says why and there is no
 * `sampleToken`.
 */
export type EmbedInfo = {
  enabled: boolean
  supported: boolean
  reason?: string
  sampleToken?: string
  /** The longest `exp - iat` the API accepts, in seconds. */
  maxLifetimeSeconds: number
  /** Unix seconds; tokens issued at or before it are withdrawn. `null` when none. */
  revokedBefore: number | null
  /** Sites allowed to frame the embed pages. */
  allowedOrigins: string[]
  /** `BI-26`: each filter column's embed mode; a column not listed is hidden. */
  filterModes?: Record<string, FilterMode>
  /** `BI-26`: the dashboard's saved filter columns, the ones that can be given a mode. */
  filterColumns?: string[]
  /** `BI-26` review fix R3: filter columns that do not pick values; they can only be hidden. */
  hiddenOnlyColumns?: string[]
}

/** What a viewer of a signed embed may do with one dashboard filter (`BI-26`). */
export type FilterMode = "locked" | "editable" | "hidden"

/** A chart of a dashboard, for the embed chart picker. */
/** `kind` lets a picker leave out the tiles that carry no data (`BI-18` part D). */
export type BoardChart = { id: string; title: string; kind?: string }

/**
 * A stored chart as the Dashboards page draws it (`BI-59`, P3): its board,
 * its kind (`| string`: a kind this console does not know is drawn as a
 * neutral tile, not dropped) and its width (`span: 2` is the full row).
 */
export type ChartOutline = { id: string; board: string; kind: ChartKind | string; span?: 1 | 2 }

/**
 * One stored chart, as `GET /api/dashboard/specs` answers it (`WEB-7` D6).
 *
 * `def` is the definition the builder wrote, kept as loose JSON because the
 * contract cannot import the builder's own type (`features/dashboards`);
 * the page hands it back to the builder that wrote it.
 */
export type StoredChart = {
  id: string
  title: string
  /** The dashboard it sits on. */
  board: string
  def: Record<string, unknown>
}

/**
 * A dashboard's public link (`BI-19` part A), from `GET`/`PUT
 * /api/dashboard/public-link`. The password is never sent back: only
 * `hasPassword`.
 */
export type PublicLink = {
  token: string
  /** RFC 3339. */
  expiresAt: string
  /** True once `expiresAt` has passed; the link no longer works. */
  expired: boolean
  hasPassword: boolean
  createdAt: string
}

export type PublicLinkState = {
  /** False while an administrator has switched public links off (Admin > Settings). */
  enabled: boolean
  link: PublicLink | null
}

/**
 * What a save sends. `password` absent keeps it, `null` removes it, a string
 * (8 to 128 characters) sets it; `newLink` makes a new token even when a live
 * link exists.
 */
export type PublicLinkInput = {
  board: string
  expiresAt: string
  password?: string | null
  newLink?: boolean
}

/** What a person may do with a dashboard or folder (`BI-19` part B, decision B1). */
export type AccessLevel = "view" | "edit" | "manage"
export type AccessKind = "board" | "folder"

/** One rule: a level for a person or a role. `email` is only on a person. */
export type AccessGrantee = {
  kind: "user" | "role"
  id: string
  name: string
  email?: string
  /** `| string` widening: a level this console does not know is shown, not dropped. */
  level: AccessLevel | string
}

/** A rule that reaches the item from a folder above it. */
export type InheritedGrantee = AccessGrantee & { folderId: string; folderName: string }

/** `GET /api/dashboard/access`. */
export type ItemAccess = {
  kind: AccessKind
  id: string
  yourLevel: AccessLevel | string
  /** Marked "only the people listed" (feature B3). */
  restricted: boolean
  rules: AccessGrantee[]
  inherited: InheritedGrantee[]
  /** Folders above that are marked: the item is restricted by them. */
  restrictedAbove: { folderId: string; folderName: string }[]
}

export type ItemAccessInput = {
  kind: AccessKind
  id: string
  restricted: boolean
  rules: { userId?: string; roleId?: string; level: AccessLevel }[]
}

export type GranteeMatches = {
  people: { id: string; name: string; email: string | null }[]
  roles: { id: string; name: string }[]
}

/** `GET /api/dashboard/access-preview` (feature B7). */
export type MoveEffect = {
  gains: { kind: "user" | "role"; id: string; name: string }[]
  loses: { kind: "user" | "role"; id: string; name: string }[]
  /** Everyone whose role gives them the dashboard stops seeing it (the destination is restricted). */
  startingPointLoses: boolean
  /** Everyone whose role gives them the dashboard starts seeing it (it leaves a restricted folder). */
  startingPointGains: boolean
}

export type CreateBoardInput = {
  name: string
  description?: string
}

/**
 * Field yang tidak dikirim tidak akan diubah — bukan dikosongkan. Karena
 * itu `description: ""` adalah cara sah untuk MENGHAPUS deskripsi, dan
 * berbeda maknanya dari `description: undefined`.
 */
export type UpdateBoardInput = {
  id: string
  name?: string
  description?: string
}

/** One column a source returns — `SourceColumn` (`type` on the wire). */
export type SqlSourceColumn = {
  name: string
  type: string
}

/** `SqlSource` (`#[serde(rename_all = "camelCase")]`, `lakehouse-bi/src/sources.rs`). */
export type SqlSource = {
  id: string
  title: string
  /**
   * The saved `SELECT`. Absent from `GET /api/dashboard/sources` for a caller
   * without `dashboard:sql` (`SEC-104` / `LH-BI-58-04`); a source just saved
   * or updated carries it.
   */
  sql?: string
  columns: SqlSourceColumn[]
  /** Empty string = root. */
  folderId: string
  /** Principal id of whoever last saved it. */
  createdBy: string
  /** When this version was saved; every save is a new version. */
  updatedAt?: string
}

/** `POST`/`PUT /api/dashboard/sources` body. */
export type SaveSqlSourceInput = {
  title: string
  sql: string
  folderId?: string
}

/** `POST /api/dashboard/sources/preview` response. */
export type SqlSourcePreview = {
  columns: SqlSourceColumn[]
  rows: Record<string, unknown>[]
  /**
   * Only when the request carried a `chart`: the render spec and rows, in
   * the shape `POST /api/dashboard/specs/preview` answers with (`result`
   * is `{ error }` when the chart's own query was refused).
   */
  chart?: { spec: Record<string, unknown>; result: Record<string, unknown> }
}

/** One suggested pair: `rank` says why (`keys`, `name_and_type` or `name`); `suggested` pairs are applied by default. */
export type JoinSuggestion = {
  left: string
  right: string
  rank: "keys" | "name_and_type" | "name" | string
  suggested: boolean
}

/** `GET /api/dashboard/join-suggestions` (`lakehouse_bi::joins::Suggestions`). */
export type JoinSuggestions = {
  left: string
  right: string
  pairs: JoinSuggestion[]
  /** The right table's sorting key (a set). */
  rightKey: string[]
  /** Whether the suggested right-hand columns cover that key; when not, rows may multiply. */
  coversRightKey: boolean
}

/**
 * A dashboard folder — `lakehouse_bi::folders::Folder`. The API returns a
 * flat list; `lib/folder-tree.ts` builds the tree from `parentId`.
 */
export type DashboardFolder = {
  id: string
  name: string
  /** Empty string = root. */
  parentId: string
  createdBy: string
  updatedAt?: string
  /**
   * The principal whose personal space this is (BI-18 part C, part 2); absent
   * for an ordinary folder. A personal space holds dashboards only and cannot
   * be renamed, moved or deleted.
   */
  ownerId?: string
}

/**
 * A tile (or an assistant tool) that failed. `error` is a fixed sentence the
 * server wrote; the database's own text never reaches it (SEC-11). `errorId`
 * is the reference under which the server logged the raw error, present when
 * the failure came from an upstream and absent for a message the product
 * wrote itself (a refused statement, a deleted source). Mirrors
 * `rust/crates/lakehouse-api/src/upstream_error.rs` (`UpstreamFailure::to_json`).
 */
export type TileFailure = {
  error: string
  errorId?: string
  /** `BI-5` plan D6: set when the time limit ended the tile; the console says the limit. Not on the server yet. */
  limit?: TileLimit
}

/**
 * One step of a chart's path (`BI-14` plan D1). `kind` is `chart`,
 * `sql_source`, `metric`, `gold`, `silver`, `bronze`, `connector`, `upload` or
 * `pipeline`. `refreshedAt` is an ISO time; `refreshSource` names the record it
 * comes from ("last Gold build", "Iceberg last update", "last connector run",
 * "upload time"); `notRecorded` is true when no record exists, and then there is
 * no `refreshedAt` (never a guess).
 */
export type LineageStep = {
  id: string
  kind: "chart" | "sql_source" | "metric" | "gold" | "silver" | "bronze" | "connector" | "upload" | "pipeline" | string
  label: string
  refreshedAt?: string
  refreshSource?: string
  notRecorded?: boolean
}

/** A recorded connection between two steps; `from` feeds `to`. Same shape as the lineage page's edges. */
export type LineageStepEdge = { id: string; from: string; to: string; kind: string; evidence?: string }

/** The columns one field of the chart comes from, step by step (`via` names the step: a build, a formula or a SQL source). */
export type FieldColumns = { field: string; columns: { table: string; column: string; via: string }[] }

/**
 * `GET /api/dashboard/charts/{id}/lineage` (`BI-14` plan D1). `chart` is the
 * chart's id and title (the plan names the field, not its shape: the console's
 * choice, the contract for T2). `steps` come in path order, the chart first.
 * `coverage` lists in words what the path leaves out.
 */
export type ChartLineage = {
  chart: { id: string; title: string }
  steps: LineageStep[]
  edges: LineageStepEdge[]
  fields: FieldColumns[]
  coverage: string[]
  supported: boolean
}

/** A comment as the server returns it (`BI-19` part E). `body` is plain text. */
export type DashboardComment = {
  id: string
  board: string
  /** `null` once the author's account is gone. */
  author: { id: string; name: string } | null
  body: string
  createdAt: string
  editedAt: string | null
  mentions: { id: string; name: string }[]
  /** Only the author edits. */
  canEdit: boolean
  /** The author, or somebody who manages the dashboard. */
  canDelete: boolean
}

/**
 * The newest comments of a dashboard, oldest first. `truncated` is true when
 * older ones exist that are not returned (`BI-19` E review E-6c).
 */
export type CommentList = { comments: DashboardComment[]; truncated: boolean }

export type CommentInput = {
  board: string
  body: string
  /** User ids; each must be able to see the dashboard or the server refuses. */
  mentions: string[]
}

export type CommentPerson = { id: string; name: string }
