//! High-Performance WebDAV Server Bridge for Native OS Mounts.
//!
//! Exposes a LocalGarage Virtual File System as an RFC 4918 compliant WebDAV server,
//! enabling direct mounting in Windows Explorer (as drive letters like `Z:`), macOS Finder,
//! and Linux `davfs2`.
//!
//! Request paths are percent-decoded into object names, and every name echoed
//! back (hrefs, display names) is percent-encoded and XML-escaped. Uploads and
//! server-side copies are streamed with their declared length, so the bridge
//! never buffers a whole object and bounded-quota accounts keep working.
//!
//! Locking is a small in-memory, advisory table: exclusive write locks of
//! depth 0 with a bounded timeout. It protects cooperating WebDAV clients of
//! this bridge from each other; it does not stop other LocalGarage clients
//! from writing, and it does not survive a restart of the bridge.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{HeaderMap, HeaderValue};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::{stream, StreamExt, TryStreamExt};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
mod auth;
use auth::MountAuth;

use crate::encoding::{encode_path_segment, percent_decode_path, xml_escape};
use crate::error::Error;
use crate::types::ObjectMeta;
use crate::vfs::{VfsNode, VirtualFileSystem};

/// How long PROPFIND may answer from the cached listing before re-listing.
const PROPFIND_LISTING_TTL: Duration = Duration::from_secs(3);
/// Lock lifetime when the client does not ask for one, and the longest
/// lifetime granted for any request.
const LOCK_TIMEOUT_DEFAULT: Duration = Duration::from_secs(3600);
const LOCK_TIMEOUT_MAX: Duration = Duration::from_secs(3600);
/// LOCK bodies are tiny XML documents.
const LOCK_BODY_LIMIT: usize = 64 * 1024;
/// Bounded concurrency for folder COPY/MOVE transfers.
const WEBDAV_TRANSFER_CONCURRENCY: usize = 4;

/// Shared state for WebDAV HTTP requests.
#[derive(Clone)]
pub struct WebDavState {
    pub vfs: Arc<VirtualFileSystem>,
    pub read_only: bool,
    locks: LockTable,
}

impl WebDavState {
    pub fn new(vfs: Arc<VirtualFileSystem>, read_only: bool) -> Self {
        WebDavState {
            vfs,
            read_only,
            locks: LockTable::default(),
        }
    }
}

/// Local connection details for one running bridge. The password grants access
/// only to this mount and is discarded when the process exits.
pub struct WebDavMount {
    pub addr: SocketAddr,
    pub password: String,
}

/// Username paired with the per-mount password.
pub const MOUNT_USER: &str = "lgmount";

/// Start a loopback-only bridge and return the credentials required by its clients.
pub async fn serve_webdav(
    vfs: Arc<VirtualFileSystem>,
    bind_addr: SocketAddr,
    read_only: bool,
) -> Result<WebDavMount, Box<dyn std::error::Error + Send + Sync>> {
    if !bind_addr.ip().is_loopback() {
        return Err("the WebDAV bridge requires a loopback address".into());
    }
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let auth = MountAuth::new(local_addr)?;
    let mount = WebDavMount {
        addr: local_addr,
        password: auth.password.clone(),
    };
    let state = WebDavState::new(vfs, read_only);

    let app = axum::Router::new()
        .fallback(handle_webdav_request)
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(auth),
            auth::authorize,
        ))
        .with_state(state);

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    Ok(mount)
}

