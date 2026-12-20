"use client";

import type { Table } from "@tanstack/react-table";
import {
  ArrowUpDown,
  ChevronDown,
  ChevronUp,
  Columns3,
  Download,
  GripVertical,
  Layers2,
  MoreHorizontal,
  RefreshCw,
  RotateCcw,
  Settings2,
  X,
} from "lucide-react";
import * as React from "react";

import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuPortal,
  DropdownMenuSeparator,
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
  DropdownMenuTrigger,
} from "@rantai/design-system/ui/dropdown-menu";
import {
  Sortable,
  SortableContent,
  SortableItem,
  SortableItemHandle,
} from "@/components/ui/sortable";
import { Spinner } from "@/components/ui/spinner";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { useIsMobile } from "@/hooks/use-mobile";
import { downloadCsv } from "@/lib/csv";
import { csvFileName, tableCsv } from "@/lib/table-csv";
import { cn } from "@/lib/utils";

interface DataTableSettingsMenuProps<TData> {
  table: Table<TData>;
  /** Refetches the page's own query. The menu hides the item without it. */
  onRefresh?: () => void;
  isRefreshing?: boolean;
  /**
   * Whether the rows on screen are actually laid out in columns. The list view
   * renders fixed fields, so hiding, reordering or resetting columns there
   * would change nothing the user can see — only Refresh still means something.
   */
  columnControls?: boolean;
  disabled?: boolean;
  /**
   * Name of what the table holds, used for the CSV file name ("Data
   * Explorer" → `data-explorer-2026-09-20.csv`). Without it there is
   * nothing sensible to call the file, so the export item stays hidden.
   */
  exportName?: string;
  /**
   * `"page"` draws this menu as the page's own ⋯ in the page frame
   * (`UX-8`, `DESIGN.md` §3: title, search, ⋯, primary on one row): a ghost
   * ⋯ button named `label`, with "Columns" for the column picker. The items
   * are the same, so a page that moves the menu up loses none of them.
   * `"settings"` (the default) is the toolbar's gear, as every other table has.
   */
  variant?: "settings" | "page";
  /** The ⋯ button's accessible name in the `"page"` variant. */
  label?: string;
  /** Page items, under their own divider after the table's (e.g. the Catalog's dropped tables). */
  extraItems?: React.ReactNode;
}

/**
 * `UX-10` (`LH-BI-18-05`): below the mobile breakpoint, the settings menu's
 * submenus open as inline disclosures in the parent dropdown instead.
 *
 * Radix `DropdownMenuSubContent` opens as a side flyout, and its popper
 * (`@radix-ui/react-popper`) passes `crossAxis: false` to Floating UI's
 * `shift`, so when neither side fits a narrow viewport it only flips once and
 * stops shifting horizontally. On a 390 px phone a 176–208 px parent menu plus
 * a 192–256 px flyout is wider than the screen, leaving the flyout at a
 * negative `x` (the reported "ame", "amespace", "ertification" labels). Rendering
 * the sections inline keeps every option inside the parent menu, which Radix
 * can keep on screen.
 */
function MobileMenuSection({
  icon,
  label,
  badge,
  children,
}: {
  icon: React.ReactNode;
  label: string;
  badge?: React.ReactNode;
  children: React.ReactNode;
}) {
  const [open, setOpen] = React.useState(false);
  const contentId = React.useId();
  return (
    <>
      <DropdownMenuItem
        aria-expanded={open}
        aria-controls={open ? contentId : undefined}
        onSelect={(event) => {
          // Keep the dropdown open so the section can expand in place instead
          // of acting as a selectable action that closes the menu.
          event.preventDefault();
          setOpen((next) => !next);
        }}
      >
        {icon}
        {label}
        {badge ? (
          <span className="text-muted-foreground ml-auto truncate text-xs">
            {badge}
          </span>
        ) : null}
        <ChevronDown
          aria-hidden
          className={cn(
            "size-4 shrink-0 text-muted-foreground transition-transform",
            badge ? "" : "ml-auto",
            open ? "rotate-180" : ""
          )}
        />
      </DropdownMenuItem>
      {open ? (
        <div
          id={contentId}
          role="group"
          aria-label={label}
          className="flex flex-col"
        >
          {children}
        </div>
      ) : null}
    </>
  );
}

