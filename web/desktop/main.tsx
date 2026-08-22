import { useEffect, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import type { ChangeEvent, DragEvent, FormEvent } from "react";
import { Badge, Button, Card, Dialog, Icon, Input } from "./components";
import type {
  AdminUser,
  LibraryKind,
  LibraryObject,
  LibraryResponse,
  SessionUser,
} from "../src/shared/types";
import "./styles.css";

const CHUNK_SIZE = 4 * 1024 * 1024;
let csrfToken = "";

type LoginResponse = SessionUser & { expires_at_unix_ms?: number };
type UploadItem = {
  id: string;
  name: string;
  progress: number;
  state: "uploading" | "done" | "error";
  error?: string;
};

type DiagnosticSnapshot = {
  status: string;
  next_lsn: number;
  sqlite_cursor?: number;
  journal_segments: number;
  journal_bytes: number;
  recovery_state: string;
  physical_capacity_bytes: number;
  physical_used_bytes: number;
  physical_available_bytes: number;
  corrupt_payloads: number;
  missing_payloads: number;
  stray_payloads: number;
  durability: string;
  role: string;
};

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const method = (init.method || "GET").toUpperCase();
  const headers = new Headers(init.headers);
  if (init.body && !headers.has("Content-Type"))
    headers.set("Content-Type", "application/json");
  if (method !== "GET" && method !== "HEAD" && csrfToken)
    headers.set("X-CSRF-Token", csrfToken);
  const response = await fetch(path, {
    credentials: "same-origin",
    ...init,
    headers,
  });
  if (!response.ok) {
    let message = `${response.status} ${response.statusText}`;
    try {
      const body = (await response.json()) as {
        error?: string;
        message?: string;
        code?: string;
      };
      message = body.error || body.message || body.code || message;
    } catch (_) {
      // Preserve the HTTP status when an error response is not JSON.
    }
    throw new Error(message);
  }
  return response.status === 204 ? (null as T) : ((await response.json()) as T);
}

