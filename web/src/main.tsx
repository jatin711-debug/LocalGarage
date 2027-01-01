import { render } from "preact";
import type { ComponentChildren } from "preact";
import { useEffect, useMemo, useRef, useState } from "preact/hooks";
import { AlertDialog, Badge, Button, Icon, Input, Logo } from "./components/ui";
import type { IconName } from "./components/ui";
import type { AdminUser, LibraryObject, SearchMode, SearchStatus, SessionUser, TrashObject } from "./shared/types";
import { DATE_RETRIES, DATE_RETRY_MS, groupObjectsByTimeline, timelineTimestamp } from "./shared/timeline";
import { nextSearchMode, objectApiUrl, runPool, SEARCH_MODE_LABELS, SMART_TAG_META, thumbnailApiUrl, uploadSingleFile } from "./shared/helpers";
import { checkSessionKept, endsSession, randomId, responseError, SESSION_ENDED } from "./shared/http";
import { restoreVersionInit, VERSIONS_NOTE, versionTime, versionsUrl } from "./shared/versions";
import type { FileVersion, VersionsResponse } from "./shared/versions";
import { appendTrashPage, bulkTrashDescription, bulkTrashTitle, nextTrashCursor, trashCountLabel, trashPageUrl } from "./shared/trash";
import type { PeopleResponse } from "./shared/people";
import { PeopleScreen, PersonBar, PhotoWithFaces } from "./components/people";
import "./styles.css";

type Kind = import("./shared/types").LibraryKind;
type Row = LibraryObject;
type User = SessionUser;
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
  journal_segments: number;
  journal_bytes: number;
  recovery_state: string;
  physical_capacity_bytes: number;
  physical_used_bytes: number;
  physical_available_bytes: number;
  corrupt_payloads: number;
  missing_payloads: number;
  stray_payloads: number;
  /** Closed journal segments the last scrub could not read to their end. */
  damaged_journal_segments: number;
  /** When the scrub behind these counts finished; null if none has yet. */
  last_scrub_unix_ms: number | null;
  durability: string;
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

type StorageState = {
  usage: number;
  quota: number | null | undefined;
  nodeCapacity?: number | null;
  nodeUsed?: number | null;
  nodeAvailable?: number | null;
  nodeLogicalUsage?: number | null;
};

let csrfToken = "";
const dateFormatter = new Intl.DateTimeFormat(undefined, {
  month: "short",
  day: "numeric",
  year: "numeric",
});

function isAbortError(cause: unknown): boolean {
  return cause instanceof DOMException && cause.name === "AbortError";
}

/** Set by `Root`, which shows the sign-in page. */
let onSessionEnded = () => {};

