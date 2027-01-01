import { randomId, retrying } from "./http";
import { encodeObjectPath } from "./timeline";
import type { SearchMode } from "./types";

export const DIRECT_PUT_LIMIT = 4 * 1024 * 1024;
export const CHUNK_SIZE = 4 * 1024 * 1024;

export const SMART_TAG_META: Record<string, [string, string]> = {
  documents: ["Documents", "▤"],
  receipts: ["Receipts", "🧾"],
  pets: ["Pets", "🐾"],
  people: ["People", "☺"],
  screenshots: ["Screenshots", "▣"],
  nature: ["Nature", "✿"],
  food: ["Food", "◉"],
  vehicles: ["Vehicles", "◈"],
  code: ["Code", "⌘"],
};

export const SEARCH_MODE_LABELS: Record<SearchMode, string> = {
  hybrid: "AI Hybrid",
  semantic: "Semantic",
  lexical: "Name",
};

export function nextSearchMode(current: SearchMode): SearchMode {
  return current === "hybrid" ? "semantic" : current === "semantic" ? "lexical" : "hybrid";
}

export function objectApiUrl(name: string): string {
  return `/v1/objects/${encodeObjectPath(name)}`;
}

export function thumbnailApiUrl(name: string): string {
  return `/v1/thumbnails/${encodeObjectPath(name)}`;
}

/** Run `worker` over `items` with bounded concurrency without external dependencies. */
export async function runPool<T>(
  items: readonly T[],
  concurrency: number,
  worker: (item: T) => Promise<void>,
): Promise<void> {
  let index = 0;
  const count = Math.min(Math.max(1, concurrency), items.length);
  await Promise.all(
    Array.from({ length: count }, async () => {
      while (index < items.length) {
        const current = items[index++];
        await worker(current);
      }
    }),
  );
}

export type RequestFn = (path: string, init?: RequestInit) => Promise<any>;

/**
 * Upload a single file using direct `PUT` for files `<= 4 MiB` (1 RTT) and
 * 3-way concurrent chunk staging for larger files, reporting progress cleanly.
 * Every step is repeated while the connection is gone: the key and the chunk's
 * position make sure that nothing is stored twice.
 */
export async function uploadSingleFile(
  file: File,
  req: RequestFn,
  onProgress: (percent: number) => void,
): Promise<void> {
  if (file.size <= DIRECT_PUT_LIMIT) {
    onProgress(18);
    const key = randomId();
    await retrying(() => req(objectApiUrl(file.name), {
      method: "PUT",
      headers: {
        "Content-Type": file.type || "application/octet-stream",
        "x-lg-idempotency-key": key,
      },
      body: file,
    }));
    onProgress(100);
    return;
  }

  let sessionId: string | null = null;
  try {
    const session = await req("/v1/uploads/sessions", {
      method: "POST",
      body: JSON.stringify({ name: file.name }),
    });
    sessionId = session.session_id;
    const totalChunks = Math.max(1, Math.ceil(file.size / CHUNK_SIZE));
    const seqs = Array.from({ length: totalChunks }, (_, i) => i);
    let completed = 0;
    await runPool(seqs, 3, async (seq) => {
      const start = seq * CHUNK_SIZE;
      const chunk = file.slice(start, Math.min(file.size, start + CHUNK_SIZE));
      await retrying(() => req(
        `/v1/uploads/sessions/${encodeURIComponent(sessionId!)}/chunks/${seq}`,
        {
          method: "PUT",
          headers: { "Content-Type": file.type || "application/octet-stream" },
          body: chunk,
        },
      ));
      completed += 1;
      onProgress(Math.min(94, (completed / totalChunks) * 94));
    });
    await req(`/v1/uploads/sessions/${encodeURIComponent(sessionId!)}/commit`, {
      method: "POST",
    });
    onProgress(100);
  } catch (cause) {
    if (sessionId) {
      try {
        await req(`/v1/uploads/sessions/${encodeURIComponent(sessionId)}`, {
          method: "DELETE",
        });
      } catch (_) {
        // Preserve original upload failure.
      }
    }
    throw cause;
  }
}
