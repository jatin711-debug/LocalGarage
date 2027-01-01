/**
 * Official TypeScript/JavaScript client for LocalGarage v0.11.2.
 *
 * The daemon is the authority for authentication, ownership, quota, and
 * integrity. This client only wraps HTTP and validates response boundaries; it
 * never turns a short verified read into a successful download.
 */

export const SESSION_CHUNK_MAX = 4 * 1024 * 1024;

export type MediaKind =
  | "photo"
  | "video"
  | "audio"
  | "document"
  | "archive"
  | "code"
  | "other";

export interface ObjectMeta {
  name: string;
  object_id: string;
  version: number;
  size: number;
  content_hash: string;
  lsn: number;
  deduplicated: boolean;
  mime_type: string;
  kind?: MediaKind | string;
}

export interface ListedObject {
  name: string;
  size: number;
  version: number;
  content_hash: string;
  mime_type: string;
  created_at_unix_ms: number;
  /** When a photo was taken, by the camera's own clock: YYYY-MM-DDTHH:MM:SS, no time zone. */
  captured_at?: string;
  kind: MediaKind | string;
}

export interface LibraryQuery {
  prefix?: string;
  after?: string;
  limit?: number;
  kind?: MediaKind;
  mime?: string;
  q?: string;
  from_unix_ms?: number;
  to_unix_ms?: number;
  min_size?: number;
  max_size?: number;
}

export interface ListResponse {
  names: string[];
  objects: ListedObject[];
  next_after?: string;
}

export interface LoginResponse {
  account_id: string;
  username: string;
  role: "admin" | "member" | string;
  csrf_token?: string | null;
  expires_at_unix_ms?: number;
  must_change_password: boolean;
  quota_bytes?: number | null;
  usage_bytes: number;
  node_capacity_bytes?: number | null;
  node_used_bytes?: number | null;
  node_available_bytes?: number | null;
  node_logical_usage_bytes?: number | null;
  scopes?: string[];
}

export interface NodeHealth {
  status: string;
  node_id: string;
  uptime_seconds: number;
  next_lsn: number;
  uploads_in_flight: number;
  durability: string;
  role?: string;
  primary_url?: string | null;
}

export interface ListOptions {
  prefix?: string;
  after?: string;
  limit?: number;
}

export interface SessionChunk {
  seq: number;
  /** The hash staging the chunk returned. */
  hash: string;
  /** Bytes sent. */
  len: number;
}

export interface SessionStatus {
  session_id: string;
  name: string;
  bytes: number;
  chunk_count: number;
  /** The chunks that have arrived; missing from a daemon older than v0.12. */
  chunks?: SessionChunk[];
  created_at_unix_ms: number;
  updated_at_unix_ms: number;
}

export interface StageChunkResponse {
  session_id: string;
  seq: number;
  hash: string;
  len: number;
}

export interface AdminUser {
  id: string;
  username: string;
  role: string;
  enabled: boolean;
  /** Turned off, and without a password until an administrator sets one. */
  deleted?: boolean;
  quota_bytes?: number | null;
  usage_bytes: number;
  must_change_password: boolean;
}

export interface AuditEvent {
  lsn: number;
  event_id: string;
  actor_account_id?: string | null;
  target_account_id?: string | null;
  target_token_id?: string | null;
  action: string;
  result: string;
  created_at_unix_ms: number;
  correlation_id: string;
  detail: string;
}

export interface AuditPage {
  events: AuditEvent[];
  next_after?: number;
}

export interface BackupJob {
  job_id: string;
  name: string;
  status: string;
  cutoff_lsn?: number | null;
  files: number;
  bytes: number;
  bundle?: string | null;
  error?: string | null;
}

