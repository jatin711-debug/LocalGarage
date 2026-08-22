import { render } from "preact";
import { useEffect, useRef, useState } from "preact/hooks";
import { Badge, Button, Card, Input } from "./components/ui";
import type { AdminUser, LibraryObject, SessionUser } from "./shared/types";
import "./styles.css";

type Kind = import("./shared/types").LibraryKind;
type Row = LibraryObject;
type User = SessionUser;
type DiagnosticSnapshot = {
  status: string;
  next_lsn: number;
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
};

let csrfToken = "";

async function request(path: string, init?: RequestInit): Promise<any> {
  const method = (init?.method || "GET").toUpperCase();
  const headers: Record<string, string> = { "Content-Type": "application/json" };
  if (init?.headers) Object.assign(headers, init.headers);
  if (method !== "GET" && method !== "HEAD" && csrfToken) headers["X-CSRF-Token"] = csrfToken;
  const response = await fetch(path, { credentials: "same-origin", ...init, headers });
  if (!response.ok) {
    let message = response.status + " " + response.statusText;
    try {
      const body = await response.json();
      message = body.error || body.message || body.code || message;
    } catch (_) {}
    throw new Error(message);
  }
  return response.status === 204 ? null : response.json();
}

function bytes(value: number): string {
  if (value < 1024) return value + " B";
  const units = ["KB", "MB", "GB", "TB"];
  let current = value;
  let index = -1;
  while (current >= 1024 && index < units.length - 1) {
    current /= 1024;
    index++;
  }
  return current.toFixed(current >= 10 ? 0 : 1) + " " + units[index];
}

function quotaGb(value: number | null): string {
  return value === null ? "" : (value / (1024 ** 3)).toFixed(2).replace(/\.00$/, "");
}

function remainingBytes(usage: number, quota: number | null | undefined): number | null {
  return quota === null || quota === undefined ? null : Math.max(quota - usage, 0);
}

function usagePercent(usage: number, quota: number | null | undefined): number {
  return quota && quota > 0 ? Math.min((usage / quota) * 100, 100) : 0;
}

function formatDate(timestamp: number): string {
  if (!timestamp) return "Unknown date";
  return new Date(timestamp).toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    year: "numeric",
  });
}

function kindIcon(kind: string): string {
  return ({
    photo: "◉",
    video: "▶",
    audio: "◌",
    document: "▤",
    archive: "▧",
    code: "⌘",
  } as Record<string, string>)[kind] || "◇";
}

function ScreenLoader(props: { label: string }) {
  return <div class="screen-loader" role="status" aria-live="polite">
    <div class="screen-loader-card">
      <div class="screen-loader-spinner" aria-hidden="true" />
      <strong>{props.label}</strong>
      <span>Preparing your library…</span>
    </div>
  </div>;
}

function StorageSummary(props: {
  usage: number;
  quota: number | null | undefined;
  nodeCapacity?: number;
  nodeUsed?: number;
  nodeAvailable?: number;
  nodeLogicalUsage?: number;
  showNodeOverall?: boolean;
  compact?: boolean;
  class?: string;
}) {
  const hasQuota = props.quota !== null && props.quota !== undefined;
  const hasNodeStats = props.nodeCapacity !== undefined;
  if (!hasQuota && !hasNodeStats) {
    return <Card class={`storage-summary ${props.compact ? "storage-summary-compact" : ""} ${props.class || ""}`.trim()}>
      <div class="storage-summary-heading"><span>Storage</span><strong>Unlimited</strong></div>
      <div class="storage-summary-meta"><span>{bytes(props.usage)} used</span><span>No quota limit</span></div>
    </Card>;
  }
  const total = hasQuota ? props.quota! : props.nodeCapacity!;
  const used = hasQuota ? props.usage : props.nodeUsed ?? props.usage;
  const remaining = hasQuota ? remainingBytes(props.usage, props.quota) : props.nodeAvailable ?? 0;
  return <Card class={`storage-summary ${props.compact ? "storage-summary-compact" : ""} ${props.class || ""}`.trim()}>
    <div class="storage-summary-heading"><span>{hasQuota ? "Your quota" : "Device storage"}</span><strong>{hasQuota ? `${bytes(total)} allocated` : `${bytes(total)} total`}</strong></div>
    <div class="storage-progress"><span style={{ width: `${usagePercent(used, total)}%` }} /></div>
    <div class="storage-summary-meta"><span>{bytes(used)} {hasQuota ? "used by you" : "used on device"}</span><span>{bytes(remaining ?? 0)} {hasQuota ? "remaining" : "free"}</span></div>
    {props.showNodeOverall && <div class="storage-summary-overall"><span>All-user logical usage</span><strong>{bytes(props.nodeLogicalUsage ?? 0)}</strong></div>}
  </Card>;
}