async function request(path: string, init?: RequestInit): Promise<any> {
  const method = (init?.method || "GET").toUpperCase();
  const headers: Record<string, string> = { "Content-Type": "application/json" };
  if (init?.headers) Object.assign(headers, init.headers);
  if (method !== "GET" && method !== "HEAD" && csrfToken) headers["X-CSRF-Token"] = csrfToken;
  const response = await fetch(path, { credentials: "same-origin", ...init, headers });
  if (!response.ok) {
    if (endsSession(path, response.status)) onSessionEnded();
    throw await responseError(response);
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
  return dateFormatter.format(new Date(timestamp));
}

function kindIcon(kind: string): IconName {
  return ["photo", "video", "audio", "document", "archive", "code"].includes(kind) ? kind as IconName : "other";
}

const plural = (count: number, noun: string) => `${count} ${noun}${count === 1 ? "" : "s"}`;

function MobileNav(props: {
  sections: Array<[Kind, string, IconName]>;
  active: Kind;
  onNavigate: (kind: Kind) => void;
  trashOpen: boolean;
  onTrash: () => void;
  adminOpen: boolean;
  isAdmin: boolean;
  onAdmin: () => void;
  peopleActive: boolean;
  onPeople?: () => void;
  storage: ComponentChildren;
}) {
  const [moreOpen, setMoreOpen] = useState(false);
  const primary = props.sections.slice(0, 4);
  const secondary = props.sections.slice(4);
  const moreActive = moreOpen || props.peopleActive || props.trashOpen || props.adminOpen || secondary.some(([key]) => key === props.active);
  const closeMore = () => setMoreOpen(false);

  return <>
    <nav class="mobile-nav" aria-label="Mobile library navigation">
      {primary.map(([key, label, icon]) => <button type="button" class={`mobile-nav-item ${props.active === key && !props.peopleActive ? "active" : ""}`} aria-current={props.active === key && !props.peopleActive ? "page" : undefined} onClick={() => { closeMore(); props.onNavigate(key); }} key={key}>
        <Icon name={icon} /><small>{label === "Library" ? "Home" : label}</small>
      </button>)}
      <button type="button" class={`mobile-nav-item ${moreActive ? "active" : ""}`} aria-expanded={moreOpen} onClick={() => setMoreOpen((current) => !current)}>
        <Icon name="more" /><small>More</small>
      </button>
    </nav>
    {moreOpen && <>
      <button type="button" class="mobile-nav-backdrop" aria-label="Close navigation menu" onClick={closeMore} />
      <div class="mobile-nav-menu" role="dialog" aria-label="More navigation">
        <div class="mobile-nav-menu-heading"><h2>More</h2><Button class="icon-button" type="button" variant="ghost" onClick={closeMore} aria-label="Close navigation menu"><Icon name="close" /></Button></div>
          {props.onPeople && <button type="button" class={`nav-item ${props.peopleActive ? "active" : ""}`} onClick={() => { closeMore(); props.onPeople?.(); }}><Icon name="people" />People</button>}
          {secondary.map(([key, label, icon]) => <button type="button" class={`nav-item ${props.active === key ? "active" : ""}`} onClick={() => { closeMore(); props.onNavigate(key); }} key={key}>
            <Icon name={icon} />{label}
          </button>)}
          <button type="button" class={`nav-item ${props.trashOpen ? "active" : ""}`} onClick={() => { closeMore(); props.onTrash(); }}><Icon name="trash" />Trash</button>
          {props.isAdmin && <button type="button" class={`nav-item ${props.adminOpen ? "active" : ""}`} onClick={() => { closeMore(); props.onAdmin(); }}><Icon name="admin" />Admin</button>}
        {props.storage}
      </div>
    </>}
  </>;
}

function ScreenLoader(props: { label: string }) {
  return <div class="screen-loader" role="status" aria-live="polite">
    <div class="screen-loader-card"><div class="spinner" aria-hidden="true" /><strong>{props.label}</strong></div>
  </div>;
}

function DeleteProgress(props: { progress: DeleteProgressState }) {
  const { total, completed, failed, bytes: cleanedBytes, totalBytes } = props.progress;
  const percent = total ? Math.min(100, ((completed + failed) / total) * 100) : 0;
  return <div class="alert-dialog-backdrop" role="status" aria-live="polite">
    <section class="alert-dialog">
      <h2>Moving files to Trash</h2>
      <div class="storage-progress"><span style={{ width: `${percent}%` }} /></div>
      <p>{completed + failed} of {plural(total, "file")}, {bytes(cleanedBytes)} of {bytes(totalBytes)}</p>
      {failed > 0 && <p class="error">{plural(failed, "file")} could not be moved.</p>}
    </section>
  </div>;
}

function CleanupToast(props: { result: CleanupResult; onClose: () => void }) {
  const { moved, failed, bytes: size } = props.result;
  return <div class="cleanup-toast" role="status" aria-live="polite">
    <Icon name={failed ? "trash" : "check"} />
    <div class="cleanup-toast-copy"><strong>{failed ? "Some files were not moved" : "Moved to Trash"}</strong><span>{plural(moved, "file")}, {bytes(size)}</span>{failed > 0 && <small>{plural(failed, "file")} failed. You can try again.</small>}</div>
    <Button class="icon-button" size="sm" variant="ghost" onClick={props.onClose} aria-label="Dismiss cleanup summary"><Icon name="close" /></Button>
  </div>;
}

function CommandPalette(props: {
  kind: Kind;
  search: string;
  view: "grid" | "list";
  sections: Array<[Kind, string, IconName]>;
  onSearch: (value: string) => void;
  onKind: (value: Kind) => void;
  onToggleView: () => void;
  onClose: () => void;
}) {
  const [query, setQuery] = useState(props.search);
  const [activeIndex, setActiveIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);
  useEffect(() => inputRef.current?.focus(), []);

  const commands = [
    ...(query.trim() ? [{
      id: "search",
      label: `Search for “${query.trim()}”`,
      detail: "Apply server-side library search",
      icon: "search" as IconName,
      run: () => { props.onSearch(query.trim()); props.onClose(); },
    }] : []),
    ...props.sections.map(([key, label, icon]) => ({
      id: key,
      label: `Open ${label.toLowerCase()}`,
      detail: key === props.kind ? "Currently open" : "Switch library view",
      icon,
      run: () => { props.onKind(key); props.onClose(); },
    })),
    {
      id: "view",
      label: props.view === "grid" ? "Switch to list view" : "Switch to grid view",
      detail: "Change how your library is arranged",
      icon: (props.view === "grid" ? "list" : "grid") as IconName,
      run: () => { props.onToggleView(); props.onClose(); },
    },
  ];
  const normalizedQuery = query.trim().toLowerCase();
  const filtered = commands.filter((command) => !normalizedQuery || `${command.label} ${command.detail}`.toLowerCase().includes(normalizedQuery));
  useEffect(() => setActiveIndex((current) => filtered.length ? Math.min(current, filtered.length - 1) : 0), [query, filtered.length]);

  function onKeyDown(event: KeyboardEvent) {
    if (event.key === "Escape") { event.preventDefault(); props.onClose(); }
    else if (event.key === "ArrowDown") { event.preventDefault(); setActiveIndex((current) => filtered.length ? (current + 1) % filtered.length : 0); }
    else if (event.key === "ArrowUp") { event.preventDefault(); setActiveIndex((current) => filtered.length ? (current - 1 + filtered.length) % filtered.length : 0); }
    else if (event.key === "Enter") { event.preventDefault(); filtered[activeIndex]?.run(); }
  }

  return <div class="command-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) props.onClose(); }}>
    <section class="command-palette" role="dialog" aria-modal="true" aria-label="Library command palette" onMouseDown={(event) => event.stopPropagation()}>
      <div class="command-input-row"><Icon name="search" /><input ref={inputRef} value={query} onInput={(event) => setQuery((event.target as HTMLInputElement).value)} onKeyDown={onKeyDown} placeholder="Search files, views, and actions…" aria-label="Search commands" /></div>
      <div class="command-list scroll-fade-y" role="listbox" aria-label="Commands">
        {filtered.length ? filtered.map((command, index) => <button class={`command-item ${index === activeIndex ? "active" : ""}`} type="button" role="option" aria-selected={index === activeIndex} onMouseEnter={() => setActiveIndex(index)} onClick={command.run} key={command.id}><Icon name={command.icon} /><strong>{command.label}</strong><small>{command.detail}</small></button>) : <div class="command-empty">No matching actions.</div>}
      </div>
    </section>
  </div>;
}

function StorageSummary(props: { storage: StorageState; showNodeOverall: boolean }) {
  const { usage, quota, nodeCapacity, nodeUsed, nodeAvailable, nodeLogicalUsage } = props.storage;
  const hasQuota = quota !== null && quota !== undefined;
  const total = hasQuota ? quota : nodeCapacity;
  const used = hasQuota ? usage : nodeUsed ?? usage;
  const free = hasQuota ? remainingBytes(usage, quota) : nodeAvailable;
  return <div class="storage-summary">
    {total == null ? <p>{bytes(usage)} used, no limit</p> : <>
      <strong>{bytes(free ?? 0)} free</strong>
      <div class="storage-progress"><span style={{ width: `${usagePercent(used, total)}%` }} /></div>
      <p>{bytes(used)} of {bytes(total)} used {hasQuota ? "by you" : "on this device"}</p>
      {props.showNodeOverall && <p>{bytes(nodeLogicalUsage ?? 0)} stored by everyone</p>}
    </>}
  </div>;
}

function LoginFrame(props: { children: ComponentChildren }) {
  return <main class="login-shell">
    <section class="login-door">
      <h1>Your files, on your own machine.</h1>
      <p>Photos, documents and backups stay on hardware you control.</p>
    </section>
    <section class="login-side"><div class="login-card"><Logo />{props.children}</div></section>
  </main>;
}

function Login(props: { notice: string; onLogin: (user: User) => void }) {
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
      await checkSessionKept(request);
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
    <LoginFrame>
        <h2>Sign in to LocalGarage</h2>
        {props.notice && !error && <p class="muted" role="status">{props.notice}</p>}
        <form onSubmit={submit}>
          <label>Username<Input value={username} onInput={(e) => setUsername((e.target as HTMLInputElement).value)} required /></label>
          <label>Password<Input type="password" value={password} onInput={(e) => setPassword((e.target as HTMLInputElement).value)} required /></label>
          {error && <p class="error">{error}</p>}
          <Button disabled={busy}>{busy ? "Signing in…" : "Sign in"}</Button>
        </form>
    </LoginFrame>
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
    <LoginFrame>
        <h2>Choose a new password</h2>
        <p class="muted">The administrator’s temporary password can only be used once. Set a permanent password for {props.user.username}.</p>
        <form onSubmit={submit}>
          <label>New password<Input type="password" minLength={12} value={password} onInput={(e) => setPassword((e.target as HTMLInputElement).value)} required autoFocus /></label>
          <label>Confirm password<Input type="password" minLength={12} value={confirmation} onInput={(e) => setConfirmation((e.target as HTMLInputElement).value)} required /></label>
          {error && <p class="error">{error}</p>}
          <Button disabled={busy}>{busy ? "Saving…" : "Set password"}</Button>
          <Button type="button" variant="ghost" onClick={() => void request("/v1/auth/logout", { method: "POST" }).finally(props.logout)}>Sign out</Button>
        </form>
    </LoginFrame>
  );
}

