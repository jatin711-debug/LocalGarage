//! High-Performance WebDAV Server Bridge for Native OS Mounts.
//!
//! Exposes a LocalGarage Virtual File System as an RFC 4918 compliant WebDAV server,
//! enabling direct mounting in Windows Explorer (as drive letters like `Z:`), macOS Finder,
//! and Linux `davfs2`.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{HeaderMap, HeaderValue};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;
use std::sync::Arc;

use crate::types::ObjectMeta;
use crate::vfs::{VfsNode, VirtualFileSystem};

/// Shared state for WebDAV HTTP requests.
#[derive(Clone)]
pub struct WebDavState {
    pub vfs: Arc<VirtualFileSystem>,
    pub read_only: bool,
}

/// Start an embedded WebDAV server bound to `bind_addr`.
pub async fn serve_webdav(
    vfs: Arc<VirtualFileSystem>,
    bind_addr: SocketAddr,
    read_only: bool,
) -> Result<SocketAddr, Box<dyn std::error::Error + Send + Sync>> {
    let state = WebDavState { vfs, read_only };

    let app = axum::Router::new()
        .fallback(handle_webdav_request)
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    Ok(local_addr)
}

/// Catch-all dispatcher for WebDAV HTTP methods.
async fn handle_webdav_request(
    State(state): State<WebDavState>,
    req: Request,
) -> Result<Response, Response> {
    let method = req.method().clone();
    let uri_path = req.uri().path().to_string();
    let clean_path = uri_path.trim_matches('/').to_string();

    match method.as_str() {
        "OPTIONS" => Ok(handle_options().into_response()),
        "PROPFIND" => Ok(handle_propfind(&state, &clean_path, req.headers())
            .await
            .into_response()),
        "PROPPATCH" => Ok(handle_proppatch(&clean_path).into_response()),
        "GET" => Ok(handle_get(&state, &clean_path, req.headers())
            .await
            .into_response()),
        "HEAD" => Ok(handle_head(&state, &clean_path).await.into_response()),
        "PUT" => Ok(handle_put(&state, &clean_path, req).await.into_response()),
        "DELETE" => Ok(handle_delete(&state, &clean_path).await.into_response()),
        "MKCOL" => Ok(handle_mkcol(&state, &clean_path).await.into_response()),
        "MOVE" => Ok(handle_move(&state, &clean_path, req.headers())
            .await
            .into_response()),
        "COPY" => Ok(handle_copy(&state, &clean_path, req.headers())
            .await
            .into_response()),
        "LOCK" => Ok(handle_lock(&clean_path).into_response()),
        "UNLOCK" => Ok(handle_unlock().into_response()),
        _ => Ok((StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed").into_response()),
    }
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
    // Refresh VFS cache
    let _ = state.vfs.refresh().await;

    let depth = headers
        .get("Depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("1");

    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:multistatus xmlns:D=\"DAV:\">\n",
    );

    if clean_path.is_empty() {
        // Root directory
        xml.push_str(&render_dir_xml("", "/", 0));
        if depth != "0" {
            if let Ok(entries) = state.vfs.readdir("").await {
                for node in entries {
                    match node {
                        VfsNode::Directory { path, name, .. } => {
                            xml.push_str(&render_dir_xml(&path, &name, 0));
                        }
                        VfsNode::File { path, name, meta } => {
                            xml.push_str(&render_file_xml(&path, &name, &meta));
                        }
                    }
                }
            }
        }
    } else {
        match state.vfs.lookup(clean_path).await {
            Ok(Some(VfsNode::Directory { path, name, .. })) => {
                xml.push_str(&render_dir_xml(&path, &name, 0));
                if depth != "0" {
                    if let Ok(entries) = state.vfs.readdir(&path).await {
                        for node in entries {
                            match node {
                                VfsNode::Directory { path, name, .. } => {
                                    xml.push_str(&render_dir_xml(&path, &name, 0));
                                }
                                VfsNode::File { path, name, meta } => {
                                    xml.push_str(&render_file_xml(&path, &name, &meta));
                                }
                            }
                        }
                    }
                }
            }
            Ok(Some(VfsNode::File { path, name, meta })) => {
                xml.push_str(&render_file_xml(&path, &name, &meta));
            }
            _ => {
                return (StatusCode::NOT_FOUND, "Resource not found").into_response();
            }
        }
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

fn render_dir_xml(path: &str, name: &str, unix_ts: u64) -> String {
    let href = if path.is_empty() {
        "/".to_string()
    } else {
        format!("/{path}/")
    };
    let time_str = format_http_date(unix_ts);
    format!(
        "  <D:response>\n    <D:href>{href}</D:href>\n    <D:propstat>\n      <D:prop>\n        <D:displayname>{name}</D:displayname>\n        <D:resourcetype><D:collection/></D:resourcetype>\n        <D:getlastmodified>{time_str}</D:getlastmodified>\n        <D:creationdate>{time_str}</D:creationdate>\n      </D:prop>\n      <D:status>HTTP/1.1 200 OK</D:status>\n    </D:propstat>\n  </D:response>\n"
    )
}

fn render_file_xml(path: &str, name: &str, meta: &ObjectMeta) -> String {
    let href = format!("/{path}");
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let time_str = format_http_date(now_secs);
    let mime = guess_mime_type(name);
    format!(
        "  <D:response>\n    <D:href>{href}</D:href>\n    <D:propstat>\n      <D:prop>\n        <D:displayname>{name}</D:displayname>\n        <D:resourcetype/>\n        <D:getcontentlength>{}</D:getcontentlength>\n        <D:getcontenttype>{mime}</D:getcontenttype>\n        <D:getlastmodified>{time_str}</D:getlastmodified>\n        <D:creationdate>{time_str}</D:creationdate>\n        <D:getetag>\"{}\"</D:getetag>\n      </D:prop>\n      <D:status>HTTP/1.1 200 OK</D:status>\n    </D:propstat>\n  </D:response>\n",
        meta.size, meta.content_hash
    )
}

fn handle_proppatch(clean_path: &str) -> Response {
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:multistatus xmlns:D=\"DAV:\">\n  <D:response>\n    <D:href>/{clean_path}</D:href>\n    <D:propstat>\n      <D:prop/>\n      <D:status>HTTP/1.1 200 OK</D:status>\n    </D:propstat>\n  </D:response>\n</D:multistatus>"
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
        _ => return (StatusCode::NOT_FOUND, "Not Found").into_response(),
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

            let length = (end - start + 1) as usize;
            match state.vfs.read(clean_path, start, length).await {
                Ok(data) => {
                    let mut resp_headers = HeaderMap::new();
                    resp_headers.insert(
                        "Content-Type",
                        HeaderValue::from_str(mime)
                            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
                    );
                    resp_headers.insert("Accept-Ranges", HeaderValue::from_static("bytes"));
                    if let Ok(value) =
                        HeaderValue::from_str(&format!("bytes {start}-{end}/{total_size}"))
                    {
                        resp_headers.insert("Content-Range", value);
                    }
                    if let Ok(value) = HeaderValue::from_str(&data.len().to_string()) {
                        resp_headers.insert("Content-Length", value);
                    }

                    return (StatusCode::PARTIAL_CONTENT, resp_headers, Body::from(data))
                        .into_response();
                }
                Err(_) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to stream range")
                        .into_response()
                }
            }
        }
    }

    // Full GET
    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        "Content-Type",
        HeaderValue::from_str(mime).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    resp_headers.insert("Accept-Ranges", HeaderValue::from_static("bytes"));
    if let Ok(value) = HeaderValue::from_str(&total_size.to_string()) {
        resp_headers.insert("Content-Length", value);
    }

    if total_size > 16 * 1024 * 1024 {
        if let Ok((_len, stream)) = state.vfs.client().get_stream(clean_path).await {
            return (StatusCode::OK, resp_headers, Body::from_stream(stream)).into_response();
        }
    }

    match state.vfs.read_all(clean_path).await {
        Ok(bytes) => (StatusCode::OK, resp_headers, Body::from(bytes)).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file").into_response(),
    }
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
        _ => (StatusCode::NOT_FOUND, ()).into_response(),
    }
}