export interface DiagnosticSnapshot {
  status: string;
  node_id: string;
  role: string;
  journal_first_lsn: number;
  journal_last_lsn?: number | null;
  next_lsn: number;
  sqlite_cursor?: number | null;
  checkpoint_lsn?: number | null;
  journal_segments: number;
  journal_bytes: number;
  recovery_state: string;
  journal_truncated: boolean;
  recovery_records_applied: number;
  index_integrity: string;
  live_objects: number;
  logical_bytes: number;
  accounts: number;
  enabled_accounts: number;
  allocated_quota_bytes: number;
  logical_usage_bytes: number;
  physical_capacity_bytes: number;
  physical_used_bytes: number;
  physical_available_bytes: number;
  loose_blobs_checked: number;
  packed_blobs_checked: number;
  corrupt_payloads: number;
  missing_payloads: number;
  stray_payloads: number;
  /** Closed journal segments the last scrub could not read to their end. */
  damaged_journal_segments: number;
  /** When the scrub behind these counts finished; null if none has yet. */
  last_scrub_unix_ms: number | null;
  active_sessions: number;
  staging_entries: number;
  encrypted: boolean;
  durability: string;
  /** The data directory's filesystem, e.g. `ntfs`, `ext4`, `apfs`, `nfs`, `exfat`, or `unknown`. */
  filesystem_type: string;
  /** `local`, `network`, `fat`, or `unknown`. */
  filesystem_class: string;
  /** Limitations of that filesystem; empty when there are none. */
  filesystem_warnings: string[];
  lock_status: string;
  backup_root_same_filesystem: boolean;
  replication_lag_lsn?: number | null;
  resync_required: boolean;
}

export interface DropToken {
  id: string;
  label: string;
  prefix: string;
  created_at_unix_ms: number;
  expires_at_unix_ms: number;
  max_bytes?: number | null;
  bytes_uploaded: number;
}

export interface ReplicatedRecord {
  lsn: number;
  kind: number;
  payload_base64: string;
}

export interface ReplicationResponse {
  requested_lsn: number;
  first_lsn?: number | null;
  ending_lsn?: number | null;
  continuation_lsn: number;
  history_floor_lsn: number;
  resync_required: boolean;
  records: ReplicatedRecord[];
  has_more: boolean;
}

export interface ClientConfig {
  endpoint: string;
  token?: string;
  /** Browser clients should use include to retain the HttpOnly session cookie. */
  credentials?: RequestCredentials;
  /** Useful for tests, Bun adapters, and applications with a custom fetch. */
  fetch?: typeof globalThis.fetch;
}

export interface ResumableUploadOptions {
  chunkSize?: number;
  concurrency?: number;
  signal?: AbortSignal;
  onProgress?: (uploadedBytes: number, totalBytes: number) => void;
  /**
   * Called with the id of the upload session before anything is sent. With it
   * the session outlives a failed upload, so that `sessionId` can go on with it
   * later; the daemon drops sessions nobody has touched for a day. Without it a
   * failed upload is given up.
   */
  onSession?: (sessionId: string) => void;
  /**
   * Go on with this session: only the chunks that are missing are sent. Name,
   * data and `chunkSize` have to be the same as before.
   */
  sessionId?: string;
}

/**
 * Error kinds after which re-sending the same write with the same idempotency
 * key is safe and expected to succeed: the node is catching its index up from
 * the journal (`index_behind`, `index_stale`), a staged chunk moved under
 * the upload (`upload_raced`), or it has too much to do (`busy`).
 */
export const RETRYABLE_WRITE_KINDS: ReadonlySet<string> = new Set([
  "index_behind",
  "index_stale",
  "upload_raced",
  "busy",
]);

/** Re-sends of a buffered write after a retryable failure before it is thrown. */
export const WRITE_RETRIES = 3;

/**
 * Stable daemon error with machine-readable kind and optional retry delay.
 *
 * `committed` is true for `index_behind`: the write reached the journal and is
 * durable, but the node has not made it visible yet. Re-send it with the same
 * idempotency key to receive its result; never treat it as lost.
 * `durableThroughLsn` names the journal position it is durable at.
 */
export class LocalGarageError extends Error {
  readonly status: number;
  readonly kind: string;
  readonly retryAfter?: number;
  readonly durableThroughLsn?: number;

  constructor(
    message: string,
    status: number,
    kind = "http_error",
    retryAfter?: number,
    durableThroughLsn?: number,
  ) {
    super(message);
    this.name = "LocalGarageError";
    this.status = status;
    this.kind = kind;
    this.retryAfter = retryAfter;
    this.durableThroughLsn = durableThroughLsn;
  }

  /** Whether the failed write is nevertheless durable. */
  get committed(): boolean {
    return this.kind === "index_behind";
  }
}

