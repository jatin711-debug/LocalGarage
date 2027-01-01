//! LocalGarage Rust Client SDK.
//!
//! Provides an ergonomic asynchronous client to interact with LocalGarage nodes.

pub mod encoding;
pub mod error;
pub mod types;
pub mod vfs;
#[cfg(feature = "webdav")]
pub mod webdav;

pub use bytes::Bytes;
pub use encoding::{encode_object_path, encode_path_segment};
pub use error::{Error, Result};
pub use types::{
    HealthResponse, LibraryQuery, ListResponse, ObjectMeta, SessionStatus, StageChunkMeta,
    TrashObject, TrashResponse,
};
pub use vfs::{VfsNode, VirtualFileSystem};
#[cfg(feature = "webdav")]
pub use webdav::{serve_webdav, WebDavMount, WebDavState};

/// Maximum plaintext payload accepted for one resumable session chunk. The
/// daemon encrypts each session chunk independently, so splitting must happen
/// before the request rather than after ciphertext is produced.
pub const SESSION_CHUNK_MAX: usize = 4 * 1024 * 1024;

/// Largest buffer reserved up front from a server-declared Content-Length when
/// collecting a download into memory. Larger bodies still download; the
/// buffer simply grows instead of trusting the header with one allocation.
const DOWNLOAD_PREALLOC_MAX: u64 = 64 * 1024 * 1024;

use reqwest::header::{
    HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, ETAG, RANGE,
};
use reqwest::{Client as HttpClient, StatusCode};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

fn default_http_builder() -> reqwest::ClientBuilder {
    HttpClient::builder()
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
}

fn precompute_auth_header(token: Option<&str>) -> Option<HeaderValue> {
    token.and_then(|t| HeaderValue::from_str(&format!("Bearer {t}")).ok())
}

/// Client for communicating with a LocalGarage daemon endpoint.
#[derive(Clone, Debug)]
pub struct Client {
    endpoint: String,
    auth_header: Option<HeaderValue>,
    /// Cookie and CSRF token of a signed-in session, instead of a bearer token.
    session: Option<(HeaderValue, HeaderValue)>,
    http: HttpClient,
}