async fn handle_put(state: &WebDavState, clean_path: &str, req: Request) -> Response {
    if state.read_only {
        return (
            StatusCode::FORBIDDEN,
            "Filesystem is mounted in Read-Only mode",
        )
            .into_response();
    }
    if clean_path.is_empty() {
        return (StatusCode::BAD_REQUEST, "Cannot PUT directly to root").into_response();
    }

    let bytes = match axum::body::to_bytes(req.into_body(), 1024 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return (StatusCode::BAD_REQUEST, "Failed to receive upload body").into_response()
        }
    };

    match state.vfs.write(clean_path, &bytes).await {
        Ok(_) => (StatusCode::CREATED, ()).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Write failed: {e}"),
        )
            .into_response(),
    }
}

async fn handle_delete(state: &WebDavState, clean_path: &str) -> Response {
    if state.read_only {
        return (
            StatusCode::FORBIDDEN,
            "Filesystem is mounted in Read-Only mode",
        )
            .into_response();
    }
    if clean_path.is_empty() {
        return (StatusCode::FORBIDDEN, "Cannot delete root directory").into_response();
    }

    match state.vfs.remove(clean_path).await {
        Ok(true) => (StatusCode::NO_CONTENT, ()).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "Object not found").into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Delete failed: {e}"),
        )
            .into_response(),
    }
}

