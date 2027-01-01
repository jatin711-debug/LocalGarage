import { memo, useEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import type { ChangeEvent, DragEvent, FormEvent, ReactNode } from "react";
import { AlertDialog, Button, Empty, Icon, Input, Logo, Modal } from "./components";
import type { IconName } from "./components";
import type {
  AdminUser,
  LibraryKind,
  LibraryObject,
  LibraryResponse,
  SearchMode,
  SearchStatus,
  SessionUser,
  TrashObject,
  TrashResponse,
} from "../src/shared/types";
import { DATE_RETRIES, DATE_RETRY_MS, groupObjectsByTimeline, timelineTimestamp } from "../src/shared/timeline";
import type { TimelineBucket } from "../src/shared/timeline";
import { objectApiUrl, runPool, SMART_TAG_META, thumbnailApiUrl, uploadSingleFile } from "../src/shared/helpers";
import { checkSessionKept, endsSession, randomId, responseError, SESSION_ENDED } from "../src/shared/http";
import { restoreVersionInit, VERSIONS_NOTE, versionTime, versionsUrl } from "../src/shared/versions";
import type { FileVersion, VersionsResponse } from "../src/shared/versions";
import { appendTrashPage, bulkTrashDescription, bulkTrashTitle, nextTrashCursor, trashCountLabel, trashPageUrl } from "../src/shared/trash";
import type { PeopleResponse } from "../src/shared/people";
import { PeopleScreen, PersonBar, PhotoWithFaces } from "./people";
import "./styles.css";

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
  /** Closed journal segments the last scrub could not read to their end. */
  damaged_journal_segments: number;
  /** When the scrub behind these counts finished; null if none has yet. */
  last_scrub_unix_ms: number | null;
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

/** Set by `App`, which shows the sign-in page. */
let onSessionEnded = () => {};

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
    if (endsSession(path, response.status)) onSessionEnded();
    throw await responseError(response);
  }
  return response.status === 204 ? (null as T) : ((await response.json()) as T);
}

const errMsg = (cause: unknown, fallback: string) =>
  cause instanceof Error ? cause.message : fallback;
const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