function Login(props: { onLogin: (user: User) => void }) {
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  async function submit(event: SubmitEvent) {
    event.preventDefault();
    setBusy(true);
    setError("");
    try {
      const result = await request("/v1/auth/login", {
        method: "POST",
        body: JSON.stringify({ username, password }),
      });
      csrfToken = result.csrf_token || "";
      props.onLogin({
        account_id: result.account_id,
        username: result.username,
        role: result.role,
        scopes: [],
        csrf_token: csrfToken,
        must_change_password: !!result.must_change_password,
        quota_bytes: result.quota_bytes,
        usage_bytes: result.usage_bytes,
        node_capacity_bytes: result.node_capacity_bytes,
        node_used_bytes: result.node_used_bytes,
        node_available_bytes: result.node_available_bytes,
        node_logical_usage_bytes: result.node_logical_usage_bytes,
      });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Login failed");
    } finally {
      setBusy(false);
    }
  }
  return (
    <main class="login-shell">
      <Card class="login-card">
        <div class="brand-mark">LG</div>
        <p class="eyebrow">PRIVATE STORAGE</p>
        <h1>Your library, your machine.</h1>
        <p class="muted">Sign in to browse your files, photos, and videos.</p>
        <form onSubmit={submit}>
          <label>Username<Input value={username} onInput={(e) => setUsername((e.target as HTMLInputElement).value)} required /></label>
          <label>Password<Input type="password" value={password} onInput={(e) => setPassword((e.target as HTMLInputElement).value)} required /></label>
          {error && <p class="error">{error}</p>}
          <Button disabled={busy}>{busy ? "Signing in…" : "Sign in"}</Button>
        </form>
      </Card>
    </main>
  );
}

function PasswordReset(props: { user: User; onComplete: (user: User) => void; logout: () => void }) {
  const [password, setPassword] = useState("");
  const [confirmation, setConfirmation] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  async function submit(event: SubmitEvent) {
    event.preventDefault();
    if (password.length < 12) return setError("Use at least 12 characters.");
    if (password !== confirmation) return setError("Passwords do not match.");
    setBusy(true);
    setError("");
    try {
      const result = await request("/v1/auth/password", {
        method: "POST",
        body: JSON.stringify({ password }),
      });
      csrfToken = result.csrf_token || csrfToken;
      props.onComplete({ ...props.user, ...result, csrf_token: csrfToken, must_change_password: false });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not update password");
    } finally {
      setBusy(false);
    }
  }
  return (
    <main class="login-shell">
      <Card class="login-card reset-card">
        <Badge>FIRST LOGIN</Badge>
        <p class="eyebrow">SECURE YOUR ACCOUNT</p>
        <h1>Choose a new password.</h1>
        <p class="muted">The administrator’s temporary password can only be used once. Set a permanent password for {props.user.username}.</p>
        <form onSubmit={submit}>
          <label>New password<Input type="password" minLength={12} value={password} onInput={(e) => setPassword((e.target as HTMLInputElement).value)} required autoFocus /></label>
          <label>Confirm password<Input type="password" minLength={12} value={confirmation} onInput={(e) => setConfirmation((e.target as HTMLInputElement).value)} required /></label>
          {error && <p class="error">{error}</p>}
          <Button disabled={busy}>{busy ? "Saving…" : "Set password"}</Button>
          <Button type="button" variant="ghost" onClick={() => void request("/v1/auth/logout", { method: "POST" }).finally(props.logout)}>Sign out</Button>
        </form>
      </Card>
    </main>
  );
}