function TrashScreen(props: {
  rows: TrashObject[];
  loading: boolean;
  hasMore: boolean;
  loadingMore: boolean;
  loadMore: () => void;
  error: string;
  close: () => void;
  restore: (row: TrashObject) => void;
  purge: (row: TrashObject) => void;
  restoreAll: () => void;
  purgeAll: () => void;
}) {
  const [confirmation, setConfirmation] = useState<"restore-all" | "purge-all" | TrashObject | null>(null);
  const confirmAction = () => {
    const action = confirmation;
    setConfirmation(null);
    if (action === "restore-all") props.restoreAll();
    else if (action === "purge-all") props.purgeAll();
    else if (action) props.purge(action);
  };
  return <div class="modal-backdrop" onClick={props.close}>
    <section class="trash-modal" onClick={(event) => event.stopPropagation()}>
      <Button class="close-button" variant="ghost" onClick={props.close} aria-label="Close trash"><Icon name="close" /></Button>
      <div class="section-heading"><div><h2>Trash</h2><p class="muted">Files are deleted for good after 30 days.</p></div><Badge>{trashCountLabel(props.rows.length, props.hasMore)}</Badge></div>
      <div class="trash-actions"><Button size="sm" variant="outline" disabled={!props.rows.length || props.loading} onClick={() => setConfirmation("restore-all")}>Restore all in Trash</Button><Button size="sm" variant="destructive" disabled={!props.rows.length || props.loading} onClick={() => setConfirmation("purge-all")}>Delete all in Trash forever</Button></div>
      {props.error && <div class="error-banner">{props.error}</div>}
      {props.loading ? <div class="trash-loading"><div class="spinner" />Loading deleted files…</div> : props.rows.length ? <div class="trash-list">{props.rows.map((row) => <div class="trash-row" key={`${row.name}-${row.version}`}><Icon name={kindIcon(row.kind)} /><div class="trash-copy"><strong title={row.name}>{row.name}</strong><small>{bytes(row.size)}, deleted {formatDate(row.deleted_at_unix_ms)}, kept until {formatDate(row.expires_at_unix_ms)}</small></div><div class="trash-row-actions"><Button size="sm" variant="outline" onClick={() => props.restore(row)}>Restore</Button><Button size="sm" variant="ghost" onClick={() => setConfirmation(row)}>Delete forever</Button></div></div>)}{props.hasMore && <div class="trash-more"><Button size="sm" variant="outline" disabled={props.loadingMore} onClick={props.loadMore}>{props.loadingMore ? "Loading…" : "Load more"}</Button></div>}</div> : <div class="empty-state"><Icon name="trash" /><h3>Trash is empty</h3><p>Deleted files will appear here for 30 days.</p></div>}
      <AlertDialog
        open={confirmation !== null}
        title={confirmation === "restore-all" || confirmation === "purge-all" ? bulkTrashTitle(confirmation) : "Delete forever?"}
        description={confirmation === "restore-all" || confirmation === "purge-all" ? bulkTrashDescription(confirmation, props.rows.length, props.hasMore) : `“${confirmation?.name || "This file"}” will be permanently removed. This cannot be undone.`}
        confirmLabel={confirmation === "restore-all" ? "Restore all" : confirmation === "purge-all" ? "Delete all forever" : "Delete forever"}
        confirmVariant={confirmation === "restore-all" ? "default" : "destructive"}
        busy={props.loading}
        onConfirm={confirmAction}
        onCancel={() => setConfirmation(null)}
      />
    </section>
  </div>;
}

/** What the file contained before it was overwritten. */
function Versions(props: { name: string; restored: () => void }) {
  const [rows, setRows] = useState<FileVersion[] | null>(null);
  const [next, setNext] = useState<number | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  async function run(action: () => Promise<void>) {
    setBusy(true);
    setError("");
    try {
      await action();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not load earlier versions");
    }
    setBusy(false);
  }
  const load = (before: number | null) => run(async () => {
    const page: VersionsResponse = await request(versionsUrl(props.name, before));
    setRows((shown) => [...(before === null ? [] : shown ?? []), ...page.versions.filter((row) => !row.current)]);
    setNext(page.next_before);
  });
  useEffect(() => { void load(null); }, [props.name]);

  return <section class="versions" aria-label="Earlier versions">
    <p class="muted">{VERSIONS_NOTE}</p>
    {error && <div class="error-banner">{error}</div>}
    {rows === null ? !error && <p class="muted">Loading…</p> : !rows.length && <p class="muted">There are no earlier versions.</p>}
    {rows?.map((row) => <div class="version-row" key={row.version}>
      <span>{versionTime(row.created_at_unix_ms)}<small>{bytes(row.size)}, kept until {formatDate(row.expires_at_unix_ms ?? 0)}</small></span>
      <a class="ui-button ui-button-outline ui-button-sm" href={`${objectApiUrl(props.name)}?version=${row.version}`} download>Download</a>
      <Button size="sm" variant="outline" disabled={busy} onClick={() => void run(async () => {
        await request("/v1/versions/restore", restoreVersionInit(props.name, row.version));
        props.restored();
      })}>Restore</Button>
    </div>)}
    {next !== null && <Button size="sm" variant="outline" disabled={busy} onClick={() => void load(next)}>Show more</Button>}
  </section>;
}

