import type { TrashObject, TrashResponse } from "./types";

/** Trash entries requested per page by the dashboards. */
export const TRASH_PAGE_SIZE = 120;

/** URL of one Trash page; `after` is the cursor returned by the previous page. */
export function trashPageUrl(after: string | null): string {
  const params = new URLSearchParams({ limit: String(TRASH_PAGE_SIZE) });
  if (after) params.set("after", after);
  return `/v1/trash?${params.toString()}`;
}

/**
 * Cursor for the next Trash page, or null once the listing is exhausted.
 * The daemon returns the last name of every non-empty page, so a page shorter
 * than the requested size is the final one.
 */
export function nextTrashCursor(page: TrashResponse): string | null {
  const objects = page.objects ?? [];
  return objects.length >= TRASH_PAGE_SIZE && page.next_after ? page.next_after : null;
}

/** Append a page, skipping names already shown (a restore between pages can shift the cursor). */
export function appendTrashPage(current: TrashObject[], page: TrashObject[]): TrashObject[] {
  const seen = new Set(current.map((row) => row.name));
  return [...current, ...page.filter((row) => !seen.has(row.name))];
}

export function trashCountLabel(loaded: number, more: boolean): string {
  return more ? `${loaded} loaded · more in Trash` : `${loaded} item${loaded === 1 ? "" : "s"}`;
}

export type BulkTrashAction = "restore-all" | "purge-all";

export function bulkTrashTitle(action: BulkTrashAction): string {
  return action === "restore-all" ? "Restore everything in Trash?" : "Delete everything in Trash forever?";
}

/**
 * Bulk actions apply to the whole Trash on the server, not only the rows
 * loaded so far, so the confirmation must say so.
 */
export function bulkTrashDescription(action: BulkTrashAction, loaded: number, more: boolean): string {
  const scope = more
    ? `Every item in Trash, including items not loaded yet (more than the ${loaded} shown),`
    : `All ${loaded} item${loaded === 1 ? "" : "s"} in Trash`;
  return action === "restore-all"
    ? `${scope} will return to your library.`
    : `${scope} will be permanently removed. This cannot be undone.`;
}