impl Client {
    /// Create a client without authentication (for open local daemons).
    pub fn new(endpoint: impl Into<String>) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        Ok(Client {
            endpoint,
            auth_header: None,
            session: None,
            http: default_http_builder().build()?,
        })
    }

    /// Create a client with a bearer token.
    pub fn with_token(endpoint: impl Into<String>, token: impl Into<String>) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        let token = token.into();
        Ok(Client {
            endpoint,
            auth_header: precompute_auth_header(Some(&token)),
            session: None,
            http: default_http_builder().build()?,
        })
    }

    /// Create a client with a caller-owned HTTP transport.
    ///
    /// This is useful for long-lived applications such as the TUI, which need
    /// one configured connection pool with explicit timeouts and TLS policy
    /// instead of constructing a fresh transport for every refresh.
    pub fn with_http_client(
        endpoint: impl Into<String>,
        token: Option<String>,
        http: HttpClient,
    ) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        Ok(Client {
            endpoint,
            auth_header: precompute_auth_header(token.as_deref()),
            session: None,
            http,
        })
    }

    /// Create a client for an HTTPS endpoint with a trusted root certificate in PEM format.
    pub fn with_root_certificate(
        endpoint: impl Into<String>,
        token: Option<String>,
        cert_pem: &[u8],
    ) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        let cert = reqwest::Certificate::from_pem(cert_pem)?;
        let http = default_http_builder().add_root_certificate(cert).build()?;
        Ok(Client {
            endpoint,
            auth_header: precompute_auth_header(token.as_deref()),
            session: None,
            http,
        })
    }

    /// Create a client that accepts invalid TLS certificates.
    ///
    /// This disables server identity verification and is intended only for
    /// explicit local development. Prefer a trusted root or an `lg://` URI with
    /// a SHA-256 certificate fingerprint.
    pub fn danger_insecure_tls(endpoint: impl Into<String>, token: Option<String>) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        let http = default_http_builder()
            .danger_accept_invalid_certs(true)
            .build()?;
        Ok(Client {
            endpoint,
            auth_header: precompute_auth_header(token.as_deref()),
            session: None,
            http,
        })
    }

    /// Create an HTTPS client that accepts only the certificate with the given
    /// SHA-256 fingerprint.
    ///
    /// A fingerprint is an explicit server-identity trust decision. The TLS
    /// handshake signatures are still verified, while CA and hostname checks
    /// are replaced by exact leaf-certificate pinning.
    pub fn with_pinned_certificate(
        endpoint: impl Into<String>,
        token: Option<String>,
        fingerprint: &str,
    ) -> Result<Self> {
        let endpoint = endpoint.into().trim_end_matches('/').to_string();
        if !endpoint.starts_with("https://") {
            return Err(Error::Configuration(
                "certificate pinning requires an HTTPS endpoint".to_string(),
            ));
        }

        let expected = parse_fingerprint(fingerprint)?;
        let provider = rustls::crypto::ring::default_provider();
        let verifier = FingerprintVerifier {
            expected,
            algorithms: provider.signature_verification_algorithms,
        };
        let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|error| Error::Configuration(error.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let http = default_http_builder().use_preconfigured_tls(tls).build()?;
        Ok(Client {
            endpoint,
            auth_header: precompute_auth_header(token.as_deref()),
            session: None,
            http,
        })
    }

    /// Parse a connection URI while preserving secure TLS defaults.
    ///
    /// Standard HTTPS endpoints use platform/WebPKI certificate validation.
    /// An `lg://` URI carrying `fp=` pins that exact leaf certificate. TLS
    /// validation is disabled only when `insecure` is explicitly true.
    pub fn from_uri(uri: &str, override_token: Option<String>, insecure: bool) -> Result<Self> {
        let parsed = parse_connection_uri(uri)?;
        let final_token = override_token.or(parsed.token);

        if parsed.endpoint.starts_with("https://") {
            if insecure {
                Self::danger_insecure_tls(parsed.endpoint, final_token)
            } else if let Some(fingerprint) = parsed.fingerprint {
                Self::with_pinned_certificate(parsed.endpoint, final_token, &fingerprint)
            } else if let Some(token) = final_token {
                Self::with_token(parsed.endpoint, token)
            } else {
                Self::new(parsed.endpoint)
            }
        } else if let Some(token) = final_token {
            Self::with_token(parsed.endpoint, token)
        } else {
            Self::new(parsed.endpoint)
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Whether requests go through a network without encryption, where anybody
    /// on the way can read them.
    pub fn is_exposed(&self) -> bool {
        let Ok(url) = reqwest::Url::parse(&self.endpoint) else {
            return true;
        };
        let host = url.host_str().unwrap_or_default();
        let this_machine = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        url.scheme() != "https" && !this_machine
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.endpoint)
    }

    /// URL of one object, with every segment of `name` percent-encoded so
    /// characters such as `#`, `?`, `%` and spaces stay part of the name.
    fn object_url(&self, name: &str) -> Result<String> {
        Ok(format!(
            "{}/v1/objects/{}",
            self.endpoint,
            encode_object_path(name)?
        ))
    }

    fn auth_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(val) = &self.auth_header {
            headers.insert(AUTHORIZATION, val.clone());
        }
        if let Some((cookie, csrf)) = &self.session {
            headers.insert(reqwest::header::COOKIE, cookie.clone());
            headers.insert("x-csrf-token", csrf.clone());
        }
        headers
    }

    /// Sign in with an account's password. The returned client acts as that
    /// account until [`Client::sign_out`], for 12 hours at most.
    ///
    /// Programs should use a bearer token instead; this is for a person at a
    /// terminal, and for obtaining the first token.
    ///
    /// The password is sent as it is. Ask [`Client::is_exposed`] first whether
    /// others can read it on the way.
    pub async fn sign_in(&self, username: &str, password: &str) -> Result<Client> {
        #[derive(serde::Deserialize)]
        struct Login {
            csrf_token: String,
            must_change_password: bool,
        }
        let res = self
            .http
            .post(self.url("/v1/auth/login"))
            .json(&serde_json::json!({ "username": username, "password": password }))
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(api_error(res, "sign_in_failed").await);
        }
        let cookie = res
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .and_then(|value| HeaderValue::from_str(value).ok());
        let login: Login = res.json().await?;
        if login.must_change_password {
            return Err(Error::Configuration(
                "the account still has a temporary password; change it in the dashboard first"
                    .to_string(),
            ));
        }
        let session = cookie.zip(HeaderValue::from_str(&login.csrf_token).ok());
        if session.is_none() {
            return Err(Error::Configuration(
                "the node answered the sign-in without a session".to_string(),
            ));
        }
        Ok(Client {
            endpoint: self.endpoint.clone(),
            auth_header: None,
            session,
            http: self.http.clone(),
        })
    }

    /// End the session of a client returned by [`Client::sign_in`].
    pub async fn sign_out(self) -> Result<()> {
        let res = self
            .http
            .post(self.url("/v1/auth/logout"))
            .headers(self.auth_headers())
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(api_error(res, "sign_out_failed").await);
        }
        Ok(())
    }

    /// Put an object from an in-memory buffer.
    ///
    /// Success means the daemon's journal commit for the new version is
    /// durable. See [`Client::put_with_idempotency`] for retries.
    pub async fn put(&self, name: &str, data: impl Into<Bytes>) -> Result<ObjectMeta> {
        self.put_with_idempotency(name, data, None).await
    }

    /// Put an object from an in-memory buffer under an idempotency key.
    ///
    /// Every buffered put carries a key; one is generated when `None` is
    /// given. A write the node reports as committed but not yet visible
    /// (`index_behind`), or refused while its index catches up
    /// (`index_stale`, `upload_raced`), is re-sent with the same key up to
    /// [`WRITE_RETRIES`] times. The daemon applies a key once, so a re-sent
    /// write returns the original result (`deduplicated` set) rather than a
    /// second version. When retries run out the error is returned; check
    /// [`Error::is_committed`] before treating the write as lost.
    pub async fn put_with_idempotency(
        &self,
        name: &str,
        data: impl Into<Bytes>,
        idempotency_key: Option<&str>,
    ) -> Result<ObjectMeta> {
        // Declare the length explicitly: the transport omits Content-Length
        // for an empty body, and bounded-quota accounts reject uploads that
        // do not declare one.
        let data = data.into();
        let len = data.len() as u64;
        let generated;
        let key = match idempotency_key {
            Some(key) => key,
            None => {
                generated = new_idempotency_key()?;
                generated.as_str()
            }
        };
        let mut attempt = 0;
        loop {
            let body = reqwest::Body::from(data.clone());
            match self.put_body(name, body, Some(len), Some(key)).await {
                Err(error) if error.is_retryable_write() && attempt < WRITE_RETRIES => {
                    tokio::time::sleep(write_retry_delay(attempt)).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// Stream an object's payload to the daemon without buffering it in
    /// memory.
    ///
    /// No Content-Length is declared, so the body is sent chunked. Accounts
    /// with a storage quota require a declared length; use
    /// [`Client::put_stream_sized`] whenever the size is known in advance.
    pub async fn put_stream<S>(
        &self,
        name: &str,
        stream: S,
        idempotency_key: Option<&str>,
    ) -> Result<ObjectMeta>
    where
        S: futures_util::Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + 'static,
    {
        self.put_body(
            name,
            reqwest::Body::wrap_stream(stream),
            None,
            idempotency_key,
        )
        .await
    }

    /// Stream an object's payload with a declared length.
    ///
    /// `len` is sent as Content-Length, which the daemon requires for
    /// bounded-quota accounts and uses to reject over-quota uploads before
    /// any bytes are stored. The body is checked against `len` on the way
    /// out: if the stream ends early or yields more than `len` bytes, the
    /// request body fails and the daemon commits nothing.
    pub async fn put_stream_sized<S>(
        &self,
        name: &str,
        stream: S,
        len: u64,
        idempotency_key: Option<&str>,
    ) -> Result<ObjectMeta>
    where
        S: futures_util::Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + 'static,
    {
        let guarded = exact_length_stream(stream, len);
        self.put_body(
            name,
            reqwest::Body::wrap_stream(guarded),
            Some(len),
            idempotency_key,
        )
        .await
    }

    async fn put_body(
        &self,
        name: &str,
        body: reqwest::Body,
        declared_len: Option<u64>,
        idempotency_key: Option<&str>,
    ) -> Result<ObjectMeta> {
        let mut req = self
            .http
            .put(self.object_url(name)?)
            .headers(self.auth_headers())
            .header(CONTENT_TYPE, "application/octet-stream");
        if let Some(len) = declared_len {
            req = req.header(CONTENT_LENGTH, len);
        }
        if let Some(key) = idempotency_key {
            req = req.header("x-lg-idempotency-key", key);
        }

        let res = req.body(body).send().await?;
        handle_error(res.status(), name, res).await
    }

    /// The current version of an object and the ones it replaced, newest
    /// first. Pass the page's `next_before` as `before` for the next page.
    pub async fn list_versions(
        &self,
        name: &str,
        before: Option<u64>,
        limit: Option<usize>,
    ) -> Result<VersionsResponse> {
        let mut req = self
            .http
            .get(self.url("/v1/versions"))
            .headers(self.auth_headers())
            .query(&[("name", name)]);
        if let Some(before) = before {
            req = req.query(&[("before", before)]);
        }
        if let Some(limit) = limit {
            req = req.query(&[("limit", limit)]);
        }
        let res = req.send().await?;
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }
        Ok(res.json().await?)
    }

    /// [`Client::get_object_stream`] for one version of an object.
    pub async fn get_version_stream(&self, name: &str, version: u64) -> Result<ObjectDownload> {
        let res = self
            .http
            .get(self.object_url(name)?)
            .query(&[("version", version)])
            .headers(self.auth_headers())
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }
        Ok(ObjectDownload::new(res))
    }

    /// Make an older version current again. It is committed as a new version,
    /// so the one it replaces can be brought back the same way.
    pub async fn restore_version(&self, name: &str, version: u64) -> Result<ObjectMeta> {
        let res = self
            .http
            .post(self.url("/v1/versions/restore"))
            .headers(self.auth_headers())
            .json(&json!({ "name": name, "version": version }))
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }
        Ok(res.json().await?)
    }

    /// Permanently remove one older version of an object, or all of them. The
    /// current version stays. `false` if there was nothing to remove.
    pub async fn purge_versions(&self, name: &str, version: Option<u64>) -> Result<bool> {
        let res = self
            .http
            .post(self.url("/v1/versions/purge"))
            .headers(self.auth_headers())
            .json(&json!({ "name": name, "version": version }))
            .send()
            .await?;
        match res.status() {
            StatusCode::NO_CONTENT => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => Err(api_error(res, "error").await),
        }
    }

    async fn send_object_get(
        &self,
        name: &str,
        range: Option<String>,
    ) -> Result<reqwest::Response> {
        let mut req = self
            .http
            .get(self.object_url(name)?)
            .headers(self.auth_headers());
        if let Some(range) = range {
            req = req.header(RANGE, range);
        }
        let res = req.send().await?;
        check_object_response(name, res).await
    }

    /// Pass a reader's `Range` and `If-Range` on as they are. Whether it gets a
    /// part or everything is the daemon's answer.
    pub(crate) async fn get_object_as_asked(
        &self,
        name: &str,
        asked: &HeaderMap,
    ) -> Result<ObjectDownload> {
        let mut req = self
            .http
            .get(self.object_url(name)?)
            .headers(self.auth_headers());
        for header in [RANGE, reqwest::header::IF_RANGE] {
            if let Some(value) = asked.get(&header) {
                req = req.header(header, value);
            }
        }
        let res = check_object_response(name, req.send().await?).await?;
        Ok(ObjectDownload::new(res))
    }

    /// Download an object as a non-blocking byte stream.
    ///
    /// The returned length is the advertised Content-Length, or 0 when the
    /// server sent none. The stream does not check that length; prefer
    /// [`Client::get_object_stream`], which does.
    pub async fn get_stream(
        &self,
        name: &str,
    ) -> Result<(
        u64,
        impl futures_util::Stream<Item = std::result::Result<Bytes, reqwest::Error>>,
    )> {
        let res = self.send_object_get(name, None).await?;
        let expected_len = content_length(res.headers()).unwrap_or(0);
        Ok((expected_len, res.bytes_stream()))
    }

    /// Stream a specific byte range of an object.
    pub async fn get_range_stream(
        &self,
        name: &str,
        start: u64,
        end: u64,
    ) -> Result<(
        u64,
        impl futures_util::Stream<Item = std::result::Result<Bytes, reqwest::Error>>,
    )> {
        let res = self
            .send_object_get(name, Some(format!("bytes={start}-{end}")))
            .await?;
        let content_len = content_length(res.headers()).unwrap_or(0);
        Ok((content_len, res.bytes_stream()))
    }

    /// Open a streaming, length-verified download of bytes `start..=end`.
    ///
    /// The server may answer with fewer bytes than asked for when the object
    /// is shorter; [`ObjectDownload::content_range`] reports what it sent.
    pub async fn get_range_download(
        &self,
        name: &str,
        start: u64,
        end: u64,
    ) -> Result<ObjectDownload> {
        let res = self
            .send_object_get(name, Some(format!("bytes={start}-{end}")))
            .await?;
        Ok(ObjectDownload::new(res))
    }

    /// Open a streaming, length-verified download of a whole object.
    ///
    /// Use this to write large objects to disk without holding them in
    /// memory. See [`ObjectDownload`] for the verification contract.
    pub async fn get_object_stream(&self, name: &str) -> Result<ObjectDownload> {
        let res = self.send_object_get(name, None).await?;
        Ok(ObjectDownload::new(res))
    }

    /// Download the content of an object into memory.
    ///
    /// Verifies that Content-Length is satisfied. On a damaged chunk, the daemon
    /// cuts the transfer short and this method returns [`Error::TruncatedDownload`].
    /// For large objects prefer [`Client::get_object_stream`].
    pub async fn get(&self, name: &str) -> Result<Vec<u8>> {
        self.get_object_stream(name).await?.into_vec().await
    }

    /// Download a byte subrange of an object using HTTP Range header.
    pub async fn get_range(&self, name: &str, start: u64, end: Option<u64>) -> Result<Vec<u8>> {
        let range_val = match end {
            Some(e) => format!("bytes={start}-{e}"),
            None => format!("bytes={start}-"),
        };
        let res = self.send_object_get(name, Some(range_val)).await?;
        ObjectDownload::new(res).into_vec().await
    }

    /// Retrieve object metadata via HEAD without downloading bytes.
    pub async fn head(&self, name: &str) -> Result<Option<ObjectMeta>> {
        let res = self
            .http
            .head(self.object_url(name)?)
            .headers(self.auth_headers())
            .send()
            .await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if res.status() == StatusCode::UNAUTHORIZED {
            return Err(Error::Unauthorized {
                message: "unauthorized".to_string(),
            });
        }
        if !res.status().is_success() {
            return Err(Error::Api {
                status: res.status(),
                kind: "error".to_string(),
                message: "head request failed".to_string(),
            });
        }

        let headers = res.headers();
        let size = content_length(headers).unwrap_or(0);
        let content_hash = etag_hash(headers).unwrap_or_default();
        let version = headers
            .get("x-lg-version")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let object_id = headers
            .get("x-lg-object-id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let lsn = headers
            .get("x-lg-lsn")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mime_type = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let created_at_unix_ms = headers
            .get("x-lg-created-at-ms")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);

        Ok(Some(ObjectMeta {
            name: name.to_string(),
            object_id,
            version,
            size,
            content_hash,
            mime_type,
            lsn,
            deduplicated: false,
            created_at_unix_ms,
        }))
    }

    /// Delete an object (idempotent tombstone). Returns true if deleted.
    pub async fn delete(&self, name: &str) -> Result<bool> {
        let res = self
            .http
            .delete(self.object_url(name)?)
            .headers(self.auth_headers())
            .send()
            .await?;

        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(api_error(res, "error").await)
        }
    }

    /// List objects in the authenticated owner's recoverable trash.
    pub async fn list_trash(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> Result<TrashResponse> {
        let mut req = self
            .http
            .get(self.url("/v1/trash"))
            .headers(self.auth_headers())
            .query(&[("prefix", prefix)]);
        if let Some(after) = after {
            req = req.query(&[("after", after)]);
        }
        if let Some(limit) = limit {
            req = req.query(&[("limit", limit.to_string())]);
        }
        let res = req.send().await?;
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }
        Ok(res.json().await?)
    }

    /// Restore a deleted object name. Returns false when there is no trash
    /// entry by that name.
    pub async fn restore(&self, name: &str) -> Result<bool> {
        let res = self
            .http
            .post(self.url("/v1/trash/restore"))
            .headers(self.auth_headers())
            .json(&json!({ "name": name }))
            .send()
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(api_error(res, "error").await)
        }
    }

    /// Restore every recoverable object in the authenticated owner's trash.
    pub async fn restore_all(&self) -> Result<bool> {
        let res = self
            .http
            .post(self.url("/v1/trash/restore-all"))
            .headers(self.auth_headers())
            .send()
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(api_error(res, "error").await)
        }
    }

    /// Permanently purge one deleted object name.
    pub async fn purge_trash(&self, name: &str) -> Result<bool> {
        let res = self
            .http
            .post(self.url("/v1/trash/purge"))
            .headers(self.auth_headers())
            .json(&json!({ "name": name }))
            .send()
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(api_error(res, "error").await)
        }
    }

    /// Permanently purge every deleted object in the authenticated owner's
    /// trash. Physical chunks remain subject to safe background GC.
    pub async fn purge_all_trash(&self) -> Result<bool> {
        let res = self
            .http
            .delete(self.url("/v1/trash"))
            .headers(self.auth_headers())
            .send()
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(api_error(res, "error").await)
        }
    }

    /// List objects under a prefix with optional pagination.
    pub async fn list(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ListResponse> {
        let mut req = self
            .http
            .get(self.url("/v1/objects"))
            .headers(self.auth_headers())
            .query(&[("prefix", prefix)]);

        if let Some(after) = after {
            req = req.query(&[("after", after)]);
        }
        if let Some(limit) = limit {
            req = req.query(&[("limit", limit.to_string())]);
        }

        let res = req.send().await?;
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }

        Ok(res.json().await?)
    }

    /// Query the authenticated user's library using server-side media and
    /// metadata filters. Pagination remains cursor-based so large libraries do
    /// not require the client to download every object name.
    pub async fn list_filtered(&self, query: &LibraryQuery) -> Result<ListResponse> {
        let mut req = self
            .http
            .get(self.url("/v1/objects"))
            .headers(self.auth_headers());
        if let Some(value) = &query.prefix {
            req = req.query(&[("prefix", value)]);
        }
        if let Some(value) = &query.after {
            req = req.query(&[("after", value)]);
        }
        if let Some(value) = query.limit {
            req = req.query(&[("limit", value.to_string())]);
        }
        if let Some(value) = &query.kind {
            req = req.query(&[("kind", value)]);
        }
        if let Some(value) = &query.mime {
            req = req.query(&[("mime", value)]);
        }
        if let Some(value) = &query.search {
            req = req.query(&[("q", value)]);
        }
        if let Some(value) = query.from_unix_ms {
            req = req.query(&[("from_unix_ms", value.to_string())]);
        }
        if let Some(value) = query.to_unix_ms {
            req = req.query(&[("to_unix_ms", value.to_string())]);
        }
        if let Some(value) = query.min_size {
            req = req.query(&[("min_size", value.to_string())]);
        }
        if let Some(value) = query.max_size {
            req = req.query(&[("max_size", value.to_string())]);
        }
        let res = req.send().await?;
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }
        Ok(res.json().await?)
    }

    /// Inspect daemon health.
    pub async fn health(&self) -> Result<HealthResponse> {
        let res = self.http.get(self.url("/v1/health")).send().await?;
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }
        Ok(res.json().await?)
    }

    /// Fetch Prometheus exposition metrics. Needs an administrator token.
    pub async fn metrics(&self) -> Result<String> {
        let res = self
            .http
            .get(self.url("/v1/metrics"))
            .headers(self.auth_headers())
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }
        Ok(res.text().await?)
    }

    /// Start an administrator-authorized asynchronous backup job.
    pub async fn start_backup(&self, name: &str) -> Result<serde_json::Value> {
        self.start_backup_with(name, false).await
    }

    /// [`Self::start_backup`], choosing whether to go on without payloads the
    /// node has already lost. Their names are in the job's `damage` field.
    pub async fn start_backup_with(
        &self,
        name: &str,
        allow_damaged: bool,
    ) -> Result<serde_json::Value> {
        let res = self
            .http
            .post(self.url("/v1/system/backups"))
            .headers(self.auth_headers())
            .json(&json!({ "name": name, "allow_damaged": allow_damaged }))
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(api_error(res, "backup_failed").await);
        }
        Ok(res.json().await?)
    }

    /// Read an administrator backup job status.
    pub async fn backup_status(&self, job_id: &str) -> Result<serde_json::Value> {
        let res = self
            .http
            .get(self.url(&format!(
                "/v1/system/backups/{}",
                encode_path_segment(job_id)
            )))
            .headers(self.auth_headers())
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(api_error(res, "backup_status_failed").await);
        }
        Ok(res.json().await?)
    }

    /// Fetch sanitized administrator diagnostics.
    pub async fn diagnostics(&self) -> Result<serde_json::Value> {
        let res = self
            .http
            .get(self.url("/v1/system/diagnostics"))
            .headers(self.auth_headers())
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(api_error(res, "diagnostics_failed").await);
        }
        Ok(res.json().await?)
    }

    /// Read a bounded keyset page of redacted administrator audit events.
    pub async fn audit(&self, after: Option<u64>, limit: usize) -> Result<serde_json::Value> {
        let mut req = self
            .http
            .get(self.url("/v1/admin/audit"))
            .headers(self.auth_headers())
            .query(&[("limit", limit.clamp(1, 200).to_string())]);
        if let Some(after) = after {
            req = req.query(&[("after", after.to_string())]);
        }
        let res = req.send().await?;
        if !res.status().is_success() {
            return Err(api_error(res, "audit_failed").await);
        }
        Ok(res.json().await?)
    }

    // ---- multipart session APIs ----

    /// Start a new multipart upload session.
    pub async fn create_upload_session(&self, name: &str) -> Result<String> {
        let res = self
            .http
            .post(self.url("/v1/uploads/sessions"))
            .headers(self.auth_headers())
            .json(&json!({ "name": name }))
            .send()
            .await?;

        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }

        let body: serde_json::Value = res.json().await?;
        let session_id = body["session_id"]
            .as_str()
            .ok_or_else(|| Error::Api {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                kind: "invalid_response".to_string(),
                message: "missing session_id in response".to_string(),
            })?
            .to_string();
        Ok(session_id)
    }

    /// Upload one chunk of a multipart upload session, retrying transient
    /// retryable write failures (`index_stale`, `upload_raced`). Chunk staging
    /// is idempotent for a given `(session_id, seq)`.
    pub async fn stage_chunk(
        &self,
        session_id: &str,
        seq: u32,
        data: impl Into<Bytes>,
    ) -> Result<StageChunkMeta> {
        let data = data.into();
        if data.len() > SESSION_CHUNK_MAX {
            return Err(Error::Api {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                kind: "session_chunk_too_large".to_string(),
                message: format!("session chunks are limited to {SESSION_CHUNK_MAX} bytes"),
            });
        }
        let url = self.url(&format!(
            "/v1/uploads/sessions/{}/chunks/{seq}",
            encode_path_segment(session_id)
        ));
        let mut attempt = 0;
        loop {
            let res = self
                .http
                .put(&url)
                .headers(self.auth_headers())
                .header(CONTENT_TYPE, "application/octet-stream")
                .header(CONTENT_LENGTH, data.len())
                .body(data.clone())
                .send()
                .await?;

            if res.status().is_success() {
                return Ok(res.json().await?);
            }
            let err = api_error(res, "error").await;
            if err.is_retryable_write() && attempt < WRITE_RETRIES {
                tokio::time::sleep(write_retry_delay(attempt)).await;
                attempt += 1;
                continue;
            }
            return Err(err);
        }
    }

    /// Split a large plaintext buffer into bounded session chunks and stage
    /// them concurrently (up to 4 in flight) with contiguous sequence numbers.
    /// Output metadata is returned in sequence order.
    pub async fn stage_chunks(
        &self,
        session_id: &str,
        first_seq: u32,
        data: impl Into<Bytes>,
    ) -> Result<Vec<StageChunkMeta>> {
        use futures_util::stream::{self, StreamExt};

        let data = data.into();
        if data.is_empty() {
            return Ok(vec![self.stage_chunk(session_id, first_seq, data).await?]);
        }
        let mut slices = Vec::with_capacity(data.len().div_ceil(SESSION_CHUNK_MAX));
        let mut offset = 0;
        let mut seq = first_seq;
        while offset < data.len() {
            let end = data.len().min(offset + SESSION_CHUNK_MAX);
            // `Bytes::slice` shares the buffer instead of copying each part.
            slices.push((seq, data.slice(offset..end)));
            offset = end;
            seq += 1;
        }
        if slices.len() == 1 {
            let (seq, chunk) = slices.remove(0);
            return Ok(vec![self.stage_chunk(session_id, seq, chunk).await?]);
        }
        let mut results = Vec::with_capacity(slices.len());
        let mut stream = stream::iter(slices)
            .map(|(seq, chunk)| async move { self.stage_chunk(session_id, seq, chunk).await })
            .buffered(4);
        while let Some(res) = stream.next().await {
            results.push(res?);
        }
        Ok(results)
    }

    /// Get current status of a multipart upload session.
    pub async fn get_session(&self, session_id: &str) -> Result<SessionStatus> {
        let res = self
            .http
            .get(self.url(&format!(
                "/v1/uploads/sessions/{}",
                encode_path_segment(session_id)
            )))
            .headers(self.auth_headers())
            .send()
            .await?;

        if res.status() == StatusCode::NOT_FOUND {
            return Err(Error::NotFound {
                name: session_id.to_string(),
            });
        }
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }

        Ok(res.json().await?)
    }

    /// Commit a completed multipart upload session into an object version.
    pub async fn commit_upload_session(&self, session_id: &str) -> Result<ObjectMeta> {
        let res = self
            .http
            .post(self.url(&format!(
                "/v1/uploads/sessions/{}/commit",
                encode_path_segment(session_id)
            )))
            .headers(self.auth_headers())
            .send()
            .await?;

        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }

        Ok(res.json().await?)
    }

    /// Abort a multipart upload session. Returns true if aborted.
    pub async fn abort_upload_session(&self, session_id: &str) -> Result<bool> {
        let res = self
            .http
            .delete(self.url(&format!(
                "/v1/uploads/sessions/{}",
                encode_path_segment(session_id)
            )))
            .headers(self.auth_headers())
            .send()
            .await?;

        if res.status() == StatusCode::NO_CONTENT {
            Ok(true)
        } else if res.status() == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(api_error(res, "error").await)
        }
    }

    /// Mint an ephemeral Magic Drop token for web/mobile uploads.
    pub async fn create_drop_token(
        &self,
        label: &str,
        prefix: &str,
        expires_in_secs: u64,
        max_bytes: Option<u64>,
    ) -> Result<DropTokenInfo> {
        let body = serde_json::json!({
            "label": label,
            "prefix": prefix,
            "expires_in_secs": expires_in_secs,
            "max_bytes": max_bytes,
        });

        let res = self
            .http
            .post(self.url("/v1/drop-tokens"))
            .headers(self.auth_headers())
            .json(&body)
            .send()
            .await?;

        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }

        Ok(res.json().await?)
    }

    /// List all active Magic Drop tokens.
    pub async fn list_drop_tokens(&self) -> Result<Vec<DropTokenInfo>> {
        let res = self
            .http
            .get(self.url("/v1/drop-tokens"))
            .headers(self.auth_headers())
            .send()
            .await?;

        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }

        Ok(res.json().await?)
    }

    /// Stop a Magic Drop link from accepting files. Returns `false` if there
    /// is no such link. Files that were already received stay.
    pub async fn revoke_drop_token(&self, id: &str) -> Result<bool> {
        self.delete_credential("/v1/drop-tokens", id).await
    }

    /// List every credential of the node, without secrets (administrators).
    pub async fn list_tokens(&self) -> Result<Vec<TokenInfo>> {
        #[derive(serde::Deserialize)]
        struct Listing {
            tokens: Vec<TokenInfo>,
        }
        let res = self
            .http
            .get(self.url("/v1/admin/tokens"))
            .headers(self.auth_headers())
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }
        Ok(res.json::<Listing>().await?.tokens)
    }

    /// Mint a credential (administrators). `username` names the account that
    /// a [`TokenKind::Account`] token acts for, and must be `None` otherwise.
    ///
    /// The secret is in the returned value and cannot be asked for again.
    pub async fn mint_token(
        &self,
        kind: TokenKind,
        label: &str,
        username: Option<&str>,
    ) -> Result<MintedToken> {
        let res = self
            .http
            .post(self.url("/v1/admin/tokens"))
            .headers(self.auth_headers())
            .json(&serde_json::json!({ "kind": kind, "label": label, "username": username }))
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(api_error(res, "error").await);
        }
        Ok(res.json().await?)
    }

    /// Revoke the credential with this id (administrators). It has stopped
    /// working when this returns. `false` if there is no such credential.
    pub async fn revoke_token(&self, id: &str) -> Result<bool> {
        self.delete_credential("/v1/admin/tokens", id).await
    }

    async fn delete_credential(&self, collection: &str, id: &str) -> Result<bool> {
        let res = self
            .http
            .delete(self.url(&format!("{collection}/{}", encode_path_segment(id))))
            .headers(self.auth_headers())
            .send()
            .await?;
        match res.status() {
            status if status.is_success() => Ok(true),
            reqwest::StatusCode::NOT_FOUND => Ok(false),
            _ => Err(api_error(res, "error").await),
        }
    }
}