/// Catch-all dispatcher for WebDAV HTTP methods.
async fn handle_webdav_request(State(state): State<WebDavState>, req: Request) -> Response {
    let Some(decoded) = percent_decode_path(req.uri().path()) else {
        return (
            StatusCode::BAD_REQUEST,
            "Malformed percent-encoding in path",
        )
            .into_response();
    };
    let clean_path = decoded.trim_matches('/').to_string();

    match req.method().as_str() {
        "OPTIONS" => handle_options(),
        "PROPFIND" => handle_propfind(&state, &clean_path, req.headers()).await,
        "PROPPATCH" => handle_proppatch(&clean_path),
        "GET" => handle_get(&state, &clean_path, req.headers()).await,
        "HEAD" => handle_head(&state, &clean_path).await,
        "PUT" => handle_put(&state, &clean_path, req).await,
        "DELETE" => handle_delete(&state, &clean_path, req.headers()).await,
        "MKCOL" => handle_mkcol(&state, &clean_path, req.headers()).await,
        "MOVE" => handle_move(&state, &clean_path, req.headers()).await,
        "COPY" => handle_copy(&state, &clean_path, req.headers()).await,
        "LOCK" => handle_lock(&state, &clean_path, req).await,
        "UNLOCK" => handle_unlock(&state, &clean_path, req.headers()).await,
        _ => (StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed").into_response(),
    }
}

/// Translate an SDK failure into the status a WebDAV client should see.
fn upstream_status(error: &Error) -> StatusCode {
    match error {
        Error::NotFound { .. } => StatusCode::NOT_FOUND,
        Error::InvalidName { .. } => StatusCode::BAD_REQUEST,
        Error::Unauthorized { .. } => StatusCode::FORBIDDEN,
        Error::Api { status, .. } => {
            if *status == StatusCode::UNAUTHORIZED {
                // The bridge's own credentials were refused; asking the
                // WebDAV client to authenticate would not help.
                StatusCode::FORBIDDEN
            } else if status.is_client_error()
                || *status == StatusCode::INSUFFICIENT_STORAGE
                || *status == StatusCode::SERVICE_UNAVAILABLE
            {
                *status
            } else {
                StatusCode::BAD_GATEWAY
            }
        }
        Error::Http(_) | Error::Json(_) | Error::TruncatedDownload { .. } => {
            StatusCode::BAD_GATEWAY
        }
        Error::Configuration(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn upstream_failure(context: &str, error: &Error) -> Response {
    (upstream_status(error), format!("{context}: {error}")).into_response()
}

fn read_only_response() -> Response {
    (
        StatusCode::FORBIDDEN,
        "Filesystem is mounted in Read-Only mode",
    )
        .into_response()
}

fn locked_response(path: &str) -> Response {
    (
        StatusCode::LOCKED,
        format!("/{path} is locked; supply its lock token in the If header"),
    )
        .into_response()
}

fn handle_options() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert("DAV", HeaderValue::from_static("1, 2"));
    headers.insert("MS-Author-Via", HeaderValue::from_static("DAV"));
    headers.insert(
        "Allow",
        HeaderValue::from_static(
            "OPTIONS, GET, HEAD, POST, PUT, DELETE, TRACE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK",
        ),
    );
    headers.insert("Accept-Ranges", HeaderValue::from_static("bytes"));
    (StatusCode::OK, headers, ()).into_response()
}

async fn handle_propfind(state: &WebDavState, clean_path: &str, headers: &HeaderMap) -> Response {
    // Explorer and Finder issue PROPFIND in bursts; one listing serves them.
    if let Err(error) = state.vfs.refresh_if_stale(PROPFIND_LISTING_TTL).await {
        return upstream_failure("Listing failed", &error);
    }

    let depth = headers
        .get("Depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("1");

    let target = if clean_path.is_empty() {
        Ok(Some(VfsNode::Directory {
            name: "/".to_string(),
            path: String::new(),
            entries: Vec::new(),
        }))
    } else {
        state.vfs.lookup(clean_path).await
    };

    // Folders exist only as name prefixes and carry no timestamp of their own;
    // they are reported as of this listing.
    let listed_at = unix_now_secs();
    let mut xml = String::with_capacity(512);
    xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:multistatus xmlns:D=\"DAV:\">\n");
    match target {
        Ok(Some(VfsNode::Directory { path, name, .. })) => {
            append_dir_xml(&mut xml, &path, &name, listed_at);
            if depth != "0" {
                match state.vfs.readdir(&path).await {
                    Ok(entries) => {
                        xml.reserve(entries.len().saturating_mul(384));
                        for node in entries {
                            match node {
                                VfsNode::Directory { path, name, .. } => {
                                    append_dir_xml(&mut xml, &path, &name, listed_at);
                                }
                                VfsNode::File { path, name, meta } => {
                                    append_file_xml(&mut xml, &path, &name, &meta);
                                }
                            }
                        }
                    }
                    Err(error) => return upstream_failure("Listing failed", &error),
                }
            }
        }
        Ok(Some(VfsNode::File { path, name, meta })) => {
            append_file_xml(&mut xml, &path, &name, &meta);
        }
        Ok(None) => {
            return (StatusCode::NOT_FOUND, "Resource not found").into_response();
        }
        Err(error) => return upstream_failure("Lookup failed", &error),
    }

    xml.push_str("</D:multistatus>");

    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        "Content-Type",
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    resp_headers.insert("DAV", HeaderValue::from_static("1, 2"));

    (StatusCode::MULTI_STATUS, resp_headers, xml).into_response()
}

/// Absolute href for a path: each segment percent-encoded, then XML-escaped.
fn href_for(path: &str, collection: bool) -> String {
    if path.is_empty() {
        return "/".to_string();
    }
    let mut href = String::with_capacity(path.len() + 2);
    for segment in path.split('/') {
        href.push('/');
        href.push_str(&encode_path_segment(segment));
    }
    if collection {
        href.push('/');
    }
    xml_escape(&href)
}

fn append_dir_xml(out: &mut String, path: &str, name: &str, unix_ts: u64) {
    let href = href_for(path, true);
    let name = xml_escape(name);
    let modified = format_http_date(unix_ts);
    let created = format_rfc3339(unix_ts);
    let _ = write!(
        out,
        "  <D:response>\n    <D:href>{href}</D:href>\n    <D:propstat>\n      <D:prop>\n        <D:displayname>{name}</D:displayname>\n        <D:resourcetype><D:collection/></D:resourcetype>\n        <D:getlastmodified>{modified}</D:getlastmodified>\n        <D:creationdate>{created}</D:creationdate>\n      </D:prop>\n      <D:status>HTTP/1.1 200 OK</D:status>\n    </D:propstat>\n  </D:response>\n"
    );
}

fn append_file_xml(out: &mut String, path: &str, name: &str, meta: &ObjectMeta) {
    let href = href_for(path, false);
    // Each version is immutable, so the time it was committed is both when
    // this content was created and when the name last changed.
    let committed = if meta.created_at_unix_ms == 0 {
        unix_now_secs()
    } else {
        meta.created_at_unix_ms / 1000
    };
    let modified = format_http_date(committed);
    let created = format_rfc3339(committed);
    let mime = if !meta.mime_type.is_empty() && meta.mime_type != "application/octet-stream" {
        meta.mime_type.as_str()
    } else {
        guess_mime_type(name)
    };
    let name = xml_escape(name);
    let etag = xml_escape(&meta.content_hash);
    let _ = write!(
        out,
        "  <D:response>\n    <D:href>{href}</D:href>\n    <D:propstat>\n      <D:prop>\n        <D:displayname>{name}</D:displayname>\n        <D:resourcetype/>\n        <D:getcontentlength>{}</D:getcontentlength>\n        <D:getcontenttype>{mime}</D:getcontenttype>\n        <D:getlastmodified>{modified}</D:getlastmodified>\n        <D:creationdate>{created}</D:creationdate>\n        <D:getetag>\"{etag}\"</D:getetag>\n      </D:prop>\n      <D:status>HTTP/1.1 200 OK</D:status>\n    </D:propstat>\n  </D:response>\n",
        meta.size
    );
}

fn handle_proppatch(clean_path: &str) -> Response {
    let href = href_for(clean_path, false);
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:multistatus xmlns:D=\"DAV:\">\n  <D:response>\n    <D:href>{href}</D:href>\n    <D:propstat>\n      <D:prop/>\n      <D:status>HTTP/1.1 200 OK</D:status>\n    </D:propstat>\n  </D:response>\n</D:multistatus>"
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "Content-Type",
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    (StatusCode::MULTI_STATUS, headers, xml).into_response()
}

async fn handle_get(state: &WebDavState, clean_path: &str, headers: &HeaderMap) -> Response {
    if clean_path.is_empty() {
        return (StatusCode::OK, "LocalGarage WebDAV Root").into_response();
    }

    let node = match state.vfs.lookup(clean_path).await {
        Ok(Some(n)) => n,
        Ok(None) => return (StatusCode::NOT_FOUND, "Not Found").into_response(),
        Err(error) => return upstream_failure("Lookup failed", &error),
    };

    if node.is_dir() {
        return (StatusCode::OK, format!("Directory: /{clean_path}")).into_response();
    }

    let total_size = node.size();
    let mime = guess_mime_type(node.name());

    // Check Range header
    if let Some(range_val) = headers.get("Range").and_then(|v| v.to_str().ok()) {
        if let Some((start, mut end)) = parse_range_header(range_val, total_size) {
            // For open-ended or large streaming ranges, cap chunk window to 16 MiB
            // so media players (Windows Media Player, VLC, QuickTime) start playing in 0.05s.
            let max_chunk = 16 * 1024 * 1024;
            if end - start + 1 > max_chunk {
                end = (start + max_chunk - 1).min(total_size.saturating_sub(1));
            }

            // Streamed through, not buffered: the window bounds how much one
            // request asks for, never how much memory it holds.
            let download = match state
                .vfs
                .client()
                .get_range_download(clean_path, start, end)
                .await
            {
                Ok(download) => download,
                Err(error) => return upstream_failure("Failed to stream range", &error),
            };
            // The live response is authoritative: the listing may predate a
            // newer, shorter version.
            let (first, last, total) = download.content_range().unwrap_or((start, end, total_size));
            let mut resp_headers = HeaderMap::new();
            resp_headers.insert(
                "Content-Type",
                HeaderValue::from_str(mime)
                    .unwrap_or(HeaderValue::from_static("application/octet-stream")),
            );
            resp_headers.insert("Accept-Ranges", HeaderValue::from_static("bytes"));
            if let Ok(value) = HeaderValue::from_str(&format!("bytes {first}-{last}/{total}")) {
                resp_headers.insert("Content-Range", value);
            }
            if let Some(len) = download.content_length() {
                resp_headers.insert("Content-Length", HeaderValue::from(len));
            }
            // A short upstream body ends this response with an error, so the
            // client sees the truncation rather than a clean short range.
            return (
                StatusCode::PARTIAL_CONTENT,
                resp_headers,
                Body::from_stream(download.into_stream()),
            )
                .into_response();
        }
    }

    // Full GET: stream through. The length comes from the live response, not
    // the cached listing, which may predate a newer version.
    let download = match state.vfs.client().get_object_stream(clean_path).await {
        Ok(download) => download,
        Err(error) => return upstream_failure("Failed to read file", &error),
    };
    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        "Content-Type",
        HeaderValue::from_str(mime).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    resp_headers.insert("Accept-Ranges", HeaderValue::from_static("bytes"));
    if let Some(len) = download.content_length() {
        resp_headers.insert("Content-Length", HeaderValue::from(len));
    }
    // A short or failed upstream body ends this response with an error
    // rather than a clean end, so the client sees the truncation.
    (
        StatusCode::OK,
        resp_headers,
        Body::from_stream(download.into_stream()),
    )
        .into_response()
}

async fn handle_head(state: &WebDavState, clean_path: &str) -> Response {
    if clean_path.is_empty() {
        return (StatusCode::OK, ()).into_response();
    }

    match state.vfs.lookup(clean_path).await {
        Ok(Some(node)) => {
            let mut resp_headers = HeaderMap::new();
            let mime = guess_mime_type(node.name());
            resp_headers.insert(
                "Content-Type",
                HeaderValue::from_str(mime)
                    .unwrap_or(HeaderValue::from_static("application/octet-stream")),
            );
            resp_headers.insert("Accept-Ranges", HeaderValue::from_static("bytes"));
            if let Ok(value) = HeaderValue::from_str(&node.size().to_string()) {
                resp_headers.insert("Content-Length", value);
            }
            (StatusCode::OK, resp_headers, ()).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, ()).into_response(),
        Err(error) => (upstream_status(&error), ()).into_response(),
    }
}

fn declared_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("Content-Length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
}

async fn handle_put(state: &WebDavState, clean_path: &str, req: Request) -> Response {
    if state.read_only {
        return read_only_response();
    }
    if clean_path.is_empty() {
        return (StatusCode::BAD_REQUEST, "Cannot PUT directly to root").into_response();
    }
    let headers = req.headers();
    if !state.locks.permits(clean_path, &submitted_tokens(headers)) {
        return locked_response(clean_path);
    }

    // Stream the request body straight through; a declared length is passed
    // on so bounded-quota accounts accept the upload.
    let len = declared_length(headers);
    let stream = req
        .into_body()
        .into_data_stream()
        .map_err(std::io::Error::other);
    match state.vfs.write_stream(clean_path, stream, len).await {
        Ok(_) => (StatusCode::CREATED, ()).into_response(),
        Err(error) => upstream_failure("Write failed", &error),
    }
}

async fn handle_delete(state: &WebDavState, clean_path: &str, headers: &HeaderMap) -> Response {
    if state.read_only {
        return read_only_response();
    }
    if clean_path.is_empty() {
        return (StatusCode::FORBIDDEN, "Cannot delete root directory").into_response();
    }
    if !state.locks.permits(clean_path, &submitted_tokens(headers)) {
        return locked_response(clean_path);
    }

    match state.vfs.remove(clean_path).await {
        Ok(true) => {
            state.locks.clear(clean_path);
            (StatusCode::NO_CONTENT, ()).into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, "Object not found").into_response(),
        Err(error) => upstream_failure("Delete failed", &error),
    }
}

async fn handle_mkcol(state: &WebDavState, clean_path: &str, headers: &HeaderMap) -> Response {
    if state.read_only {
        return read_only_response();
    }
    if clean_path.is_empty() {
        return (StatusCode::METHOD_NOT_ALLOWED, "The root collection exists").into_response();
    }
    if !state.locks.permits(clean_path, &submitted_tokens(headers)) {
        return locked_response(clean_path);
    }
    // LocalGarage folders exist implicitly through name prefixes, so an empty
    // collection is materialized with a placeholder object. The collection
    // exists only if that write committed.
    match state
        .vfs
        .write_bytes(&format!("{clean_path}/.lgkeep"), bytes::Bytes::new())
        .await
    {
        Ok(_) => (StatusCode::CREATED, ()).into_response(),
        Err(error) => upstream_failure("Failed to create collection", &error),
    }
}

/// Resolve the decoded, slash-trimmed object path named by `Destination`.
fn destination_path(headers: &HeaderMap) -> Result<String, (StatusCode, &'static str)> {
    let Some(dest_header) = headers.get("Destination").and_then(|v| v.to_str().ok()) else {
        return Err((StatusCode::BAD_REQUEST, "Missing Destination header"));
    };
    let raw_path = match reqwest::Url::parse(dest_header) {
        Ok(url) => url.path().to_string(),
        Err(_) => dest_header.to_string(),
    };
    match percent_decode_path(&raw_path) {
        Some(path) => Ok(path.trim_matches('/').to_string()),
        None => Err((
            StatusCode::BAD_REQUEST,
            "Malformed percent-encoding in Destination",
        )),
    }
}

/// Stream one object to another name, carrying the source length so the
/// destination upload declares it.
async fn copy_object(
    state: &WebDavState,
    source: &str,
    dest: &str,
) -> Result<(), (StatusCode, String)> {
    let download = match state.vfs.client().get_object_stream(source).await {
        Ok(download) => download,
        Err(error) => {
            return Err((
                upstream_status(&error),
                format!("Failed to read source: {error}"),
            ))
        }
    };
    let len = download.content_length();
    let stream = download.into_stream().map_err(std::io::Error::other);
    match state.vfs.write_stream(dest, stream, len).await {
        Ok(_) => Ok(()),
        Err(error) => Err((
            upstream_status(&error),
            format!("Failed to write destination: {error}"),
        )),
    }
}

/// Whether a MOVE or COPY may replace an existing destination. RFC 4918
/// section 10.6: an absent header means `T`.
fn overwrite_allowed(headers: &HeaderMap) -> bool {
    !headers
        .get("Overwrite")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("F"))
}

/// Every object name under a folder, walking the paginated listing. The
/// cached tree is not authoritative enough to decide what a transfer moves.
async fn names_under(state: &WebDavState, folder: &str) -> Result<Vec<String>, Error> {
    let prefix = format!("{folder}/");
    let mut names = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = state
            .vfs
            .client()
            .list(&prefix, after.as_deref(), Some(1000))
            .await?;
        let page_names: Vec<String> = if page.objects.is_empty() {
            page.names
        } else {
            page.objects.into_iter().map(|object| object.name).collect()
        };
        names.extend(page_names);
        match page.next_after {
            Some(next) if after.as_deref() != Some(next.as_str()) => after = Some(next),
            _ => break,
        }
    }
    Ok(names)
}

/// What exists at a path: a file, the objects of a folder, or nothing.
async fn resolve(state: &WebDavState, path: &str) -> Result<Option<(bool, Vec<String>)>, Error> {
    match state.vfs.lookup(path).await? {
        Some(VfsNode::File { .. }) => Ok(Some((false, vec![path.to_string()]))),
        Some(VfsNode::Directory { .. }) => Ok(Some((true, names_under(state, path).await?))),
        None => {
            // The cache may not know a folder created elsewhere.
            let names = names_under(state, path).await?;
            Ok((!names.is_empty()).then_some((true, names)))
        }
    }
}

/// MOVE and COPY of a file or a whole folder.
///
/// Objects are copied one by one, so the transfer is not atomic: a failure
/// part way leaves every source in place and reports the error, with any
/// destination objects already written kept. With `Overwrite: T` the
/// destination ends up exactly the source: objects there that the transfer
/// did not write are removed after the copy, the outcome RFC 4918 describes
/// as deleting the destination first, without destroying it before the copy
/// is known to have succeeded. A MOVE removes its sources last.
async fn transfer(
    state: &WebDavState,
    clean_path: &str,
    headers: &HeaderMap,
    remove_source: bool,
) -> Response {
    if state.read_only {
        return read_only_response();
    }
    let dest_clean = match destination_path(headers) {
        Ok(path) => path,
        Err(failure) => return failure.into_response(),
    };
    if clean_path.is_empty() || dest_clean.is_empty() {
        return (StatusCode::BAD_REQUEST, "Invalid destination path").into_response();
    }
    if dest_clean == clean_path || dest_clean.starts_with(&format!("{clean_path}/")) {
        return (
            StatusCode::FORBIDDEN,
            "The destination is the source or inside it",
        )
            .into_response();
    }

    let (source_is_folder, sources) = match resolve(state, clean_path).await {
        Ok(Some(found)) => found,
        Ok(None) => return (StatusCode::NOT_FOUND, "Source not found").into_response(),
        Err(error) => return upstream_failure("Lookup failed", &error),
    };
    let existing = match resolve(state, &dest_clean).await {
        Ok(found) => found.map(|(_, names)| names),
        Err(error) => return upstream_failure("Lookup failed", &error),
    };
    let destination_existed = existing.is_some();
    if destination_existed && !overwrite_allowed(headers) {
        return (
            StatusCode::PRECONDITION_FAILED,
            "The destination exists and Overwrite is F",
        )
            .into_response();
    }

    let pairs: Vec<(String, String)> = sources
        .into_iter()
        .map(|source| {
            let dest = if source_is_folder {
                let suffix = source
                    .strip_prefix(clean_path)
                    .unwrap_or(&source)
                    .trim_start_matches('/');
                format!("{dest_clean}/{suffix}")
            } else {
                dest_clean.clone()
            };
            (source, dest)
        })
        .collect();
    let dest_set: HashSet<&str> = pairs.iter().map(|(_, dest)| dest.as_str()).collect();
    let stale: Vec<String> = existing
        .unwrap_or_default()
        .into_iter()
        .filter(|name| !dest_set.contains(name.as_str()))
        .collect();

    let tokens = submitted_tokens(headers);
    let mut guarded: Vec<&str> = Vec::with_capacity(pairs.len() * 2 + stale.len());
    for (source, dest) in &pairs {
        if remove_source {
            guarded.push(source.as_str());
        }
        guarded.push(dest.as_str());
    }
    guarded.extend(stale.iter().map(String::as_str));
    for path in &guarded {
        if !state.locks.permits(path, &tokens) {
            return locked_response(path);
        }
    }

    if pairs.len() <= 1 {
        for (source, dest) in &pairs {
            if let Err(failure) = copy_object(state, source, dest).await {
                return failure.into_response();
            }
        }
    } else {
        let mut copies = stream::iter(0..pairs.len())
            .map(|idx| {
                let (source, dest) = &pairs[idx];
                copy_object(state, source, dest)
            })
            .buffer_unordered(WEBDAV_TRANSFER_CONCURRENCY);
        while let Some(res) = copies.next().await {
            if let Err(failure) = res {
                return failure.into_response();
            }
        }
    }

    if stale.len() <= 1 {
        for name in &stale {
            if let Err(error) = state.vfs.remove(name).await {
                return upstream_failure(
                    "The destination was written but its old contents could not be removed",
                    &error,
                );
            }
            state.locks.clear(name);
        }
    } else {
        let mut removals = stream::iter(0..stale.len())
            .map(|idx| {
                let name = &stale[idx];
                async move {
                    state.vfs.remove(name).await?;
                    state.locks.clear(name);
                    Ok::<(), Error>(())
                }
            })
            .buffer_unordered(WEBDAV_TRANSFER_CONCURRENCY);
        while let Some(res) = removals.next().await {
            if let Err(error) = res {
                return upstream_failure(
                    "The destination was written but its old contents could not be removed",
                    &error,
                );
            }
        }
    }

    if remove_source {
        // The destination is committed; the move is complete only once every
        // source is gone. A source that has already disappeared counts.
        if pairs.len() <= 1 {
            for (source, _) in &pairs {
                if let Err(error) = state.vfs.remove(source).await {
                    return upstream_failure(
                        "Destination was written but the source could not be removed",
                        &error,
                    );
                }
                state.locks.clear(source);
            }
        } else {
            let mut removals = stream::iter(0..pairs.len())
                .map(|idx| {
                    let (source, _) = &pairs[idx];
                    async move {
                        state.vfs.remove(source).await?;
                        state.locks.clear(source);
                        Ok::<(), Error>(())
                    }
                })
                .buffer_unordered(WEBDAV_TRANSFER_CONCURRENCY);
            while let Some(res) = removals.next().await {
                if let Err(error) = res {
                    return upstream_failure(
                        "Destination was written but the source could not be removed",
                        &error,
                    );
                }
            }
        }
    }

    // RFC 4918 sections 9.8.5 and 9.9.4: a new resource is 201, a replaced
    // one 204.
    if destination_existed {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::CREATED.into_response()
    }
}

async fn handle_move(state: &WebDavState, clean_path: &str, headers: &HeaderMap) -> Response {
    transfer(state, clean_path, headers, true).await
}

async fn handle_copy(state: &WebDavState, clean_path: &str, headers: &HeaderMap) -> Response {
    transfer(state, clean_path, headers, false).await
}

// ---- locking ----

#[derive(Clone, Debug)]
struct LockEntry {
    token: String,
    owner: Option<String>,
    timeout: Duration,
    expires_at: Instant,
}

/// Exclusive, depth-0 write locks keyed by decoded object path.
#[derive(Clone, Default)]
struct LockTable {
    inner: Arc<Mutex<HashMap<String, LockEntry>>>,
}

impl LockTable {
    fn lock_map(&self) -> std::sync::MutexGuard<'_, HashMap<String, LockEntry>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether a write to `path` may proceed: the path is unlocked, its lock
    /// has expired, or the request presents the lock's token.
    fn permits(&self, path: &str, tokens: &[String]) -> bool {
        let mut locks = self.lock_map();
        match locks.get(path) {
            None => true,
            Some(entry) if entry.expires_at <= Instant::now() => {
                locks.remove(path);
                true
            }
            Some(entry) => tokens.contains(&entry.token),
        }
    }

    /// Grant a new lock, or `None` if an unexpired lock already holds `path`.
    fn acquire(
        &self,
        path: &str,
        owner: Option<String>,
        timeout: Duration,
        token: String,
    ) -> Option<LockEntry> {
        let mut locks = self.lock_map();
        let now = Instant::now();
        if locks.len() > 256 {
            locks.retain(|_, entry| entry.expires_at > now);
        }
        if locks.get(path).is_some_and(|entry| entry.expires_at > now) {
            return None;
        }
        let entry = LockEntry {
            token,
            owner,
            timeout,
            expires_at: now + timeout,
        };
        locks.insert(path.to_string(), entry.clone());
        Some(entry)
    }

    /// Extend the lock on `path` if one of `tokens` is its token.
    fn refresh(&self, path: &str, tokens: &[String], timeout: Duration) -> Option<LockEntry> {
        let mut locks = self.lock_map();
        let now = Instant::now();
        let entry = locks.get_mut(path)?;
        if entry.expires_at <= now || !tokens.contains(&entry.token) {
            return None;
        }
        entry.timeout = timeout;
        entry.expires_at = now + timeout;
        Some(entry.clone())
    }

    /// Remove the lock on `path` if `token` is its token.
    fn release(&self, path: &str, token: &str) -> bool {
        let mut locks = self.lock_map();
        let now = Instant::now();
        match locks.get(path) {
            Some(entry) if entry.token == token && entry.expires_at > now => {
                locks.remove(path);
                true
            }
            _ => false,
        }
    }

    /// Drop any lock on a resource that no longer exists.
    fn clear(&self, path: &str) {
        self.lock_map().remove(path);
    }
}

/// Lock tokens presented by the request, from `If` and `Lock-Token`.
///
/// Every `<...>` coded URL using a lock-token scheme counts. Resource tags
/// and entity tags in the `If` grammar are not lock tokens and are ignored, as
/// are `Not` conditions; this bridge only needs "does the client hold the
/// token".
fn submitted_tokens(headers: &HeaderMap) -> Vec<String> {
    let mut tokens = Vec::new();
    for name in ["If", "Lock-Token"] {
        for value in headers.get_all(name) {
            let Ok(value) = value.to_str() else {
                continue;
            };
            let mut rest = value;
            while let Some(start) = rest.find('<') {
                let after = &rest[start + 1..];
                let Some(end) = after.find('>') else {
                    break;
                };
                let candidate = after[..end].trim();
                if candidate.starts_with("urn:uuid:") || candidate.starts_with("opaquelocktoken:") {
                    tokens.push(candidate.to_string());
                }
                rest = &after[end + 1..];
            }
        }
    }
    tokens
}

/// Parse `Timeout: Second-N` / `Infinite`, clamped to [`LOCK_TIMEOUT_MAX`].
fn requested_timeout(headers: &HeaderMap) -> Duration {
    let Some(value) = headers.get("Timeout").and_then(|v| v.to_str().ok()) else {
        return LOCK_TIMEOUT_DEFAULT;
    };
    for candidate in value.split(',').map(str::trim) {
        if candidate.eq_ignore_ascii_case("Infinite") {
            return LOCK_TIMEOUT_MAX;
        }
        if let Some(seconds) = candidate
            .get(..7)
            .filter(|prefix| prefix.eq_ignore_ascii_case("Second-"))
            .and_then(|_| candidate.get(7..))
            .and_then(|digits| digits.parse::<u64>().ok())
        {
            return Duration::from_secs(seconds.max(1)).min(LOCK_TIMEOUT_MAX);
        }
    }
    LOCK_TIMEOUT_DEFAULT
}

fn new_lock_token() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    // RFC 4122 version 4, variant 1.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Some(format!(
        "urn:uuid:{}-{}-{}-{}-{}",
        hex.get(0..8)?,
        hex.get(8..12)?,
        hex.get(12..16)?,
        hex.get(16..20)?,
        hex.get(20..32)?
    ))
}