/** A fresh random idempotency key: 128 bits, hex. Works outside secure contexts. */
function newIdempotencyKey(): string {
  const bytes = globalThis.crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

/** Milliseconds before re-send `attempt` (from 0): Retry-After, else 200 ms doubling, capped. */
function writeRetryDelay(error: LocalGarageError, attempt: number): number {
  if (error.retryAfter !== undefined) return Math.min(error.retryAfter, 30) * 1000;
  return Math.min(200 * 2 ** attempt, 2000);
}

function sleepAbortable(ms: number, signal?: AbortSignal): Promise<void> {
  if (!signal) {
    return new Promise((resolve) => setTimeout(resolve, ms));
  }
  if (signal.aborted) {
    return Promise.reject(new DOMException("Upload cancelled", "AbortError"));
  }
  return new Promise((resolve, reject) => {
    const onAbort = () => {
      clearTimeout(timer);
      reject(new DOMException("Upload cancelled", "AbortError"));
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

type JsonRecord = Record<string, unknown>;

export interface ObjectVersionInfo {
  version: number;
  size: number;
  content_hash: string;
  created_at_unix_ms: number;
  current: boolean;
  /** When the next version replaced this one; null for the current one. */
  superseded_at_unix_ms: number | null;
  /** When it is removed, unless the account's quota needs the room before. */
  expires_at_unix_ms: number | null;
}

export interface VersionsPage {
  name: string;
  versions: ObjectVersionInfo[];
  /** Pass as `before` for the next page; null on the last one. */
  next_before: number | null;
}

export class LocalGarageClient {
  private readonly endpoint: string;
  private token?: string;
  private csrfToken?: string;
  private sessionCookie?: string;
  private readonly credentials: RequestCredentials;
  private readonly requestFetch: typeof globalThis.fetch;

  constructor(config: ClientConfig) {
    let endpoint = config.endpoint.trim();
    let token = config.token;

    if (endpoint.startsWith("lg://")) {
      const [main, queryText = ""] = endpoint.slice(5).split("?", 2);
      const host = main.slice(main.lastIndexOf("@") + 1);
      const query = new URLSearchParams(queryText);
      if (query.has("fp")) {
        throw new Error(
          "the Fetch transport cannot enforce lg:// certificate fingerprints; use a trusted HTTPS endpoint or the pinned Rust SDK",
        );
      }
      const isTls = query.has("tls");
      if (!token) token = query.get("token") ?? undefined;
      endpoint = `${isTls ? "https" : "http"}://${host}`;
    }

    // Not a regex: `/\/+$/` takes quadratic time on a long run of slashes.
    let end = endpoint.length;
    while (endpoint[end - 1] === "/") end--;
    this.endpoint = endpoint.slice(0, end);
    this.token = token;
    this.credentials = config.credentials ?? "include";
    this.requestFetch = config.fetch ?? globalThis.fetch.bind(globalThis);
  }

  /** Replace or clear the bearer token without recreating the transport. */
  setToken(token?: string): void {
    this.token = token;
  }

  getEndpoint(): string {
    return this.endpoint;
  }

  private headers(custom?: HeadersInit, mutating = false): Headers {
    const headers = new Headers(custom);
    if (!headers.has("Accept")) headers.set("Accept", "application/json");
    if (this.token && !headers.has("Authorization")) {
      headers.set("Authorization", `Bearer ${this.token}`);
    }
    if (this.sessionCookie && !headers.has("Cookie")) {
      headers.set("Cookie", this.sessionCookie);
    }
    if (mutating && this.csrfToken && !headers.has("X-CSRF-Token")) {
      headers.set("X-CSRF-Token", this.csrfToken);
    }
    return headers;
  }

  private objectPath(name: string): string {
    const clean = name.replace(/^\/+/, "");
    if (!clean || clean.includes("\\")) {
      throw new Error("object names must be non-empty and use '/' separators");
    }
    const parts = clean.split("/");
    // `fetch` resolves these before sending, and the request would reach
    // something else: deleting "../trash" would empty the Trash.
    if (parts.some((part) => part === "." || part === "..")) {
      throw new Error("object names may not contain '.' or '..' path segments");
    }
    return parts.map((part) => encodeURIComponent(part)).join("/");
  }

  private component(value: string): string {
    return encodeURIComponent(value);
  }

  private async request(path: string, init: RequestInit = {}, mutating = false): Promise<Response> {
    const response = await this.requestFetch(`${this.endpoint}${path}`, {
      ...init,
      headers: this.headers(init.headers, mutating),
      credentials: init.credentials ?? this.credentials,
    });
    if (response.ok) return response;

    const retryRaw = response.headers.get("Retry-After");
    const retryAfter = retryRaw && /^\d+$/.test(retryRaw) ? Number(retryRaw) : undefined;
    let message = `${response.status} ${response.statusText}`;
    let kind = "http_error";
    let durableThroughLsn: number | undefined;
    const text = await response.text();
    if (text) {
      try {
        const payload = JSON.parse(text) as JsonRecord;
        if (payload && typeof payload === "object") {
          if (typeof payload.error === "string") message = payload.error;
          if (typeof payload.kind === "string") kind = payload.kind;
          if (typeof payload.durable_through_lsn === "number") {
            durableThroughLsn = payload.durable_through_lsn;
          }
        } else {
          message = text;
        }
      } catch {
        message = text;
      }
    }
    throw new LocalGarageError(message, response.status, kind, retryAfter, durableThroughLsn);
  }

  private async json<T>(path: string, init: RequestInit = {}, mutating = false): Promise<T> {
    const response = await this.request(path, init, mutating);
    if (response.status === 204) return undefined as T;
    return (await response.json()) as T;
  }

  async health(): Promise<NodeHealth> {
    return this.json<NodeHealth>("/v1/health");
  }

  /** Fetch Prometheus exposition text. Needs an administrator token. */
  async metrics(): Promise<string> {
    return (await this.request("/v1/metrics")).text();
  }

  async login(username: string, password: string): Promise<LoginResponse> {
    const response = await this.request("/v1/auth/login", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ username, password }),
    });
    const cookie = response.headers.get("Set-Cookie");
    if (cookie) this.sessionCookie = cookie.split(";", 1)[0];
    const value = (await response.json()) as LoginResponse;
    this.csrfToken = value.csrf_token ?? undefined;
    return value;
  }

  async logout(): Promise<void> {
    await this.json<void>("/v1/auth/logout", { method: "POST" }, true);
    this.sessionCookie = undefined;
    this.csrfToken = undefined;
  }

  async currentUser(): Promise<LoginResponse> {
    const value = await this.json<LoginResponse>("/v1/auth/me");
    if (value.csrf_token) this.csrfToken = value.csrf_token;
    return value;
  }

  async resetPassword(password: string): Promise<LoginResponse> {
    const value = await this.json<LoginResponse>(
      "/v1/auth/password",
      { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ password }) },
      true,
    );
    if (value.csrf_token) this.csrfToken = value.csrf_token;
    return value;
  }

  /**
   * Upload bytes; success means the journal commit is durable.
   *
   * Every upload carries an idempotency key; one is generated when the caller
   * gives none. A write the node reports as committed but not yet visible, or
   * refused while its index catches up, is re-sent with the same key up to
   * `WRITE_RETRIES` times, so it is applied once and its original result is
   * returned (`deduplicated` set). When retries run out the error is thrown;
   * check `committed` before treating the write as lost.
   */
  async put(
    name: string,
    data: Uint8Array | ArrayBuffer | Blob | string,
    idempotencyKey?: string,
    signal?: AbortSignal,
  ): Promise<ObjectMeta> {
    const headers: Record<string, string> = {
      "Content-Type": "application/octet-stream",
      "x-lg-idempotency-key": idempotencyKey ?? newIdempotencyKey(),
    };
    for (let attempt = 0; ; attempt++) {
      try {
        return await this.json<ObjectMeta>(
          `/v1/objects/${this.objectPath(name)}`,
          { method: "PUT", headers, body: data as unknown as BodyInit, signal },
          true,
        );
      } catch (error) {
        if (
          !(error instanceof LocalGarageError) ||
          !RETRYABLE_WRITE_KINDS.has(error.kind) ||
          attempt >= WRITE_RETRIES
        ) {
          throw error;
        }
        await sleepAbortable(writeRetryDelay(error, attempt), signal);
      }
    }
  }

  async getResponse(
    name: string,
    range?: { start: number; end?: number; signal?: AbortSignal },
  ): Promise<Response> {
    const headers: Record<string, string> = {};
    if (range) {
      if (range.start < 0 || range.end !== undefined && range.end < range.start) {
        throw new Error("invalid byte range");
      }
      headers.Range = `bytes=${range.start}-${range.end ?? ""}`;
    }
    return this.request(`/v1/objects/${this.objectPath(name)}`, {
      headers,
      signal: range?.signal,
    });
  }

  /**
   * Stream an object body while enforcing its declared `Content-Length`.
   * If the stream ends short, the returned `ReadableStream` errors with a
   * `LocalGarageError("...", status, "truncated_download")` rather than
   * closing cleanly.
   */
  async getStream(
    name: string,
    options?: { start?: number; end?: number; signal?: AbortSignal },
  ): Promise<ReadableStream<Uint8Array>> {
    const range =
      options?.start !== undefined
        ? { start: options.start, end: options.end, signal: options.signal }
        : undefined;
    const response = range
      ? await this.getResponse(name, range)
      : await this.request(`/v1/objects/${this.objectPath(name)}`, { signal: options?.signal });
    if (range && response.status !== 206) {
      throw new LocalGarageError(
        `range request returned HTTP ${response.status}`,
        response.status,
        "range_not_partial",
      );
    }
    const expectedRaw = response.headers.get("Content-Length");
    const expected = expectedRaw !== null ? Number(expectedRaw) : null;
    if (!response.body) {
      if (expected !== null && expected > 0) {
        throw new LocalGarageError(
          `truncated download: expected ${expected} bytes, got 0`,
          response.status,
          "truncated_download",
        );
      }
      return new ReadableStream<Uint8Array>({
        start(controller) {
          controller.close();
        },
      });
    }
    const reader = response.body.getReader();
    const status = response.status;
    let received = 0;
    return new ReadableStream<Uint8Array>({
      async pull(controller) {
        const { done, value } = await reader.read();
        if (done) {
          if (expected !== null && received !== expected) {
            controller.error(
              new LocalGarageError(
                `truncated download: expected ${expected} bytes, got ${received}`,
                status,
                "truncated_download",
              ),
            );
            return;
          }
          controller.close();
          return;
        }
        received += value.byteLength;
        controller.enqueue(value);
      },
      cancel(reason) {
        return reader.cancel(reason);
      },
    });
  }

  async get(name: string): Promise<Uint8Array> {
    const response = await this.getResponse(name);
    const bytes = new Uint8Array(await response.arrayBuffer());
    const expected = response.headers.get("Content-Length");
    if (expected !== null && bytes.byteLength !== Number(expected)) {
      throw new LocalGarageError(
        `truncated download: expected ${expected} bytes, got ${bytes.byteLength}`,
        response.status,
        "truncated_download",
      );
    }
    return bytes;
  }

  /** The current version of an object and the ones it replaced, newest first. */
  async listVersions(name: string, options: { before?: number; limit?: number } = {}): Promise<VersionsPage> {
    const query = new URLSearchParams({ name });
    if (options.before !== undefined) query.set("before", String(options.before));
    if (options.limit !== undefined) query.set("limit", String(options.limit));
    return this.json<VersionsPage>(`/v1/versions?${query}`);
  }

  /** Download one version of an object. */
  async getVersion(name: string, version: number): Promise<Uint8Array> {
    const response = await this.request(`/v1/objects/${this.objectPath(name)}?version=${version}`);
    const bytes = new Uint8Array(await response.arrayBuffer());
    const expected = response.headers.get("Content-Length");
    if (expected !== null && bytes.byteLength !== Number(expected)) {
      throw new LocalGarageError("truncated download", response.status, "truncated_download");
    }
    return bytes;
  }

  /**
   * Make an older version current again. It becomes a new version, so the one
   * it replaces can be brought back the same way.
   */
  async restoreVersion(name: string, version: number): Promise<ObjectMeta> {
    return this.json<ObjectMeta>("/v1/versions/restore", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ name, version }) }, true);
  }

  /** Remove one older version for good, or all of them. The current one stays. */
  async purgeVersions(name: string, version?: number): Promise<void> {
    await this.request("/v1/versions/purge", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ name, version }) }, true);
  }

  async getRange(name: string, start: number, end?: number): Promise<Uint8Array> {
    const response = await this.getResponse(name, { start, end });
    if (response.status !== 206) {
      throw new LocalGarageError(
        `range request returned HTTP ${response.status}`,
        response.status,
        "range_not_partial",
      );
    }
    const bytes = new Uint8Array(await response.arrayBuffer());
    const expected = response.headers.get("Content-Length");
    if (expected !== null && bytes.byteLength !== Number(expected)) {
      throw new LocalGarageError("truncated range response", response.status, "truncated_download");
    }
    return bytes;
  }

  async head(name: string): Promise<ObjectMeta | null> {
    try {
      const response = await this.request(`/v1/objects/${this.objectPath(name)}`, { method: "HEAD" });
      return {
        name: name.replace(/^\/+/, ""),
        object_id: response.headers.get("x-lg-object-id") ?? "",
        version: Number(response.headers.get("x-lg-version") ?? 0),
        size: Number(response.headers.get("content-length") ?? 0),
        content_hash: (response.headers.get("etag") ?? "").replace(/^"|"$/g, ""),
        lsn: Number(response.headers.get("x-lg-lsn") ?? 0),
        deduplicated: false,
        mime_type: response.headers.get("content-type") ?? "application/octet-stream",
        kind: response.headers.get("x-lg-media-kind") ?? undefined,
      };
    } catch (error) {
      if (error instanceof LocalGarageError && error.status === 404) return null;
      throw error;
    }
  }

  async delete(name: string): Promise<boolean> {
    try {
      await this.request(`/v1/objects/${this.objectPath(name)}`, { method: "DELETE" }, true);
      return true;
    } catch (error) {
      if (error instanceof LocalGarageError && error.status === 404) return false;
      throw error;
    }
  }

  async list(options?: ListOptions): Promise<string[]> {
    const response = await this.listObjects(options ?? {});
    return response.names;
  }

  async listObjects(query: LibraryQuery = {}): Promise<ListResponse> {
    const params = new URLSearchParams();
    for (const [key, value] of Object.entries(query)) {
      if (value !== undefined && value !== "") params.set(key, String(value));
    }
    const suffix = params.toString() ? `?${params.toString()}` : "";
    return this.json<ListResponse>(`/v1/objects${suffix}`);
  }

  thumbnailUrl(name: string): string {
    return `${this.endpoint}/v1/thumbnails/${this.objectPath(name)}`;
  }

  async thumbnail(name: string): Promise<Uint8Array> {
    return new Uint8Array(await (await this.request(`/v1/thumbnails/${this.objectPath(name)}`)).arrayBuffer());
  }

  async createUploadSession(name: string, signal?: AbortSignal): Promise<string> {
    const value = await this.json<{ session_id: string }>(
      "/v1/uploads/sessions",
      { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ name }), signal },
      true,
    );
    return value.session_id;
  }

  async getUploadSession(sessionId: string): Promise<SessionStatus> {
    return this.json<SessionStatus>(`/v1/uploads/sessions/${this.component(sessionId)}`);
  }

  async stageChunk(
    sessionId: string,
    seq: number,
    data: Uint8Array | ArrayBuffer | Blob,
    signal?: AbortSignal,
  ): Promise<StageChunkResponse> {
    const size = data instanceof Blob ? data.size : data instanceof ArrayBuffer ? data.byteLength : data.byteLength;
    if (size > SESSION_CHUNK_MAX) throw new Error(`session chunks must be <= ${SESSION_CHUNK_MAX} bytes`);
    for (let attempt = 0; ; attempt++) {
      try {
        return await this.json<StageChunkResponse>(
          `/v1/uploads/sessions/${this.component(sessionId)}/chunks/${seq}`,
          {
            method: "PUT",
            headers: { "Content-Type": "application/octet-stream" },
            body: data as unknown as BodyInit,
            signal,
          },
          true,
        );
      } catch (error) {
        // Staging a chunk again replaces it, so it can be repeated without an
        // answer too. `fetch` throws a TypeError when there is no connection.
        const again = error instanceof LocalGarageError
          ? RETRYABLE_WRITE_KINDS.has(error.kind)
          : error instanceof TypeError;
        if (!again || attempt >= WRITE_RETRIES) throw error;
        const delay = error instanceof LocalGarageError
          ? writeRetryDelay(error, attempt)
          : 1000 * 2 ** attempt;
        await sleepAbortable(delay, signal);
      }
    }
  }

  /**
   * Upload through a resumable session in bounded chunks, then commit the
   * object atomically. A chunk that does not get through is sent again a few
   * times; see `onSession` and `sessionId` for going on after that.
   *
   * A Blob is sliced per request, so only the active in-flight chunks are read
   * into memory at a time. Empty input is sent as a plain PUT, because the
   * daemon refuses to commit a session that staged no chunks.
   */
  async uploadResumable(
    name: string,
    data: Uint8Array | ArrayBuffer | Blob,
    options: ResumableUploadOptions = {},
  ): Promise<ObjectMeta> {
    const chunkSize = options.chunkSize ?? SESSION_CHUNK_MAX;
    if (!Number.isInteger(chunkSize) || chunkSize < 1 || chunkSize > SESSION_CHUNK_MAX) {
      throw new Error(`chunkSize must be between 1 and ${SESSION_CHUNK_MAX}`);
    }
    const concurrency = Math.max(1, Math.min(8, Math.floor(options.concurrency ?? 1)));
    const source: Blob | Uint8Array = data instanceof ArrayBuffer ? new Uint8Array(data) : data;
    const total = source instanceof Blob ? source.size : source.byteLength;
    if (options.signal?.aborted) throw new DOMException("Upload cancelled", "AbortError");
    if (total === 0) {
      const meta = await this.put(name, new Uint8Array(0), undefined, options.signal);
      options.onProgress?.(0, 0);
      return meta;
    }
    const totalChunks = Math.ceil(total / chunkSize);
    const lengthOf = (seq: number) => Math.min(chunkSize, total - seq * chunkSize);
    const arrived = new Set<number>();
    let uploadedBytes = 0;
    if (options.sessionId !== undefined) {
      const status = await this.getUploadSession(options.sessionId);
      const chunks = status.chunks ?? [];
      if (status.name !== name || chunks.some((chunk) => chunk.len !== lengthOf(chunk.seq))) {
        throw new Error("the upload session belongs to a different upload");
      }
      for (const chunk of chunks) {
        arrived.add(chunk.seq);
        uploadedBytes += chunk.len;
      }
      options.onProgress?.(uploadedBytes, total);
    }
    const sessionId = options.sessionId ?? await this.createUploadSession(name, options.signal);
    options.onSession?.(sessionId);
    const resumable = options.onSession !== undefined || options.sessionId !== undefined;
    let nextSeq = 0;
    try {
      const workerCount = Math.min(concurrency, totalChunks);
      const workers = Array.from({ length: workerCount }, async () => {
        while (true) {
          if (options.signal?.aborted) throw new DOMException("Upload cancelled", "AbortError");
          const seq = nextSeq++;
          if (seq >= totalChunks) return;
          if (arrived.has(seq)) continue;
          const offset = seq * chunkSize;
          const end = offset + lengthOf(seq);
          // Blob.slice is lazy and subarray is a view: neither copies the input.
          const chunk = source instanceof Blob ? source.slice(offset, end) : source.subarray(offset, end);
          await this.stageChunk(sessionId, seq, chunk, options.signal);
          uploadedBytes += end - offset;
          options.onProgress?.(uploadedBytes, total);
        }
      });
      await Promise.all(workers);
      // Await here so a failed commit still aborts the session below.
      return await this.commitUploadSession(sessionId, options.signal);
    } catch (error) {
      nextSeq = totalChunks; // the other workers stop
      if (!resumable) {
        try { await this.abortUploadSession(sessionId); } catch { /* preserve upload error */ }
      }
      throw error;
    }
  }

  async commitUploadSession(sessionId: string, signal?: AbortSignal): Promise<ObjectMeta> {
    return this.json<ObjectMeta>(
      `/v1/uploads/sessions/${this.component(sessionId)}/commit`,
      { method: "POST", signal },
      true,
    );
  }

  async abortUploadSession(sessionId: string): Promise<boolean> {
    try {
      const response = await this.request(`/v1/uploads/sessions/${this.component(sessionId)}`, { method: "DELETE" }, true);
      return response.status === 204;
    } catch (error) {
      if (error instanceof LocalGarageError && error.status === 404) return false;
      throw error;
    }
  }

  async users(): Promise<AdminUser[]> {
    return this.json<AdminUser[]>("/v1/admin/users");
  }

  async createUser(request: {
    username: string;
    password?: string;
    role?: string;
    quota_bytes?: number | null;
  }): Promise<JsonRecord> {
    return this.json<JsonRecord>(
      "/v1/admin/users",
      { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(request) },
      true,
    );
  }

  async setUser(username: string, request: { enabled?: boolean; quota_bytes?: number | null; clear_quota?: boolean }): Promise<AdminUser> {
    return this.json<AdminUser>(
      `/v1/admin/users/${this.component(username)}`,
      { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(request) },
      true,
    );
  }

  async deleteUser(username: string): Promise<JsonRecord> {
    return this.json<JsonRecord>(`/v1/admin/users/${this.component(username)}`, { method: "DELETE" }, true);
  }

  async resetUserPassword(username: string, password: string): Promise<JsonRecord> {
    return this.json<JsonRecord>(
      `/v1/admin/users/${this.component(username)}/password`,
      { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ password }) },
      true,
    );
  }

  async revokeUserTokens(username: string): Promise<{ username: string; revoked: number }> {
    return this.json<{ username: string; revoked: number }>(
      `/v1/admin/users/${this.component(username)}/tokens/revoke`,
      { method: "POST" },
      true,
    );
  }

  async audit(after?: number, limit = 100): Promise<AuditPage> {
    if (!Number.isInteger(limit) || limit < 1 || limit > 200) throw new Error("audit limit must be 1..200");
    const params = new URLSearchParams({ limit: String(limit) });
    if (after !== undefined) params.set("after", String(after));
    return this.json<AuditPage>(`/v1/admin/audit?${params}`);
  }

  async diagnostics(fresh = false): Promise<DiagnosticSnapshot> {
    return this.json<DiagnosticSnapshot>(`/v1/system/diagnostics${fresh ? "?fresh=1" : ""}`);
  }

  async startBackup(name: string): Promise<{ job_id: string; status: string }> {
    return this.json<{ job_id: string; status: string }>(
      "/v1/system/backups",
      { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ name }) },
      true,
    );
  }

  async backupStatus(jobId: string): Promise<BackupJob> {
    return this.json<BackupJob>(`/v1/system/backups/${this.component(jobId)}`);
  }

  async compact(request: { older_than_ms?: number; retention_floor_lsn?: number } = {}): Promise<JsonRecord> {
    return this.json<JsonRecord>("/v1/system/compact", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(request) }, true);
  }

  async pack(maxBlobSize?: number): Promise<JsonRecord> {
    return this.json<JsonRecord>("/v1/system/pack", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ max_blob_size: maxBlobSize }) }, true);
  }

  async scrub(): Promise<JsonRecord> {
    return this.json<JsonRecord>("/v1/system/scrub", { method: "POST" }, true);
  }

  /**
   * Preview garbage collection, or collect with `apply`. A preview (`dry_run`
   * in the result) reports what a collection would remove and changes nothing.
   */
  async gc({ apply = false }: { apply?: boolean } = {}): Promise<JsonRecord> {
    return this.json<JsonRecord>("/v1/system/gc", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ apply }) }, true);
  }

  async promote(): Promise<JsonRecord> {
    return this.json<JsonRecord>("/v1/system/promote", { method: "POST" }, true);
  }

  async createDropToken(request: { label: string; prefix?: string; expires_in_secs?: number; max_bytes?: number | null }): Promise<DropToken> {
    return this.json<DropToken>("/v1/drop-tokens", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(request) }, true);
  }

  async listDropTokens(): Promise<DropToken[]> {
    return this.json<DropToken[]>("/v1/drop-tokens");
  }

  async replicationRecords(fromLsn: number, limit = 100): Promise<ReplicationResponse> {
    if (limit < 1 || limit > 500) throw new Error("replication limit must be 1..500");
    const params = new URLSearchParams({ from_lsn: String(fromLsn), limit: String(limit) });
    return this.json<ReplicationResponse>(`/v1/replication/records?${params}`);
  }

  /**
   * Push one replication record to a node started with
   * `--accept-sync-replication`, using a push credential
   * (`lg token mint --replication-push`). Every other node refuses it.
   */
  async syncCommit(lsn: number, kind: number, payload: Uint8Array): Promise<void> {
    await this.json<void>(
      "/v1/replication/sync-commit",
      { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ lsn, kind, payload: Array.from(payload) }) },
      true,
    );
  }

  async getBlob(hash: string): Promise<Uint8Array> {
    return new Uint8Array(await (await this.request(`/v1/blobs/${this.component(hash)}`)).arrayBuffer());
  }

  /** Push a chunk using a push credential; the daemon verifies it against its hash. */
  async putBlob(hash: string, data: Uint8Array | ArrayBuffer | Blob): Promise<void> {
    await this.request(`/v1/blobs/${this.component(hash)}`, { method: "PUT", body: data as unknown as BodyInit }, true);
  }
}