/// One page of an object's versions.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VersionsResponse {
    pub name: String,
    pub versions: Vec<VersionInfo>,
    /// `None` on the last page.
    pub next_before: Option<u64>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VersionInfo {
    pub version: u64,
    pub size: u64,
    pub content_hash: String,
    pub created_at_unix_ms: u64,
    pub current: bool,
    /// When the next version replaced this one; `None` for the current one.
    pub superseded_at_unix_ms: Option<u64>,
    /// When it is removed, unless the account's quota needs the room before.
    pub expires_at_unix_ms: Option<u64>,
}

/// What a bearer credential may be used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    /// Acts for one account, with that account's role.
    Account,
    /// Acts for the node itself: a full administrator without an account.
    Node,
    /// Reads replication history and payloads, nothing else.
    Replication,
    /// Delivers replicated history to a node that accepts it.
    ReplicationPush,
}

/// A credential as administrators see it, without its secret.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TokenInfo {
    /// Names exactly one credential: `tok_…`, or `<kind>:<label>`.
    pub id: String,
    pub kind: TokenKind,
    pub label: String,
    /// The account an account token acts for.
    pub username: Option<String>,
    pub scopes: Vec<String>,
    /// False once revoked, or while its account is disabled.
    pub enabled: bool,
}

/// A credential that was just created, with its secret.
#[derive(Clone, serde::Deserialize)]
pub struct MintedToken {
    #[serde(flatten)]
    pub info: TokenInfo,
    pub token: String,
}