fn decode_xml_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Whether an XML tag name (with or without a namespace prefix) is `local`.
fn tag_is(tag: &str, local: &str) -> bool {
    let name = tag
        .trim_start_matches('/')
        .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .next()
        .unwrap_or("");
    name == local || name.rsplit_once(':').is_some_and(|(_, tail)| tail == local)
}

/// Text content of the `<owner>` element of a LOCK body, tags stripped.
fn extract_owner(body: &str) -> Option<String> {
    let mut search = 0;
    let content_start = loop {
        let open = search + body.get(search..)?.find('<')?;
        let close = open + body.get(open..)?.find('>')?;
        let tag = body.get(open + 1..close)?;
        if !tag.starts_with('/') && tag_is(tag, "owner") {
            if tag.ends_with('/') {
                return None;
            }
            break close + 1;
        }
        search = close + 1;
    };

    let mut text = String::new();
    let mut cursor = content_start;
    loop {
        let open = cursor + body.get(cursor..)?.find('<')?;
        text.push_str(body.get(cursor..open)?);
        let close = open + body.get(open..)?.find('>')?;
        let tag = body.get(open + 1..close)?;
        if tag.starts_with('/') && tag_is(tag, "owner") {
            break;
        }
        cursor = close + 1;
    }
    let text = decode_xml_entities(text.trim());
    (!text.is_empty()).then_some(text)
}