function Preview(props: { row: Row; close: () => void }) {
  const url = "/v1/objects/" + encodeURIComponent(props.row.name);
  return (
    <div class="modal-backdrop" onClick={props.close}>
      <section class="preview-modal" onClick={(e) => e.stopPropagation()}>
        <Button class="close-button" variant="ghost" onClick={props.close} aria-label="Close preview">×</Button>
        {props.row.kind === "photo" && <img class="preview-image" src={`/v1/thumbnails/${encodeURIComponent(props.row.name)}`} alt={props.row.name} />}
        {props.row.kind === "video" && <video class="preview-video" src={url} controls autoPlay />}
        {props.row.kind !== "photo" && props.row.kind !== "video" && <div class="file-preview"><div class="empty-icon">▤</div><h2>{props.row.name}</h2><p>{bytes(props.row.size)} · {props.row.kind}</p></div>}
        <footer class="preview-footer"><strong>{props.row.name}</strong><a class="ui-button ui-button-default ui-button-sm" href={url} download>Download</a></footer>
      </section>
    </div>
  );
}

function Admin(props: { close: () => void; currentUser: User }) {
  const [users, setUsers] = useState<AdminUser[]>([]);
  const [quotaInputs, setQuotaInputs] = useState<Record<string, string>>({});
  const [username, setUsername] = useState("");
  const [quota, setQuota] = useState("");
  const [temporaryPassword, setTemporaryPassword] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [diagnostic, setDiagnostic] = useState<DiagnosticSnapshot | null>(null);
  const [nodeStorage, setNodeStorage] = useState({
    capacity: props.currentUser.node_capacity_bytes ?? 0,
    used: props.currentUser.node_used_bytes ?? 0,
    available: props.currentUser.node_available_bytes ?? 0,
    logicalUsage: props.currentUser.node_logical_usage_bytes ?? 0,
  });

  async function load() {
    try {
      const [result, me] = await Promise.all([request("/v1/admin/users"), request("/v1/auth/me")]);
      const next = result as AdminUser[];
      setUsers(next);
      setQuotaInputs(Object.fromEntries(next.map((user) => [user.username, quotaGb(user.quota_bytes)])));
      setNodeStorage({
        capacity: me.node_capacity_bytes ?? 0,
        used: me.node_used_bytes ?? 0,
        available: me.node_available_bytes ?? 0,
        logicalUsage: me.node_logical_usage_bytes ?? 0,
      });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not load accounts");
    }
  }
  useEffect(() => { void load(); }, []);

  async function create(event: SubmitEvent) {
    event.preventDefault();
    setBusy(true);
    setError("");
    setTemporaryPassword("");
    try {
      const result = await request("/v1/admin/users", {
        method: "POST",
        body: JSON.stringify({
          username,
          role: "member",
          quota_bytes: quota.trim() ? Math.floor(Number(quota) * 1024 ** 3) : null,
        }),
      });
      setTemporaryPassword(result.temporary_password);
      setUsername("");
      setQuota("");
      await load();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not create account");
    } finally {
      setBusy(false);
    }
  }

  async function save(user: AdminUser) {
    setError("");
    try {
      const input = quotaInputs[user.username] ?? "";
      const numeric = input.trim() ? Number(input) : 0;
      if (!Number.isFinite(numeric) || numeric < 0) throw new Error("Quota must be a non-negative number");
      await request(`/v1/admin/users/${encodeURIComponent(user.username)}`, {
        method: "POST",
        body: JSON.stringify({ enabled: user.enabled, quota_bytes: input.trim() ? Math.floor(numeric * 1024 ** 3) : null, clear_quota: !input.trim() }),
      });
      await load();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not update account");
    }
  }

  async function toggle(user: AdminUser) {
    try {
      await request(`/v1/admin/users/${encodeURIComponent(user.username)}`, {
        method: "POST",
        body: JSON.stringify({ enabled: !user.enabled }),
      });
      await load();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not update account");
    }
  }

  async function inspectDiagnostics() {
    try {
      setDiagnostic(await request("/v1/system/diagnostics"));
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not load diagnostics");
    }
  }

  const totalUsage = users.reduce((total, user) => total + user.usage_bytes, 0);
  const totalAllocated = users.reduce((total, user) => total + (user.quota_bytes ?? 0), 0);
  const allocatedRemaining = Math.max(totalAllocated - totalUsage, 0);
  const unlimitedUsers = users.filter((user) => user.quota_bytes === null).length;

  return (
    <div class="modal-backdrop" onClick={props.close}>
      <section class="admin-modal" onClick={(e) => e.stopPropagation()}>
        <Button class="close-button" variant="ghost" onClick={props.close} aria-label="Close administration">×</Button>
        <p class="eyebrow">ADMINISTRATION</p>
        <h2>Accounts & storage</h2>
        <p class="muted">Provision private accounts and edit logical plaintext quotas. Physical deduplication stays shared across the node.</p>
        <div class="storage-summary-grid">
          <Card class="admin-stat"><span>Total users</span><strong>{users.length}</strong><small>{unlimitedUsers} unlimited</small></Card>
          <Card class="admin-stat"><span>Device capacity</span><strong>{bytes(nodeStorage.capacity)}</strong><small>{bytes(nodeStorage.available)} free · {bytes(nodeStorage.used)} used</small></Card>
          <Card class="admin-stat"><span>Allocated quotas</span><strong>{bytes(totalAllocated)}</strong><small>{bytes(allocatedRemaining)} allocated remaining</small></Card>
          <Card class="admin-stat"><span>All-user logical usage</span><strong>{bytes(nodeStorage.logicalUsage)}</strong><small>Across every library</small></Card>
        </div>
        <Card class="provision-card">
          <div class="section-heading"><div><h3>Create member</h3><p class="muted">A random one-time password is shown once after creation.</p></div><Badge>OWNER SCOPED</Badge></div>
          <form class="admin-form" onSubmit={create}>
            <label>Username<Input value={username} onInput={(e) => setUsername((e.target as HTMLInputElement).value)} placeholder="alice" required /></label>
            <label>Quota (GB)<Input type="number" min="0" step="0.01" value={quota} onInput={(e) => setQuota((e.target as HTMLInputElement).value)} placeholder="Optional" /></label>
            <Button disabled={busy}>{busy ? "Creating…" : "Create user"}</Button>
          </form>
          {temporaryPassword && <div class="secret-callout"><div><strong>Temporary password</strong><p>Copy this now. It will not be displayed again.</p><code>{temporaryPassword}</code></div><Button size="sm" variant="outline" onClick={() => void navigator.clipboard?.writeText(temporaryPassword)}>Copy</Button></div>}
        </Card>
        <Card class="diagnostics-card">
          <div class="section-heading"><div><h3>Node diagnostics</h3><p class="muted">Authoritative health and capacity from the daemon.</p></div><Button size="sm" variant="outline" onClick={() => void inspectDiagnostics()}>Refresh</Button></div>
          {diagnostic && <div class="diagnostics-grid"><span>Health<strong>{diagnostic.status}</strong></span><span>Journal<strong>LSN {diagnostic.next_lsn}</strong><small>{diagnostic.journal_segments} segments · {bytes(diagnostic.journal_bytes)} · recovery {diagnostic.recovery_state}</small></span><span>Capacity<strong>{bytes(diagnostic.physical_used_bytes)} used</strong><small>{bytes(diagnostic.physical_available_bytes)} free / {bytes(diagnostic.physical_capacity_bytes)} total</small></span><span>Integrity<strong>{diagnostic.corrupt_payloads ? diagnostic.corrupt_payloads + " corrupt" : "clean"}</strong><small>{diagnostic.stray_payloads} stray · {diagnostic.missing_payloads} missing · {diagnostic.durability}</small></span></div>}
        </Card>
        {error && <div class="error-banner">{error}</div>}
        <div class="user-table">
          <div class="user-row user-heading"><span>User</span><span>Usage / remaining</span><span>Quota</span><span>State</span><span /></div>
          {users.map((user) => <div class="user-row" key={user.id}>
            <div><strong>{user.username}</strong><small>{user.role}{user.must_change_password ? " · password reset pending" : ""}{user.username === props.currentUser.username ? " · current account" : ""}</small></div>
            <div class="usage-cell"><strong>{bytes(user.usage_bytes)}</strong><small>{user.quota_bytes === null ? "Unlimited" : `${bytes(remainingBytes(user.usage_bytes, user.quota_bytes) ?? 0)} remaining`}</small><div class="storage-progress"><span style={{ width: `${usagePercent(user.usage_bytes, user.quota_bytes)}%` }} /></div></div>
            <Input class="quota-input" type="number" min="0" step="0.01" value={quotaInputs[user.username] ?? ""} placeholder="Unlimited" onInput={(e) => setQuotaInputs({ ...quotaInputs, [user.username]: (e.target as HTMLInputElement).value })} />
            <Button size="sm" disabled={user.username === props.currentUser.username} title={user.username === props.currentUser.username ? "You cannot disable the account you are using" : undefined} variant={user.enabled ? "outline" : "default"} onClick={() => void toggle(user)}>{user.username === props.currentUser.username ? "Current" : user.enabled ? "Disable" : "Enable"}</Button>
            <Button size="sm" variant="ghost" onClick={() => void save(user)}>Save</Button>
          </div>)}
        </div>
      </section>
    </div>
  );
}