/// Metadata describing an ephemeral Magic Drop capability token.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DropTokenInfo {
    pub id: String,
    pub label: String,
    pub prefix: String,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    pub max_bytes: Option<u64>,
    pub bytes_uploaded: u64,
}

/// Re-sends of a buffered write after a retryable failure
/// ([`Error::is_retryable_write`]) before the error is returned.
pub const WRITE_RETRIES: u32 = 3;

/// The wait before re-send number `attempt` (from 0): 200 ms, doubling,
/// capped at 2 s. Long enough for the node's next write to catch its index
/// up, short enough not to stall a caller.
fn write_retry_delay(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_millis((200u64 << attempt.min(4)).min(2_000))
}

/// A fresh random idempotency key: 128 bits, hex.
fn new_idempotency_key() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| Error::Configuration(format!("no randomness for an idempotency key: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The error a failed response carries. The daemon answers failures with
/// `{"error": message, "kind": slug}`; both are kept so callers can branch on
/// the slug. Any other body keeps `fallback_kind` and the raw text.
async fn api_error(res: reqwest::Response, fallback_kind: &str) -> Error {
    #[derive(serde::Deserialize)]
    struct Body {
        error: Option<String>,
        kind: Option<String>,
    }
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    match serde_json::from_str::<Body>(&text) {
        Ok(Body {
            kind: Some(kind),
            error,
        }) => Error::Api {
            status,
            kind,
            message: error.unwrap_or(text),
        },
        _ => Error::Api {
            status,
            kind: fallback_kind.to_string(),
            message: text,
        },
    }
}

async fn handle_error(
    status: StatusCode,
    name: &str,
    res: reqwest::Response,
) -> Result<ObjectMeta> {
    if status.is_success() {
        return Ok(res.json().await?);
    }
    if status == StatusCode::NOT_FOUND {
        return Err(Error::NotFound {
            name: name.to_string(),
        });
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(Error::Unauthorized {
            message: "unauthorized".to_string(),
        });
    }
    Err(api_error(res, "error").await)
}

/// Map a non-success object GET response to the SDK error it represents.
async fn check_object_response(name: &str, res: reqwest::Response) -> Result<reqwest::Response> {
    let status = res.status();
    if status.is_success() {
        return Ok(res);
    }
    if status == StatusCode::NOT_FOUND {
        return Err(Error::NotFound {
            name: name.to_string(),
        });
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(Error::Unauthorized {
            message: "unauthorized".to_string(),
        });
    }
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        return Err(Error::Api {
            status,
            kind: "range_not_satisfiable".to_string(),
            message: "requested byte range not satisfiable".to_string(),
        });
    }
    Err(api_error(res, "error").await)
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// The object content hash carried in the ETag header, without quotes.
fn etag_hash(headers: &HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.trim()
                .trim_start_matches("W/")
                .trim_matches('"')
                .to_string()
        })
        .filter(|v| !v.is_empty())
}

