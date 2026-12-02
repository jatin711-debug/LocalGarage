import { memo, useEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import type { ChangeEvent, DragEvent, FormEvent } from "react";
import { AlertDialog, Badge, Button, Card, Dialog, Icon, Input } from "./components";
import type {
  AdminUser,
  LibraryKind,
  LibraryObject,
  LibraryResponse,
  SessionUser,
  TrashObject,
  TrashResponse,
} from "../src/shared/types";
import { groupObjectsByTimeline, timelineTimestamp } from "../src/shared/timeline";
import { appendTrashPage, bulkTrashDescription, bulkTrashTitle, nextTrashCursor, trashCountLabel, trashPageUrl } from "../src/shared/trash";
import "./styles.css";

const CHUNK_SIZE = 4 * 1024 * 1024;
const dateFormatter = new Intl.DateTimeFormat(undefined, {
  month: "short",
  day: "numeric",
  year: "numeric",
});
let csrfToken = "";

function isAbortError(cause: unknown): boolean {
  return cause instanceof DOMException && cause.name === "AbortError";
}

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

type CleanupResult = {
  requested: number;
  moved: number;
  failed: number;
  bytes: number;
};

type DeleteProgressState = {
  total: number;
  completed: number;
  failed: number;
  bytes: number;
  totalBytes: number;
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
  return dateFormatter.format(value);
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

function MobileNav({
  sections,
  active,
  onNavigate,
  trashOpen,
  onTrash,
  adminOpen,
  isAdmin,
  onAdmin,
}: {
  sections: Array<[LibraryKind, string, string]>;
  active: LibraryKind;
  onNavigate: (kind: LibraryKind) => void;
  trashOpen: boolean;
  onTrash: () => void;
  adminOpen: boolean;
  isAdmin: boolean;
  onAdmin: () => void;
}) {
  const [moreOpen, setMoreOpen] = useState(false);
  const primary = sections.slice(0, 4);
  const secondary = sections.slice(4);
  const moreActive = moreOpen || trashOpen || adminOpen || secondary.some(([key]) => key === active);
  const closeMore = () => setMoreOpen(false);

  return (
    <>
      <nav className="mobile-nav" aria-label="Mobile library navigation">
        {primary.map(([key, label, icon]) => (
          <button
            type="button"
            className={`mobile-nav-item ${active === key ? "active" : ""}`}
            aria-current={active === key ? "page" : undefined}
            onClick={() => { closeMore(); onNavigate(key); }}
            key={key}
          >
            <Icon name={icon} />
            <small>{label === "Overview" ? "Home" : label}</small>
          </button>
        ))}
        <button type="button" className={`mobile-nav-item ${moreActive ? "active" : ""}`} aria-expanded={moreOpen} onClick={() => setMoreOpen((current) => !current)}>
          <Icon name="•••" />
          <small>More</small>
        </button>
      </nav>
      {moreOpen && (
        <>
          <button type="button" className="mobile-nav-backdrop" aria-label="Close navigation menu" onClick={closeMore} />
          <div className="mobile-nav-menu" role="dialog" aria-label="More navigation">
            <div className="mobile-nav-menu-heading"><strong>More</strong><button type="button" onClick={closeMore} aria-label="Close navigation menu">×</button></div>
            <div className="mobile-nav-menu-grid">
              {secondary.map(([key, label, icon]) => (
                <button type="button" className={`mobile-nav-menu-item ${active === key ? "active" : ""}`} onClick={() => { closeMore(); onNavigate(key); }} key={key}>
                  <Icon name={icon} />{label}
                </button>
              ))}
              <button type="button" className={`mobile-nav-menu-item ${trashOpen ? "active" : ""}`} onClick={() => { closeMore(); onTrash(); }}><Icon name="♢" />Trash</button>
              {isAdmin && <button type="button" className={`mobile-nav-menu-item ${adminOpen ? "active" : ""}`} onClick={() => { closeMore(); onAdmin(); }}><Icon name="⚙" />Admin</button>}
            </div>
          </div>
        </>
      )}
    </>
  );
}

function ScreenLoader({ label }: { label: string }) {
  return (
    <div className="screen-loader" role="status" aria-live="polite">
      <div className="screen-loader-card">
        <div className="screen-loader-spinner" aria-hidden="true" />
        <strong>{label}</strong>
        <span className="shimmer">Preparing your library…</span>
      </div>
    </div>
  );
}

function TrashCanIcon() {
  return (
    <svg className="trash-can-svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M4 7h16" /><path d="M9 7V4h6v3" /><path d="M6 7l1 13h10l1-13" /><path d="M10 11v5M14 11v5" />
    </svg>
  );
}

function DeleteProgress({ progress }: { progress: DeleteProgressState }) {
  const { total, completed, failed, bytes: cleanedBytes, totalBytes } = progress;
  const completion = total ? Math.min(100, ((completed + failed) / total) * 100) : 0;
  return (
    <div className="delete-progress-backdrop" role="status" aria-live="polite">
      <section className="delete-progress-card">
        <div className="delete-progress-ring" style={{ background: `conic-gradient(#f87171 ${completion}%, #27272a 0)` }}>
          <div className="delete-progress-inner"><TrashCanIcon /><strong>{Math.round(completion)}%</strong></div>
        </div>
        <p className="eyebrow">CLEANING UP</p>
        <h2>Moving files to Trash</h2>
        <p className="muted">{completed + failed} of {total} processed · {formatBytes(cleanedBytes)} of {formatBytes(totalBytes)}</p>
        {failed > 0 && <small className="delete-progress-warning">{failed} item{failed === 1 ? "" : "s"} could not be moved.</small>}
      </section>
    </div>
  );
}

function CleanupToast({ result, onClose }: { result: CleanupResult; onClose: () => void }) {
  return (
    <div className="cleanup-toast" role="status" aria-live="polite">
      <div className="cleanup-toast-icon">✦</div>
      <div className="cleanup-toast-copy">
        <strong>{result.failed ? "Cleanup partially complete" : "Cleanup complete"}</strong>
        <span>{result.moved} file{result.moved === 1 ? "" : "s"} moved to Trash · {formatBytes(result.bytes)} logical space released</span>
        {result.failed > 0 && <small>{result.failed} item{result.failed === 1 ? "" : "s"} failed. You can retry them.</small>}
      </div>
      <Button size="sm" variant="ghost" onClick={onClose} aria-label="Dismiss cleanup summary">×</Button>
    </div>
  );
}

function CommandPalette({
  section,
  search,
  view,
  sections,
  onSearch,
  onSection,
  onFilters,
  onToggleView,
  onClose,
}: {
  section: LibraryKind;
  search: string;
  view: "grid" | "list";
  sections: Array<[LibraryKind, string, string]>;
  onSearch: (value: string) => void;
  onSection: (value: LibraryKind) => void;
  onFilters: () => void;
  onToggleView: () => void;
  onClose: () => void;
}) {
  const [query, setQuery] = useState(search);
  const [activeIndex, setActiveIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  const commands = [
    ...(query.trim()
      ? [{
          id: "search",
          label: `Search for “${query.trim()}”`,
          detail: "Apply server-side library search",
          icon: "⌕",
          run: () => { onSearch(query.trim()); onClose(); },
        }]
      : []),
    ...sections.map(([key, label, icon]) => ({
      id: key,
      label: `Open ${label.toLowerCase()}`,
      detail: key === section ? "Currently open" : "Switch library view",
      icon,
      run: () => { onSection(key); onClose(); },
    })),
    {
      id: "filters",
      label: "Open filters",
      detail: "Narrow by path, size, or metadata",
      icon: "≡",
      run: () => { onFilters(); onClose(); },
    },
    {
      id: "view",
      label: view === "grid" ? "Switch to list view" : "Switch to grid view",
      detail: "Change how your library is arranged",
      icon: view === "grid" ? "☷" : "▦",
      run: () => { onToggleView(); onClose(); },
    },
  ];
  const normalizedQuery = query.trim().toLowerCase();
  const filtered = commands.filter((command) =>
    !normalizedQuery || `${command.label} ${command.detail}`.toLowerCase().includes(normalizedQuery),
  );

  useEffect(() => {
    setActiveIndex((current) => filtered.length ? Math.min(current, filtered.length - 1) : 0);
  }, [query, filtered.length]);

  function onKeyDown(event: React.KeyboardEvent<HTMLInputElement>) {
    if (event.key === "Escape") { event.preventDefault(); onClose(); }
    else if (event.key === "ArrowDown") { event.preventDefault(); setActiveIndex((current) => filtered.length ? (current + 1) % filtered.length : 0); }
    else if (event.key === "ArrowUp") { event.preventDefault(); setActiveIndex((current) => filtered.length ? (current - 1 + filtered.length) % filtered.length : 0); }
    else if (event.key === "Enter") { event.preventDefault(); filtered[activeIndex]?.run(); }
  }

  return (
    <div className="command-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <section className="command-palette" role="dialog" aria-modal="true" aria-label="Library command palette" onMouseDown={(event) => event.stopPropagation()}>
        <div className="command-input-row"><Icon name="⌕" /><input ref={inputRef} value={query} onChange={(event) => setQuery(event.target.value)} onKeyDown={onKeyDown} placeholder="Search files, views, and actions…" aria-label="Search commands" /><kbd>ESC</kbd></div>
        <div className="command-list scroll-fade-y" role="listbox" aria-label="Commands">
          {filtered.length ? filtered.map((command, index) => (
            <button className={`command-item ${index === activeIndex ? "active" : ""}`} key={command.id} type="button" role="option" aria-selected={index === activeIndex} onMouseEnter={() => setActiveIndex(index)} onClick={command.run}>
              <span className="command-item-icon"><Icon name={command.icon} /></span>
              <span className="command-item-copy"><strong>{command.label}</strong><small>{command.detail}</small></span>
              <span className="command-item-arrow">↵</span>
            </button>
          )) : <div className="command-empty">No matching actions.</div>}
        </div>
        <footer className="command-footer"><span><kbd>↑</kbd><kbd>↓</kbd> Navigate</span><span><kbd>↵</kbd> Select</span><span><kbd>ESC</kbd> Close</span></footer>
      </section>
    </div>
  );
}

function StorageWidget({ user, className = "" }: { user: SessionUser; className?: string }) {
  const hasQuota = user.quota_bytes !== null && user.quota_bytes !== undefined;
  const hasDevice = user.node_capacity_bytes !== undefined;
  if (!hasQuota && !hasDevice) {
    return (
      <Card className={`storage-widget ${className}`.trim()}>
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
    <Card className={`storage-widget ${className}`.trim()}>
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
      <div className="upload-items scroll-fade-y">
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

function UploadStatusBar({
  items,
  fading,
  onDetails,
  onDismiss,
}: {
  items: UploadItem[];
  fading: boolean;
  onDetails: () => void;
  onDismiss: () => void;
}) {
  if (!items.length) return null;
  const active = items.filter((item) => item.state === "uploading").length;
  const failed = items.filter((item) => item.state === "error").length;
  const completed = items.filter((item) => item.state === "done").length;
  const progress = items.reduce((total, item) => total + item.progress, 0) / items.length;
  const current = items.find((item) => item.state === "uploading");
  const label = active
    ? `Uploading ${active} file${active === 1 ? "" : "s"}`
    : failed
      ? `${failed} upload${failed === 1 ? "" : "s"} failed`
      : "Uploads complete";
  const detail = current?.name || (failed ? "Review the upload queue for details" : `${completed} file${completed === 1 ? "" : "s"} saved`);
  return (
    <div className={`upload-status-bar ${failed ? "has-error" : ""} ${fading ? "is-fading" : ""}`} role="status" aria-live="polite">
      <div className="upload-status-heading">
        <span className={`upload-status-dot ${failed ? "danger" : active ? "active" : "complete"}`} aria-hidden="true" />
        <strong>{label}</strong>
        <button className="upload-status-detail" type="button" title={detail} aria-label="Open upload details" onClick={onDetails}>{detail}</button>
        <span className="upload-status-percent">{Math.round(progress)}%</span>
        {!active && <button className="upload-status-dismiss" type="button" onClick={onDismiss} aria-label="Dismiss upload status">×</button>}
      </div>
      <div className="upload-status-track" aria-hidden="true"><span style={{ width: `${progress}%` }} /></div>
    </div>
  );
}

function Preview({
  row,
  onClose,
  onDeleted,
}: {
  row: LibraryObject;
  onClose: () => void;
  onDeleted: (result: CleanupResult) => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [confirmOpen, setConfirmOpen] = useState(false);
  async function deleteObject() {
    setConfirmOpen(false);
    setBusy(true);
    setError("");
    try {
      await request(objectUrl(row.name), { method: "DELETE" });
      onDeleted({ requested: 1, moved: 1, failed: 0, bytes: row.size });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not move file to Trash");
      setBusy(false);
    }
  }
  return (
    <Dialog
      title={row.name}
      description={`${row.kind} · ${formatBytes(row.size)} · ${formatDate(timelineTimestamp(row))}`}
      onClose={onClose}
      className="preview-dialog"
    >
      <div className="preview-content">
        {row.kind === "photo" ? (
          <img src={thumbnailUrl(row.name)} decoding="async" alt={row.name} />
        ) : row.kind === "video" ? (
          <video src={objectUrl(row.name)} controls autoPlay playsInline preload="metadata" />
        ) : (
          <div className="generic-preview">
            <span>{kindIcon(row.kind)}</span>
            <strong>{row.name}</strong>
            <p>Preview is not available for this file type.</p>
          </div>
         )}
      </div>
      {error && <div className="form-error banner">{error}</div>}
      <div className="preview-actions">
        <a
          className="button button-default"
          href={objectUrl(row.name)}
          download
        >
          Download ↗
        </a>
        <Button variant="destructive" disabled={busy} onClick={() => setConfirmOpen(true)}>
          {busy ? "Moving…" : "Delete"}
        </Button>
        <Button variant="ghost" onClick={onClose}>
          Close
        </Button>
      </div>
      <AlertDialog
        open={confirmOpen}
        title="Move file to Trash?"
        description={`“${row.name}” will be recoverable for 30 days before automatic purge.`}
        confirmLabel="Move to Trash"
        busy={busy}
        onConfirm={() => void deleteObject()}
        onCancel={() => setConfirmOpen(false)}
      />
    </Dialog>
  );
}

function TrashScreen({
  rows,
  loading,
  hasMore,
  loadingMore,
  onLoadMore,
  error,
  onClose,
  onRestore,
  onPurge,
  onRestoreAll,
  onPurgeAll,
}: {
  rows: TrashObject[];
  loading: boolean;
  hasMore: boolean;
  loadingMore: boolean;
  onLoadMore: () => void;
  error: string;
  onClose: () => void;
  onRestore: (row: TrashObject) => void;
  onPurge: (row: TrashObject) => void;
  onRestoreAll: () => void;
  onPurgeAll: () => void;
}) {
  const [confirmation, setConfirmation] = useState<"restore-all" | "purge-all" | TrashObject | null>(null);
  const confirmAction = () => {
    const action = confirmation;
    setConfirmation(null);
    if (action === "restore-all") onRestoreAll();
    else if (action === "purge-all") onPurgeAll();
    else if (action) onPurge(action);
  };
  return (
    <Dialog
      title="Trash"
      description="Deleted files stay recoverable for 30 days, then are permanently purged."
      onClose={onClose}
      className="trash-dialog"
    >
      <div className="trash-toolbar">
        <Badge>{trashCountLabel(rows.length, hasMore)}</Badge>
        <div className="trash-actions">
          <Button size="sm" variant="outline" disabled={!rows.length || loading} onClick={() => setConfirmation("restore-all")}>Restore all in Trash</Button>
          <Button size="sm" variant="destructive" disabled={!rows.length || loading} onClick={() => setConfirmation("purge-all")}>Delete all in Trash forever</Button>
        </div>
      </div>
      {error && <div className="form-error banner">{error}</div>}
      {loading ? <div className="trash-loading"><div className="spinner" />Loading deleted files…</div> : rows.length ? <div className="trash-list">{rows.map((row) => <div className="trash-row" key={`${row.name}-${row.version}`}><div className={`trash-icon kind-${row.kind}`}>{kindIcon(row.kind)}</div><div className="trash-copy"><strong title={row.name}>{row.name}</strong><small>{row.kind} · {formatBytes(row.size)} · deleted {formatDate(row.deleted_at_unix_ms)}</small><small className="trash-expiry">Auto-purges {formatDate(row.expires_at_unix_ms)}</small></div><div className="trash-row-actions"><Button size="sm" variant="outline" onClick={() => onRestore(row)}>Restore</Button><Button size="sm" variant="ghost" onClick={() => setConfirmation(row)}>Delete forever</Button></div></div>)}{hasMore && <div className="trash-more"><Button size="sm" variant="outline" disabled={loadingMore} onClick={onLoadMore}>{loadingMore ? "Loading…" : "Load more"}</Button></div>}</div> : <div className="empty-library trash-empty"><div className="empty-orb">♢</div><h2>Trash is empty.</h2><p>Deleted files will appear here for 30 days.</p></div>}
      <AlertDialog
        open={confirmation !== null}
        title={confirmation === "restore-all" || confirmation === "purge-all" ? bulkTrashTitle(confirmation) : "Delete forever?"}
        description={confirmation === "restore-all" || confirmation === "purge-all" ? bulkTrashDescription(confirmation, rows.length, hasMore) : `“${confirmation?.name || "This file"}” will be permanently removed. This cannot be undone.`}
        confirmLabel={confirmation === "restore-all" ? "Restore all" : confirmation === "purge-all" ? "Delete all forever" : "Delete forever"}
        confirmVariant={confirmation === "restore-all" ? "default" : "destructive"}
        busy={loading}
        onConfirm={confirmAction}
        onCancel={() => setConfirmation(null)}
      />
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
  const [page, setPage] = useState(1);
  const [pageCursors, setPageCursors] = useState<Array<string | null>>([null]);
  const [loading, setLoading] = useState(true);
  const [screenTransitioning, setScreenTransitioning] = useState(true);
  const [error, setError] = useState("");
  const [filtersOpen, setFiltersOpen] = useState(false);
  const [view, setView] = useState<"grid" | "list">("grid");
  const [selected, setSelected] = useState<LibraryObject | null>(null);
  const [trashOpen, setTrashOpen] = useState(false);
  const [trashRows, setTrashRows] = useState<TrashObject[]>([]);
  const [trashLoading, setTrashLoading] = useState(false);
  const [trashNextAfter, setTrashNextAfter] = useState<string | null>(null);
  const [trashLoadingMore, setTrashLoadingMore] = useState(false);
  const [trashError, setTrashError] = useState("");
  const [adminOpen, setAdminOpen] = useState(false);
  const [uploadItems, setUploadItems] = useState<UploadItem[]>([]);
  const [uploadFading, setUploadFading] = useState(false);
  const [uploadPanelOpen, setUploadPanelOpen] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [commandOpen, setCommandOpen] = useState(false);
  const [selectMode, setSelectMode] = useState(false);
  const [selectedNames, setSelectedNames] = useState<string[]>([]);
  const [deleteDialogOpen, setDeleteDialogOpen] = useState(false);
  const [deleteProgress, setDeleteProgress] = useState<DeleteProgressState | null>(null);
  const [cleanupResult, setCleanupResult] = useState<CleanupResult | null>(null);
  const loadId = useRef(0);
  const loadAbort = useRef<AbortController | null>(null);
  const trashAbort = useRef<AbortController | null>(null);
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

  async function loadPage(targetPage: number, after: string | null) {
    const id = ++loadId.current;
    loadAbort.current?.abort();
    const controller = new AbortController();
    loadAbort.current = controller;
    setLoading(true);
    setError("");
    try {
      const params = new URLSearchParams({ limit: "120" });
      if (section !== "all") params.set("kind", section);
      if (search.trim()) params.set("q", search.trim());
      if (prefix.trim()) params.set("prefix", prefix.trim());
      if (minSize.trim()) params.set("min_size", minSize.trim());
      if (maxSize.trim()) params.set("max_size", maxSize.trim());
      if (after) params.set("after", after);
      const result = await request<LibraryResponse>(`/v1/objects?${params}`, { signal: controller.signal });
      if (id !== loadId.current) return;
      setRows(result.objects || []);
      const nextCursor = result.next_after || null;
      setNextAfter(nextCursor);
      if (nextCursor) {
        setPageCursors((current) => {
          const updated = [...current];
          updated[targetPage] = nextCursor;
          return updated;
        });
      }
    } catch (cause) {
      if (!isAbortError(cause) && id === loadId.current)
        setError(
          cause instanceof Error ? cause.message : "Could not load library",
        );
    } finally {
      if (loadAbort.current === controller) loadAbort.current = null;
      if (!controller.signal.aborted && id === loadId.current) {
        setLoading(false);
        setScreenTransitioning(false);
      }
    }
  }

  function navigate(nextSection: LibraryKind) {
    if (nextSection === section) return;
    loadId.current += 1;
    loadAbort.current?.abort();
    setLoading(true);
    setScreenTransitioning(true);
    setSelected(null);
    setSelectMode(false);
    setSelectedNames([]);
    setPage(1);
    setPageCursors([null]);
    setNextAfter(null);
    setSection(nextSection);
  }

  async function loadTrash() {
    trashAbort.current?.abort();
    const controller = new AbortController();
    trashAbort.current = controller;
    setTrashLoading(true);
    setTrashLoadingMore(false);
    setTrashError("");
    try {
      const result = await request<TrashResponse>(trashPageUrl(null), { signal: controller.signal });
      if (!controller.signal.aborted) {
        setTrashRows(result.objects || []);
        setTrashNextAfter(nextTrashCursor(result));
      }
    } catch (cause) {
      if (!isAbortError(cause)) setTrashError(cause instanceof Error ? cause.message : "Could not load trash");
    } finally {
      if (trashAbort.current === controller) {
        trashAbort.current = null;
        setTrashLoading(false);
      }
    }
  }

  async function loadMoreTrash() {
    const cursor = trashNextAfter;
    if (!cursor || trashAbort.current) return;
    const controller = new AbortController();
    trashAbort.current = controller;
    setTrashLoadingMore(true);
    setTrashError("");
    try {
      const result = await request<TrashResponse>(trashPageUrl(cursor), { signal: controller.signal });
      if (!controller.signal.aborted) {
        setTrashRows((current) => appendTrashPage(current, result.objects || []));
        setTrashNextAfter(nextTrashCursor(result));
      }
    } catch (cause) {
      if (!isAbortError(cause)) setTrashError(cause instanceof Error ? cause.message : "Could not load more of the trash");
    } finally {
      if (trashAbort.current === controller) {
        trashAbort.current = null;
        setTrashLoadingMore(false);
      }
    }
  }

  useEffect(() => {
    if (trashOpen) void loadTrash();
    else trashAbort.current?.abort();
  }, [trashOpen]);

  async function refreshAfterTrashChange() {
    setTrashOpen(true);
    setPage(1);
    setPageCursors([null]);
    await Promise.all([loadTrash(), loadPage(1, null)]);
  }

  async function restoreTrash(row: TrashObject) {
    try {
      await request("/v1/trash/restore", { method: "POST", body: JSON.stringify({ name: row.name }) });
      await refreshAfterTrashChange();
    } catch (cause) {
      setTrashError(cause instanceof Error ? cause.message : "Could not restore file");
    }
  }

  async function purgeTrash(row?: TrashObject) {
    const all = !row;
    try {
      await request(all ? "/v1/trash" : "/v1/trash/purge", { method: all ? "DELETE" : "POST", ...(row ? { body: JSON.stringify({ name: row.name }) } : {}) });
      await refreshAfterTrashChange();
    } catch (cause) {
      setTrashError(cause instanceof Error ? cause.message : "Could not permanently delete file");
    }
  }

  async function restoreAllTrash() {
    try {
      await request("/v1/trash/restore-all", { method: "POST" });
      await refreshAfterTrashChange();
    } catch (cause) {
      setTrashError(cause instanceof Error ? cause.message : "Could not restore files");
    }
  }

  function toggleSelection(name: string) {
    setSelectedNames((current) => current.includes(name) ? current.filter((item) => item !== name) : [...current, name]);
  }

  async function deleteSelected() {
    const targets = rows.filter((row) => selectedNames.includes(row.name));
    if (!targets.length) return;
    const totalBytes = targets.reduce((total, row) => total + row.size, 0);
    setDeleteDialogOpen(false);
    setDeleteProgress({ total: targets.length, completed: 0, failed: 0, bytes: 0, totalBytes });
    let moved = 0;
    let failed = 0;
    let cleanedBytes = 0;
    for (const row of targets) {
      try {
        await request(objectUrl(row.name), { method: "DELETE" });
        moved += 1;
        cleanedBytes += row.size;
        setDeleteProgress((current) => current ? { ...current, completed: current.completed + 1, bytes: cleanedBytes } : current);
      } catch (_) {
        failed += 1;
        setDeleteProgress((current) => current ? { ...current, failed: current.failed + 1 } : current);
      }
    }
    setSelectMode(false);
    setSelectedNames([]);
    setDeleteProgress(null);
    setCleanupResult({ requested: targets.length, moved, failed, bytes: cleanedBytes });
    setPage(1);
    setPageCursors([null]);
    await loadPage(1, null);
    await onUserRefresh();
  }

  useEffect(() => {
    if (!cleanupResult) return;
    const timer = window.setTimeout(() => setCleanupResult(null), 5200);
    return () => window.clearTimeout(timer);
  }, [cleanupResult]);

  function goNext() {
    if (!nextAfter || loading) return;
    const targetPage = page + 1;
    const cursor = nextAfter;
    setPageCursors((current) => {
      const updated = [...current];
      updated[targetPage - 1] = cursor;
      return updated;
    });
    setPage(targetPage);
    void loadPage(targetPage, cursor);
  }

  function goPrevious() {
    if (page <= 1 || loading) return;
    const targetPage = page - 1;
    setPage(targetPage);
    void loadPage(targetPage, pageCursors[targetPage - 1] ?? null);
  }

  useEffect(() => {
    loadId.current += 1;
    loadAbort.current?.abort();
    setPage(1);
    setPageCursors([null]);
    const hasActiveFilter = search.trim() || prefix.trim() || minSize.trim() || maxSize.trim();
    const timer = window.setTimeout(() => void loadPage(1, null), hasActiveFilter ? 240 : 0);
    return () => window.clearTimeout(timer);
  }, [section, search, prefix, minSize, maxSize]);

  useEffect(() => () => {
    loadAbort.current?.abort();
    trashAbort.current?.abort();
  }, []);

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      const target = event.target as HTMLElement | null;
      const typing = target?.tagName === "INPUT" || target?.tagName === "TEXTAREA";
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setCommandOpen(true);
      } else if (event.key === "/" && !typing) {
        event.preventDefault();
        setCommandOpen(true);
      } else if (event.key === "Escape") {
        setCommandOpen(false);
      }
    }
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  useEffect(() => {
    if (!uploadItems.length) return;
    const hasActive = uploadItems.some((item) => item.state === "uploading");
    const hasFailure = uploadItems.some((item) => item.state === "error");
    if (hasActive || hasFailure) {
      setUploadFading(false);
      return;
    }
    const fadeTimer = window.setTimeout(() => setUploadFading(true), 2600);
    const dismissTimer = window.setTimeout(() => {
      setUploadItems([]);
      setUploadFading(false);
    }, 3100);
    return () => {
      window.clearTimeout(fadeTimer);
      window.clearTimeout(dismissTimer);
    };
  }, [uploadItems]);

  function updateUpload(id: string, patch: Partial<UploadItem>) {
    setUploadItems((items) =>
      items.map((item) => (item.id === id ? { ...item, ...patch } : item)),
    );
  }
  async function uploadOne(file: File, id: string) {
    let sessionId: string | null = null;
    try {
      const session = await request<{ session_id: string }>(
        "/v1/uploads/sessions",
        { method: "POST", body: JSON.stringify({ name: file.name }) },
      );
      sessionId = session.session_id;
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
      if (sessionId) {
        try {
          await request(`/v1/uploads/sessions/${encodeURIComponent(sessionId)}`, { method: "DELETE" });
        } catch (_) {
          // Preserve the original upload error in the queue.
        }
      }
      updateUpload(id, {
        state: "error",
        error: cause instanceof Error ? cause.message : "Upload failed",
      });
    }
  }
  async function uploadFiles(files: File[]) {
    setUploadFading(false);
    setUploadPanelOpen(true);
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
    setPage(1);
    setPageCursors([null]);
    await loadPage(1, null);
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
  const selectedNameSet = useMemo(() => new Set(selectedNames), [selectedNames]);
  const selectedSize = useMemo(() => rows.reduce((total, row) => total + (selectedNameSet.has(row.name) ? row.size : 0), 0), [rows, selectedNameSet]);
  const loadedPhotoCount = useMemo(() => rows.reduce((count, row) => count + (row.kind === "photo" ? 1 : 0), 0), [rows]);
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
                  {loadedPhotoCount || ""}
                </small>
              )}
            </button>
          ))}
        </nav>
        <button className={`side-link trash-link ${trashOpen ? "active" : ""}`} onClick={() => setTrashOpen(true)}>
          <Icon name="♢" />
          <span>Trash</span>
        </button>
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
        <StorageWidget user={user} className="sidebar-storage" />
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
            <StorageWidget user={user} className="header-storage" />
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
            <kbd role="button" tabIndex={0} onClick={() => setCommandOpen(true)} onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") setCommandOpen(true); }}>⌘ K</kbd>
          </div>
          <Button
            size="sm"
            variant={filtersOpen ? "default" : "outline"}
            onClick={() => setFiltersOpen(!filtersOpen)}
          >
            <Icon name="≡" /> Filters
          </Button>
          <Button
            size="sm"
            variant={selectMode ? "default" : "outline"}
            onClick={() => {
              setSelectMode((current) => !current);
              setSelectedNames([]);
            }}
          >
            {selectMode ? "Cancel selection" : "Delete multiple"}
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
        {selectMode && (
          <div className="selection-toolbar">
            <span><strong>{selectedNames.length}</strong> selected{selectedNames.length > 0 && ` · ${formatBytes(selectedSize)}`}</span>
            <div>
              <Button size="sm" variant="ghost" onClick={() => setSelectedNames([])} disabled={!selectedNames.length}>Clear</Button>
              <Button size="sm" variant="destructive" onClick={() => setDeleteDialogOpen(true)} disabled={!selectedNames.length}>Delete selected</Button>
            </div>
          </div>
        )}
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
        ) : view === "grid" ? (
          <TimelineGrid
            rows={visibleRows}
            refreshing={loading}
            onOpen={(row) => setSelected(row)}
            selecting={selectMode}
            selectedNames={selectedNameSet}
            onSelect={toggleSelection}
          />
        ) : (
          <div className={`desktop-list ${loading ? "is-refreshing" : ""}`} aria-busy={loading}>
            {visibleRows.map((row) => (
              <ObjectCard
                row={row}
                key={`${row.name}-${row.version}`}
                view={view}
                onOpen={() => setSelected(row)}
                selecting={selectMode}
                selected={selectedNameSet.has(row.name)}
                onSelect={toggleSelection}
              />
            ))}
          </div>
        )}
        {visibleRows.length > 0 && (
          <Pagination
            page={page}
            pageSize={120}
            hasPrevious={page > 1}
            hasNext={Boolean(nextAfter)}
            loading={loading}
            onPrevious={goPrevious}
            onNext={goNext}
          />
        )}
      </main>
      <MobileNav sections={sections} active={section} onNavigate={navigate} trashOpen={trashOpen} onTrash={() => setTrashOpen(true)} adminOpen={adminOpen} isAdmin={user.role === "admin"} onAdmin={() => setAdminOpen(true)} />
      {uploadItems.length > 0 && uploadPanelOpen && (
        <UploadPanel items={uploadItems} onClose={() => setUploadPanelOpen(false)} />
      )}
      <UploadStatusBar items={uploadItems} fading={uploadFading} onDetails={() => setUploadPanelOpen(true)} onDismiss={() => { setUploadItems([]); setUploadFading(false); setUploadPanelOpen(false); }} />
      {commandOpen && <CommandPalette section={section} search={search} view={view} sections={sections} onSearch={setSearch} onSection={navigate} onFilters={() => setFiltersOpen(true)} onToggleView={() => setView((current) => current === "grid" ? "list" : "grid")} onClose={() => setCommandOpen(false)} />}
      {selected && <Preview row={selected} onClose={() => setSelected(null)} onDeleted={(result) => { setSelected(null); setCleanupResult(result); setPage(1); setPageCursors([null]); void loadPage(1, null); void onUserRefresh(); if (trashOpen) void loadTrash(); }} />}
      {trashOpen && <TrashScreen rows={trashRows} loading={trashLoading} hasMore={trashNextAfter !== null} loadingMore={trashLoadingMore} onLoadMore={() => void loadMoreTrash()} error={trashError} onClose={() => setTrashOpen(false)} onRestore={(row) => void restoreTrash(row)} onPurge={(row) => void purgeTrash(row)} onRestoreAll={() => void restoreAllTrash()} onPurgeAll={() => void purgeTrash()} />}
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
      <AlertDialog
        open={deleteDialogOpen}
        title={`Move ${selectedNames.length} file${selectedNames.length === 1 ? "" : "s"} to Trash?`}
        description={<span>These files will be recoverable for 30 days. <strong>{formatBytes(selectedSize)}</strong> of logical quota will be released.</span>}
        confirmLabel="Move to Trash"
        onConfirm={() => void deleteSelected()}
        onCancel={() => setDeleteDialogOpen(false)}
      />
      {deleteProgress && <DeleteProgress progress={deleteProgress} />}
      {cleanupResult && <CleanupToast result={cleanupResult} onClose={() => setCleanupResult(null)} />}
    </div>
  );
}

