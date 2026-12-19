const LAST_BOARD_KEY = "dashboards:last-board";

/**
 * The last dashboard this browser opened, kept for Home's focal dashboard
 * (`WEB-17`). BI-78: the sidebar's Dashboards row opens the list at
 * `/dashboards` and no longer reads this, and `/dashboards?board=<id>` goes
 * directly to `/dashboards/<id>`.
 *
 * Stored in localStorage, per browser rather than per account. It is only a
 * navigation preference: the worst wrong guess opens another board, and the
 * server still checks access to every board.
 */
export function readLastBoard(): string | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage.getItem(LAST_BOARD_KEY) || null;
  } catch {
    return null;
  }
}

export function rememberLastBoard(id: string) {
  if (typeof window === "undefined" || !id) return;
  try {
    window.localStorage.setItem(LAST_BOARD_KEY, id);
  } catch {
    /* mode privat / kuota penuh — navigasi tetap jalan tanpa ingatan */
  }
}

/** Panggil saat board dihapus, supaya resolver tidak menuju board hantu. */
export function forgetLastBoard(id?: string) {
  if (typeof window === "undefined") return;
  try {
    if (id && window.localStorage.getItem(LAST_BOARD_KEY) !== id) return;
    window.localStorage.removeItem(LAST_BOARD_KEY);
  } catch {
    /* ignore */
  }
}