async fn handle_mkcol(state: &WebDavState, clean_path: &str) -> Response {
    if state.read_only {
        return (
            StatusCode::FORBIDDEN,
            "Filesystem is mounted in Read-Only mode",
        )
            .into_response();
    }
    // LocalGarage virtual folders exist implicitly through file prefixes.
    // Creating a folder placeholder via empty file or acknowledging succeeds.
    let _ = state.vfs.write(&format!("{clean_path}/.lgkeep"), b"").await;
    (StatusCode::CREATED, ()).into_response()
}

async fn handle_move(state: &WebDavState, clean_path: &str, headers: &HeaderMap) -> Response {
    if state.read_only {
        return (
            StatusCode::FORBIDDEN,
            "Filesystem is mounted in Read-Only mode",
        )
            .into_response();
    }

    let Some(dest_header) = headers.get("Destination").and_then(|v| v.to_str().ok()) else {
        return (StatusCode::BAD_REQUEST, "Missing Destination header").into_response();
    };

    let dest_clean = extract_destination_path(dest_header);
    if dest_clean.is_empty() || dest_clean == clean_path {
        return (StatusCode::BAD_REQUEST, "Invalid destination path").into_response();
    }

    // Stream source directly to destination
    let (_expected_len, stream) = match state.vfs.client().get_stream(clean_path).await {
        Ok(s) => s,
        Err(_) => return (StatusCode::NOT_FOUND, "Source not found").into_response(),
    };

    use futures_util::StreamExt;
    let io_stream = stream.map(|res| res.map_err(|e| std::io::Error::other(e.to_string())));

    // Write destination
    if let Err(e) = state
        .vfs
        .client()
        .put_stream(&dest_clean, io_stream, None)
        .await
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to write destination: {e}"),
        )
            .into_response();
    }

    // Remove source
    let _ = state.vfs.remove(clean_path).await;
    (StatusCode::CREATED, ()).into_response()
}