/// Pass `stream` through unchanged while enforcing that it yields exactly
/// `len` bytes. A shortfall or an overrun becomes a stream error, which aborts
/// the request body instead of letting the transport silently truncate or the
/// daemon commit a short object.
fn exact_length_stream<S>(
    stream: S,
    len: u64,
) -> impl futures_util::Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + 'static
where
    S: futures_util::Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + 'static,
{
    use futures_util::StreamExt;
    futures_util::stream::try_unfold(
        (Box::pin(stream), 0u64),
        move |(mut stream, sent)| async move {
            match stream.next().await {
                Some(Ok(chunk)) => {
                    let sent = sent.saturating_add(chunk.len() as u64);
                    if sent > len {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("upload stream exceeded its declared length of {len} bytes"),
                        ));
                    }
                    Ok(Some((chunk, (stream, sent))))
                }
                Some(Err(error)) => Err(error),
                None if sent == len => Ok(None),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("upload stream ended after {sent} of {len} declared bytes"),
                )),
            }
        },
    )
}

/// Parse `bytes first-last/total` from a Content-Range header.
fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let spec = value.trim().strip_prefix("bytes ")?;
    let (range, total) = spec.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let first = first.trim().parse().ok()?;
    let last = last.trim().parse().ok()?;
    let total = total.trim().parse().ok()?;
    (first <= last && last < total).then_some((first, last, total))
}