function formatBytes(value: number): string {
  if (value < 1024) return `${value} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let current = value;
  let index = -1;
  while (current >= 1024 && index < 3) {
    current /= 1024;
    index += 1;
  }
  return `${current.toFixed(current >= 10 ? 0 : 1)} ${units[index]}`;
}

const formatDate = (value: number) => dateFormatter.format(value);
const percent = (used: number, total?: number | null) =>
  total && total > 0 ? Math.min(100, (used / total) * 100) : 0;

const objectUrl = objectApiUrl;
const thumbnailUrl = thumbnailApiUrl;
const SECTIONS: Array<[LibraryKind, string, IconName]> = [
  ["all", "All files", "all"],
  ["photo", "Photos", "photo"],
  ["video", "Videos", "video"],
  ["document", "Documents", "document"],
  ["audio", "Audio", "audio"],
  ["archive", "Archives", "archive"],
];
const KIND_LABELS: Record<string, string> = {
  photo: "Photo", video: "Video", audio: "Audio", document: "Document", archive: "Archive", code: "Code",
};
const kindLabel = (kind: string) => KIND_LABELS[kind] || "File";
const kindIcon = (kind: string): IconName => (kind in KIND_LABELS ? (kind as IconName) : "other");
const tagLabel = (tag: string) => SMART_TAG_META[tag]?.[0] || tag;

type NavItem = { key: string; label: string; icon: IconName; active: boolean; open: () => void };

function NavLinks({ items }: { items: NavItem[] }) {
  return items.map((item) => (
    <button type="button" className="side-link" aria-current={item.active ? "page" : undefined} onClick={item.open} key={item.key}>
      <Icon name={item.icon} />
      {item.label}
    </button>
  ));
}

function MobileNav({ library, places, user, onLogout }: { library: NavItem[]; places: NavItem[]; user: SessionUser; onLogout: () => void }) {
  const [open, setOpen] = useState(false);
  const primary = library.slice(0, 4);
  const more = [...library.slice(4), ...places];
  const sheetItems = more.map((item) => ({ ...item, open: () => { setOpen(false); item.open(); } }));
  return (
    <>
      <nav className="mobile-nav" aria-label="Library">
        {primary.map((item) => (
          <button type="button" aria-current={item.active ? "page" : undefined} onClick={item.open} key={item.key}>
            <Icon name={item.icon} />
            {item.key === "document" ? "Docs" : item.label}
          </button>
        ))}
        <button type="button" aria-current={more.some((item) => item.active) ? "page" : undefined} aria-haspopup="dialog" onClick={() => setOpen(true)}>
          <Icon name="more" />
          More
        </button>
      </nav>
      {open && (
        <Modal label="More" className="sheet" onClose={() => setOpen(false)}>
          <div className="sheet-body">
            <NavLinks items={sheetItems} />
            <button type="button" className="side-link" onClick={onLogout}><Icon name="signout" />Sign out</button>
            <StorageMeter user={user} />
          </div>
        </Modal>
      )}
    </>
  );
}

function DeleteProgress({ progress }: { progress: DeleteProgressState }) {
  const done = progress.completed + progress.failed;
  return (
    <Modal label="Moving files to Trash" className="alert" onClose={() => {}}>
      <div className="progress-body" role="status">
        <h2>Moving files to Trash</h2>
        <div className="meter"><span style={{ width: `${percent(done, progress.total)}%` }} /></div>
        <p className="quiet">
          {done} of {progress.total} done
          {progress.failed > 0 && `, ${plural(progress.failed, "file")} could not be moved`}
        </p>
      </div>
    </Modal>
  );
}

function CleanupToast({ result, onTrash, onClose }: { result: CleanupResult; onTrash: () => void; onClose: () => void }) {
  return (
    <div className="toast" role="status">
      <div>
        <strong>{result.moved ? `${plural(result.moved, "file")} moved to Trash` : "Nothing was moved"}</strong>
        <small>{result.failed ? `${plural(result.failed, "file")} could not be moved. Select them and try again.` : formatBytes(result.bytes)}</small>
      </div>
      <Button size="sm" variant="ghost" onClick={onTrash}>Open Trash</Button>
      <Button size="icon" variant="ghost" onClick={onClose} aria-label="Dismiss"><Icon name="close" /></Button>
    </div>
  );
}

function CommandPalette({
  view,
  places,
  onSearch,
  onFilters,
  onToggleView,
  onClose,
}: {
  view: "grid" | "list";
  places: NavItem[];
  onSearch: (value: string) => void;
  onFilters: () => void;
  onToggleView: () => void;
  onClose: () => void;
}) {
  const [query, setQuery] = useState("");
  const [activeIndex, setActiveIndex] = useState(0);
  const wanted = query.trim();
  const actions: Array<{ id: string; label: string; icon: IconName; run: () => void }> = [
    ...places.map((place) => ({ id: place.key, label: `Go to ${place.label}`, icon: place.icon, run: place.open })),
    { id: "filters", label: "Filter by folder or size", icon: "filters", run: onFilters },
    { id: "view", label: view === "grid" ? "Show as a list" : "Show as a grid", icon: view === "grid" ? "list" : "grid", run: onToggleView },
  ];
  const commands = [
    ...(wanted ? [{ id: "search", label: `Search files for “${wanted}”`, icon: "search" as const, run: () => onSearch(wanted) }] : []),
    ...actions.filter((action) => action.label.toLowerCase().includes(wanted.toLowerCase())),
  ];
  const active = Math.min(activeIndex, commands.length - 1);
  const run = (action: () => void) => { onClose(); action(); };

  function onKeyDown(event: React.KeyboardEvent<HTMLInputElement>) {
    const step = event.key === "ArrowDown" ? 1 : event.key === "ArrowUp" ? -1 : 0;
    if (step) {
      event.preventDefault();
      setActiveIndex((active + step + commands.length) % commands.length);
    } else if (event.key === "Enter" && commands[active]) {
      event.preventDefault();
      run(commands[active].run);
    }
  }

  return (
    <Modal label="Quick actions" className="palette" onClose={onClose}>
      <div className="palette-input">
        <Icon name="search" />
        <input data-autofocus value={query} onChange={(event) => { setQuery(event.target.value); setActiveIndex(0); }} onKeyDown={onKeyDown} placeholder="Search files or jump to a section" aria-label="Search files or jump to a section" />
      </div>
      <div className="palette-list" role="listbox" aria-label="Actions">
        {commands.map((command, index) => (
          <button key={command.id} type="button" role="option" aria-selected={index === active} onMouseEnter={() => setActiveIndex(index)} onClick={() => run(command.run)}>
            <Icon name={command.icon} />
            {command.label}
          </button>
        ))}
        {!commands.length && <p>Type to search your files.</p>}
      </div>
    </Modal>
  );
}

function StorageMeter({ user }: { user: SessionUser }) {
  const hasQuota = user.quota_bytes !== null && user.quota_bytes !== undefined;
  const total = hasQuota ? user.quota_bytes! : user.node_capacity_bytes;
  const used = hasQuota ? user.usage_bytes || 0 : user.node_used_bytes || 0;
  if (total === undefined)
    return <div className="storage"><p>{formatBytes(user.usage_bytes || 0)} used</p></div>;
  const free = hasQuota ? Math.max(total - used, 0) : user.node_available_bytes || 0;
  const share = percent(used, total);
  return (
    <div className="storage">
      <strong>{formatBytes(free)} free</strong>
      <div className="meter"><span className={share > 90 ? "danger" : ""} style={{ width: `${share}%` }} /></div>
      <p>{formatBytes(used)} of {formatBytes(total)} used {hasQuota ? "by you" : "on this device"}</p>
    </div>
  );
}

function AuthFrame({ children }: { children: ReactNode }) {
  return (
    <main className="auth">
      <section className="auth-door">
        <h1>Your files, on your own machine.</h1>
        <p>Photos, documents and backups stay on hardware you control.</p>
      </section>
      <section className="auth-side">{children}</section>
    </main>
  );
}

function Login({ notice, onLogin }: { notice: string; onLogin: (user: SessionUser) => void }) {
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
      await checkSessionKept(request);
      onLogin(result);
    } catch (cause) {
      setError(errMsg(cause, "Could not sign in"));
    } finally {
      setBusy(false);
    }
  }
  return (
    <AuthFrame>
      <form className="auth-form" onSubmit={submit}>
        <header>
          <Logo />
          <h2>Sign in to LocalGarage</h2>
          {notice && !error && <p className="muted" role="status">{notice}</p>}
        </header>
        <label className="field">
          Username
          <Input value={username} onChange={(event) => setUsername(event.target.value)} autoComplete="username" autoFocus required />
        </label>
        <label className="field">
          Password
          <Input type="password" value={password} onChange={(event) => setPassword(event.target.value)} autoComplete="current-password" required />
        </label>
        {error && <p className="form-error" role="alert">{error}</p>}
        <Button disabled={busy}>{busy ? "Signing in…" : "Sign in"}</Button>
      </form>
    </AuthFrame>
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
      setError(errMsg(cause, "Could not update password"));
    } finally {
      setBusy(false);
    }
  }
  return (
    <AuthFrame>
      <form className="auth-form" onSubmit={submit}>
        <header>
          <Logo />
          <h2>Choose your own password</h2>
          <p className="quiet">You signed in as {user.username} with a temporary password. Replace it to open your library.</p>
        </header>
        <label className="field">
          New password (at least 12 characters)
          <Input type="password" minLength={12} value={password} onChange={(event) => setPassword(event.target.value)} autoComplete="new-password" required />
        </label>
        <label className="field">
          Repeat new password
          <Input type="password" minLength={12} value={confirmation} onChange={(event) => setConfirmation(event.target.value)} autoComplete="new-password" required />
        </label>
        {error && <p className="form-error" role="alert">{error}</p>}
        <Button disabled={busy}>{busy ? "Saving…" : "Save password"}</Button>
        <Button type="button" variant="ghost" onClick={onLogout}>Sign out</Button>
      </form>
    </AuthFrame>
  );
}

function UploadTray({
  items,
  fading,
  open,
  onToggle,
  onDismiss,
}: {
  items: UploadItem[];
  fading: boolean;
  open: boolean;
  onToggle: () => void;
  onDismiss: () => void;
}) {
  const active = items.filter((item) => item.state === "uploading").length;
  const failed = items.filter((item) => item.state === "error").length;
  const progress = items.reduce((total, item) => total + (item.state === "error" ? 100 : item.progress), 0) / items.length;
  const label = active ? `Uploading ${plural(active, "file")}` : failed ? `${plural(failed, "upload")} failed` : `${plural(items.length, "file")} uploaded`;
  return (
    <section className={`tray ${fading ? "is-fading" : ""}`} aria-label="Uploads">
      <div className="tray-head">
        <strong role="status">{label}</strong>
        <Button size="icon" variant="ghost" className={open ? "is-open" : "is-closed"} onClick={onToggle} aria-label={open ? "Hide upload list" : "Show upload list"}><Icon name="down" /></Button>
        {!active && <Button size="icon" variant="ghost" onClick={onDismiss} aria-label="Dismiss uploads"><Icon name="close" /></Button>}
      </div>
      <div className="meter"><span className={failed ? "danger" : ""} style={{ width: `${progress}%` }} /></div>
      {open && (
        <ul className="tray-items">
          {items.map((item) => (
            <li key={item.id}>
              <div>
                <span title={item.name}>{item.name}</span>
                <small>{item.state === "error" ? "Failed" : item.state === "done" ? "Uploaded" : `${Math.round(item.progress)}%`}</small>
              </div>
              {item.state === "error" && <p>{item.error}</p>}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

/** What the file contained before it was overwritten. */
function Versions({ name, onRestored }: { name: string; onRestored: () => void }) {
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
      setError(errMsg(cause, "Could not load earlier versions"));
    }
    setBusy(false);
  }
  const load = (before: number | null) => run(async () => {
    const page = await request<VersionsResponse>(versionsUrl(name, before));
    setRows((shown) => [...(before === null ? [] : shown ?? []), ...page.versions.filter((row) => !row.current)]);
    setNext(page.next_before);
  });
  useEffect(() => { void load(null); }, [name]);

  return (
    <section className="versions">
      <h3>Earlier versions</h3>
      <p className="quiet">{VERSIONS_NOTE}</p>
      {error && <p className="form-error" role="alert">{error}</p>}
      {rows === null ? !error && <p className="quiet">Loading…</p> : !rows.length && <p className="quiet">There are no earlier versions.</p>}
      {rows?.map((row) => (
        <div className="version-row" key={row.version}>
          <span>{versionTime(row.created_at_unix_ms)}<small>{formatBytes(row.size)}, kept until {formatDate(row.expires_at_unix_ms ?? 0)}</small></span>
          <a className="button button-outline button-sm" href={`${objectUrl(name)}?version=${row.version}`} download>Download</a>
          <Button size="sm" variant="outline" disabled={busy} onClick={() => void run(async () => {
            await request("/v1/versions/restore", restoreVersionInit(name, row.version));
            onRestored();
          })}>Restore</Button>
        </div>
      ))}
      {next !== null && <Button size="sm" variant="outline" disabled={busy} onClick={() => void load(next)}>Show more</Button>}
    </section>
  );
}

function Preview({
  row,
  index,
  total,
  onPrev,
  onNext,
  onClose,
  onDeleted,
  onRestored,
  people,
  onPeopleChanged,
}: {
  row: LibraryObject;
  index: number;
  total: number;
  onPrev: () => void;
  onNext: () => void;
  onClose: () => void;
  onDeleted: (result: CleanupResult) => void;
  onRestored: () => void;
  people: PeopleResponse | null;
  onPeopleChanged: () => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [confirmOpen, setConfirmOpen] = useState(false);

  useEffect(() => {
    function onKey(event: KeyboardEvent) {
      if (confirmOpen || total <= 1 || event.target instanceof HTMLInputElement || event.target instanceof HTMLMediaElement) return;
      if (event.key === "ArrowLeft") onPrev();
      else if (event.key === "ArrowRight") onNext();
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [confirmOpen, total, onPrev, onNext]);

  async function deleteObject() {
    setConfirmOpen(false);
    setBusy(true);
    setError("");
    try {
      await request(objectUrl(row.name), { method: "DELETE" });
      onDeleted({ requested: 1, moved: 1, failed: 0, bytes: row.size });
    } catch (cause) {
      setError(errMsg(cause, "Could not move file to Trash"));
      setBusy(false);
    }
  }
  const arrows = total > 1 && (
    <>
      <button type="button" className="viewer-nav viewer-prev" onClick={onPrev} aria-label="Previous file"><Icon name="left" /></button>
      <button type="button" className="viewer-nav viewer-next" onClick={onNext} aria-label="Next file"><Icon name="right" /></button>
    </>
  );
  const details = (
    <>
    <section>
      <h3>Details</h3>
      <dl className="facts">
        <dt>Name</dt><dd>{row.name}</dd>
        <dt>Type</dt><dd>{kindLabel(row.kind)}</dd>
        <dt>Size</dt><dd>{formatBytes(row.size)}</dd>
        <dt>Date</dt><dd>{formatDate(timelineTimestamp(row))}</dd>
        {row.width && row.height && <><dt>Pixels</dt><dd>{row.width} × {row.height}</dd></>}
        {row.tags && row.tags.length > 0 && <><dt>Tags</dt><dd>{row.tags.map(tagLabel).join(", ")}</dd></>}
      </dl>
      {error && <p className="form-error" role="alert">{error}</p>}
    </section>
    {row.version > 1 && <Versions key={row.name} name={row.name} onRestored={onRestored} />}
    </>
  );
  return (
    <Modal label={row.name} className="viewer" onClose={onClose}>
      <header className="viewer-bar">
        <h2 title={row.name}>{row.name.split("/").pop()}</h2>
        {total > 1 && <span className="quiet">{index + 1} of {total}</span>}
        <a className="button button-default" href={objectUrl(row.name)} download data-autofocus><Icon name="download" />Download</a>
        <Button variant="outline" disabled={busy} onClick={() => setConfirmOpen(true)}><Icon name="trash" />{busy ? "Moving…" : "Move to Trash"}</Button>
        <Button size="icon" variant="ghost" onClick={onClose} aria-label="Close"><Icon name="close" /></Button>
      </header>
      {row.kind === "photo" && people?.active ? (
        <PhotoWithFaces
          key={row.name}
          photo={row.name}
          src={objectUrl(row.name)}
          people={people.people}
          request={request}
          onChanged={onPeopleChanged}
          controls={arrows}
          details={details}
        />
      ) : (
        <>
          <div className="stage">
            {row.kind === "photo" ? (
              <img src={objectUrl(row.name)} decoding="async" alt={row.name} />
            ) : row.kind === "video" ? (
              <video key={row.name} src={objectUrl(row.name)} controls autoPlay playsInline preload="metadata" />
            ) : row.kind === "audio" ? (
              <div className="stage-none"><Icon name="audio" /><audio key={row.name} src={objectUrl(row.name)} controls preload="metadata" /></div>
            ) : (
              <div className="stage-none">
                <Icon name={kindIcon(row.kind)} />
                <p>This type of file has no preview. Download it to open it.</p>
              </div>
            )}
            {arrows}
          </div>
          <aside className="viewer-side">{details}</aside>
        </>
      )}
      <AlertDialog
        open={confirmOpen}
        title="Move this file to Trash?"
        description={`You can restore “${row.name}” from Trash for 30 days.`}
        confirmLabel="Move to Trash"
        busy={busy}
        onConfirm={() => void deleteObject()}
        onCancel={() => setConfirmOpen(false)}
      />
    </Modal>
  );
}

function TrashScreen({
  rows,
  loading,
  hasMore,
  loadingMore,
  onLoadMore,
  error,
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
  onRestore: (row: TrashObject) => void;
  onPurge: (row: TrashObject) => void;
  onRestoreAll: () => void;
  onPurgeAll: () => void;
}) {
  const [confirmation, setConfirmation] = useState<"restore-all" | "purge-all" | TrashObject | null>(null);
  const bulk = confirmation === "restore-all" || confirmation === "purge-all" ? confirmation : null;
  const confirmAction = () => {
    const action = confirmation;
    setConfirmation(null);
    if (action === "restore-all") onRestoreAll();
    else if (action === "purge-all") onPurgeAll();
    else if (action) onPurge(action);
  };
  return (
    <>
      <PageHead title="Trash" note="Files are deleted for good after 30 days.">
        {rows.length > 0 && (
          <>
            <span className="quiet">{trashCountLabel(rows.length, hasMore)}</span>
            <Button size="sm" variant="outline" disabled={loading} onClick={() => setConfirmation("restore-all")}>Restore all</Button>
            <Button size="sm" variant="destructive" disabled={loading} onClick={() => setConfirmation("purge-all")}>Empty Trash</Button>
          </>
        )}
      </PageHead>
      {error && <p className="form-error" role="alert">{error}</p>}
      {loading && !rows.length ? (
        <p className="note" role="status"><span className="spinner" />Loading Trash…</p>
      ) : rows.length ? (
        <div className={`library rows ${loading ? "is-refreshing" : ""}`}>
          {rows.map((row) => (
            <div className="trash-row" key={`${row.name}-${row.version}`}>
              <Icon name={kindIcon(row.kind)} />
              <div className="file-copy">
                <strong title={row.name}>{row.name}</strong>
                <small>{formatBytes(row.size)}, deleted {formatDate(row.deleted_at_unix_ms)}, <span className={row.expires_at_unix_ms - Date.now() < 3 * 86_400_000 ? "soon" : ""}>kept until {formatDate(row.expires_at_unix_ms)}</span></small>
              </div>
              <div className="page-tools">
                <Button size="sm" variant="outline" onClick={() => onRestore(row)}>Restore</Button>
                <Button size="sm" variant="ghost" onClick={() => setConfirmation(row)}>Delete forever</Button>
              </div>
            </div>
          ))}
          {hasMore && <div className="pages"><Button size="sm" variant="outline" disabled={loadingMore} onClick={onLoadMore}>{loadingMore ? "Loading…" : "Show more"}</Button></div>}
        </div>
      ) : (
        <Empty icon="trash" title="Trash is empty" text="Files you move to Trash wait here for 30 days, so you can restore them." />
      )}
      <AlertDialog
        open={confirmation !== null}
        title={bulk ? bulkTrashTitle(bulk) : "Delete this file forever?"}
        description={confirmation && typeof confirmation === "object" ? `“${confirmation.name}” will be removed permanently. This cannot be undone.` : bulk && bulkTrashDescription(bulk, rows.length, hasMore)}
        confirmLabel={bulk === "restore-all" ? "Restore all" : bulk ? "Delete all forever" : "Delete forever"}
        confirmVariant={bulk === "restore-all" ? "default" : "destructive"}
        busy={loading}
        onConfirm={confirmAction}
        onCancel={() => setConfirmation(null)}
      />
    </>
  );
}

function PageHead({ title, note, children }: { title?: string; note?: string; children?: ReactNode }) {
  return (
    <header className="page-head">
      <div className="page-title">
        {title && <h1>{title}</h1>}
        {note && <p>{note}</p>}
      </div>
      {children && <div className="page-tools">{children}</div>}
    </header>
  );
}

function AdminScreen({
  user,
  searchStatus,
  onSearchRefresh,
  onUserRefresh,
}: {
  user: SessionUser;
  searchStatus: SearchStatus | null;
  onSearchRefresh: () => void;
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
          result.map((a) => [
            a.username,
            a.quota_bytes === null ? "" : String((a.quota_bytes / 1024 ** 3).toFixed(2)),
          ]),
        ),
      );
      await onUserRefresh();
    } catch (cause) {
      setError(errMsg(cause, "Could not load accounts"));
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
      const result = await request<{ temporary_password: string }>("/v1/admin/users", {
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
      setError(errMsg(cause, "Could not create account"));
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
      setError(errMsg(cause, "Could not update account"));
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
      setError(errMsg(cause, "Could not update account"));
    }
  }
  async function inspectDiagnostics() {
    try {
      setDiagnostic(await request<DiagnosticSnapshot>("/v1/system/diagnostics"));
    } catch (cause) {
      setError(errMsg(cause, "Could not load diagnostics"));
    }
  }
  async function triggerReindex() {
    try {
      await request("/v1/search/reindex", { method: "POST" });
      onSearchRefresh();
    } catch (cause) {
      setError(errMsg(cause, "Could not start reindex"));
    }
  }
  const totalUsage = users.reduce((sum, a) => sum + a.usage_bytes, 0);
  return (
    <>
      <PageHead title="Administration" note="Accounts, storage limits and the health of this device." />
      {error && <p className="form-error" role="alert">{error}</p>}
      <div className="stack">
        <dl className="figures">
          <div><dt>Free on this device</dt><dd>{formatBytes(user.node_available_bytes || 0)}</dd><small>of {formatBytes(user.node_capacity_bytes || 0)}</small></div>
          <div><dt>Stored by everyone</dt><dd>{formatBytes(user.node_logical_usage_bytes || totalUsage)}</dd><small>in all libraries</small></div>
          <div><dt>Accounts</dt><dd>{users.length}</dd><small>{users.filter((a) => a.quota_bytes === null).length} without a limit</small></div>
          <div><dt>Smart search</dt><dd>{searchStatus?.active ? "On" : "Off"}</dd><small>{searchStatus?.active ? `${searchStatus.indexed_count} of ${searchStatus.total_count} files ready` : "No AI server connected"}</small></div>
        </dl>
        <section>
          <h2>Accounts</h2>
          <table className="accounts">
            <thead><tr><th>Name</th><th>Used</th><th>Limit in GB</th><th aria-label="Actions" /></tr></thead>
            <tbody>
              {users.map((account) => {
                const self = account.username === user.username;
                const state = [account.role === "admin" ? "Administrator" : "Member", self && "you", account.deleted ? "deleted" : !account.enabled && "turned off", !account.deleted && account.must_change_password && "has not set a password yet"].filter(Boolean).join(", ");
                return (
                  <tr key={account.id}>
                    <td><strong>{account.username}</strong><small>{state}</small></td>
                    <td>{formatBytes(account.usage_bytes)}</td>
                    <td>
                      <Input
                        type="number"
                        min="0"
                        step="0.01"
                        placeholder="No limit"
                        aria-label={`Limit in GB for ${account.username}`}
                        value={quotaInputs[account.username] || ""}
                        onChange={(e) => setQuotaInputs({ ...quotaInputs, [account.username]: e.target.value })}
                      />
                    </td>
                    <td>
                      <div className="account-actions">
                        <Button size="sm" variant="outline" onClick={() => void save(account)}>Save limit</Button>
                        {!self && !account.deleted && <Button size="sm" variant="ghost" onClick={() => void toggle(account)}>{account.enabled ? "Turn off" : "Turn on"}</Button>}
                      </div>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </section>
        <section>
          <div className="section-head">
            <div>
              <h2>Add someone</h2>
              <p>They get their own private library and choose a password when they first sign in.</p>
            </div>
          </div>
          <form className="admin-form" onSubmit={create}>
            <label className="field">
              Username
              <Input value={username} onChange={(e) => setUsername(e.target.value)} autoComplete="off" required />
            </label>
            <label className="field">
              Limit in GB
              <Input type="number" min="0" step="0.01" value={quota} onChange={(e) => setQuota(e.target.value)} placeholder="No limit" />
            </label>
            <Button disabled={busy}>{busy ? "Creating…" : "Create account"}</Button>
          </form>
          {temporaryPassword && (
            <div className="secret">
              <div>
                <strong>Temporary password</strong>
                <code>{temporaryPassword}</code>
                <small className="quiet">Copy it now. It is not shown again.</small>
              </div>
              <Button size="sm" onClick={() => void navigator.clipboard?.writeText(temporaryPassword)}>Copy</Button>
            </div>
          )}
        </section>
        <section>
          <div className="section-head">
            <div>
              <h2>Device health</h2>
              <p>{searchStatus?.active ? `Smart search uses ${searchStatus.model || "a local model"}.` : "Checks stored files and free space."}</p>
            </div>
            <div className="page-tools">
              {searchStatus?.active && <Button size="sm" variant="outline" onClick={() => void triggerReindex()}>Rebuild smart search</Button>}
              <Button size="sm" variant="outline" onClick={() => void inspectDiagnostics()}>{diagnostic ? "Check again" : "Check now"}</Button>
            </div>
          </div>
          {diagnostic && (
            <dl className="figures">
              <div><dt>Status</dt><dd>{diagnostic.status}</dd><small>recovery {diagnostic.recovery_state}</small></div>
              <div><dt>Stored files</dt><dd>{diagnostic.corrupt_payloads ? `${diagnostic.corrupt_payloads} damaged` : diagnostic.last_scrub_unix_ms ? "No damage found" : "Not checked yet"}</dd><small>{diagnostic.missing_payloads} missing, {diagnostic.stray_payloads} unused</small></div>
              <div><dt>Disk</dt><dd>{formatBytes(diagnostic.physical_used_bytes)} used</dd><small>{formatBytes(diagnostic.physical_available_bytes)} free</small></div>
              <div><dt>Journal</dt><dd>{formatBytes(diagnostic.journal_bytes)}</dd><small>{plural(diagnostic.journal_segments, "segment")}, entry {diagnostic.next_lsn}</small></div>
            </dl>
          )}
        </section>
      </div>
    </>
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
  const [searchMode, setSearchMode] = useState<SearchMode>("hybrid");
  const [activeTag, setActiveTag] = useState("");
  const [searchStatus, setSearchStatus] = useState<SearchStatus | null>(null);
  const [people, setPeople] = useState<PeopleResponse | null>(null);
  const [peopleOpen, setPeopleOpen] = useState(false);
  const [personId, setPersonId] = useState<string | null>(null);
  const [prefix, setPrefix] = useState("");
  const [minSize, setMinSize] = useState("");
  const [maxSize, setMaxSize] = useState("");
  const [rows, setRows] = useState<LibraryObject[]>([]);
  const [nextAfter, setNextAfter] = useState<string | null>(null);
  const [page, setPage] = useState(1);
  const [pageCursors, setPageCursors] = useState<Array<string | null>>([null]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [filtersOpen, setFiltersOpen] = useState(false);
  const [view, setView] = useState<"grid" | "list">("grid");
  const ranked = Boolean(search.trim() && searchStatus?.active && searchMode !== "lexical");
  const timeline = view === "grid" && !ranked;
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
  const searchInputRef = useRef<HTMLInputElement>(null);
  const dragDepth = useRef(0);
  const person = people?.people.find((item) => item.id === personId);
  async function refreshSearchStatus() {
    try {
      setSearchStatus(await request<SearchStatus>("/v1/search/status"));
    } catch (_) {}
  }

  async function refreshPeople() {
    try {
      const result = await request<PeopleResponse>("/v1/people");
      setPeople(result);
      setPersonId((current) => (result.people.some((item) => item.id === current) ? current : null));
    } catch (_) {}
  }

  function openPeople() {
    leavePanels();
    setPersonId(null);
    setPeopleOpen(true);
    void refreshPeople();
  }

  function showPerson(id: string | null) {
    leavePanels();
    setSection("all");
    setSearch("");
    setActiveTag("");
    setPersonId(id);
  }

  useEffect(() => {
    void refreshSearchStatus();
    void refreshPeople();
  }, []);

  // While files are being read, keep the count on screen current.
  useEffect(() => {
    if (!searchStatus?.pending_count) return;
    const timer = window.setTimeout(() => void refreshSearchStatus(), 4000);
    return () => window.clearTimeout(timer);
  }, [searchStatus]);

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
      if (timeline) params.set("sort", "newest");
      if (section !== "all") params.set("kind", section);
      if (search.trim()) {
        params.set("q", search.trim());
        if (searchStatus?.active) params.set("mode", searchMode);
      }
      if (activeTag) params.set("tag", activeTag);
      if (personId) params.set("person", personId);
      if (prefix.trim()) params.set("prefix", prefix.trim());
      if (minSize.trim()) params.set("min_size", String(Math.round(Number(minSize) * 1024 ** 2)));
      if (maxSize.trim()) params.set("max_size", String(Math.round(Number(maxSize) * 1024 ** 2)));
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
      if (result.dates_pending && retry < DATE_RETRIES)
        window.setTimeout(() => {
          if (id === loadId.current) void loadPage(targetPage, after, retry + 1);
        }, DATE_RETRY_MS);
    } catch (cause) {
      if (!retry && !isAbortError(cause) && id === loadId.current)
        setError(errMsg(cause, "Could not load library"));
    } finally {
      if (loadAbort.current === controller) loadAbort.current = null;
      if (!controller.signal.aborted && id === loadId.current) {
        setLoading(false);
      }
    }
  }

  function navigate(nextSection: LibraryKind) {
    leavePanels();
    if (nextSection === section && !personId) return;
    loadId.current += 1;
    loadAbort.current?.abort();
    setLoading(true);
    setSelected(null);
    setPage(1);
    setPageCursors([null]);
    setNextAfter(null);
    setPersonId(null);
    setSection(nextSection);
  }

  async function fetchTrash(cursor: string | null) {
    if (cursor && trashAbort.current) return;
    if (!cursor) trashAbort.current?.abort();
    const controller = new AbortController();
    trashAbort.current = controller;
    if (cursor) setTrashLoadingMore(true);
    else { setTrashLoading(true); setTrashLoadingMore(false); }
    setTrashError("");
    try {
      const result = await request<TrashResponse>(trashPageUrl(cursor), { signal: controller.signal });
      if (!controller.signal.aborted) {
        setTrashRows((cur) => cursor ? appendTrashPage(cur, result.objects || []) : (result.objects || []));
        setTrashNextAfter(nextTrashCursor(result));
      }
    } catch (cause) {
      if (!isAbortError(cause)) setTrashError(errMsg(cause, "Could not load trash"));
    } finally {
      if (trashAbort.current === controller) {
        trashAbort.current = null;
        if (cursor) setTrashLoadingMore(false);
        else setTrashLoading(false);
      }
    }
  }

  useEffect(() => {
    if (trashOpen) void fetchTrash(null);
    else trashAbort.current?.abort();
  }, [trashOpen]);

  async function refreshAfterTrashChange() {
    setPage(1);
    setPageCursors([null]);
    await Promise.all([fetchTrash(null), loadPage(1, null)]);
  }

  async function trashAction(path: string, method: string, body?: object, fallback = "Trash action failed") {
    try {
      await request(path, { method, ...(body ? { body: JSON.stringify(body) } : {}) });
      await refreshAfterTrashChange();
    } catch (cause) {
      setTrashError(errMsg(cause, fallback));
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
    await runPool(targets, 4, async (row) => {
      try {
        await request(objectUrl(row.name), { method: "DELETE" });
        moved += 1;
        cleanedBytes += row.size;
        setDeleteProgress((c) => c ? { ...c, completed: moved, bytes: cleanedBytes } : c);
      } catch (_) {
        failed += 1;
        setDeleteProgress((c) => c ? { ...c, failed } : c);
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
    const hasTypingFilter = search.trim() || prefix.trim() || minSize.trim() || maxSize.trim();
    const timer = window.setTimeout(() => void loadPage(1, null), hasTypingFilter ? 220 : 0);
    return () => window.clearTimeout(timer);
  }, [section, search, searchMode, activeTag, personId, prefix, minSize, maxSize, timeline]);

  useEffect(() => () => {
    loadId.current += 1;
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
      } else if (event.key === "/" && !typing && !document.querySelector("dialog[open]")) {
        event.preventDefault();
        searchInputRef.current?.focus();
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

  async function uploadFiles(files: File[]) {
    setUploadFading(false);
    setUploadPanelOpen(true);
    const queue = files.map((file) => ({
      file,
      id: `${file.name}-${randomId()}`,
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
    await runPool(queue, 3, async ({ file, id }) => {
      try {
        await uploadSingleFile(file, request, (p) => updateUpload(id, { progress: p }));
        updateUpload(id, { progress: 100, state: "done" });
      } catch (cause) {
        updateUpload(id, {
          state: "error",
          error: cause instanceof Error ? cause.message : "Upload failed",
        });
      }
    });
    setPage(1);
    setPageCursors([null]);
    await loadPage(1, null);
    await onUserRefresh();
    void refreshSearchStatus();
  }

  function onFiles(event: ChangeEvent<HTMLInputElement>) {
    const files = Array.from(event.target.files || []);
    if (files.length) void uploadFiles(files);
    event.target.value = "";
  }
  function onDrop(event: DragEvent<HTMLDivElement>) {
    event.preventDefault();
    dragDepth.current = 0;
    setDragging(false);
    const files = Array.from(event.dataTransfer.files);
    if (files.length) void uploadFiles(files);
  }

  const buckets = useMemo(() => (timeline ? groupObjectsByTimeline(rows).map(mediaFirst) : []), [rows, timeline]);
  // The viewer steps through files in the order they are shown.
  const visibleRows = useMemo(() => (timeline ? buckets.flatMap((bucket) => bucket.rows) : rows), [buckets, rows, timeline]);
  const selectedNameSet = useMemo(() => new Set(selectedNames), [selectedNames]);
  const selectedSize = useMemo(() => rows.reduce((total, row) => total + (selectedNameSet.has(row.name) ? row.size : 0), 0), [rows, selectedNameSet]);
  const selectedIndex = selected ? visibleRows.findIndex((r) => r.name === selected.name && r.version === selected.version) : -1;
  const semanticReady = Boolean(searchStatus?.active);
  const smartChips = useMemo(() => {
    if (!searchStatus?.active) return [];
    return searchStatus.available_tags.length ? searchStatus.available_tags : searchStatus.smart_tags;
  }, [searchStatus]);
  const filterCount = [prefix, minSize, maxSize].filter((value) => value.trim()).length;
  const narrowed = Boolean(search.trim() || activeTag || filterCount);
  const libraryOpen = !trashOpen && !adminOpen && !peopleOpen;

  function leavePanels() {
    setTrashOpen(false);
    setAdminOpen(false);
    setPeopleOpen(false);
    setSelectMode(false);
    setSelectedNames([]);
  }
  function openTrash() {
    leavePanels();
    setTrashOpen(true);
  }
  function openAdmin() {
    leavePanels();
    setAdminOpen(true);
  }
  function searchFor(value: string) {
    if (!libraryOpen) leavePanels();
    setSearch(value);
  }
  function clearFilters() {
    setSearch("");
    setActiveTag("");
    setPrefix("");
    setMinSize("");
    setMaxSize("");
  }

  const library: NavItem[] = SECTIONS.map(([key, label, icon]) => ({
    key, label, icon, active: libraryOpen && !personId && section === key, open: () => navigate(key),
  }));
  const places: NavItem[] = [
    ...(people?.active ? [{ key: "people", label: "People", icon: "people" as const, active: peopleOpen || (libraryOpen && personId !== null), open: openPeople }] : []),
    { key: "trash", label: "Trash", icon: "trash", active: trashOpen, open: openTrash },
    ...(user.role === "admin" ? [{ key: "admin", label: "Administration", icon: "admin" as const, active: adminOpen, open: openAdmin }] : []),
  ];
  const wanted = search.trim();
  const shown = nextAfter || page > 1 ? `Page ${page}` : `${plural(rows.length, "file")}${wanted ? ` for “${wanted}”` : ""}`;
  const cardProps = { selecting: selectMode, onOpen: setSelected, onSelect: toggleSelection };

  return (
    <div
      className="shell"
      onDragEnter={(event) => {
        event.preventDefault();
        dragDepth.current += 1;
        if (dragDepth.current === 1) setDragging(true);
      }}
      onDragOver={(event) => {
        event.preventDefault();
      }}
      onDragLeave={() => {
        dragDepth.current = Math.max(0, dragDepth.current - 1);
        if (dragDepth.current === 0) setDragging(false);
      }}
      onDrop={onDrop}
    >
      <aside className="sidebar">
        <div className="brand"><Logo />LocalGarage</div>
        <nav aria-label="Library">
          <NavLinks items={library} />
          <div className="nav-gap" />
          <NavLinks items={places} />
        </nav>
        <div className="sidebar-foot">
          <StorageMeter user={user} />
          <div className="account">
            <div>
              <strong>{user.username}</strong>
              <small>{user.role === "admin" ? "Administrator" : "Member"}</small>
            </div>
            <Button size="icon" variant="ghost" onClick={onLogout} aria-label="Sign out" title="Sign out"><Icon name="signout" /></Button>
          </div>
        </div>
      </aside>
      <main className="main">
        <div className="topbar">
          <div className="search" role="search">
            <Icon name="search" />
            <input
              ref={searchInputRef}
              value={search}
              onChange={(event) => searchFor(event.target.value)}
              aria-label="Search files"
              placeholder={semanticReady ? "Search names and contents" : "Search by name"}
            />
            {search && (
              <button type="button" className="search-clear" onClick={() => setSearch("")} aria-label="Clear search"><Icon name="close" /></button>
            )}
            {semanticReady && (search || searchMode !== "hybrid") && (
              <select value={searchMode} onChange={(event) => setSearchMode(event.target.value as SearchMode)} aria-label="Search in">
                <option value="hybrid">Everything</option>
                <option value="semantic">Contents only</option>
                <option value="lexical">Names only</option>
              </select>
            )}
          </div>
          <label className="button button-default upload-button">
            <Icon name="upload" />
            <span>Upload</span>
            <input type="file" multiple onChange={onFiles} />
          </label>
        </div>
        {trashOpen ? (
          <TrashScreen
            rows={trashRows}
            loading={trashLoading}
            hasMore={trashNextAfter !== null}
            loadingMore={trashLoadingMore}
            onLoadMore={() => void fetchTrash(trashNextAfter)}
            error={trashError}
            onRestore={(row) => void trashAction("/v1/trash/restore", "POST", { name: row.name }, "Could not restore file")}
            onPurge={(row) => void trashAction("/v1/trash/purge", "POST", { name: row.name }, "Could not permanently delete file")}
            onRestoreAll={() => void trashAction("/v1/trash/restore-all", "POST", undefined, "Could not restore files")}
            onPurgeAll={() => void trashAction("/v1/trash", "DELETE", undefined, "Could not empty trash")}
          />
        ) : adminOpen ? (
          <AdminScreen
            user={user}
            searchStatus={searchStatus}
            onSearchRefresh={() => void refreshSearchStatus()}
            onUserRefresh={onUserRefresh}
          />
        ) : peopleOpen ? (
          <>
            <PageHead title="People" note={people?.people.length ? "Choose someone to see their photos." : undefined} />
            <PeopleScreen people={people?.people ?? []} onOpen={(item) => showPerson(item.id)} />
          </>
        ) : (
          <>
            {person ? (
              <header className="page-head">
                <PersonBar
                  key={person.id}
                  person={person}
                  request={request}
                  onChanged={() => void refreshPeople()}
                  onClose={openPeople}
                />
              </header>
            ) : null}
            <PageHead title={person ? undefined : SECTIONS.find(([key]) => key === section)?.[1]} note={loading && !rows.length ? undefined : shown}>
              <Button size="sm" variant="outline" aria-expanded={filtersOpen} onClick={() => setFiltersOpen(!filtersOpen)}>
                <Icon name="filters" />{filterCount ? `Filters (${filterCount})` : "Filters"}
              </Button>
              <Button size="sm" variant="outline" aria-pressed={selectMode} onClick={() => { setSelectMode(!selectMode); setSelectedNames([]); }}>
                <Icon name="select" />Select
              </Button>
              <div className="toggle" role="group" aria-label="Layout">
                <Button size="icon" variant="outline" aria-pressed={view === "grid"} onClick={() => setView("grid")} aria-label="Grid" title="Grid"><Icon name="grid" /></Button>
                <Button size="icon" variant="outline" aria-pressed={view === "list"} onClick={() => setView("list")} aria-label="List" title="List"><Icon name="list" /></Button>
              </div>
            </PageHead>
            {filtersOpen && (
              <div className="filters">
                <label className="field">
                  Folder
                  <Input value={prefix} onChange={(event) => setPrefix(event.target.value)} placeholder="projects/" />
                </label>
                <label className="field">
                  At least (MB)
                  <Input type="number" min="0" step="any" value={minSize} onChange={(event) => setMinSize(event.target.value)} />
                </label>
                <label className="field">
                  At most (MB)
                  <Input type="number" min="0" step="any" value={maxSize} onChange={(event) => setMaxSize(event.target.value)} />
                </label>
                <Button variant="ghost" disabled={!filterCount} onClick={() => { setPrefix(""); setMinSize(""); setMaxSize(""); }}>Clear</Button>
              </div>
            )}
            {semanticReady && !person && smartChips.length > 0 && (
              <div className="chips" role="group" aria-label="Show only">
                {["", ...smartChips].map((tag) => (
                  <button type="button" className="chip" key={tag} aria-pressed={activeTag === tag} onClick={() => setActiveTag((current) => (current === tag ? "" : tag))}>
                    {tag ? tagLabel(tag) : "All"}
                  </button>
                ))}
              </div>
            )}
            {selectMode && (
              <div className="selection" role="status">
                <span>{selectedNames.length ? <><strong>{plural(selectedNames.length, "file")}</strong> selected, {formatBytes(selectedSize)}</> : "Choose the files to move to Trash"}</span>
                <Button size="sm" variant="ghost" onClick={() => setSelectedNames(selectedNames.length === rows.length ? [] : rows.map((row) => row.name))}>{selectedNames.length === rows.length ? "Select none" : "Select all"}</Button>
                <Button size="sm" variant="ghost" onClick={() => { setSelectMode(false); setSelectedNames([]); }}>Cancel</Button>
                <Button size="sm" variant="destructive" onClick={() => setDeleteDialogOpen(true)} disabled={!selectedNames.length}><Icon name="trash" />Move to Trash</Button>
              </div>
            )}
            {semanticReady && Boolean(searchStatus?.pending_count) && (
              <p className="note">Smart search is still reading your files: {searchStatus!.indexed_count} of {searchStatus!.total_count} ready.</p>
            )}
            {error && <p className="form-error" role="alert">{error}</p>}
            {loading && !rows.length ? (
              <div className="tiles" role="status" aria-label="Loading files">
                {Array.from({ length: 18 }, (_, index) => <div className="skeleton" key={index} />)}
              </div>
            ) : !rows.length ? (
              narrowed ? (
                <Empty icon="search" title="No files match" text="Try other words, or clear the search and filters to see everything here.">
                  <Button variant="outline" onClick={clearFilters}>Clear search and filters</Button>
                </Empty>
              ) : person ? (
                <Empty icon="people" title={`No photos of ${person.name}`} text="Open a photo and confirm a face, and matching photos appear here." />
              ) : (
                <Empty icon={section === "all" ? "upload" : kindIcon(section)} title={section === "all" ? "Add your first files" : "Nothing here yet"} text="Drop files anywhere on this page, or choose them from your device.">
                  <label className="button button-default upload-button">
                    Choose files
                    <input type="file" multiple onChange={onFiles} />
                  </label>
                </Empty>
              )
            ) : (
              <div className={`library ${loading ? "is-refreshing" : ""}`} aria-busy={loading}>
                {timeline ? (
                  buckets.map((bucket, index) => (
                    <section className="day" key={bucket.dayKey}>
                      {buckets[index - 1]?.monthKey !== bucket.monthKey && (
                        <h2 className="month">{bucket.yearLabel === bucket.monthLabel ? bucket.monthLabel : `${bucket.monthLabel} ${bucket.yearLabel}`}</h2>
                      )}
                      <div className="day-row">
                        <div className="day-label">
                          <strong>{bucket.dayLabel}</strong>
                          <small>{plural(bucket.rows.length, "file")}</small>
                        </div>
                        <div className="day-content">
                          <FileGroup rows={bucket.rows.filter(isMedia)} className="tiles" look="tile" picked={selectedNameSet} {...cardProps} />
                          <FileGroup rows={bucket.rows.filter((row) => !isMedia(row))} className="files" look="file" picked={selectedNameSet} {...cardProps} />
                        </div>
                      </div>
                    </section>
                  ))
                ) : view === "grid" ? (
                  <FileGroup rows={rows} className="tiles tiles-named" look="named" picked={selectedNameSet} {...cardProps} />
                ) : (
                  <FileGroup rows={rows} className="rows" look="row" picked={selectedNameSet} {...cardProps} />
                )}
              </div>
            )}
            {(page > 1 || nextAfter) && (
              <nav className="pages" aria-label="Pages">
                <Button variant="outline" size="sm" disabled={page <= 1 || loading} onClick={goPrevious}><Icon name="left" />Previous</Button>
                <span className="quiet" aria-live="polite">Page {page}</span>
                <Button variant="outline" size="sm" disabled={!nextAfter || loading} onClick={goNext}>Next<Icon name="right" /></Button>
              </nav>
            )}
          </>
        )}
      </main>
      <MobileNav library={library} places={places} user={user} onLogout={onLogout} />
      {dragging && (
        <div className="drop" aria-hidden="true">
          <Icon name="upload" />
          <h2>Drop files to upload</h2>
        </div>
      )}
      <div className="corner">
        {cleanupResult && <CleanupToast result={cleanupResult} onTrash={() => { setCleanupResult(null); openTrash(); }} onClose={() => setCleanupResult(null)} />}
        {uploadItems.length > 0 && (
          <UploadTray
            items={uploadItems}
            fading={uploadFading}
            open={uploadPanelOpen}
            onToggle={() => setUploadPanelOpen(!uploadPanelOpen)}
            onDismiss={() => { setUploadItems([]); setUploadFading(false); setUploadPanelOpen(false); }}
          />
        )}
      </div>
      {commandOpen && (
        <CommandPalette
          view={view}
          places={[...library, ...places]}
          onSearch={searchFor}
          onFilters={() => { if (!libraryOpen) leavePanels(); setFiltersOpen(true); }}
          onToggleView={() => { if (!libraryOpen) leavePanels(); setView(view === "grid" ? "list" : "grid"); }}
          onClose={() => setCommandOpen(false)}
        />
      )}
      {selected && (
        <Preview
          row={selected}
          index={Math.max(0, selectedIndex)}
          total={visibleRows.length}
          onPrev={() => setSelected(visibleRows[(selectedIndex - 1 + visibleRows.length) % visibleRows.length] || null)}
          onNext={() => setSelected(visibleRows[(selectedIndex + 1) % visibleRows.length] || null)}
          onClose={() => setSelected(null)}
          people={people}
          onPeopleChanged={() => {
            void refreshPeople();
            if (personId) void loadPage(page, pageCursors[page - 1] ?? null);
          }}
          onRestored={() => {
            setSelected(null);
            void loadPage(page, pageCursors[page - 1] ?? null);
            void onUserRefresh();
          }}
          onDeleted={(result) => {
            setSelected(null);
            void refreshPeople();
            setCleanupResult(result);
            setPage(1);
            setPageCursors([null]);
            void loadPage(1, null);
            void onUserRefresh();
          }}
        />
      )}
      <AlertDialog
        open={deleteDialogOpen}
        title={`Move ${plural(selectedNames.length, "file")} to Trash?`}
        description={`This frees ${formatBytes(selectedSize)}. You can restore ${selectedNames.length === 1 ? "it" : "them"} from Trash for 30 days.`}
        confirmLabel="Move to Trash"
        onConfirm={() => void deleteSelected()}
        onCancel={() => setDeleteDialogOpen(false)}
      />
      {deleteProgress && <DeleteProgress progress={deleteProgress} />}
    </div>
  );
}

const isMedia = (row: LibraryObject) => row.kind === "photo" || row.kind === "video";

/** Within a day, photos and videos come first and other files follow. */
function mediaFirst(bucket: TimelineBucket): TimelineBucket {
  return { ...bucket, rows: [...bucket.rows.filter(isMedia), ...bucket.rows.filter((row) => !isMedia(row))] };
}

type CardLook = "tile" | "named" | "file" | "row";
type CardActions = {
  look: CardLook;
  selecting: boolean;
  onOpen: (row: LibraryObject) => void;
  onSelect: (name: string) => void;
};

function FileGroup({ rows, className, picked, ...card }: CardActions & { rows: LibraryObject[]; className: string; picked: ReadonlySet<string> }) {
  if (!rows.length) return null;
  return (
    <div className={className}>
      {rows.map((row) => <FileCard key={`${row.name}-${row.version}`} row={row} selected={picked.has(row.name)} {...card} />)}
    </div>
  );
}

const FileCard = memo(function FileCard({ row, look, selecting, selected, onOpen, onSelect }: CardActions & { row: LibraryObject; selected: boolean }) {
  const name = row.name.split("/").pop();
  const match = row.score === undefined ? "" : `${Math.round(Math.max(0, Math.min(1, row.score)) * 100)}% match`;
  const button = {
    type: "button" as const,
    title: row.name,
    "aria-pressed": selecting ? selected : undefined,
    "aria-label": `${selecting ? "Select" : "Open"} ${row.name}`,
    onClick: () => (selecting ? onSelect(row.name) : onOpen(row)),
  };
  const pick = selecting && <span className="pick"><Icon name="check" /></span>;
  if (look === "row")
    return (
      <button className="row" {...button}>
        {pick || <Icon name={kindIcon(row.kind)} />}
        <span className="row-name">{row.name}</span>
        <span className="row-kind">{match || kindLabel(row.kind)}</span>
        <span className="row-size">{formatBytes(row.size)}</span>
        <span className="row-date">{formatDate(timelineTimestamp(row))}</span>
      </button>
    );
  if (look === "file")
    return (
      <button className="file" {...button}>
        {pick || <Icon name={kindIcon(row.kind)} />}
        <span className="file-copy">
          <strong>{name}</strong>
          <small>{kindLabel(row.kind)}, {formatBytes(row.size)}</small>
        </span>
      </button>
    );
  const photo = row.kind === "photo";
  return (
    <button className={`tile ${photo && look === "tile" ? "tile-quiet" : ""}`} {...button}>
      {photo ? <img src={thumbnailUrl(row.name)} loading="lazy" decoding="async" draggable={false} alt="" /> : <span className="tile-face"><Icon name={row.kind === "video" ? "play" : kindIcon(row.kind)} /></span>}
      {pick}
      <span className="tile-name"><span>{name}</span>{match && <small>{match}</small>}</span>
    </button>
  );
});

function App() {
  const [user, setUser] = useState<SessionUser | null>(null);
  const [loading, setLoading] = useState(true);
  const [notice, setNotice] = useState("");
  async function refreshUser() {
    const result = await request<SessionUser>("/v1/auth/me");
    csrfToken = result.csrf_token || csrfToken;
    setUser(result);
  }
  useEffect(() => {
    onSessionEnded = () => {
      csrfToken = "";
      setNotice(SESSION_ENDED);
      setUser(null);
    };
    void refreshUser()
      .catch(() => setUser(null))
      .finally(() => setLoading(false));
  }, []);
  async function logout() {
    try {
      await request("/v1/auth/logout", { method: "POST" });
    } finally {
      csrfToken = "";
      setNotice("");
      setUser(null);
    }
  }
  if (loading)
    return (
      <div className="boot" role="status">
        <span className="spinner" />
        Opening LocalGarage…
      </div>
    );
  if (!user) return <Login notice={notice} onLogin={setUser} />;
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