function TimelineGrid({
  rows,
  refreshing,
  onOpen,
  selecting,
  selectedNames,
  onSelect,
}: {
  rows: LibraryObject[];
  refreshing: boolean;
  onOpen: (row: LibraryObject) => void;
  selecting: boolean;
  selectedNames: ReadonlySet<string>;
  onSelect: (name: string) => void;
}) {
  const buckets = useMemo(() => groupObjectsByTimeline(rows), [rows]);
  return (
    <div className={`timeline-library ${refreshing ? "is-refreshing" : ""}`} aria-busy={refreshing}>
      {buckets.map((bucket, index) => {
        const previous = buckets[index - 1];
        const showYear = !previous || previous.yearKey !== bucket.yearKey;
        const showMonth = showYear || previous.monthKey !== bucket.monthKey;
        return (
          <section className="timeline-day" key={bucket.dayKey}>
            {showYear && <h2 className="timeline-year">{bucket.yearLabel}</h2>}
            {showMonth && <h3 className="timeline-month">{bucket.monthLabel}</h3>}
            <div className="timeline-day-heading">
              <strong>{bucket.dayLabel}</strong>
              <small>{bucket.rows.length} item{bucket.rows.length === 1 ? "" : "s"}</small>
            </div>
            <div className="desktop-grid timeline-grid">
              {bucket.rows.map((row) => (
                <ObjectCard
                  row={row}
                  key={`${row.name}-${row.version}`}
                  view="grid"
                  onOpen={() => onOpen(row)}
                  selecting={selecting}
                  selected={selectedNames.has(row.name)}
                  onSelect={onSelect}
                />
              ))}
            </div>
          </section>
        );
      })}
    </div>
  );
}

