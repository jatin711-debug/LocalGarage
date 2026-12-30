import type { LibraryObject } from "./types";

const monthFormatter = new Intl.DateTimeFormat(undefined, { month: "long" });
const dayFormatter = new Intl.DateTimeFormat(undefined, {
  weekday: "short",
  month: "short",
  day: "numeric",
});

export type TimelineBucket = {
  yearKey: string;
  yearLabel: string;
  monthKey: string;
  monthLabel: string;
  dayKey: string;
  dayLabel: string;
  rows: LibraryObject[];
};

/** Encode an object key segment-by-segment so nested paths keep '/' intact. */
export function encodeObjectPath(name: string): string {
  return name
    .replace(/^\/+/, "")
    .split("/")
    .map((part) => encodeURIComponent(part))
    .join("/");
}

/**
 * When a photo was taken, or else when the file was uploaded. The date has no
 * time zone, so it reads as local time and shows the day the camera showed.
 */
export function timelineTimestamp(row: LibraryObject): number {
  return (row.captured_at && Date.parse(row.captured_at)) || row.created_at_unix_ms;
}

/** How often, and after how long, a page is reloaded for dates still being read. */
export const DATE_RETRIES = 5;
export const DATE_RETRY_MS = 1500;

/** Group the currently loaded page into a Google Photos-style chronological timeline. */
export function groupObjectsByTimeline(rows: LibraryObject[]): TimelineBucket[] {
  const sorted = [...rows].sort((left, right) => {
    const timestampDifference = timelineTimestamp(right) - timelineTimestamp(left);
    if (timestampDifference !== 0) return timestampDifference;
    return left.name < right.name ? -1 : left.name > right.name ? 1 : 0;
  });
  const buckets = new Map<string, TimelineBucket>();

  for (const row of sorted) {
    const timestamp = timelineTimestamp(row);
    const date = new Date(timestamp);
    const validDate = Number.isFinite(timestamp) && !Number.isNaN(date.valueOf());
    const yearKey = validDate ? String(date.getFullYear()) : "undated";
    const monthKey = validDate
      ? `${yearKey}-${String(date.getMonth() + 1).padStart(2, "0")}`
      : "undated";
    const dayKey = validDate
      ? `${monthKey}-${String(date.getDate()).padStart(2, "0")}`
      : "undated";
    const bucket = buckets.get(dayKey);
    if (bucket) {
      bucket.rows.push(row);
      continue;
    }
    buckets.set(dayKey, {
      yearKey,
      yearLabel: validDate ? yearKey : "Undated",
      monthKey,
      monthLabel: validDate ? monthFormatter.format(date) : "Undated",
      dayKey,
      dayLabel: validDate ? dayFormatter.format(date) : "No date available",
      rows: [row],
    });
  }

  return [...buckets.values()];
}