fn lock_discovery_response(status: StatusCode, path: &str, entry: &LockEntry) -> Response {
    let root = href_for(path, false);
    let token = xml_escape(&entry.token);
    let owner = entry
        .owner
        .as_deref()
        .map(|owner| format!("      <D:owner>{}</D:owner>\n", xml_escape(owner)))
        .unwrap_or_default();
    let seconds = entry.timeout.as_secs();
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:prop xmlns:D=\"DAV:\">\n  <D:lockdiscovery>\n    <D:activelock>\n      <D:locktype><D:write/></D:locktype>\n      <D:lockscope><D:exclusive/></D:lockscope>\n      <D:depth>0</D:depth>\n{owner}      <D:timeout>Second-{seconds}</D:timeout>\n      <D:locktoken><D:href>{token}</D:href></D:locktoken>\n      <D:lockroot><D:href>{root}</D:href></D:lockroot>\n    </D:activelock>\n  </D:lockdiscovery>\n</D:prop>"
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "Content-Type",
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&format!("<{}>", entry.token)) {
        headers.insert("Lock-Token", value);
    }
    (status, headers, xml).into_response()
}

async fn handle_lock(state: &WebDavState, clean_path: &str, req: Request) -> Response {
    let timeout = requested_timeout(req.headers());
    let tokens = submitted_tokens(req.headers());
    let body = match axum::body::to_bytes(req.into_body(), LOCK_BODY_LIMIT).await {
        Ok(body) => body,
        Err(_) => return (StatusCode::BAD_REQUEST, "Unreadable LOCK body").into_response(),
    };
    let body = String::from_utf8_lossy(&body);

    if body.trim().is_empty() {
        // A LOCK without a body refreshes a lock the client already holds.
        if tokens.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                "A LOCK refresh requires the lock token in the If header",
            )
                .into_response();
        }
        return match state.locks.refresh(clean_path, &tokens, timeout) {
            Some(entry) => lock_discovery_response(StatusCode::OK, clean_path, &entry),
            None => (
                StatusCode::PRECONDITION_FAILED,
                "No matching lock to refresh",
            )
                .into_response(),
        };
    }

    let Some(token) = new_lock_token() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not generate a lock token",
        )
            .into_response();
    };
    match state
        .locks
        .acquire(clean_path, extract_owner(&body), timeout, token)
    {
        Some(entry) => lock_discovery_response(StatusCode::OK, clean_path, &entry),
        None => locked_response(clean_path),
    }
}

