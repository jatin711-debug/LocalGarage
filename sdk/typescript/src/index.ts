export interface ObjectMeta {
  name: string;
  object_id: string;
  version: number;
  size: number;
  content_hash: string;
  lsn: number;
  deduplicated: boolean;
  kind?: string;
  mime_type?: string;
}

export type MediaKind = "photo" | "video" | "audio" | "document" | "archive" | "code" | "other";

export interface ListedObject extends ObjectMeta {
  created_at_unix_ms: number;
  kind: MediaKind | string;
  mime_type: string;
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
  role: "admin" | "member";
  csrf_token: string;
  expires_at_unix_ms: number;
}

export interface NodeHealth {
  status: string;
  node_id: string;
  uptime_seconds: number;
  next_lsn: number;
  uploads_in_flight: number;
  durability: string;
}

export interface ListOptions {
  prefix?: string;
  after?: string;
  limit?: number;
}

export interface ClientConfig {
  endpoint: string;
  token?: string;
}

export class LocalGarageClient {
  private endpoint: string;
  private token?: string;

  constructor(config: ClientConfig) {
    let ep = config.endpoint.trim();
    let tok = config.token;

    if (ep.startsWith("lg://")) {
      const rest = ep.slice(5);
      const [mainPart, queryPart] = rest.split("?", 2);
      const hostPort = mainPart.includes("@") ? mainPart.split("@")[1] : mainPart;
      let isTls = false;

      if (queryPart) {
        for (const pair of queryPart.split("&")) {
          const [k, v] = pair.split("=", 2);
          if (k === "token" && !tok) {
            tok = v;
          }
          if (k === "fp" || k === "tls") {
            isTls = true;
          }
        }
      }

      const proto = isTls ? "https" : "http";
      ep = `${proto}://${hostPort}`;
    }

    this.endpoint = ep.replace(/\/+$/, "");
    this.token = tok;
  }

  private headers(custom?: Record<string, string>): HeadersInit {
    const h: Record<string, string> = {};
    if (this.token) {
      h["Authorization"] = `Bearer ${this.token}`;
    }
    if (custom) {
      Object.assign(h, custom);
    }
    return h;
  }

  private objectPath(name: string): string {
    return name.replace(/^\/+/, "").split("/").map(encodeURIComponent).join("/");
  }

  /**
   * Check node health and uptime.
   */
  async health(): Promise<NodeHealth> {
    const res = await fetch(`${this.endpoint}/v1/health`, {
      headers: this.headers(),
    });
    if (!res.ok) {
      throw new Error(`Health check failed with status ${res.status}`);
    }
    return res.json();
  }

  /**
   * Fetch Prometheus metrics.
   */
  async metrics(): Promise<string> {
    const res = await fetch(`${this.endpoint}/v1/metrics`, {
      headers: this.headers(),
    });
    if (!res.ok) {
      throw new Error(`Failed to fetch metrics: ${res.status}`);
    }
    return res.text();
  }

  /**
   * Upload an object.
   */
  async put(
    name: string,
    data: Uint8Array | ArrayBuffer | Blob | string,
    idempotencyKey?: string
  ): Promise<ObjectMeta> {
    const cleanName = this.objectPath(name);
    const customHeaders: Record<string, string> = {};
    if (idempotencyKey) {
      customHeaders["x-lg-idempotency-key"] = idempotencyKey;
    }

    const res = await fetch(`${this.endpoint}/v1/objects/${cleanName}`, {
      method: "PUT",
      headers: this.headers(customHeaders),
      body: data as unknown as BodyInit,
    });

    if (!res.ok) {
      const errText = await res.text();
      throw new Error(`PUT '${name}' failed (${res.status}): ${errText}`);
    }

    return res.json();
  }

  /**
   * Download full object payload as Uint8Array.
   */
  async get(name: string): Promise<Uint8Array> {
    const cleanName = this.objectPath(name);
    const res = await fetch(`${this.endpoint}/v1/objects/${cleanName}`, {
      method: "GET",
      headers: this.headers(),
    });

    if (!res.ok) {
      throw new Error(`GET '${name}' failed with status ${res.status}`);
    }

    const arrayBuffer = await res.arrayBuffer();
    const bytes = new Uint8Array(arrayBuffer);
    const expectedLength = res.headers.get("content-length");
    if (expectedLength && bytes.length !== parseInt(expectedLength, 10)) {
      throw new Error(
        `Truncated download: expected ${expectedLength} bytes, got ${bytes.length}`
      );
    }

    return bytes;
  }