function LibraryItem(props: { row: Row; view: "grid" | "list"; open: () => void }) {
  const objectUrl = "/v1/objects/" + encodeURIComponent(props.row.name);
  if (props.view === "list") {
    return <button class="library-row" onClick={props.open}>
      <span class={`library-row-icon kind-${props.row.kind}`}>{kindIcon(props.row.kind)}</span>
      <span class="library-row-name"><strong title={props.row.name}>{props.row.name}</strong><small>{props.row.kind} · {formatDate(props.row.created_at_unix_ms)}</small></span>
      <span class="library-row-size">{bytes(props.row.size)}</span>
      <span class="library-row-date">{formatDate(props.row.created_at_unix_ms)}</span>
      <span class="library-row-arrow">→</span>
    </button>;
  }
  return <button class="library-card" onClick={props.open}>
    {props.row.kind === "photo" ? <img src={`/v1/thumbnails/${encodeURIComponent(props.row.name)}`} loading="lazy" alt={props.row.name} /> :
      props.row.kind === "video" ? <div class="library-card-media"><video src={objectUrl} preload="metadata" muted /><span class="play-mark">▶</span></div> :
      <div class={`library-card-file kind-${props.row.kind}`}><span>{kindIcon(props.row.kind)}</span><small>{props.row.kind}</small></div>}
    <span class="library-card-footer"><strong title={props.row.name}>{props.row.name}</strong><small>{bytes(props.row.size)} · {formatDate(props.row.created_at_unix_ms)}</small></span>
  </button>;
}

