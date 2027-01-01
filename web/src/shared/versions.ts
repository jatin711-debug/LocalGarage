/** One version of a file, as `GET /v1/versions` lists them. */
export type FileVersion = {
  version: number;
  size: number;
  created_at_unix_ms: number;
  current: boolean;
  expires_at_unix_ms: number | null;
};

export type VersionsResponse = { versions: FileVersion[]; next_before: number | null };

export const VERSIONS_NOTE = "Kept for 30 days after they are replaced, or until your storage needs the room.";

/** URL of one page of a file's versions, newest first. */
export function versionsUrl(name: string, before: number | null): string {
  const params = new URLSearchParams({ name, limit: "50" });
  if (before !== null) params.set("before", String(before));
  return `/v1/versions?${params.toString()}`;
}

/** Request that makes an older version current again. */
export function restoreVersionInit(name: string, version: number): RequestInit {
  return { method: "POST", body: JSON.stringify({ name, version }) };
}

/** With the time: a file is often overwritten several times in one day. */
export function versionTime(ms: number): string {
  return new Date(ms).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}