function Pagination({
  page,
  pageSize,
  hasPrevious,
  hasNext,
  loading,
  onPrevious,
  onNext,
}: {
  page: number;
  pageSize: number;
  hasPrevious: boolean;
  hasNext: boolean;
  loading: boolean;
  onPrevious: () => void;
  onNext: () => void;
}) {
  return (
    <nav className="pagination" aria-label="Library pagination">
      <Button variant="outline" size="sm" disabled={!hasPrevious || loading} onClick={onPrevious}>
        ← Previous
      </Button>
      <span className="pagination-status" aria-live="polite">
        <strong>Page {page}</strong>
        <small>{pageSize} per page</small>
      </span>
      <Button variant="outline" size="sm" disabled={!hasNext || loading} onClick={onNext}>
        {loading ? "Loading…" : "Next →"}
      </Button>
    </nav>
  );
}

type ObjectCardProps = {
  row: LibraryObject;
  view: "grid" | "list";
  onOpen: () => void;
  selecting: boolean;
  selected: boolean;
  onSelect: (name: string) => void;
};

const ObjectCard = memo(function ObjectCard({
  row,
  view,
  onOpen,
  selecting,
  selected,
  onSelect,
}: ObjectCardProps) {
  const activate = () => selecting ? onSelect(row.name) : onOpen();
  const state = `${selecting ? " is-selecting" : ""}${selected ? " is-selected" : ""}`;
  if (view === "list")
    return (
      <button className={`object-row${state}`} aria-pressed={selecting ? selected : undefined} aria-label={selecting ? `${selected ? "Deselect" : "Select"} ${row.name}` : `Open ${row.name}`} onClick={activate}>
        {selecting && <span className="selection-check" aria-hidden="true">{selected ? "✓" : ""}</span>}
        <span className={`row-icon kind-${row.kind}`}>
          {kindIcon(row.kind)}
        </span>
        <span className="row-name">
          <strong>{row.name}</strong>
          <small>
            {row.kind} · {formatDate(timelineTimestamp(row))}
          </small>
        </span>
        <span>{formatBytes(row.size)}</span>
        <span className="row-date">{formatDate(timelineTimestamp(row))}</span>
        <span>→</span>
      </button>
    );
  return (
    <button className={`object-card${state}`} aria-pressed={selecting ? selected : undefined} aria-label={selecting ? `${selected ? "Deselect" : "Select"} ${row.name}` : `Open ${row.name}`} onClick={activate}>
      {selecting && <span className="selection-check selection-check-card" aria-hidden="true">{selected ? "✓" : ""}</span>}
      {row.kind === "photo" ? (
        <img src={thumbnailUrl(row.name)} loading="lazy" decoding="async" draggable={false} alt={row.name} />
      ) : row.kind === "video" ? (
        <div className="video-tile video-placeholder" aria-hidden="true">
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
          {formatBytes(row.size)} · {formatDate(timelineTimestamp(row))}
        </small>
      </div>
    </button>
  );
}, (previous, next) => previous.row === next.row
  && previous.view === next.view
  && previous.selecting === next.selecting
  && previous.selected === next.selected);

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
