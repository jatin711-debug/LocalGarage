export type SessionUser = {
  account_id: string;
  username: string;
  role: string;
  scopes: string[];
  csrf_token?: string;
  must_change_password?: boolean;
  quota_bytes?: number | null;
  usage_bytes?: number;
  node_capacity_bytes?: number;
  node_used_bytes?: number;
  node_available_bytes?: number;
  node_logical_usage_bytes?: number;
};

export type LibraryObject = {
  name: string;
  size: number;
  version: number;
  created_at_unix_ms: number;
  kind: string;
  mime_type?: string;
  /** When a photo was taken, by the camera's own clock: YYYY-MM-DDTHH:MM:SS, no time zone. */
  captured_at?: string;
  width?: number;
  height?: number;
  duration_ms?: number;
  score?: number;
  tags?: string[];
};

export type SearchMode = "hybrid" | "semantic" | "lexical";

export type SearchStatus = {
  enabled: boolean;
  active: boolean;
  encrypted_blocked: boolean;
  model: string | null;
  dim: number | null;
  indexed_count: number;
  total_count: number;
  pending_count: number;
  indexing: boolean;
  available_tags: string[];
  smart_tags: string[];
  last_error?: string;
};

export type AdminUser = {
  id: string;
  username: string;
  role: string;
  enabled: boolean;
  deleted: boolean;
  quota_bytes: number | null;
  usage_bytes: number;
  must_change_password: boolean;
};

export type LibraryKind =
  | "all"
  | "photo"
  | "video"
  | "document"
  | "audio"
  | "archive"
  | "code"
  | "other";

export type LibraryResponse = {
  objects?: LibraryObject[];
  names?: string[];
  next_after?: string | null;
  facets?: Record<string, number>;
  search_mode?: SearchMode;
  /** Some photo dates are still being read, so ask again shortly. */
  dates_pending?: boolean;
};

export type TrashObject = LibraryObject & {
  deleted_at_unix_ms: number;
  expires_at_unix_ms: number;
};

export type TrashResponse = {
  objects?: TrashObject[];
  next_after?: string | null;
};