function Preview(props: {
  row: Row;
  index: number;
  total: number;
  onPrev: () => void;
  onNext: () => void;
  close: () => void;
  deleted: (result: CleanupResult) => void;
  restored: () => void;
  people: PeopleResponse | null;
  peopleChanged: () => void;
}) {
  const [versionsOpen, setVersionsOpen] = useState(false);
  const url = objectApiUrl(props.row.name);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [confirmOpen, setConfirmOpen] = useState(false);

  useEffect(() => {
    function onKey(event: KeyboardEvent) {
      if (confirmOpen || event.target instanceof HTMLInputElement) return;
      if (event.key === "Escape") props.close();
      else if (event.key === "ArrowLeft" && props.total > 1) props.onPrev();
      else if (event.key === "ArrowRight" && props.total > 1) props.onNext();
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [confirmOpen, props.total, props.onPrev, props.onNext, props.close]);

  async function deleteObject() {
    setConfirmOpen(false);
    setBusy(true);
    setError("");
    try {
      await request(url, { method: "DELETE" });
      props.deleted({ requested: 1, moved: 1, failed: 0, bytes: props.row.size });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not move file to Trash");
      setBusy(false);
    }
  }
  return (
    <div class="modal-backdrop" onClick={props.close}>
      <section class="preview-modal" onClick={(e) => { if (e.target !== e.currentTarget) e.stopPropagation(); }}>
        <Button class="close-button" variant="ghost" onClick={props.close} aria-label="Close preview"><Icon name="close" /></Button>
        {props.total > 1 && <>
          <button type="button" class="lightbox-nav lightbox-prev" onClick={props.onPrev} aria-label="Previous file"><Icon name="left" /></button>
          <button type="button" class="lightbox-nav lightbox-next" onClick={props.onNext} aria-label="Next file"><Icon name="right" /></button>
        </>}
        {props.row.kind === "photo" && props.people?.active && <PhotoWithFaces key={props.row.name} photo={props.row.name} src={url} people={props.people.people} request={request} onChanged={props.peopleChanged} />}
        {props.row.kind === "photo" && !props.people?.active && <img class="preview-image" src={url} decoding="async" alt={props.row.name} />}
        {props.row.kind === "video" && <video class="preview-video" src={url} controls autoPlay playsInline preload="metadata" />}
        {props.row.kind !== "photo" && props.row.kind !== "video" && <div class="file-preview"><Icon name={kindIcon(props.row.kind)} /><h2>{props.row.name}</h2><p>This file has no preview. Download it to open it.</p></div>}
        {error && <div class="error-banner">{error}</div>}
        <footer class="preview-footer">
          <div class="preview-meta">
            <strong>{props.row.name}</strong>
            <small>
              {[props.total > 1 && `${props.index + 1} of ${props.total}`, bytes(props.row.size), formatDate(timelineTimestamp(props.row)), ...props.row.tags ?? []].filter(Boolean).join(", ")}
            </small>
          </div>
          <div class="preview-actions">{props.row.version > 1 && <Button size="sm" variant="outline" aria-expanded={versionsOpen} onClick={() => setVersionsOpen(!versionsOpen)}>Earlier versions</Button>}<a class="ui-button ui-button-default ui-button-sm" href={url} download>Download</a><Button size="sm" variant="destructive" disabled={busy} onClick={() => setConfirmOpen(true)}>{busy ? "Moving…" : "Delete"}</Button></div>
        </footer>
        {versionsOpen && <Versions key={props.row.name} name={props.row.name} restored={props.restored} />}
      </section>
      <AlertDialog open={confirmOpen} title="Move file to Trash?" description={`“${props.row.name}” will be recoverable for 30 days before automatic purge.`} confirmLabel="Move to Trash" busy={busy} onConfirm={() => void deleteObject()} onCancel={() => setConfirmOpen(false)} />
    </div>
  );
}

function Admin(props: { close: () => void; currentUser: User; onSearchRefresh?: () => void }) {
  const [users, setUsers] = useState<AdminUser[]>([]);
  const [quotaInputs, setQuotaInputs] = useState<Record<string, string>>({});
  const [username, setUsername] = useState("");
  const [quota, setQuota] = useState("");
  const [temporaryPassword, setTemporaryPassword] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [reindexing, setReindexing] = useState(false);
  const [searchStatus, setSearchStatus] = useState<SearchStatus | null>(null);
  const [diagnostic, setDiagnostic] = useState<DiagnosticSnapshot | null>(null);
  const [nodeStorage, setNodeStorage] = useState({
    capacity: props.currentUser.node_capacity_bytes ?? 0,
    used: props.currentUser.node_used_bytes ?? 0,
    available: props.currentUser.node_available_bytes ?? 0,
    logicalUsage: props.currentUser.node_logical_usage_bytes ?? 0,
  });

  async function load() {
    try {
      const [result, me, status] = await Promise.all([
        request("/v1/admin/users"),
        request("/v1/auth/me"),
        request("/v1/search/status").catch(() => null),
      ]);
      const next = result as AdminUser[];
      setUsers(next);
      setSearchStatus(status);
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

  async function triggerReindex() {
    setReindexing(true);
    setError("");
    try {
      const res = await request("/v1/search/reindex", { method: "POST", body: JSON.stringify({ sync_batch: 32 }) });
      if (res?.status) setSearchStatus(res.status);
      props.onSearchRefresh?.();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not reindex semantic search");
    } finally {
      setReindexing(false);
    }
  }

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
        <Button class="close-button" variant="ghost" onClick={props.close} aria-label="Close administration"><Icon name="close" /></Button>
        <div><h1>Administration</h1><p class="muted">Accounts, storage limits and the health of this device.</p></div>
        <div class="storage-summary-grid">
          <div class="stat"><span>Total users</span><strong>{users.length}</strong><small>{unlimitedUsers} unlimited</small></div>
          <div class="stat"><span>Device capacity</span><strong>{bytes(nodeStorage.capacity)}</strong><small>{bytes(nodeStorage.available)} free, {bytes(nodeStorage.used)} used</small></div>
          <div class="stat"><span>Allocated quotas</span><strong>{bytes(totalAllocated)}</strong><small>{bytes(allocatedRemaining)} allocated remaining</small></div>
          <div class="stat"><span>All-user logical usage</span><strong>{bytes(nodeStorage.logicalUsage)}</strong><small>Across every library</small></div>
        </div>
        <section class="admin-section">
          <div class="section-heading"><div><h3>Create member</h3><p class="muted">A random one-time password is shown once after creation.</p></div></div>
          <form class="admin-form" onSubmit={create}>
            <label>Username<Input value={username} onInput={(e) => setUsername((e.target as HTMLInputElement).value)} placeholder="alice" required /></label>
            <label>Quota (GB)<Input type="number" min="0" step="0.01" value={quota} onInput={(e) => setQuota((e.target as HTMLInputElement).value)} placeholder="Optional" /></label>
            <Button disabled={busy}>{busy ? "Creating…" : "Create user"}</Button>
          </form>
          {temporaryPassword && <div class="secret-callout"><div><strong>Temporary password</strong><p>Copy this now. It will not be displayed again.</p><code>{temporaryPassword}</code></div><Button size="sm" variant="outline" onClick={() => void navigator.clipboard?.writeText(temporaryPassword)}>Copy</Button></div>}
        </section>
        {searchStatus && <section class="admin-section">
          <div class="section-heading"><div><h3>Semantic search (Embedder)</h3><p class="muted">{searchStatus.active ? `${searchStatus.model}, ${searchStatus.indexed_count} of ${searchStatus.total_count} files indexed` : searchStatus.encrypted_blocked ? "Paused on encrypted vault (pass --embedder-allow-encrypted)" : "Optional HTTP embedder not configured (--embedder-url)"}</p></div>{searchStatus.active && <Button size="sm" variant="outline" disabled={reindexing} onClick={() => void triggerReindex()}>{reindexing ? "Indexing…" : "Reindex now"}</Button>}</div>
          {searchStatus.last_error && <p class="error">{searchStatus.last_error}</p>}
        </section>}
        <section class="admin-section">
          <div class="section-heading"><div><h3>Node diagnostics</h3><p class="muted">Authoritative health and capacity from the daemon.</p></div><Button size="sm" variant="outline" onClick={() => void inspectDiagnostics()}>Refresh</Button></div>
          {diagnostic && <div class="diagnostics-grid"><div class="stat">Health<strong>{diagnostic.status}</strong></div><div class="stat">Journal<strong>LSN {diagnostic.next_lsn}</strong><small>{diagnostic.journal_segments} segments, {bytes(diagnostic.journal_bytes)}, recovery {diagnostic.recovery_state}</small></div><div class="stat">Capacity<strong>{bytes(diagnostic.physical_used_bytes)} used</strong><small>{bytes(diagnostic.physical_available_bytes)} free / {bytes(diagnostic.physical_capacity_bytes)} total</small></div><div class="stat">Integrity<strong>{diagnostic.corrupt_payloads ? diagnostic.corrupt_payloads + " corrupt" : diagnostic.last_scrub_unix_ms ? "clean" : "not checked yet"}</strong><small>{diagnostic.stray_payloads} stray, {diagnostic.missing_payloads} missing, {diagnostic.durability}</small></div></div>}
        </section>
        {error && <div class="error-banner">{error}</div>}
        <div class="user-table">
          <div class="user-row user-heading"><span>User</span><span>Usage / remaining</span><span>Quota</span><span>State</span><span /></div>
          {users.map((user) => <div class="user-row" key={user.id}>
            <div><strong>{user.username}</strong><small>{user.role}{user.deleted ? ", deleted" : user.must_change_password ? ", password reset pending" : ""}{user.username === props.currentUser.username ? ", current account" : ""}</small></div>
            <div class="usage-cell"><strong>{bytes(user.usage_bytes)}</strong><small>{user.quota_bytes === null ? "Unlimited" : `${bytes(remainingBytes(user.usage_bytes, user.quota_bytes) ?? 0)} remaining`}</small><div class="storage-progress"><span style={{ width: `${usagePercent(user.usage_bytes, user.quota_bytes)}%` }} /></div></div>
            <Input class="quota-input" type="number" min="0" step="0.01" value={quotaInputs[user.username] ?? ""} placeholder="Unlimited" onInput={(e) => setQuotaInputs({ ...quotaInputs, [user.username]: (e.target as HTMLInputElement).value })} />
            <Button size="sm" disabled={user.deleted || user.username === props.currentUser.username} title={user.username === props.currentUser.username ? "You cannot disable the account you are using" : undefined} variant={user.enabled ? "outline" : "default"} onClick={() => void toggle(user)}>{user.username === props.currentUser.username ? "Current" : user.enabled ? "Disable" : "Enable"}</Button>
            <Button size="sm" variant="ghost" onClick={() => void save(user)}>Save</Button>
          </div>)}
        </div>
      </section>
    </div>
  );
}

type LibraryItemProps = { row: Row; view: "grid" | "list"; open: () => void; selecting: boolean; selected: boolean; onSelect: (name: string) => void };

function LibraryItem(props: LibraryItemProps) {
  const activate = () => props.selecting ? props.onSelect(props.row.name) : props.open();
  const state = `${props.selecting ? " is-selecting" : ""}${props.selected ? " is-selected" : ""}`;
  const scorePct = props.row.score !== undefined ? `${Math.round(Math.max(0, Math.min(1, props.row.score)) * 100)}%` : null;
  if (props.view === "list") {
    return <button class={`library-row${state}`} aria-pressed={props.selecting ? props.selected : undefined} aria-label={props.selecting ? `${props.selected ? "Deselect" : "Select"} ${props.row.name}` : `Open ${props.row.name}`} onClick={activate}>
      {props.selecting ? <span class="selection-check" aria-hidden="true"><Icon name="check" /></span> : <Icon name={kindIcon(props.row.kind)} />}
      <strong title={props.row.name}>{props.row.name}</strong>
      <span class="library-row-kind muted">{[scorePct && `${scorePct} match`, props.row.kind, ...props.row.tags ?? []].filter(Boolean).join(", ")}</span>
      <span class="library-row-size muted">{bytes(props.row.size)}</span>
      <span class="library-row-date muted">{formatDate(timelineTimestamp(props.row))}</span>
    </button>;
  }
  return <button class={`library-card${state}`} aria-pressed={props.selecting ? props.selected : undefined} aria-label={props.selecting ? `${props.selected ? "Deselect" : "Select"} ${props.row.name}` : `Open ${props.row.name}`} onClick={activate}>
    {props.selecting && <span class="selection-check selection-check-card" aria-hidden="true"><Icon name="check" /></span>}
    {scorePct && <span class="score-pill">{scorePct}</span>}
    {props.row.kind === "photo" ? <img src={thumbnailApiUrl(props.row.name)} loading="lazy" decoding="async" draggable={false} alt={props.row.name} /> :
      <span class="library-card-file"><Icon name={props.row.kind === "video" ? "play" : kindIcon(props.row.kind)} /></span>}
    <span class="library-card-footer">
      <strong title={props.row.name}>{props.row.name}</strong>
      <small>{[bytes(props.row.size), ...props.row.tags ?? []].join(", ")}</small>
    </span>
  </button>;
}

function TimelineGrid(props: { rows: Row[]; refreshing: boolean; open: (row: Row) => void; selecting: boolean; selectedNames: ReadonlySet<string>; onSelect: (name: string) => void }) {
  const buckets = useMemo(() => groupObjectsByTimeline(props.rows), [props.rows]);
  return <div class={`timeline-library ${props.refreshing ? "is-refreshing" : ""}`} aria-busy={props.refreshing}>
    {buckets.map((bucket, index) => {
      const previous = buckets[index - 1];
      return <section class="timeline-day" key={bucket.dayKey}>
        {previous?.monthKey !== bucket.monthKey && <h2 class="timeline-month">{bucket.yearLabel === bucket.monthLabel ? bucket.monthLabel : `${bucket.monthLabel} ${bucket.yearLabel}`}</h2>}
        <div class="timeline-row">
        <div class="timeline-day-heading"><strong>{bucket.dayLabel}</strong><small>{plural(bucket.rows.length, "file")}</small></div>
        <div class="library-grid">{bucket.rows.map((row) => <LibraryItem key={`${row.name}-${row.version}`} row={row} view="grid" selecting={props.selecting} selected={props.selectedNames.has(row.name)} onSelect={props.onSelect} open={() => props.open(row)} />)}</div>
        </div>
      </section>;
    })}
  </div>;
}

function UploadStatusBar(props: { items: UploadItem[]; fading: boolean; onDismiss: () => void }) {
  if (!props.items.length) return null;
  const active = props.items.filter((item) => item.state === "uploading").length;
  const failed = props.items.filter((item) => item.state === "error").length;
  const completed = props.items.filter((item) => item.state === "done").length;
  const progress = props.items.reduce((total, item) => total + item.progress, 0) / props.items.length;
  const current = props.items.find((item) => item.state === "uploading");
  const label = active
    ? `Uploading ${active} file${active === 1 ? "" : "s"}`
    : failed
      ? `${failed} upload${failed === 1 ? "" : "s"} failed`
      : "Uploads complete";
  const detail = current?.name || (failed ? "Review the upload error above" : `${completed} file${completed === 1 ? "" : "s"} saved`);
  return <div class={`upload-status-bar ${failed ? "has-error" : ""} ${props.fading ? "is-fading" : ""}`} role="status" aria-live="polite">
    <div class="upload-status-heading">
      <strong>{label}</strong>
      <span class="upload-status-detail" title={detail}>{detail}</span>
      <span class="upload-status-percent">{Math.round(progress)}%</span>
      {!active && <button class="search-clear" type="button" onClick={props.onDismiss} aria-label="Dismiss upload status"><Icon name="close" /></button>}
    </div>
    <div class="storage-progress" aria-hidden="true"><span style={{ width: `${progress}%` }} /></div>
  </div>;
}

function Library(props: { user: User; logout: () => void }) {
  const [kind, setKind] = useState<Kind>("all");
  const [search, setSearch] = useState("");
  const [searchMode, setSearchMode] = useState<SearchMode>("hybrid");
  const [activeTag, setActiveTag] = useState("");
  const [searchStatus, setSearchStatus] = useState<SearchStatus | null>(null);
  const [people, setPeople] = useState<PeopleResponse | null>(null);
  const [peopleOpen, setPeopleOpen] = useState(false);
  const [personId, setPersonId] = useState<string | null>(null);
  const [rows, setRows] = useState<Row[]>([]);
  const [nextAfter, setNextAfter] = useState<string | null>(null);
  const [page, setPage] = useState(1);
  const [pageCursors, setPageCursors] = useState<Array<string | null>>([null]);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  const [screenTransitioning, setScreenTransitioning] = useState(true);
  const [selected, setSelected] = useState<Row | null>(null);
  const [trashOpen, setTrashOpen] = useState(false);
  const [trashRows, setTrashRows] = useState<TrashObject[]>([]);
  const [trashLoading, setTrashLoading] = useState(false);
  const [trashNextAfter, setTrashNextAfter] = useState<string | null>(null);
  const [trashLoadingMore, setTrashLoadingMore] = useState(false);
  const [trashError, setTrashError] = useState("");
  const [view, setView] = useState<"grid" | "list">("grid");
  const isSemanticRanked = Boolean(search.trim() && searchStatus?.active && searchMode !== "lexical");
  const newestFirst = view === "grid" && !isSemanticRanked;
  const [admin, setAdmin] = useState(false);
  const [uploadItems, setUploadItems] = useState<UploadItem[]>([]);
  const [uploadFading, setUploadFading] = useState(false);
  const [commandOpen, setCommandOpen] = useState(false);
  const [selectMode, setSelectMode] = useState(false);
  const [selectedNames, setSelectedNames] = useState<string[]>([]);
  const [deleteDialogOpen, setDeleteDialogOpen] = useState(false);
  const [deleteProgress, setDeleteProgress] = useState<DeleteProgressState | null>(null);
  const [cleanupResult, setCleanupResult] = useState<CleanupResult | null>(null);
  const [dragging, setDragging] = useState(false);
  const [storage, setStorage] = useState<StorageState>({
    usage: props.user.usage_bytes ?? 0,
    quota: props.user.quota_bytes,
    nodeCapacity: props.user.node_capacity_bytes,
    nodeUsed: props.user.node_used_bytes,
    nodeAvailable: props.user.node_available_bytes,
    nodeLogicalUsage: props.user.node_logical_usage_bytes,
  });
  const loadId = useRef(0);
  const loadAbort = useRef<AbortController | null>(null);
  const trashAbort = useRef<AbortController | null>(null);
  const searchInputRef = useRef<HTMLInputElement>(null);
  const dragDepth = useRef(0);
  const sections: Array<[Kind, string, IconName]> = [
    ["all", "Library", "all"], ["photo", "Photos", "photo"], ["video", "Videos", "video"],
    ["document", "Documents", "document"], ["audio", "Audio", "audio"], ["archive", "Archives", "archive"],
  ];

  async function refreshSearchStatus() {
    try {
      const status = await request("/v1/search/status");
      setSearchStatus(status);
    } catch (_) {}
  }

  async function refreshPeople() {
    try {
      const result: PeopleResponse = await request("/v1/people");
      setPeople(result);
      setPersonId((current) => result.people.some((item) => item.id === current) ? current : null);
    } catch (_) {}
  }

  function openPeople() {
    setPeopleOpen(true);
    setSelectMode(false);
    setSelectedNames([]);
    void refreshPeople();
  }

  function showPerson(id: string | null) {
    setPeopleOpen(false);
    setKind("all");
    setSearch("");
    setActiveTag("");
    setPersonId(id);
  }

  useEffect(() => { void refreshSearchStatus(); void refreshPeople(); }, []);

  /** `retry` counts quiet reloads that only pick up photo dates still being read. */
  async function loadPage(targetPage: number, after: string | null, retry = 0) {
    const id = ++loadId.current;
    loadAbort.current?.abort();
    const controller = new AbortController();
    loadAbort.current = controller;
    if (!retry) {
      setLoading(true);
      setError("");
    }
    try {
      const params = new URLSearchParams({ limit: "120" });
      if (newestFirst) params.set("sort", "newest");
      if (kind !== "all") params.set("kind", kind);
      if (search.trim()) {
        params.set("q", search.trim());
        if (searchStatus?.active) params.set("mode", searchMode);
      }
      if (activeTag) params.set("tag", activeTag);
      if (personId) params.set("person", personId);
      if (after) params.set("after", after);
      const result = await request("/v1/objects?" + params.toString(), { signal: controller.signal });
      if (id !== loadId.current) return;
      setRows(result.objects || []);
      setNextAfter(result.next_after || null);
      if (result.next_after) {
        setPageCursors((current: Array<string | null>) => {
          const updated = [...current];
          updated[targetPage] = result.next_after;
          return updated;
        });
      }
      if (!retry) setError("");
      if (result.dates_pending && retry < DATE_RETRIES) {
        setTimeout(() => {
          if (id === loadId.current) void loadPage(targetPage, after, retry + 1);
        }, DATE_RETRY_MS);
      }
    } catch (cause) {
      if (!retry && !isAbortError(cause) && id === loadId.current) setError(cause instanceof Error ? cause.message : "Could not load library");
    } finally {
      if (loadAbort.current === controller) loadAbort.current = null;
      if (!controller.signal.aborted && id === loadId.current) {
        setLoading(false);
        setScreenTransitioning(false);
      }
    }
  }

  function navigate(nextKind: Kind) {
    setPeopleOpen(false);
    if (nextKind === kind && !personId) return;
    loadId.current += 1;
    loadAbort.current?.abort();
    setLoading(true);
    setScreenTransitioning(true);
    setSelected(null);
    setSelectMode(false);
    setSelectedNames([]);
    setCommandOpen(false);
    setPage(1);
    setPageCursors([null]);
    setNextAfter(null);
    setPersonId(null);
    setKind(nextKind);
  }

  async function loadTrash() {
    trashAbort.current?.abort();
    const controller = new AbortController();
    trashAbort.current = controller;
    setTrashLoading(true);
    setTrashLoadingMore(false);
    setTrashError("");
    try {
      const result = await request(trashPageUrl(null), { signal: controller.signal });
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
      const result = await request(trashPageUrl(cursor), { signal: controller.signal });
      if (!controller.signal.aborted) {
        setTrashRows((current: TrashObject[]) => appendTrashPage(current, result.objects || []));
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
    await Promise.all([loadTrash(), loadPage(1, null)]);
    setPage(1);
    setPageCursors([null]);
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

  async function refreshStorage() {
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

  async function deleteSelected() {
    const targets = rows.filter((row) => selectedNames.includes(row.name));
    if (!targets.length) return;
    const totalBytes = targets.reduce((total, row) => total + row.size, 0);
    setDeleteDialogOpen(false);
    setDeleteProgress({ total: targets.length, completed: 0, failed: 0, bytes: 0, totalBytes });
    let moved = 0;
    let failed = 0;
    let cleanedBytes = 0;
    await runPool(targets, 4, async (row) => {
      try {
        await request(objectApiUrl(row.name), { method: "DELETE" });
        moved++;
        cleanedBytes += row.size;
        setDeleteProgress((current) => current ? { ...current, completed: moved, bytes: cleanedBytes } : current);
      } catch (_) {
        failed++;
        setDeleteProgress((current) => current ? { ...current, failed } : current);
      }
    });
    setSelectMode(false);
    setSelectedNames([]);
    setDeleteProgress(null);
    setCleanupResult({ requested: targets.length, moved, failed, bytes: cleanedBytes });
    setPage(1);
    setPageCursors([null]);
    await loadPage(1, null);
    void refreshPeople();
    await refreshStorage();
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
    function onKeyDown(event: KeyboardEvent) {
      const target = event.target as HTMLElement | null;
      const typing = target?.tagName === "INPUT" || target?.tagName === "TEXTAREA";
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setCommandOpen(true);
      } else if (event.key === "/" && !typing) {
        event.preventDefault();
        searchInputRef.current?.focus();
      } else if (event.key === "Escape") {
        setCommandOpen(false);
      }
    }
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  useEffect(() => {
    loadId.current += 1;
    loadAbort.current?.abort();
    setPage(1);
    setPageCursors([null]);
    const delay = search.trim() ? 220 : 0;
    const timer = window.setTimeout(() => void loadPage(1, null), delay);
    return () => window.clearTimeout(timer);
  }, [kind, search, searchMode, activeTag, personId, newestFirst]);

  useEffect(() => () => {
    loadId.current += 1;
    loadAbort.current?.abort();
    trashAbort.current?.abort();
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
    setUploadItems((items) => items.map((item) => item.id === id ? { ...item, ...patch } : item));
  }

  async function uploadFiles(files: File[]) {
    if (!files.length) return;
    setUploadFading(false);
    const queue = files.map((file) => ({
      file,
      id: `${file.name}-${randomId()}`,
    }));
    setUploadItems((items) => [
      ...queue.map(({ file, id }) => ({ id, name: file.name, progress: 0, state: "uploading" as const })),
      ...items.filter((item) => item.state === "error"),
    ].slice(0, 30));
    await runPool(queue, 3, async ({ file, id }) => {
      try {
        await uploadSingleFile(file, request, (progress) => updateUpload(id, { progress }));
        updateUpload(id, { progress: 100, state: "done" });
      } catch (cause) {
        updateUpload(id, { state: "error", error: cause instanceof Error ? cause.message : "Upload failed" });
        setError(file.name + ": " + (cause instanceof Error ? cause.message : "upload failed"));
      }
    });
    setPage(1);
    setPageCursors([null]);
    await loadPage(1, null);
    await refreshStorage();
    void refreshSearchStatus();
  }

  function upload(event: Event) {
    const input = event.target as HTMLInputElement;
    const files = Array.from(input.files || []);
    input.value = "";
    if (files.length) void uploadFiles(files);
  }

  const person = people?.people.find((item) => item.id === personId);
  const peopleActive = peopleOpen || personId !== null;
  const title = peopleOpen ? "People" : person ? person.name : sections.find((section) => section[0] === kind)?.[1] || "Library";
  const selectedNameSet = useMemo(() => new Set(selectedNames), [selectedNames]);
  const selectedSize = useMemo(() => rows.reduce((total, row) => total + (selectedNameSet.has(row.name) ? row.size : 0), 0), [rows, selectedNameSet]);
  const selectedIndex = selected ? rows.findIndex((r) => r.name === selected.name && r.version === selected.version) : -1;
  const semanticReady = Boolean(searchStatus?.active);
  const smartChips = useMemo(() => {
    if (!searchStatus?.active) return [];
    return searchStatus.available_tags.length ? searchStatus.available_tags : searchStatus.smart_tags;
  }, [searchStatus]);

  const storageSummary = <StorageSummary storage={storage} showNodeOverall={props.user.role === "admin"} />;

  return <div
    class="app-shell"
    onDragEnter={(e: DragEvent) => { e.preventDefault(); dragDepth.current += 1; if (dragDepth.current === 1) setDragging(true); }}
    onDragOver={(e: DragEvent) => { e.preventDefault(); }}
    onDragLeave={() => { dragDepth.current = Math.max(0, dragDepth.current - 1); if (dragDepth.current === 0) setDragging(false); }}
    onDrop={(e: DragEvent) => { e.preventDefault(); dragDepth.current = 0; setDragging(false); const files = Array.from(e.dataTransfer?.files || []); if (files.length) void uploadFiles(files); }}
  >
    <aside class="sidebar">
      <div class="brand"><Logo /><span>LocalGarage</span></div>
      <nav>{sections.map((section) => <button class={kind === section[0] && !peopleActive ? "nav-item active" : "nav-item"} onClick={() => navigate(section[0])} key={section[0]}><Icon name={section[2]} />{section[1]}</button>)}{people?.active && <button class={peopleActive ? "nav-item active" : "nav-item"} onClick={openPeople}><Icon name="people" />People</button>}</nav>
      <button class={`nav-item trash-link ${trashOpen ? "active" : ""}`} onClick={() => setTrashOpen(true)}><Icon name="trash" />Trash</button>
      {props.user.role === "admin" && <button class="nav-item admin-link" onClick={() => setAdmin(true)}><Icon name="admin" />Admin</button>}
      {storageSummary}
      <div class="sidebar-footer"><span class="user-name"><strong>{props.user.username}</strong><small>{props.user.role === "admin" ? "Administrator" : "Member"}</small></span><Button class="icon-button" variant="ghost" title="Sign out" aria-label="Sign out" onClick={() => void request("/v1/auth/logout", { method: "POST" }).finally(props.logout)}><Icon name="signout" /></Button></div>
    </aside>
    <main class="content">
      <header class="topbar">
        {!peopleOpen && <div class="search-box">
          <Icon name="search" />
          <input ref={searchInputRef} value={search} onInput={(e) => setSearch((e.target as HTMLInputElement).value)} placeholder={semanticReady ? "Search by meaning or name (dog, receipts, invoice…)" : "Search your library"} />
          {search && <button type="button" class="search-clear" onClick={() => setSearch("")} aria-label="Clear search"><Icon name="close" /></button>}
          {semanticReady && <button type="button" class={`mode-pill ${searchMode !== "lexical" ? "is-ai" : ""}`} onClick={() => setSearchMode((m) => nextSearchMode(m))} title="Switch search mode">{SEARCH_MODE_LABELS[searchMode]}</button>}
          <kbd role="button" tabIndex={0} onClick={() => setCommandOpen(true)} onKeyDown={(event) => { if (event.key === "Enter" || event.key === " ") setCommandOpen(true); }}>Ctrl K</kbd>
        </div>}
        <label class="ui-button upload-button"><Icon name="upload" /><span>Upload</span><input type="file" multiple onChange={upload} /></label>
      </header>
      <div class="page-head">
        <div class="page-title"><h1>{title}</h1>{!peopleOpen && <span class="muted">{plural(rows.length, "file")}{(page > 1 || nextAfter) && " on this page"}</span>}</div>
        {!peopleOpen && <div class="page-tools">
          <Button size="sm" variant="outline" onClick={() => { setSelectMode((current) => !current); setSelectedNames([]); }}>{selectMode ? "Cancel selection" : "Delete multiple"}</Button>
          <div class="view-toggle" role="group" aria-label="Library view"><Button size="sm" variant="ghost" aria-pressed={view === "grid"} onClick={() => setView("grid")} title="Grid view"><Icon name="grid" /></Button><Button size="sm" variant="ghost" aria-pressed={view === "list"} onClick={() => setView("list")} title="List view"><Icon name="list" /></Button></div>
        </div>}
      </div>
      {peopleOpen ? <PeopleScreen people={people?.people ?? []} onOpen={(item) => showPerson(item.id)} /> : <>
      {person && <PersonBar key={person.id} person={person} request={request} onChanged={() => void refreshPeople()} onClose={() => showPerson(null)} />}
      {semanticReady && smartChips.length > 0 && <div class="smart-chips scroll-fade-x" role="toolbar" aria-label="Smart filters">
        <button type="button" class={`smart-chip ${activeTag === "" ? "active" : ""}`} onClick={() => setActiveTag("")}>All</button>
        {smartChips.map((tag) => {
          const label = SMART_TAG_META[tag]?.[0] || tag;
          return <button type="button" key={tag} class={`smart-chip ${activeTag === tag ? "active" : ""}`} onClick={() => setActiveTag((cur) => cur === tag ? "" : tag)}>{label}</button>;
        })}
        <span class="ai-status-pill" title={searchStatus?.model || undefined}>{searchStatus?.pending_count ? `Indexing ${searchStatus.indexed_count} of ${searchStatus.total_count}` : `AI ready, ${plural(searchStatus?.indexed_count || 0, "file")}`}</span>
      </div>}
      {selectMode && <div class="selection-toolbar"><span><strong>{selectedNames.length}</strong> selected{selectedNames.length > 0 && `, ${bytes(selectedSize)}`}</span><div><Button size="sm" variant="ghost" onClick={() => setSelectedNames([])} disabled={!selectedNames.length}>Clear</Button><Button size="sm" variant="destructive" onClick={() => setDeleteDialogOpen(true)} disabled={!selectedNames.length}>Delete selected</Button></div></div>}
      {loading && rows.length > 0 && <div class="refresh-strip" role="status"><span class="spinner" />Refreshing {title.toLowerCase()}…</div>}
      {error && <div class="error-banner">{error}</div>}
      {loading && rows.length === 0 ? <div class="loading-grid">{Array.from({ length: 8 }, (_, index) => <div class="skeleton" key={index} />)}</div> : rows.length === 0 ? <div class="empty-state"><Icon name={kind === "all" ? "upload" : kindIcon(kind)} /><h2>{search || activeTag || personId ? "No matching files" : "Nothing here yet"}</h2><p>{search || activeTag || personId ? "Try another query, switch search mode, or clear active filters." : "Drop files anywhere or upload to start building your private library."}</p>{(search || activeTag || personId) && <Button size="sm" variant="outline" onClick={() => showPerson(null)}>Clear filters</Button>}</div> : view === "grid" ?
        (isSemanticRanked
          ? <div class={`library-grid ${loading ? "is-refreshing" : ""}`} aria-busy={loading}>{rows.map((row) => <LibraryItem key={`${row.name}-${row.version}`} row={row} view="grid" selecting={selectMode} selected={selectedNameSet.has(row.name)} onSelect={toggleSelection} open={() => setSelected(row)} />)}</div>
          : <TimelineGrid rows={rows} refreshing={loading} open={setSelected} selecting={selectMode} selectedNames={selectedNameSet} onSelect={toggleSelection} />) :
        <div class={`library-list ${loading ? "is-refreshing" : ""}`} aria-busy={loading}>{rows.map((row) => <LibraryItem key={`${row.name}-${row.version}`} row={row} view={view} selecting={selectMode} selected={selectedNameSet.has(row.name)} onSelect={toggleSelection} open={() => setSelected(row)} />)}</div>}
      {rows.length > 0 && <Pagination page={page} hasPrevious={page > 1} hasNext={Boolean(nextAfter)} loading={loading} onPrevious={goPrevious} onNext={goNext} />}
      </>}
    </main>
    {dragging && <div class="drop-overlay" aria-hidden="true"><Icon name="upload" /><h2>Drop files to upload</h2></div>}
    <MobileNav sections={sections} active={kind} onNavigate={navigate} trashOpen={trashOpen} onTrash={() => setTrashOpen(true)} adminOpen={admin} isAdmin={props.user.role === "admin"} onAdmin={() => setAdmin(true)} peopleActive={peopleActive} onPeople={people?.active ? openPeople : undefined} storage={storageSummary} />
    {selected && <Preview row={selected} index={Math.max(0, selectedIndex)} total={rows.length} onPrev={() => setSelected(rows[(selectedIndex - 1 + rows.length) % rows.length] || null)} onNext={() => setSelected(rows[(selectedIndex + 1) % rows.length] || null)} close={() => setSelected(null)} people={people} peopleChanged={() => { void refreshPeople(); if (personId) void loadPage(page, pageCursors[page - 1] ?? null); }} restored={() => { setSelected(null); void loadPage(page, pageCursors[page - 1] ?? null); void refreshStorage(); }} deleted={(result) => { setSelected(null); void refreshPeople(); setCleanupResult(result); setPage(1); setPageCursors([null]); void loadPage(1, null); void refreshStorage(); if (trashOpen) void loadTrash(); }} />}
    {trashOpen && <TrashScreen rows={trashRows} loading={trashLoading} hasMore={trashNextAfter !== null} loadingMore={trashLoadingMore} loadMore={() => void loadMoreTrash()} error={trashError} close={() => setTrashOpen(false)} restore={restoreTrash} purge={(row) => void purgeTrash(row)} restoreAll={() => void restoreAllTrash()} purgeAll={() => void purgeTrash()} />}
    {admin && <Admin close={() => setAdmin(false)} currentUser={props.user} onSearchRefresh={() => void refreshSearchStatus()} />}
    <AlertDialog open={deleteDialogOpen} title={`Move ${selectedNames.length} file${selectedNames.length === 1 ? "" : "s"} to Trash?`} description={<span>These files will be recoverable for 30 days. <strong>{bytes(selectedSize)}</strong> of logical quota will be released.</span>} confirmLabel="Move to Trash" onConfirm={() => void deleteSelected()} onCancel={() => setDeleteDialogOpen(false)} />
    {deleteProgress && <DeleteProgress progress={deleteProgress} />}
    {cleanupResult && <CleanupToast result={cleanupResult} onClose={() => setCleanupResult(null)} />}
    <UploadStatusBar items={uploadItems} fading={uploadFading} onDismiss={() => { setUploadItems([]); setUploadFading(false); }} />
    {commandOpen && <CommandPalette kind={kind} search={search} view={view} sections={sections} onSearch={setSearch} onKind={navigate} onToggleView={() => setView((current) => current === "grid" ? "list" : "grid")} onClose={() => setCommandOpen(false)} />}
    {screenTransitioning && loading && <ScreenLoader label={`Loading ${title.toLowerCase()}`} />}
  </div>;
}

function Pagination(props: { page: number; hasPrevious: boolean; hasNext: boolean; loading: boolean; onPrevious: () => void; onNext: () => void }) {
  return <nav class="pagination" aria-label="Library pagination">
    <Button size="sm" variant="outline" disabled={!props.hasPrevious || props.loading} onClick={props.onPrevious}><Icon name="left" />Previous</Button>
    <span aria-live="polite">Page {props.page}</span>
    <Button size="sm" variant="outline" disabled={!props.hasNext || props.loading} onClick={props.onNext}>Next<Icon name="right" /></Button>
  </nav>;
}

function Root() {
  const [user, setUser] = useState<User | null>(null);
  const [loading, setLoading] = useState(true);
  const [notice, setNotice] = useState("");
  const show = (next: User | null, why = "") => {
    if (!next) csrfToken = "";
    setNotice(why);
    setUser(next);
  };
  useEffect(() => {
    onSessionEnded = () => show(null, SESSION_ENDED);
    void request("/v1/auth/me").then((result) => {
      csrfToken = result.csrf_token || "";
      setUser(result);
    }).catch(() => setUser(null)).finally(() => setLoading(false));
  }, []);
  if (loading) return <div class="boot"><Logo />Connecting…</div>;
  if (!user) return <Login notice={notice} onLogin={show} />;
  if (user.must_change_password) return <PasswordReset user={user} onComplete={show} logout={() => show(null)} />;
  return <Library user={user} logout={() => show(null)} />;
}

render(<Root />, document.getElementById("app")!);