/// A streaming object download that verifies the body length.
///
/// Bytes are handed out as they arrive. [`ObjectDownload::chunk`] returns
/// `Ok(None)` only once the body has ended with exactly the advertised
/// Content-Length; a body that stops early yields
/// [`Error::TruncatedDownload`]. The daemon verifies each chunk against its
/// BLAKE3 hash before sending it and cuts the transfer short on a mismatch, so
/// a clean end of stream means the whole object arrived. Callers persisting
/// the bytes should still write to a temporary location and publish only after
/// `Ok(None)`; [`ObjectDownload::content_hash`] allows an end-to-end check.
#[derive(Debug)]
pub struct ObjectDownload {
    response: reqwest::Response,
    content_length: Option<u64>,
    content_hash: Option<String>,
    content_range: Option<(u64, u64, u64)>,
    received: u64,
}

impl ObjectDownload {
    fn new(response: reqwest::Response) -> Self {
        let content_length = content_length(response.headers());
        let content_hash = etag_hash(response.headers());
        let content_range = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range);
        ObjectDownload {
            response,
            content_length,
            content_hash,
            content_range,
            received: 0,
        }
    }

    /// For a partial response, the `(first, last, total)` bytes it carries.
    pub fn content_range(&self) -> Option<(u64, u64, u64)> {
        self.content_range
    }

    /// The advertised body length, if the server declared one.
    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    /// Lowercase hex BLAKE3 digest of the complete object, from the ETag.
    pub fn content_hash(&self) -> Option<&str> {
        self.content_hash.as_deref()
    }

    /// Bytes received so far.
    pub fn received(&self) -> u64 {
        self.received
    }

    /// Receive the next chunk of the body.
    ///
    /// Returns `Ok(None)` at a verified end of body. A transport failure
    /// after Content-Length was declared is reported as
    /// [`Error::TruncatedDownload`].
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        match self.response.chunk().await {
            Ok(Some(chunk)) => {
                self.received = self.received.saturating_add(chunk.len() as u64);
                Ok(Some(chunk))
            }
            Ok(None) => match self.content_length {
                Some(expected) if expected != self.received => Err(Error::TruncatedDownload {
                    expected,
                    actual: self.received,
                }),
                _ => Ok(None),
            },
            Err(error) => match self.content_length {
                Some(expected) => Err(Error::TruncatedDownload {
                    expected,
                    actual: self.received,
                }),
                None => Err(error.into()),
            },
        }
    }

    /// Convert into a byte stream with the same verification: the stream
    /// ends cleanly only after exactly Content-Length bytes, and otherwise
    /// yields an error as its last item.
    pub fn into_stream(self) -> impl futures_util::Stream<Item = Result<Bytes>> + Send + 'static {
        futures_util::stream::try_unfold(self, |mut download| async move {
            Ok(download.chunk().await?.map(|chunk| (chunk, download)))
        })
    }

    /// Collect the remaining body into one buffer with a single copy per
    /// received chunk.
    pub async fn into_vec(mut self) -> Result<Vec<u8>> {
        let capacity = self
            .content_length
            .unwrap_or(0)
            .min(DOWNLOAD_PREALLOC_MAX)
            .saturating_sub(self.received);
        let mut out = Vec::with_capacity(usize::try_from(capacity).unwrap_or(0));
        while let Some(chunk) = self.chunk().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionUri {
    pub endpoint: String,
    pub token: Option<String>,
    pub is_tls: bool,
    pub fingerprint: Option<String>,
}

#[derive(Debug)]
struct FingerprintVerifier {
    expected: [u8; 32],
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl rustls::client::danger::ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls_pki_types::CertificateDer<'_>,
        _intermediates: &[rustls_pki_types::CertificateDer<'_>],
        _server_name: &rustls_pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls_pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let actual = ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref());
        if actual.as_ref() != self.expected {
            return Err(rustls::Error::General(
                "certificate fingerprint does not match the connection URI".to_string(),
            ));
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn parse_fingerprint(value: &str) -> Result<[u8; 32]> {
    let clean = value
        .strip_prefix("SHA256:")
        .unwrap_or(value)
        .replace([':', ' '], "")
        .to_ascii_lowercase();
    if clean.len() != 64 {
        return Err(Error::Configuration(
            "certificate fingerprint must contain 32 SHA-256 bytes".to_string(),
        ));
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&clean[index * 2..index * 2 + 2], 16).map_err(|_| {
            Error::Configuration(
                "certificate fingerprint must contain only hexadecimal bytes".to_string(),
            )
        })?;
    }
    Ok(out)
}

/// Parse a standard or LocalGarage connection URI, retaining any TLS pin.
pub fn parse_connection_uri(uri: &str) -> Result<ConnectionUri> {
    let trimmed = uri.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(ConnectionUri {
            endpoint: trimmed.trim_end_matches('/').to_string(),
            token: None,
            is_tls: trimmed.starts_with("https://"),
            fingerprint: None,
        });
    }

    if let Some(rest) = trimmed.strip_prefix("lg://") {
        let (main_part, query_part) = match rest.split_once('?') {
            Some((main, query)) => (main, Some(query)),
            None => (rest, None),
        };
        let host_port = match main_part.split_once('@') {
            Some((_node_id, value)) => value,
            None => main_part,
        };
        if host_port.is_empty() {
            return Err(Error::Configuration(
                "connection URI must contain a host".to_string(),
            ));
        }

        let mut token = None;
        let mut is_tls = false;
        let mut fingerprint = None;
        if let Some(query) = query_part {
            for pair in query.split('&') {
                if let Some((key, value)) = pair.split_once('=') {
                    match key {
                        "token" => token = Some(value.to_string()),
                        "fp" => {
                            parse_fingerprint(value)?;
                            fingerprint = Some(value.to_string());
                            is_tls = true;
                        }
                        "tls" => is_tls = true,
                        _ => {}
                    }
                }
            }
        }

        return Ok(ConnectionUri {
            endpoint: format!("{}://{host_port}", if is_tls { "https" } else { "http" }),
            token,
            is_tls,
            fingerprint,
        });
    }

    Ok(ConnectionUri {
        endpoint: format!("http://{}", trimmed.trim_end_matches('/')),
        token: None,
        is_tls: false,
        fingerprint: None,
    })
}

/// Parse an endpoint URI into `(base_url, token, is_tls)`.
///
/// This compatibility helper validates a supplied fingerprint. New code that
/// needs to enforce the pin should use [`parse_connection_uri`].
pub fn parse_lg_uri(uri: &str) -> Result<(String, Option<String>, bool)> {
    let parsed = parse_connection_uri(uri)?;
    Ok((parsed.endpoint, parsed.token, parsed.is_tls))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_standard_http_and_https_uris() {
        let (url, tok, tls) = parse_lg_uri("http://127.0.0.1:7700/").unwrap();
        assert_eq!(url, "http://127.0.0.1:7700");
        assert_eq!(tok, None);
        assert!(!tls);

        let (url, tok, tls) = parse_lg_uri("https://storage.local:7700").unwrap();
        assert_eq!(url, "https://storage.local:7700");
        assert_eq!(tok, None);
        assert!(tls);
    }

    #[test]
    fn only_https_and_this_machine_are_private() {
        let exposed = |endpoint: &str| Client::new(endpoint).unwrap().is_exposed();
        for private in [
            "https://nas.example",
            "http://localhost:7700",
            "http://LOCALHOST:7700",
            "http://127.0.0.1:7700",
            "http://127.8.8.8",
            "http://[::1]:7700",
        ] {
            assert!(!exposed(private), "{private}");
        }
        for open in [
            "http://192.168.1.50:7700",
            "http://nas.local:7700",
            "http://[fe80::1]:7700",
            "http://localhost.example:7700",
            "http://127.0.0.1@nas.example:7700",
            "http://localhost:80@nas.example",
        ] {
            assert!(exposed(open), "{open}");
        }
    }

    #[test]
    fn test_parse_magic_lg_uris() {
        let fingerprint = "ab".repeat(32);
        let uri =
            format!("lg://018f3a5b@198.51.100.24:7700?token=mysecret&fp=SHA256:{fingerprint}");
        let parsed = parse_connection_uri(&uri).unwrap();
        assert_eq!(parsed.endpoint, "https://198.51.100.24:7700");
        assert_eq!(parsed.token, Some("mysecret".to_string()));
        assert!(parsed.is_tls);
        assert_eq!(parsed.fingerprint, Some(format!("SHA256:{fingerprint}")));

        let (url, tok, tls) = parse_lg_uri("lg://192.168.1.50:7700").unwrap();
        assert_eq!(url, "http://192.168.1.50:7700");
        assert_eq!(tok, None);
        assert!(!tls);

        assert!(parse_connection_uri("lg://host:7700?fp=not-a-fingerprint").is_err());
    }
}