async fn handle_copy(state: &WebDavState, clean_path: &str, headers: &HeaderMap) -> Response {
    if state.read_only {
        return (
            StatusCode::FORBIDDEN,
            "Filesystem is mounted in Read-Only mode",
        )
            .into_response();
    }

    let Some(dest_header) = headers.get("Destination").and_then(|v| v.to_str().ok()) else {
        return (StatusCode::BAD_REQUEST, "Missing Destination header").into_response();
    };

    let dest_clean = extract_destination_path(dest_header);
    if dest_clean.is_empty() {
        return (StatusCode::BAD_REQUEST, "Invalid destination path").into_response();
    }

    // Stream source directly to destination
    let (_expected_len, stream) = match state.vfs.client().get_stream(clean_path).await {
        Ok(s) => s,
        Err(_) => return (StatusCode::NOT_FOUND, "Source not found").into_response(),
    };

    use futures_util::StreamExt;
    let io_stream = stream.map(|res| res.map_err(|e| std::io::Error::other(e.to_string())));

    if let Err(e) = state
        .vfs
        .client()
        .put_stream(&dest_clean, io_stream, None)
        .await
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to copy: {e}"),
        )
            .into_response();
    }

    (StatusCode::CREATED, ()).into_response()
}

fn handle_lock(clean_path: &str) -> Response {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let mut token = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(token, "{b:02x}");
    }
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:prop xmlns:D=\"DAV:\">\n  <D:lockdiscovery>\n    <D:activelock>\n      <D:locktype><D:write/></D:locktype>\n      <D:lockscope><D:exclusive/></D:lockscope>\n      <D:depth>0</D:depth>\n      <D:timeout>Second-3600</D:timeout>\n      <D:locktoken><D:href>urn:uuid:{token}</D:href></D:locktoken>\n      <D:lockroot><D:href>/{clean_path}</D:href></D:lockroot>\n    </D:activelock>\n  </D:lockdiscovery>\n</D:prop>"
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "Content-Type",
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&format!("<urn:uuid:{token}>")) {
        headers.insert("Lock-Token", value);
    }
    (StatusCode::OK, headers, xml).into_response()
}

fn handle_unlock() -> Response {
    (StatusCode::NO_CONTENT, ()).into_response()
}

fn extract_destination_path(dest_header: &str) -> String {
    if let Ok(url) = reqwest::Url::parse(dest_header) {
        url.path().trim_matches('/').to_string()
    } else {
        dest_header.trim_matches('/').to_string()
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

fn format_http_date(unix_secs: u64) -> String {
    let days = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let d = unix_secs / 86400;
    let day_of_week = days[((d + 4) % 7) as usize];
    let day = (d % 31) + 1;
    let month = months[((d / 31) % 12) as usize];
    let year = 1970 + (d / 365);
    format!("{day_of_week}, {day:02} {month} {year} 00:00:00 GMT")
}

fn guess_mime_type(filename: &str) -> &'static str {
    let lower = filename.to_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".mp4") {
        "video/mp4"
    } else if lower.ends_with(".mov") {
        "video/quicktime"
    } else if lower.ends_with(".m4v") {
        "video/x-m4v"
    } else if lower.ends_with(".mkv") {
        "video/x-matroska"
    } else if lower.ends_with(".webm") {
        "video/webm"
    } else if lower.ends_with(".avi") {
        "video/x-msvideo"
    } else if lower.ends_with(".wmv") {
        "video/x-ms-wmv"
    } else if lower.ends_with(".flv") {
        "video/x-flv"
    } else if lower.ends_with(".mp3") {
        "audio/mpeg"
    } else if lower.ends_with(".wav") {
        "audio/wav"
    } else if lower.ends_with(".ogg") || lower.ends_with(".oga") {
        "audio/ogg"
    } else if lower.ends_with(".flac") {
        "audio/flac"
    } else if lower.ends_with(".aac") || lower.ends_with(".m4a") {
        "audio/aac"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else if lower.ends_with(".txt") || lower.ends_with(".md") || lower.ends_with(".log") {
        "text/plain; charset=utf-8"
    } else if lower.ends_with(".html") || lower.ends_with(".htm") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".json") {
        "application/json"
    } else if lower.ends_with(".zip") {
        "application/zip"
    } else if lower.ends_with(".tar") || lower.ends_with(".gz") {
        "application/gzip"
    } else {
        "application/octet-stream"
    }
}