function Library(props: { user: User; logout: () => void }) {
  const [kind, setKind] = useState<Kind>("all");
  const [search, setSearch] = useState("");
  const [rows, setRows] = useState<Row[]>([]);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  const [screenTransitioning, setScreenTransitioning] = useState(true);
  const [selected, setSelected] = useState<Row | null>(null);
  const [view, setView] = useState<"grid" | "list">("grid");
  const [admin, setAdmin] = useState(false);
  const [uploading, setUploading] = useState(0);
  const [storage, setStorage] = useState({
    usage: props.user.usage_bytes ?? 0,
    quota: props.user.quota_bytes,
    nodeCapacity: props.user.node_capacity_bytes,
    nodeUsed: props.user.node_used_bytes,
    nodeAvailable: props.user.node_available_bytes,
    nodeLogicalUsage: props.user.node_logical_usage_bytes,
  });
  const loadId = useRef(0);
  const sections: Array<[Kind, string, string]> = [
    ["all", "Library", "⌂"], ["photo", "Photos", "◉"], ["video", "Videos", "▶"],
    ["document", "Documents", "▤"], ["audio", "Audio", "◌"], ["archive", "Archives", "▧"],
  ];
  async function load() {
    const id = ++loadId.current;
    setLoading(true);
    try {
      const params = new URLSearchParams({ limit: "120" });
      if (kind !== "all") params.set("kind", kind);
      if (search.trim()) params.set("q", search.trim());
      const result = await request("/v1/objects?" + params.toString());
      if (id !== loadId.current) return;
      setRows(result.objects || []);
      setError("");
    } catch (cause) {
      if (id === loadId.current) setError(cause instanceof Error ? cause.message : "Could not load library");
    } finally {
      if (id === loadId.current) {
        setLoading(false);
        setScreenTransitioning(false);
      }
    }
  }

  function navigate(nextKind: Kind) {
    if (nextKind === kind) return;
    loadId.current += 1;
    setLoading(true);
    setScreenTransitioning(true);
    setSelected(null);
    setKind(nextKind);
  }

  useEffect(() => {
    const timer = window.setTimeout(() => void load(), 180);
    return () => window.clearTimeout(timer);
  }, [kind, search]);
  async function upload(event: Event) {
    const input = event.target as HTMLInputElement;
    const files = Array.from(input.files || []);
    setUploading(files.length);
    for (const file of files) {
      try {
        const session = await request("/v1/uploads/sessions", { method: "POST", body: JSON.stringify({ name: file.name }) });
        const chunkSize = 4 * 1024 * 1024;
        let sequence = 0;
        for (let offset = 0; offset < file.size; offset += chunkSize) {
          const chunk = file.slice(offset, Math.min(offset + chunkSize, file.size));
          await request(`/v1/uploads/sessions/${encodeURIComponent(session.session_id)}/chunks/${sequence}`, {
            method: "PUT", headers: { "Content-Type": file.type || "application/octet-stream" }, body: chunk,
          });
          sequence++;
        }
        await request(`/v1/uploads/sessions/${encodeURIComponent(session.session_id)}/commit`, { method: "POST" });
      } catch (cause) {
        setError(file.name + ": " + (cause instanceof Error ? cause.message : "upload failed"));
      }
    }
    setUploading(0);
    input.value = "";
    await load();
    try {
      const me = await request("/v1/auth/me");
      setStorage({
        usage: me.usage_bytes ?? 0,
        quota: me.quota_bytes,
        nodeCapacity: me.node_capacity_bytes,
        nodeUsed: me.node_used_bytes,
        nodeAvailable: me.node_available_bytes,
        nodeLogicalUsage: me.node_logical_usage_bytes,
      });
    } catch (_) {}
  }
  const title = sections.find((section) => section[0] === kind)?.[1] || "Library";
  return <div class="app-shell">
    <aside class="sidebar">
      <div class="brand"><span class="brand-mark small">LG</span><span>LocalGarage</span></div>
      <nav>{sections.map((section) => <button class={kind === section[0] ? "nav-item active" : "nav-item"} onClick={() => navigate(section[0])}><span>{section[2]}</span>{section[1]}</button>)}</nav>
      {props.user.role === "admin" && <button class="nav-item admin-link" onClick={() => setAdmin(true)}><span>⚙</span>Admin</button>}
      <div class="sidebar-footer"><span class="avatar">{props.user.username.slice(0, 1).toUpperCase()}</span><span class="user-name">{props.user.username}</span><Button class="icon-button" variant="ghost" onClick={() => void request("/v1/auth/logout", { method: "POST" }).finally(props.logout)}>↪</Button></div>
    </aside>
    <main class="content">
      <header class="topbar"><div><p class="eyebrow">PRIVATE LIBRARY</p><h1>{title}</h1></div><div class="topbar-actions"><StorageSummary usage={storage.usage} quota={storage.quota} nodeCapacity={storage.nodeCapacity} nodeUsed={storage.nodeUsed} nodeAvailable={storage.nodeAvailable} nodeLogicalUsage={storage.nodeLogicalUsage} showNodeOverall={props.user.role === "admin"} compact /><label class="upload-button">＋ Upload<input type="file" multiple onChange={upload} /></label></div></header>
       <section class="toolbar"><div class="search-box">⌕<Input value={search} onInput={(e) => setSearch((e.target as HTMLInputElement).value)} placeholder="Search your library" /></div><span class="toolbar-meta">{rows.length} loaded</span><div class="view-toggle" role="group" aria-label="Library view"><Button size="sm" variant={view === "grid" ? "default" : "ghost"} aria-pressed={view === "grid"} onClick={() => setView("grid")} title="Grid view">▦</Button><Button size="sm" variant={view === "list" ? "default" : "ghost"} aria-pressed={view === "list"} onClick={() => setView("list")} title="List view">☷</Button></div></section>
       {uploading > 0 && <div class="upload-strip">Uploading {uploading} file{uploading === 1 ? "" : "s"}…</div>}
       {loading && rows.length > 0 && <div class="refresh-strip" role="status"><span class="mini-spinner" />Refreshing {title.toLowerCase()}…</div>}
       {error && <div class="error-banner">{error}</div>}
       {loading && rows.length === 0 ? <div class="loading-grid">{Array.from({ length: 8 }, (_, index) => <div class="skeleton" key={index} />)}</div> : rows.length === 0 ? <div class="empty-state"><div class="empty-icon">⌁</div><h2>Nothing here yet</h2><p>Upload something to start building your private library.</p></div> :
         <div class={`${view === "grid" ? "library-grid" : "library-list"} ${loading ? "is-refreshing" : ""}`} aria-busy={loading}>{rows.map((row) => <LibraryItem key={`${row.name}-${row.version}`} row={row} view={view} open={() => setSelected(row)} />)}</div>}
    </main>
    {selected && <Preview row={selected} close={() => setSelected(null)} />}
    {admin && <Admin close={() => setAdmin(false)} currentUser={props.user} />}
    {screenTransitioning && loading && <ScreenLoader label={`Loading ${title.toLowerCase()}`} />}
  </div>;
}

function Root() {
  const [user, setUser] = useState<User | null>(null);
  const [loading, setLoading] = useState(true);
  useEffect(() => {
    void request("/v1/auth/me").then((result) => {
      csrfToken = result.csrf_token || "";
      setUser(result);
    }).catch(() => setUser(null)).finally(() => setLoading(false));
  }, []);
  if (loading) return <div class="empty-state"><div class="spinner" />Connecting…</div>;
  if (!user) return <Login onLogin={setUser} />;
  if (user.must_change_password) return <PasswordReset user={user} onComplete={setUser} logout={() => { csrfToken = ""; setUser(null); }} />;
  return <Library user={user} logout={() => { csrfToken = ""; setUser(null); }} />;
}

render(<Root />, document.getElementById("app")!);