  /**
   * Download partial byte subrange [start, end].
   */
  async getRange(
    name: string,
    start: number,
    end?: number
  ): Promise<Uint8Array> {
    const cleanName = this.objectPath(name);
    const rangeHeader = end !== undefined ? `bytes=${start}-${end}` : `bytes=${start}-`;

    const res = await fetch(`${this.endpoint}/v1/objects/${cleanName}`, {
      method: "GET",
      headers: this.headers({ Range: rangeHeader }),
    });

    if (!res.ok && res.status !== 206) {
      throw new Error(`Range GET '${name}' failed with status ${res.status}`);
    }

    const buffer = await res.arrayBuffer();
    return new Uint8Array(buffer);
  }

  /**
   * Delete / tombstone an object.
   */
  async delete(name: string): Promise<boolean> {
    const cleanName = this.objectPath(name);
    const res = await fetch(`${this.endpoint}/v1/objects/${cleanName}`, {
      method: "DELETE",
      headers: this.headers(),
    });

    if (res.status === 204) return true;
    if (res.status === 404) return false;
    throw new Error(`DELETE '${name}' failed with status ${res.status}`);
  }

  /**
   * List live objects with optional prefix filtering.
   */
  async list(options?: ListOptions): Promise<string[]> {
    const params = new URLSearchParams();
    if (options?.prefix) params.set("prefix", options.prefix);
    if (options?.after) params.set("after", options.after);
    if (options?.limit !== undefined) params.set("limit", options.limit.toString());

    const query = params.toString() ? `?${params.toString()}` : "";
    const res = await fetch(`${this.endpoint}/v1/objects${query}`, {
      method: "GET",
      headers: this.headers(),
    });

    const data = await res.json();
    if (data && Array.isArray(data.names)) {
      return data.names;
    }
    return Array.isArray(data) ? data : [];
  }

  /** Query the owner-scoped media library without loading the full catalog. */
  async listObjects(query: LibraryQuery = {}): Promise<ListResponse> {
    const params = new URLSearchParams();
    for (const [key, value] of Object.entries(query)) {
      if (value !== undefined && value !== "") params.set(key, String(value));
    }
    const suffix = params.toString() ? `?${params}` : "";
    const res = await fetch(`${this.endpoint}/v1/objects${suffix}`, {
      headers: this.headers(),
    });
    if (!res.ok) throw new Error(`Library query failed with status ${res.status}`);
    return res.json();
  }

  /** Return the authenticated user's browser-compatible login session data. */
  async login(username: string, password: string): Promise<LoginResponse> {
    const res = await fetch(`${this.endpoint}/v1/auth/login`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ username, password }),
      credentials: "include",
    });
    if (!res.ok) throw new Error(`Login failed with status ${res.status}`);
    return res.json();
  }

  thumbnailUrl(name: string): string {
    return `${this.endpoint}/v1/thumbnails/${this.objectPath(name)}`;
  }

  // Resumable Multipart Upload Sessions

  /**
   * Create a new upload session for large objects.
   */
  async createUploadSession(name: string): Promise<string> {
    const res = await fetch(`${this.endpoint}/v1/uploads/sessions`, {
      method: "POST",
      headers: this.headers({ "Content-Type": "application/json" }),
      body: JSON.stringify({ name }),
    });

    if (!res.ok) {
      throw new Error(`Create upload session failed: ${res.status}`);
    }

    const data = await res.json();
    return data.session_id;
  }

  /**
   * Stage an ordered chunk sequence.
   */
  async stageChunk(
    sessionId: string,
    seq: number,
    data: Uint8Array | ArrayBuffer | Blob
  ): Promise<{ session_id: string; seq: number; hash: string; len: number }> {
    const res = await fetch(
      `${this.endpoint}/v1/uploads/sessions/${sessionId}/chunks/${seq}`,
      {
        method: "PUT",
        headers: this.headers({ "Content-Type": "application/octet-stream" }),
        body: data as unknown as BodyInit,
      }
    );

    if (!res.ok) {
      throw new Error(`Stage chunk ${seq} failed: ${res.status}`);
    }

    return res.json();
  }

  /**
   * Atomically commit the upload session into a durable object.
   */
  async commitUploadSession(sessionId: string): Promise<ObjectMeta> {
    const res = await fetch(
      `${this.endpoint}/v1/uploads/sessions/${sessionId}/commit`,
      {
        method: "POST",
        headers: this.headers(),
      }
    );

    if (!res.ok) {
      throw new Error(`Commit upload session failed: ${res.status}`);
    }

    return res.json();
  }

  /**
   * Abort upload session and discard uncommitted staging data.
   */
  async abortUploadSession(sessionId: string): Promise<boolean> {
    const res = await fetch(
      `${this.endpoint}/v1/uploads/sessions/${sessionId}`,
      {
        method: "DELETE",
        headers: this.headers(),
      }
    );

    return res.status === 204;
  }
}