async fn handle_unlock(state: &WebDavState, clean_path: &str, headers: &HeaderMap) -> Response {
    let token = headers
        .get("Lock-Token")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .trim()
                .to_string()
        });
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "Missing Lock-Token header").into_response();
    };
    if state.locks.release(clean_path, &token) {
        (StatusCode::NO_CONTENT, ()).into_response()
    } else {
        (
            StatusCode::CONFLICT,
            "Lock token does not match a lock on this resource",
        )
            .into_response()
    }
}

fn parse_range_header(range_str: &str, total_size: u64) -> Option<(u64, u64)> {
    if total_size == 0 {
        return None;
    }
    let s = range_str.strip_prefix("bytes=")?;
    // Take the first range if multiple comma-separated ranges are given
    let s = s.split(',').next()?.trim();
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 2 {
        return None;
    }
    if parts[0].is_empty() {
        // Suffix range: bytes=-1048576 (last N bytes for video moov atom)
        let suffix_len: u64 = parts[1].parse().ok()?;
        let start = total_size.saturating_sub(suffix_len);
        let end = total_size.saturating_sub(1);
        Some((start, end))
    } else {
        let start: u64 = parts[0].parse().ok()?;
        let end: u64 = if parts[1].is_empty() {
            total_size.saturating_sub(1)
        } else {
            parts[1].parse().ok()?
        };
        if start <= end && start < total_size {
            Some((start, end.min(total_size.saturating_sub(1))))
        } else {
            None
        }
    }
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Proleptic Gregorian `(year, month, day)` for days since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn split_unix(unix_secs: u64) -> (i64, (i64, u32, u32), u64, u64, u64) {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    (
        days,
        civil_from_days(days),
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60,
    )
}

/// RFC 7231 IMF-fixdate, as `getlastmodified` requires.
fn format_http_date(unix_secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (days, (year, month, day), hour, minute, second) = split_unix(unix_secs);
    let weekday = DAYS[days.rem_euclid(7) as usize];
    let month = MONTHS[(month - 1) as usize];
    format!("{weekday}, {day:02} {month} {year} {hour:02}:{minute:02}:{second:02} GMT")
}

/// RFC 3339 date-time, as `creationdate` requires.
fn format_rfc3339(unix_secs: u64) -> String {
    let (_, (year, month, day), hour, minute, second) = split_unix(unix_secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn guess_mime_type(filename: &str) -> &'static str {
    let Some((_, ext)) = filename.rsplit_once('.') else {
        return "application/octet-stream";
    };
    if ext.eq_ignore_ascii_case("png") {
        "image/png"
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        "image/jpeg"
    } else if ext.eq_ignore_ascii_case("gif") {
        "image/gif"
    } else if ext.eq_ignore_ascii_case("webp") {
        "image/webp"
    } else if ext.eq_ignore_ascii_case("svg") {
        "image/svg+xml"
    } else if ext.eq_ignore_ascii_case("mp4") {
        "video/mp4"
    } else if ext.eq_ignore_ascii_case("mov") {
        "video/quicktime"
    } else if ext.eq_ignore_ascii_case("m4v") {
        "video/x-m4v"
    } else if ext.eq_ignore_ascii_case("mkv") {
        "video/x-matroska"
    } else if ext.eq_ignore_ascii_case("webm") {
        "video/webm"
    } else if ext.eq_ignore_ascii_case("avi") {
        "video/x-msvideo"
    } else if ext.eq_ignore_ascii_case("wmv") {
        "video/x-ms-wmv"
    } else if ext.eq_ignore_ascii_case("flv") {
        "video/x-flv"
    } else if ext.eq_ignore_ascii_case("mp3") {
        "audio/mpeg"
    } else if ext.eq_ignore_ascii_case("wav") {
        "audio/wav"
    } else if ext.eq_ignore_ascii_case("ogg") || ext.eq_ignore_ascii_case("oga") {
        "audio/ogg"
    } else if ext.eq_ignore_ascii_case("flac") {
        "audio/flac"
    } else if ext.eq_ignore_ascii_case("aac") || ext.eq_ignore_ascii_case("m4a") {
        "audio/aac"
    } else if ext.eq_ignore_ascii_case("pdf") {
        "application/pdf"
    } else if ext.eq_ignore_ascii_case("txt")
        || ext.eq_ignore_ascii_case("md")
        || ext.eq_ignore_ascii_case("log")
    {
        "text/plain; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
        "text/html; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("json") {
        "application/json"
    } else if ext.eq_ignore_ascii_case("zip") {
        "application/zip"
    } else if ext.eq_ignore_ascii_case("tar") || ext.eq_ignore_ascii_case("gz") {
        "application/gzip"
    } else {
        "application/octet-stream"
    }
}

#[cfg(test)]
mod date_tests {
    use super::{format_http_date, format_rfc3339};

    #[test]
    fn dates_are_formatted_per_their_rfcs() {
        // The example date of RFC 7231 section 7.1.1.1.
        assert_eq!(
            format_http_date(784_111_777),
            "Sun, 06 Nov 1994 08:49:37 GMT"
        );
        assert_eq!(format_rfc3339(784_111_777), "1994-11-06T08:49:37Z");
        assert_eq!(format_http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        // A leap day, and the turn of a century that is a leap year.
        assert_eq!(format_rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(
            format_http_date(1_709_164_800),
            "Thu, 29 Feb 2024 00:00:00 GMT"
        );
    }
}