export function DataTableSettingsMenu<TData>({
  table,
  onRefresh,
  isRefreshing,
  columnControls = true,
  disabled,
  exportName,
  variant = "settings",
  label = "More actions",
  extraItems,
}: DataTableSettingsMenuProps<TData>) {
  const page = variant === "page";
  // `UX-10` (`LH-BI-18-05`): below 768 px side flyouts cannot fit beside the
  // open menu, so the same options render as inline disclosures.
  const isMobile = useIsMobile();
  const resetLayout = table.options.meta?.resetLayout;
  const groupBy = table.options.meta?.groupBy ?? null;
  const setGroupBy = table.options.meta?.setGroupBy;

  const groupableColumns = React.useMemo(() => {
    return table
      .getAllLeafColumns()
      .filter((column) => {
        if (!column.columnDef.meta?.enableGrouping) return false;
        return column.accessorFn != null;
      })
      .map((column) => ({
        id: column.id,
        label: column.columnDef.meta?.label ?? column.id,
      }));
  }, [table]);

  const activeGroupLabel =
    groupableColumns.find((column) => column.id === groupBy)?.label ?? groupBy;

  // Leaf columns, not `getAllColumns()` — only the leaf list is run through the
  // column order, so this keeps both lists in step after a reorder.
  //
  // A column the page hides for its own reasons (the Data Explorer hides what
  // does not fit the window) is left out: it is not the user's to toggle,
  // and it comes back with the width.
  const hiddenByPage = table.options.meta?.hiddenColumns ?? [];
  const hideableColumns = table
    .getAllLeafColumns()
    .filter(
      (column) =>
        typeof column.accessorFn !== "undefined" &&
        column.getCanHide() &&
        !hiddenByPage.includes(column.id)
    );

  // Pinned columns are held against the edges and are not part of the run being
  // sorted, so this covers the same columns a header drag can move.
  const movableColumns = table.getCenterVisibleLeafColumns();

  function applyOrder(ids: string[]) {
    // Refill only the slots this menu is allowed to touch, so pinned and hidden
    // columns keep the positions they already had.
    const movable = new Set(ids);
    let cursor = 0;
    table.setColumnOrder(
      table
        .getAllLeafColumns()
        .map((column) => (movable.has(column.id) ? ids[cursor++] : column.id))
    );
  }

  // What a download would contain: the rows the table holds right now —
  // filtered and sorted as on screen, and on an infinite table only as far
  // as the user has scrolled. The count is shown next to the menu item so
  // that scope is visible before clicking, not a surprise in the file.
  const exportableRows = table.getRowModel().rows;

  function exportCsv() {
    const columns = table
      .getVisibleLeafColumns()
      .filter((column) => column.accessorFn != null)
      .map((column) => ({
        id: column.id,
        label: column.columnDef.meta?.label ?? column.id,
      }));
    const rows = exportableRows.map((row) =>
      Object.fromEntries(columns.map((c) => [c.id, row.getValue(c.id)]))
    );
    downloadCsv(
      csvFileName(exportName ?? "table"),
      tableCsv(columns, rows)
    );
  }

  function moveColumn(index: number, delta: number) {
    const ids = movableColumns.map((column) => column.id);
    const target = index + delta;
    if (target < 0 || target >= ids.length) return;

    [ids[index], ids[target]] = [ids[target], ids[index]];
    applyOrder(ids);
  }

  // `UX-10`: inline rows must wrap their labels instead of truncating them at
  // the narrower phone menu width.
  const labelClass = isMobile
    ? "min-w-0 flex-1 break-words"
    : "truncate";
  const reorderLabelClass = isMobile
    ? "min-w-0 flex-1 break-words"
    : "flex-1 truncate";

  const columnItems = hideableColumns.map((column) => (
    <DropdownMenuCheckboxItem
      key={column.id}
      checked={column.getIsVisible()}
      // Radix closes the whole menu on select; holding it open lets
      // several columns be toggled in one visit.
      onSelect={(event) => event.preventDefault()}
      onCheckedChange={(checked) => column.toggleVisibility(checked)}
    >
      <span className={labelClass}>
        {column.columnDef.meta?.label ?? column.id}
      </span>
    </DropdownMenuCheckboxItem>
  ));

  const reorderItems = (
    <Sortable
      value={movableColumns}
      onValueChange={(next) => applyOrder(next.map((column) => column.id))}
      getItemValue={(column) => column.id}
    >
      <SortableContent asChild>
        <div role="list" className="flex flex-col">
          {movableColumns.map((column, index) => {
            const label = column.columnDef.meta?.label ?? column.id;

            return (
              // A plain row, not a DropdownMenuItem: an item would close the
              // menu on click and swallow the buttons' own activation.
              <SortableItem key={column.id} value={column.id} asChild>
                <div
                  role="listitem"
                  className="flex items-center gap-1 rounded-sm py-1 pr-1 pl-1 text-sm data-[dragging=true]:opacity-80"
                >
                  {/* Upstream set `delayDuration={400}` per
                      tooltip. base-ui has no per-root delay —
                      it is configured once on the provider in
                      `app/layout.tsx` — so these now use the
                      app-wide delay like every other tooltip. */}
                  <Tooltip>
                    <TooltipTrigger
                      render={
                        <SortableItemHandle asChild>
                          <Button
                            variant="ghost"
                            size="icon-xs"
                            aria-label={`Drag ${label} to reorder`}
                            className="shrink-0 text-muted-foreground cursor-grab data-[dragging=true]:cursor-grabbing"
                          >
                            <GripVertical />
                          </Button>
                        </SortableItemHandle>
                      }
                    />
                    <TooltipContent>Drag to reorder</TooltipContent>
                  </Tooltip>
                  <span className={reorderLabelClass}>{label}</span>
                  <Tooltip>
                    <TooltipTrigger
                      render={
                        <Button
                          variant="ghost"
                          size="icon-xs"
                          // Specific for screen readers, where a column of
                          // repeated "Move up" would say nothing.
                          aria-label={`Move ${label} up`}
                          disabled={index === 0}
                          className="shrink-0 text-muted-foreground"
                          onClick={() => moveColumn(index, -1)}
                        >
                          <ChevronUp />
                        </Button>
                      }
                    />
                    <TooltipContent>Move up</TooltipContent>
                  </Tooltip>
                  <Tooltip>
                    <TooltipTrigger
                      render={
                        <Button
                          variant="ghost"
                          size="icon-xs"
                          aria-label={`Move ${label} down`}
                          disabled={index === movableColumns.length - 1}
                          className="shrink-0 text-muted-foreground"
                          onClick={() => moveColumn(index, 1)}
                        >
                          <ChevronDown />
                        </Button>
                      }
                    />
                    <TooltipContent>Move down</TooltipContent>
                  </Tooltip>
                </div>
              </SortableItem>
            );
          })}
        </div>
      </SortableContent>
    </Sortable>
  );

  const groupItems = (
    <>
      {groupableColumns.map((column) => (
        <DropdownMenuItem
          key={column.id}
          onSelect={() =>
            setGroupBy?.(column.id === groupBy ? null : column.id)
          }
        >
          <span className={labelClass}>{column.label}</span>
          {column.id === groupBy ? (
            <span className="text-muted-foreground ml-auto shrink-0 text-xs">
              Active
            </span>
          ) : null}
        </DropdownMenuItem>
      ))}
      {groupBy ? (
        <>
          <DropdownMenuSeparator />
          <DropdownMenuItem onSelect={() => setGroupBy?.(null)}>
            <X className="text-muted-foreground" />
            Clear grouping
          </DropdownMenuItem>
        </>
      ) : null}
    </>
  );

  return (
    <DropdownMenu>
      {/* `TooltipTrigger` takes `render` (base-ui) while `DropdownMenuTrigger`
          takes `asChild` (radix) — the two primitives come from different
          libraries, so the composition props differ even though they are
          doing the same job here. */}
      <Tooltip>
        <TooltipTrigger
          render={
            <DropdownMenuTrigger asChild>
              {page ? (
                <Button
                  aria-label={label}
                  variant="ghost"
                  size="icon"
                  disabled={disabled}
                  className="text-muted-foreground data-[state=open]:bg-muted"
                >
                  <MoreHorizontal />
                </Button>
              ) : (
                <Button
                  aria-label="Table settings"
                  variant="outline"
                  size="icon"
                  disabled={disabled}
                >
                  <Settings2 className="text-muted-foreground" />
                </Button>
              )}
            </DropdownMenuTrigger>
          }
        />
        <TooltipContent>{page ? "More" : "Settings"}</TooltipContent>
      </Tooltip>

      <DropdownMenuContent
        align="end"
        collisionPadding={8}
        className={cn(
          page ? "w-52" : "w-44",
          // Inline disclosures carry the reorder controls too, so the settings
          // variant gets a little more room on a phone.
          isMobile && !page && "w-56",
          "max-w-[calc(100vw-1rem)]"
        )}
      >
        {columnControls &&
          (isMobile ? (
            <>
              <MobileMenuSection
                icon={<Columns3 className="text-muted-foreground" />}
                label={page ? "Columns" : "View"}
              >
                {columnItems}
              </MobileMenuSection>
              <MobileMenuSection
                icon={<ArrowUpDown className="text-muted-foreground" />}
                label="Reorder"
              >
                {reorderItems}
              </MobileMenuSection>
            </>
          ) : (
            <>
              <DropdownMenuSub>
                <DropdownMenuSubTrigger>
                  <Columns3 className="text-muted-foreground" />
                  {page ? "Columns" : "View"}
                </DropdownMenuSubTrigger>
                <DropdownMenuPortal>
                  <DropdownMenuSubContent
                    collisionPadding={8}
                    className="max-h-72 w-48 max-w-[calc(100vw-1rem)] overflow-y-auto"
                  >
                    {columnItems}
                  </DropdownMenuSubContent>
                </DropdownMenuPortal>
              </DropdownMenuSub>

              <DropdownMenuSub>
                <DropdownMenuSubTrigger>
                  <ArrowUpDown className="text-muted-foreground" />
                  Reorder
                </DropdownMenuSubTrigger>
                <DropdownMenuPortal>
                  <DropdownMenuSubContent
                    collisionPadding={8}
                    className="max-h-72 w-64 max-w-[calc(100vw-1rem)] overflow-y-auto"
                  >
                    {reorderItems}
                  </DropdownMenuSubContent>
                </DropdownMenuPortal>
              </DropdownMenuSub>
            </>
          ))}

        {setGroupBy &&
          groupableColumns.length > 0 &&
          (isMobile ? (
            <MobileMenuSection
              icon={<Layers2 className="text-muted-foreground" />}
              label="Group"
              badge={groupBy ? activeGroupLabel : undefined}
            >
              {groupItems}
            </MobileMenuSection>
          ) : (
            <DropdownMenuSub>
              <DropdownMenuSubTrigger>
                <Layers2 className="text-muted-foreground" />
                Group
                {groupBy ? (
                  <span className="text-muted-foreground ml-auto truncate text-xs">
                    {activeGroupLabel}
                  </span>
                ) : null}
              </DropdownMenuSubTrigger>
              <DropdownMenuPortal>
                <DropdownMenuSubContent
                  collisionPadding={8}
                  className="max-h-72 w-48 max-w-[calc(100vw-1rem)] overflow-y-auto"
                >
                  {groupItems}
                </DropdownMenuSubContent>
              </DropdownMenuPortal>
            </DropdownMenuSub>
          ))}

        {exportName && columnControls && (
          <DropdownMenuItem
            onSelect={exportCsv}
            disabled={exportableRows.length === 0}
          >
            <Download className="text-muted-foreground" />
            Export CSV
            <span className="text-muted-foreground ml-auto text-xs tabular-nums">
              {exportableRows.length}
            </span>
          </DropdownMenuItem>
        )}

        {onRefresh && (
          <DropdownMenuItem
            onSelect={() => onRefresh()}
            disabled={isRefreshing}
          >
            {isRefreshing ? (
              <Spinner />
            ) : (
              <RefreshCw className="text-muted-foreground" />
            )}
            Refresh data
          </DropdownMenuItem>
        )}

        {extraItems ? (
          <>
            <DropdownMenuSeparator />
            {extraItems}
          </>
        ) : null}

        {columnControls && resetLayout && (
          <>
            <DropdownMenuSeparator />
            <DropdownMenuItem onSelect={resetLayout}>
              <RotateCcw className="text-muted-foreground" />
              Reset layout
            </DropdownMenuItem>
          </>
        )}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