function formatBytes(value: number): string {
  if (value < 1024) return `${value} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let current = value;
  let index = -1;
  while (current >= 1024 && index < units.length - 1) {
    current /= 1024;
    index += 1;
  }
  return `${current.toFixed(current >= 10 ? 0 : 1)} ${units[index]}`;
}

function formatDate(value: number): string {
  return new Intl.DateTimeFormat(undefined, {
    month: "short",
    day: "numeric",
    year: "numeric",
  }).format(value);
}

function formatDuration(value?: number): string {
  if (!value) return "";
  const seconds = Math.round(value / 1000);
  const minutes = Math.floor(seconds / 60);
  return `${minutes}:${String(seconds % 60).padStart(2, "0")}`;
}

function percent(used: number, total?: number | null): number {
  return total && total > 0 ? Math.min(100, (used / total) * 100) : 0;
}

function objectUrl(name: string): string {
  return `/v1/objects/${encodeURIComponent(name)}`;
}

function thumbnailUrl(name: string): string {
  return `/v1/thumbnails/${encodeURIComponent(name)}`;
}

function kindIcon(kind: string): string {
  return (
    (
      {
        photo: "◉",
        video: "▶",
        audio: "◌",
        document: "▤",
        archive: "▧",
        code: "⌘",
      } as Record<string, string>
    )[kind] || "◇"
  );
}

function ScreenLoader({ label }: { label: string }) {
  return (
    <div className="screen-loader" role="status" aria-live="polite">
      <div className="screen-loader-card">
        <div className="screen-loader-spinner" aria-hidden="true" />
        <strong>{label}</strong>
        <span>Preparing your library…</span>
      </div>
    </div>
  );
}

function StorageWidget({ user }: { user: SessionUser }) {
  const hasQuota = user.quota_bytes !== null && user.quota_bytes !== undefined;
  const hasDevice = user.node_capacity_bytes !== undefined;
  if (!hasQuota && !hasDevice) {
    return (
      <Card className="storage-widget">
        <div>
          <span>Storage</span>
          <strong>Unlimited</strong>
        </div>
        <small className="storage-meta">
          <span>{formatBytes(user.usage_bytes || 0)} used</span>
          <span>No quota limit</span>
        </small>
      </Card>
    );
  }
  const total = hasQuota ? user.quota_bytes! : user.node_capacity_bytes!;
  const used = hasQuota ? user.usage_bytes || 0 : user.node_used_bytes || 0;
  const free = hasQuota
    ? Math.max(total - used, 0)
    : user.node_available_bytes || 0;
  return (
    <Card className="storage-widget">
      <div>
        <span>{hasQuota ? "Your quota" : "Device storage"}</span>
        <strong>
          {formatBytes(total)} {hasQuota ? "allocated" : "total"}
        </strong>
      </div>
      <div className="progress">
        <span style={{ width: `${percent(used, total)}%` }} />
      </div>
      <small className="storage-meta">
        <span>{formatBytes(used)} used</span>
        <span>{formatBytes(free)} {hasQuota ? "remaining" : "free"}</span>
      </small>
      {!hasQuota && user.role === "admin" && (
        <small className="storage-overall">
          All libraries: {formatBytes(user.node_logical_usage_bytes || 0)}{" "}
          logical
        </small>
      )}
    </Card>
  );
}

function Login({ onLogin }: { onLogin: (user: SessionUser) => void }) {
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  async function submit(event: FormEvent) {
    event.preventDefault();
    setBusy(true);
    setError("");
    try {
      const result = await request<LoginResponse>("/v1/auth/login", {
        method: "POST",
        body: JSON.stringify({ username, password }),
      });
      csrfToken = result.csrf_token || "";
      onLogin(result);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Sign in failed");
    } finally {
      setBusy(false);
    }
  }
  return (
    <main className="auth-shell">
      <section className="auth-pitch">
        <div className="logo-mark">LG</div>
        <Badge>PRIVATE BY DESIGN</Badge>
        <h1>
          Your files.
          <br />
          <em>Your machine.</em>
        </h1>
        <p>
          LocalGarage keeps your library close, verifiable, and under your
          control.
        </p>
        <div className="pitch-points">
          <span>
            <Icon name="✦" /> Content-addressed storage
          </span>
          <span>
            <Icon name="◈" /> Journal-backed durability
          </span>
          <span>
            <Icon name="⌁" /> Built for your devices
          </span>
        </div>
      </section>
      <Card className="auth-card">
        <div className="auth-card-heading">
          <span className="eyebrow">WELCOME BACK</span>
          <h2>Sign in</h2>
          <p>Access your private LocalGarage library.</p>
        </div>
        <form onSubmit={submit}>
          <label>
            Username
            <Input
              value={username}
              onChange={(event) => setUsername(event.target.value)}
              autoComplete="username"
              required
            />
          </label>
          <label>
            Password
            <Input
              type="password"
              value={password}
              onChange={(event) => setPassword(event.target.value)}
              autoComplete="current-password"
              required
            />
          </label>
          {error && <div className="form-error">{error}</div>}
          <Button disabled={busy}>
            {busy ? "Signing in…" : "Continue"}
            <span>↗</span>
          </Button>
        </form>
        <p className="auth-footnote">
          Self-hosted · Offline-capable · No external identity provider
        </p>
      </Card>
    </main>
  );
}

function PasswordReset({
  user,
  onComplete,
  onLogout,
}: {
  user: SessionUser;
  onComplete: (user: SessionUser) => void;
  onLogout: () => void;
}) {
  const [password, setPassword] = useState("");
  const [confirmation, setConfirmation] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  async function submit(event: FormEvent) {
    event.preventDefault();
    if (password.length < 12) return setError("Use at least 12 characters.");
    if (password !== confirmation) return setError("Passwords do not match.");
    setBusy(true);
    setError("");
    try {
      const result = await request<SessionUser>("/v1/auth/password", {
        method: "POST",
        body: JSON.stringify({ password }),
      });
      csrfToken = result.csrf_token || csrfToken;
      onComplete({ ...user, ...result, must_change_password: false });
    } catch (cause) {
      setError(
        cause instanceof Error ? cause.message : "Could not update password",
      );
    } finally {
      setBusy(false);
    }
  }
  return (
    <main className="auth-shell">
      <Card className="auth-card reset-card">
        <Badge>FIRST LOGIN</Badge>
        <span className="eyebrow">SECURE YOUR ACCOUNT</span>
        <h2>Choose a new password.</h2>
        <p>
          Set a permanent password for <strong>{user.username}</strong> before
          entering the library.
        </p>
        <form onSubmit={submit}>
          <label>
            New password
            <Input
              type="password"
              minLength={12}
              value={password}
              onChange={(event) => setPassword(event.target.value)}
              required
            />
          </label>
          <label>
            Confirm password
            <Input
              type="password"
              minLength={12}
              value={confirmation}
              onChange={(event) => setConfirmation(event.target.value)}
              required
            />
          </label>
          {error && <div className="form-error">{error}</div>}
          <Button disabled={busy}>{busy ? "Saving…" : "Set password"}</Button>
          <Button type="button" variant="ghost" onClick={onLogout}>
            Sign out
          </Button>
        </form>
      </Card>
    </main>
  );
}

function UploadPanel({
  items,
  onClose,
}: {
  items: UploadItem[];
  onClose: () => void;
}) {
  if (!items.length) return null;
  const active = items.filter((item) => item.state === "uploading").length;
  return (
    <aside className="upload-panel">
      <div className="panel-heading">
        <div>
          <Badge>{active ? "IN PROGRESS" : "COMPLETE"}</Badge>
          <h3>Upload queue</h3>
        </div>
        <Button
          size="icon"
          variant="ghost"
          onClick={onClose}
          aria-label="Close upload queue"
        >
          ×
        </Button>
      </div>
      <div className="upload-items">
        {items.map((item) => (
          <div className="upload-item" key={item.id}>
            <div>
              <strong>{item.name}</strong>
              <small>
                {item.state === "error"
                  ? item.error
                  : item.state === "done"
                    ? "Uploaded"
                    : `${Math.round(item.progress)}%`}
              </small>
            </div>
            <div className="progress">
              <span
                className={item.state === "error" ? "danger" : ""}
                style={{ width: `${item.progress}%` }}
              />
            </div>
          </div>
        ))}
      </div>
    </aside>
  );
}

function Preview({
  row,
  onClose,
}: {
  row: LibraryObject;
  onClose: () => void;
}) {
  return (
    <Dialog
      title={row.name}
      description={`${row.kind} · ${formatBytes(row.size)} · ${formatDate(row.created_at_unix_ms)}`}
      onClose={onClose}
      className="preview-dialog"
    >
      <div className="preview-content">
        {row.kind === "photo" ? (
          <img src={objectUrl(row.name)} alt={row.name} />
        ) : row.kind === "video" ? (
          <video src={objectUrl(row.name)} controls autoPlay />
        ) : (
          <div className="generic-preview">
            <span>{kindIcon(row.kind)}</span>
            <strong>{row.name}</strong>
            <p>Preview is not available for this file type.</p>
          </div>
        )}
      </div>
      <div className="preview-actions">
        <a
          className="button button-default"
          href={objectUrl(row.name)}
          download
        >
          Download ↗
        </a>
        <Button variant="ghost" onClick={onClose}>
          Close
        </Button>
      </div>
    </Dialog>
  );
}

function AdminDialog({
  user,
  onClose,
  onUserRefresh,
}: {
  user: SessionUser;
  onClose: () => void;
  onUserRefresh: () => Promise<void>;
}) {
  const [users, setUsers] = useState<AdminUser[]>([]);
  const [quotaInputs, setQuotaInputs] = useState<Record<string, string>>({});
  const [username, setUsername] = useState("");
  const [quota, setQuota] = useState("");
  const [temporaryPassword, setTemporaryPassword] = useState("");
  const [diagnostic, setDiagnostic] = useState<DiagnosticSnapshot | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  async function load() {
    try {
      const result = await request<AdminUser[]>("/v1/admin/users");
      setUsers(result);
      setQuotaInputs(
        Object.fromEntries(
          result.map((account) => [
            account.username,
            account.quota_bytes === null
              ? ""
              : String((account.quota_bytes / 1024 ** 3).toFixed(2)),
          ]),
        ),
      );
      await onUserRefresh();
    } catch (cause) {
      setError(
        cause instanceof Error ? cause.message : "Could not load accounts",
      );
    }
  }
  useEffect(() => {
    void load();
  }, []);
  async function create(event: FormEvent) {
    event.preventDefault();
    setBusy(true);
    setError("");
    try {
      const result = await request<{ temporary_password: string }>(
        "/v1/admin/users",
        {
          method: "POST",
          body: JSON.stringify({
            username,
            role: "member",
            quota_bytes: quota.trim()
              ? Math.floor(Number(quota) * 1024 ** 3)
              : null,
          }),
        },
      );
      setTemporaryPassword(result.temporary_password);
      setUsername("");
      setQuota("");
      await load();
    } catch (cause) {
      setError(
        cause instanceof Error ? cause.message : "Could not create account",
      );
    } finally {
      setBusy(false);
    }
  }
  async function save(account: AdminUser) {
    try {
      const value = quotaInputs[account.username] ?? "";
      const number = value.trim() ? Number(value) : 0;
      if (!Number.isFinite(number) || number < 0)
        throw new Error("Quota must be a non-negative number");
      await request(`/v1/admin/users/${encodeURIComponent(account.username)}`, {
        method: "POST",
        body: JSON.stringify({
          enabled: account.enabled,
          quota_bytes: value.trim() ? Math.floor(number * 1024 ** 3) : null,
          clear_quota: !value.trim(),
        }),
      });
      await load();
    } catch (cause) {
      setError(
        cause instanceof Error ? cause.message : "Could not update account",
      );
    }
  }
  async function toggle(account: AdminUser) {
    try {
      await request(`/v1/admin/users/${encodeURIComponent(account.username)}`, {
        method: "POST",
        body: JSON.stringify({ enabled: !account.enabled }),
      });
      await load();
    } catch (cause) {
      setError(
        cause instanceof Error ? cause.message : "Could not update account",
      );
    }
  }
  async function inspectDiagnostics() {
    try {
      setDiagnostic(await request<DiagnosticSnapshot>("/v1/system/diagnostics"));
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not load diagnostics");
    }
  }
  const totalUsage = users.reduce(
    (sum, account) => sum + account.usage_bytes,
    0,
  );
  const totalAllocated = users.reduce(
    (sum, account) => sum + (account.quota_bytes || 0),
    0,
  );
  return (
    <Dialog
      title="Accounts & storage"
      description="Provision private accounts and manage logical plaintext quotas."
      onClose={onClose}
      className="admin-dialog"
    >
      <div className="admin-overview">
        <Card>
          <span>Total users</span>
          <strong>{users.length}</strong>
          <small>
            {users.filter((account) => account.quota_bytes === null).length}{" "}
            unlimited
          </small>
        </Card>
        <Card>
          <span>Device capacity</span>
          <strong>{formatBytes(user.node_capacity_bytes || 0)}</strong>
          <small>{formatBytes(user.node_available_bytes || 0)} free</small>
        </Card>
        <Card>
          <span>Logical usage</span>
          <strong>
            {formatBytes(user.node_logical_usage_bytes || totalUsage)}
          </strong>
          <small>Across all libraries</small>
        </Card>
        <Card>
          <span>Allocated quotas</span>
          <strong>{formatBytes(totalAllocated)}</strong>
          <small>Member allocations</small>
        </Card>
      </div>
      <Card className="provision">
        <div className="section-heading">
          <div>
            <h3>Create member</h3>
            <p className="muted">A one-time password is shown once.</p>
          </div>
          <Badge>ADMIN ONLY</Badge>
        </div>
        <form className="admin-form" onSubmit={create}>
          <label>
            Username
            <Input
              value={username}
              onChange={(event) => setUsername(event.target.value)}
              placeholder="alice"
              required
            />
          </label>
          <label>
            Quota (GB)
            <Input
              type="number"
              min="0"
              step="0.01"
              value={quota}
              onChange={(event) => setQuota(event.target.value)}
              placeholder="Optional"
            />
          </label>
          <Button disabled={busy}>{busy ? "Creating…" : "Create user"}</Button>
        </form>
        {temporaryPassword && (
          <div className="secret-callout">
            <div>
              <strong>Temporary password</strong>
              <small>Copy this now; it will not be shown again.</small>
              <code>{temporaryPassword}</code>
            </div>
            <Button
              size="sm"
              variant="outline"
              onClick={() =>
                void navigator.clipboard?.writeText(temporaryPassword)
              }
            >
              Copy
            </Button>
          </div>
        )}
      </Card>
      <Card className="diagnostics-card">
        <div className="section-heading">
          <div>
            <h3>Node diagnostics</h3>
            <p className="muted">Integrity and capacity from the daemon, not browser estimates.</p>
          </div>
          <Button size="sm" variant="outline" onClick={() => void inspectDiagnostics()}>
            Refresh diagnostics
          </Button>
        </div>
        {diagnostic && (
          <div className="diagnostics-grid">
            <span>Health<strong>{diagnostic.status}</strong></span>
            <span>Journal<strong>LSN {diagnostic.next_lsn}</strong><small>{diagnostic.journal_segments} segments · {formatBytes(diagnostic.journal_bytes)} · recovery {diagnostic.recovery_state}</small></span>
            <span>Capacity<strong>{formatBytes(diagnostic.physical_used_bytes)} used</strong><small>{formatBytes(diagnostic.physical_available_bytes)} free / {formatBytes(diagnostic.physical_capacity_bytes)} total</small></span>
            <span>Integrity<strong>{diagnostic.corrupt_payloads ? `${diagnostic.corrupt_payloads} corrupt` : "clean"}</strong><small>{diagnostic.stray_payloads} stray payloads · {diagnostic.missing_payloads} missing · {diagnostic.durability}</small></span>
          </div>
        )}
      </Card>
      {error && <div className="form-error banner">{error}</div>}
      <div className="account-list">
        <div className="account-list-heading">
          <span>User</span>
          <span>Usage</span>
          <span>Quota</span>
          <span>State</span>
          <span />
        </div>
        {users.map((account) => (
          <div className="account-row" key={account.id}>
            <div>
              <strong>{account.username}</strong>
              <small>
                {account.role}
                {account.must_change_password ? " · reset pending" : ""}
                {account.username === user.username ? " · current account" : ""}
              </small>
            </div>
            <div>
              <strong>{formatBytes(account.usage_bytes)}</strong>
              <small>
                {account.quota_bytes === null
                  ? "Unlimited"
                  : `${formatBytes(Math.max(account.quota_bytes - account.usage_bytes, 0))} remaining`}
              </small>
            </div>
            <Input
              type="number"
              min="0"
              step="0.01"
              placeholder="Unlimited"
              value={quotaInputs[account.username] || ""}
              onChange={(event) =>
                setQuotaInputs({
                  ...quotaInputs,
                  [account.username]: event.target.value,
                })
              }
            />
            <Button
              size="sm"
              disabled={account.username === user.username}
              variant={account.enabled ? "outline" : "default"}
              onClick={() => void toggle(account)}
            >
              {account.username === user.username
                ? "Current"
                : account.enabled
                  ? "Disable"
                  : "Enable"}
            </Button>
            <Button
              size="sm"
              variant="ghost"
              onClick={() => void save(account)}
            >
              Save
            </Button>
          </div>
        ))}
      </div>
    </Dialog>
  );
}

function Library({
  user,
  onUserRefresh,
  onLogout,
}: {
  user: SessionUser;
  onUserRefresh: () => Promise<void>;
  onLogout: () => void;
}) {
  const [section, setSection] = useState<LibraryKind>("all");
  const [search, setSearch] = useState("");
  const [prefix, setPrefix] = useState("");
  const [minSize, setMinSize] = useState("");
  const [maxSize, setMaxSize] = useState("");
  const [rows, setRows] = useState<LibraryObject[]>([]);
  const [nextAfter, setNextAfter] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [screenTransitioning, setScreenTransitioning] = useState(true);
  const [error, setError] = useState("");
  const [filtersOpen, setFiltersOpen] = useState(false);
  const [view, setView] = useState<"grid" | "list">("grid");
  const [selected, setSelected] = useState<LibraryObject | null>(null);
  const [adminOpen, setAdminOpen] = useState(false);
  const [uploadItems, setUploadItems] = useState<UploadItem[]>([]);
  const [dragging, setDragging] = useState(false);
  const loadId = useRef(0);
  const sectionLabel =
    section === "all"
      ? "Library"
      : `${section[0].toUpperCase()}${section.slice(1)}s`;
  const sections: Array<[LibraryKind, string, string]> = [
    ["all", "Overview", "⌂"],
    ["photo", "Photos", "◉"],
    ["video", "Videos", "▶"],
    ["document", "Documents", "▤"],
    ["audio", "Audio", "◌"],
    ["archive", "Archives", "▧"],
  ];

  async function load(reset = true) {
    const id = ++loadId.current;
    setLoading(true);
    setError("");
    try {
      const params = new URLSearchParams({ limit: "120" });
      if (section !== "all") params.set("kind", section);
      if (search.trim()) params.set("q", search.trim());
      if (prefix.trim()) params.set("prefix", prefix.trim());
      if (minSize.trim()) params.set("min_size", minSize.trim());
      if (maxSize.trim()) params.set("max_size", maxSize.trim());
      if (!reset && nextAfter) params.set("after", nextAfter);
      const result = await request<LibraryResponse>(`/v1/objects?${params}`);
      if (id !== loadId.current) return;
      setRows((current) =>
        reset ? result.objects || [] : [...current, ...(result.objects || [])],
      );
      setNextAfter(result.next_after || null);
    } catch (cause) {
      if (id === loadId.current)
        setError(
          cause instanceof Error ? cause.message : "Could not load library",
        );
    } finally {
      if (id === loadId.current) {
        setLoading(false);
        setScreenTransitioning(false);
      }
    }
  }

  function navigate(nextSection: LibraryKind) {
    if (nextSection === section) return;
    loadId.current += 1;
    setLoading(true);
    setScreenTransitioning(true);
    setSelected(null);
    setSection(nextSection);
  }

  useEffect(() => {
    const timer = window.setTimeout(() => void load(true), search ? 220 : 0);
    return () => window.clearTimeout(timer);
  }, [section, search, prefix, minSize, maxSize]);

  function updateUpload(id: string, patch: Partial<UploadItem>) {
    setUploadItems((items) =>
      items.map((item) => (item.id === id ? { ...item, ...patch } : item)),
    );
  }
  async function uploadOne(file: File, id: string) {
    try {
      const session = await request<{ session_id: string }>(
        "/v1/uploads/sessions",
        { method: "POST", body: JSON.stringify({ name: file.name }) },
      );
      const chunks = Math.max(1, Math.ceil(file.size / CHUNK_SIZE));
      for (
        let offset = 0, sequence = 0;
        offset < file.size || (file.size === 0 && sequence === 0);
        offset += CHUNK_SIZE, sequence += 1
      ) {
        const chunk = file.slice(
          offset,
          Math.min(file.size, offset + CHUNK_SIZE),
        );
        await request(
          `/v1/uploads/sessions/${encodeURIComponent(session.session_id)}/chunks/${sequence}`,
          {
            method: "PUT",
            headers: {
              "Content-Type": file.type || "application/octet-stream",
            },
            body: chunk,
          },
        );
        updateUpload(id, {
          progress: Math.min(92, ((sequence + 1) / chunks) * 92),
        });
        if (file.size === 0) break;
      }
      await request(
        `/v1/uploads/sessions/${encodeURIComponent(session.session_id)}/commit`,
        { method: "POST" },
      );
      updateUpload(id, { progress: 100, state: "done" });
    } catch (cause) {
      updateUpload(id, {
        state: "error",
        error: cause instanceof Error ? cause.message : "Upload failed",
      });
    }
  }
  async function uploadFiles(files: File[]) {
    const queue = files.map((file) => ({
      file,
      id: `${file.name}-${crypto.randomUUID()}`,
    }));
    setUploadItems((items) =>
      [
        ...queue.map(({ file, id }) => ({
          id,
          name: file.name,
          progress: 0,
          state: "uploading" as const,
        })),
        ...items,
      ].slice(0, 30),
    );
    const pending = [...queue];
    async function worker() {
      while (pending.length) {
        const item = pending.shift();
        if (item) await uploadOne(item.file, item.id);
      }
    }
    await Promise.all(
      Array.from({ length: Math.min(3, queue.length) }, () => worker()),
    );
    await load(true);
    await onUserRefresh();
  }
  function onFiles(event: ChangeEvent<HTMLInputElement>) {
    const files = Array.from(event.target.files || []);
    if (files.length) void uploadFiles(files);
    event.target.value = "";
  }
  function onDrop(event: DragEvent<HTMLDivElement>) {
    event.preventDefault();
    setDragging(false);
    const files = Array.from(event.dataTransfer.files);
    if (files.length) void uploadFiles(files);
  }
  const visibleRows = rows;
  return (
    <div
      className="desktop-shell"
      onDragOver={(event) => {
        event.preventDefault();
        setDragging(true);
      }}
      onDragLeave={() => setDragging(false)}
      onDrop={onDrop}
    >
      <aside className="desktop-sidebar">
        <div className="desktop-brand">
          <div className="logo-mark small">LG</div>
          <span>LocalGarage</span>
          <Badge>DESKTOP</Badge>
        </div>
        <div className="workspace-label">YOUR LIBRARY</div>
        <nav>
          {sections.map(([key, label, icon]) => (
            <button
              className={`side-link ${section === key ? "active" : ""}`}
              key={key}
              onClick={() => navigate(key)}
            >
              <Icon name={icon} />
              <span>{label}</span>
              {key === "photo" && (
                <small>
                  {rows.filter((row) => row.kind === "photo").length || ""}
                </small>
              )}
            </button>
          ))}
        </nav>
        <div className="sidebar-spacer" />
        {user.role === "admin" && (
          <button
            className="side-link admin-side-link"
            onClick={() => setAdminOpen(true)}
          >
            <Icon name="⚙" />
            <span>Administration</span>
          </button>
        )}
        <div className="desktop-user">
          <div className="avatar">
            {user.username.slice(0, 1).toUpperCase()}
          </div>
          <div>
            <strong>{user.username}</strong>
            <small>{user.role === "admin" ? "Administrator" : "Member"}</small>
          </div>
          <Button
            size="icon"
            variant="ghost"
            onClick={onLogout}
            aria-label="Sign out"
          >
            ↪
          </Button>
        </div>
      </aside>
      <main className="desktop-main">
        <header className="desktop-header">
          <div>
            <p className="eyebrow">PRIVATE LIBRARY</p>
            <h1>{sectionLabel}</h1>
            <p className="header-subtitle">
              {section === "all"
                ? "Everything in your personal storage space."
                : `Your ${section} collection, indexed and ready.`}
            </p>
          </div>
          <div className="header-actions">
            <StorageWidget user={user} />
            <label className="upload-button">
              <span>＋</span> Upload
              <input type="file" multiple onChange={onFiles} />
            </label>
          </div>
        </header>
        <section className="toolbar">
          <div className="search-field">
            <Icon name="⌕" />
            <Input
              value={search}
              onChange={(event) => setSearch(event.target.value)}
              placeholder="Search your library…"
            />
            <kbd>⌘ K</kbd>
          </div>
          <Button
            size="sm"
            variant={filtersOpen ? "default" : "outline"}
            onClick={() => setFiltersOpen(!filtersOpen)}
          >
            <Icon name="≡" /> Filters
          </Button>
          <div className="view-toggle">
            <Button
              size="icon"
              variant={view === "grid" ? "default" : "ghost"}
              onClick={() => setView("grid")}
              aria-label="Grid view"
            >
              ▦
            </Button>
            <Button
              size="icon"
              variant={view === "list" ? "default" : "ghost"}
              onClick={() => setView("list")}
              aria-label="List view"
            >
              ☷
            </Button>
          </div>
        </section>
        {filtersOpen && (
          <Card className="filter-panel">
            <label>
              Path prefix
              <Input
                value={prefix}
                onChange={(event) => setPrefix(event.target.value)}
                placeholder="projects/"
              />
            </label>
            <label>
              Minimum bytes
              <Input
                type="number"
                min="0"
                value={minSize}
                onChange={(event) => setMinSize(event.target.value)}
              />
            </label>
            <label>
              Maximum bytes
              <Input
                type="number"
                min="0"
                value={maxSize}
                onChange={(event) => setMaxSize(event.target.value)}
              />
            </label>
            <Button
              size="sm"
              variant="ghost"
              onClick={() => {
                setPrefix("");
                setMinSize("");
                setMaxSize("");
              }}
            >
              Clear filters
            </Button>
          </Card>
        )}
        <div className="content-meta">
          <span>
            {visibleRows.length} loaded{nextAfter ? " · more available" : ""}
          </span>
          {dragging && <Badge>DROP TO UPLOAD</Badge>}
          <span className="meta-right">
            Server-side filtering · verified reads
          </span>
        </div>
        {loading && visibleRows.length > 0 && (
          <div className="refresh-strip" role="status">
            <span className="mini-spinner" />
            Refreshing {sectionLabel.toLowerCase()}…
          </div>
        )}
        {error && <div className="form-error banner">{error}</div>}
        {loading && !visibleRows.length ? (
          <div className="loading-grid">
            {Array.from({ length: 8 }, (_, index) => (
              <div className="skeleton" key={index} />
            ))}
          </div>
        ) : !visibleRows.length ? (
          <div className="empty-library">
            <div className="empty-orb">⌁</div>
            <h2>Your library is quiet.</h2>
            <p>
              Drop files anywhere or use Upload to start building your private
              collection.
            </p>
            <label className="button button-default">
              Upload files
              <input type="file" multiple onChange={onFiles} />
            </label>
          </div>
        ) : (
          <div className={`${view === "grid" ? "desktop-grid" : "desktop-list"} ${loading ? "is-refreshing" : ""}`} aria-busy={loading}>
            {visibleRows.map((row) => (
              <ObjectCard
                row={row}
                key={`${row.name}-${row.version}`}
                view={view}
                onOpen={() => setSelected(row)}
              />
            ))}
          </div>
        )}
        {nextAfter && (
          <div className="load-more">
            <Button
              variant="outline"
              onClick={() => void load(false)}
              disabled={loading}
            >
              {loading ? "Loading…" : "Load more"}
            </Button>
          </div>
        )}
      </main>
      {uploadItems.length > 0 && (
        <UploadPanel items={uploadItems} onClose={() => setUploadItems([])} />
      )}
      {selected && <Preview row={selected} onClose={() => setSelected(null)} />}
      {adminOpen && (
        <AdminDialog
          user={user}
          onClose={() => setAdminOpen(false)}
          onUserRefresh={onUserRefresh}
        />
      )}
      {screenTransitioning && loading && (
        <ScreenLoader label={`Loading ${sectionLabel.toLowerCase()}`} />
      )}
    </div>
  );
}

function ObjectCard({
  row,
  view,
  onOpen,
}: {
  row: LibraryObject;
  view: "grid" | "list";
  onOpen: () => void;
}) {
  if (view === "list")
    return (
      <button className="object-row" onClick={onOpen}>
        <span className={`row-icon kind-${row.kind}`}>
          {kindIcon(row.kind)}
        </span>
        <span className="row-name">
          <strong>{row.name}</strong>
          <small>
            {row.kind} · {formatDate(row.created_at_unix_ms)}
          </small>
        </span>
        <span>{formatBytes(row.size)}</span>
        <span className="row-date">{formatDate(row.created_at_unix_ms)}</span>
        <span>→</span>
      </button>
    );
  return (
    <button className="object-card" onClick={onOpen}>
      {row.kind === "photo" ? (
        <img src={thumbnailUrl(row.name)} loading="lazy" alt={row.name} />
      ) : row.kind === "video" ? (
        <div className="video-tile">
          <video src={objectUrl(row.name)} preload="metadata" muted />
          <span className="play-mark">▶</span>
        </div>
      ) : (
        <div className={`file-tile kind-${row.kind}`}>
          <span>{kindIcon(row.kind)}</span>
          <Badge>{row.kind}</Badge>
        </div>
      )}
      <div className="object-card-footer">
        <strong title={row.name}>{row.name}</strong>
        <small>
          {formatBytes(row.size)} · {formatDate(row.created_at_unix_ms)}
        </small>
      </div>
    </button>
  );
}

function App() {
  const [user, setUser] = useState<SessionUser | null>(null);
  const [loading, setLoading] = useState(true);
  async function refreshUser() {
    const result = await request<SessionUser>("/v1/auth/me");
    csrfToken = result.csrf_token || csrfToken;
    setUser(result);
  }
  useEffect(() => {
    void refreshUser()
      .catch(() => setUser(null))
      .finally(() => setLoading(false));
  }, []);
  async function logout() {
    try {
      await request("/v1/auth/logout", { method: "POST" });
    } finally {
      csrfToken = "";
      setUser(null);
    }
  }
  if (loading)
    return (
      <div className="boot-screen">
        <div className="logo-mark">LG</div>
        <div className="spinner" />
        <span>Connecting to your node…</span>
      </div>
    );
  if (!user) return <Login onLogin={setUser} />;
  if (user.must_change_password)
    return <PasswordReset user={user} onComplete={setUser} onLogout={logout} />;
  return (
    <Library
      user={user}
      onUserRefresh={refreshUser}
      onLogout={() => void logout()}
    />
  );
}

const root = document.getElementById("root");
if (root) createRoot(root).render(<App />);
