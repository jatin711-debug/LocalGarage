"""Dependency-free Python client for the LocalGarage v0.11.2 API.

The client intentionally uses only the Python standard library so it can run on
desktop Python, Termux, and small maintenance scripts. Object downloads are
validated against the daemon's declared ``Content-Length``; a short verified
read is surfaced as an error instead of being returned as a successful object.
"""

from __future__ import annotations

import concurrent.futures
import http.client
import json
import os
import queue
import socket
import ssl
import stat
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, BinaryIO, Callable, Dict, Iterator, List, Mapping, Optional, Tuple, Union
import uuid


SESSION_CHUNK_MAX = 4 * 1024 * 1024
_UNSET = object()

# Error kinds after which re-sending the same write with the same idempotency
# key is safe and expected to succeed: the node is catching its index up from
# the journal (``index_behind``, ``index_stale``), a staged chunk was relocated
# under the upload (``upload_raced``), or it has too much to do (``busy``).
RETRYABLE_WRITE_KINDS = frozenset(
    {"index_behind", "index_stale", "upload_raced", "busy"}
)


class LocalGarageError(RuntimeError):
    """An HTTP or transport error returned by a LocalGarage node.

    ``kind`` is the stable machine-readable daemon error code. Callers should
    branch on it rather than parsing ``message``. ``retry_after`` is the
    daemon's ``Retry-After`` in seconds, when it sent one.

    ``committed`` is true for ``index_behind``: the write reached the journal
    and is durable, but the node has not made it visible yet. Re-send it with
    the same idempotency key to receive its result; never treat it as lost.
    ``durable_through_lsn`` then names the journal position it is durable at.
    """

    def __init__(
        self,
        message: str,
        *,
        status: Optional[int] = None,
        kind: str = "client_error",
        retry_after: Optional[int] = None,
        durable_through_lsn: Optional[int] = None,
    ) -> None:
        super().__init__(message)
        self.status = status
        self.kind = kind
        self.retry_after = retry_after
        self.durable_through_lsn = durable_through_lsn

    @property
    def committed(self) -> bool:
        """Whether the failed write is nevertheless durable."""
        return self.kind == "index_behind"


def _retry_delay(error: LocalGarageError, attempt: int) -> float:
    """Seconds to wait before re-sending a write: the daemon's Retry-After,
    else a short exponential backoff."""
    if error.retry_after is not None:
        return float(min(error.retry_after, 30))
    return min(0.2 * (2 ** attempt), 5.0)


@dataclass
class ObjectMeta:
    name: str
    object_id: str
    version: int
    size: int
    content_hash: str
    lsn: int
    deduplicated: bool
    mime_type: str = "application/octet-stream"
    kind: Optional[str] = None


@dataclass
class ListedObject:
    name: str
    size: int
    version: int
    content_hash: str
    mime_type: str
    created_at_unix_ms: int
    kind: str
    #: When a photo was taken, by the camera's own clock:
    #: ``YYYY-MM-DDTHH:MM:SS`` without a time zone.
    captured_at: Optional[str] = None


@dataclass
class ListResponse:
    names: List[str]
    objects: List[ListedObject]
    next_after: Optional[str]


@dataclass
class NodeHealth:
    status: str
    node_id: str
    uptime_seconds: int
    next_lsn: int
    uploads_in_flight: int
    durability: str
    role: Optional[str] = None
    primary_url: Optional[str] = None


@dataclass
class LoginResponse:
    account_id: str
    username: str
    role: str
    csrf_token: Optional[str] = None
    expires_at_unix_ms: Optional[int] = None
    must_change_password: bool = False
    quota_bytes: Optional[int] = None
    usage_bytes: int = 0
    node_capacity_bytes: Optional[int] = None
    node_used_bytes: Optional[int] = None
    node_available_bytes: Optional[int] = None
    node_logical_usage_bytes: Optional[int] = None
    scopes: Optional[List[str]] = None


@dataclass
class AdminUser:
    id: str
    username: str
    role: str
    enabled: bool
    quota_bytes: Optional[int]
    usage_bytes: int
    must_change_password: bool
    deleted: bool = False


@dataclass
class AuditEvent:
    lsn: int
    event_id: str
    actor_account_id: Optional[str]
    target_account_id: Optional[str]
    target_token_id: Optional[str]
    action: str
    result: str
    created_at_unix_ms: int
    correlation_id: str
    detail: str


@dataclass
class AuditPage:
    events: List[AuditEvent]
    next_after: Optional[int]


@dataclass
class SessionStatus:
    session_id: str
    name: str
    bytes: int
    chunk_count: int
    created_at_unix_ms: int
    updated_at_unix_ms: int
    #: The chunks that have arrived, as ``{"seq", "hash", "len"}``. Empty from a
    #: daemon older than v0.12.
    chunks: List[Dict[str, Any]] = field(default_factory=list)


@dataclass
class BackupJob:
    job_id: str
    name: str
    status: str
    cutoff_lsn: Optional[int]
    files: int
    bytes: int
    bundle: Optional[str]
    error: Optional[str]


@dataclass
class DropToken:
    id: str
    label: str
    prefix: str
    created_at_unix_ms: int
    expires_at_unix_ms: int
    max_bytes: Optional[int]
    bytes_uploaded: int


def _known(cls: Any, value: Mapping[str, Any]) -> Any:
    """Build a dataclass from a JSON object, leaving out fields that a newer
    daemon sends and this version does not know."""
    fields = cls.__dataclass_fields__
    return cls(**{key: value[key] for key in value if key in fields})


class _FilePart:
    """The next ``size`` bytes of a file as a request body.

    The size is declared before the file is read. Sending more, because the file
    has grown meanwhile, would be taken for the next request on the connection;
    less would leave the daemon waiting.
    """

    def __init__(self, stream: BinaryIO, size: int) -> None:
        self._stream = stream
        self._left = size

    def read(self, amount: int = -1) -> bytes:
        if amount < 0 or amount > self._left:
            amount = self._left
        data = self._stream.read(amount)
        if amount and not data:
            raise OSError("the file became shorter while it was being sent")
        self._left -= len(data)
        return data


def _object_meta(value: Mapping[str, Any]) -> ObjectMeta:
    return ObjectMeta(
        name=str(value["name"]),
        object_id=str(value.get("object_id", "")),
        version=int(value.get("version", 0)),
        size=int(value.get("size", 0)),
        content_hash=str(value.get("content_hash", "")),
        lsn=int(value.get("lsn", 0)),
        deduplicated=bool(value.get("deduplicated", False)),
        mime_type=str(value.get("mime_type", "application/octet-stream")),
        kind=value.get("kind"),
    )


class _PooledHTTPResponse:
    """File-like HTTP response wrapper that returns reusable Keep-Alive
    connections to ``LocalGarageClient``'s pool on close."""

    def __init__(
        self,
        client: "LocalGarageClient",
        conn: http.client.HTTPConnection,
        response: http.client.HTTPResponse,
    ) -> None:
        self._client = client
        self._conn: Optional[http.client.HTTPConnection] = conn
        self._response = response
        self.status = response.status
        self.reason = response.reason
        self.headers = response.headers

    def read(self, amt: Optional[int] = None) -> bytes:
        try:
            return self._response.read(amt)
        except (http.client.HTTPException, OSError) as error:
            raise self._broken(error) from error

    def readinto(self, b: bytearray) -> int:
        try:
            return self._response.readinto(b)
        except (http.client.HTTPException, OSError) as error:
            raise self._broken(error) from error

    @staticmethod
    def _broken(error: Exception) -> LocalGarageError:
        if isinstance(error, http.client.IncompleteRead):
            return LocalGarageError(
                f"truncated download: {error}", kind="truncated_download"
            )
        return LocalGarageError(str(error), kind="transport_error")

    def close(self) -> None:
        conn = self._conn
        if conn is None:
            return
        self._conn = None
        can_reuse = (
            self._response.isclosed()
            and not self._response.will_close
            and conn.sock is not None
        )
        self._response.close()
        if can_reuse:
            self._client._release_connection(conn)
        else:
            conn.close()

    def __enter__(self) -> "_PooledHTTPResponse":
        return self

    def __exit__(self, *exc: Any) -> bool:
        self.close()
        return False


class LocalGarageClient:
    """Synchronous client for a LocalGarage storage node.

    Uses a thread-safe stdlib HTTP/1.1 Keep-Alive connection pool with zero
    third-party dependencies. ``verify_tls`` defaults to ``True``. For private
    certificate authorities, pass ``ca_file``. Disabling verification is intended
    only for local development and should never be used for a public tunnel.
    """

    def __init__(
        self,
        endpoint: str,
        token: Optional[str] = None,
        verify_tls: bool = True,
        *,
        ca_file: Optional[Union[str, Path]] = None,
        timeout: float = 30.0,
        pool_size: int = 8,
    ) -> None:
        endpoint, uri_token, _ = self._parse_endpoint(endpoint)
        self.endpoint = endpoint.rstrip("/")
        self.token = token or uri_token
        self.timeout = timeout
        self.verify_tls = verify_tls
        self._session_cookie: Optional[str] = None
        self._csrf_token: Optional[str] = None

        parsed = urllib.parse.urlsplit(self.endpoint)
        self._scheme = parsed.scheme.lower()
        self._host = parsed.hostname or ""
        self._port = parsed.port or (443 if self._scheme == "https" else 80)
        self._base_path = parsed.path.rstrip("/")
        self._pool: queue.LifoQueue[http.client.HTTPConnection] = queue.LifoQueue(
            maxsize=max(1, pool_size)
        )

        if not verify_tls:
            self.ssl_context = ssl._create_unverified_context()
        else:
            self.ssl_context = ssl.create_default_context(
                cafile=str(ca_file) if ca_file else None
            )

    def close(self) -> None:
        """Close all idle Keep-Alive connections in the pool."""
        while True:
            try:
                conn = self._pool.get_nowait()
            except queue.Empty:
                break
            try:
                conn.close()
            except Exception:
                pass

    def __enter__(self) -> "LocalGarageClient":
        return self

    def __exit__(self, *exc: Any) -> bool:
        self.close()
        return False

    def _new_connection(self) -> http.client.HTTPConnection:
        if self._scheme == "https":
            return http.client.HTTPSConnection(
                self._host,
                self._port,
                timeout=self.timeout,
                context=self.ssl_context,
            )
        return http.client.HTTPConnection(
            self._host,
            self._port,
            timeout=self.timeout,
        )

    def _acquire_connection(self) -> tuple[http.client.HTTPConnection, bool]:
        while True:
            try:
                conn = self._pool.get_nowait()
            except queue.Empty:
                return self._new_connection(), False
            if conn.sock is not None:
                return conn, True
            conn.close()

    def _release_connection(self, conn: http.client.HTTPConnection) -> None:
        try:
            self._pool.put_nowait(conn)
        except queue.Full:
            conn.close()

    def set_token(self, token: Optional[str]) -> None:
        """Replace the bearer token on a long-lived client."""
        self.token = token

    @staticmethod
    def _parse_endpoint(endpoint: str):
        if not endpoint.startswith("lg://"):
            return endpoint.strip(), None, endpoint.startswith("https://")
        main, _, query_text = endpoint[5:].partition("?")
        host = main.rsplit("@", 1)[-1]
        query = urllib.parse.parse_qs(query_text)
        if "fp" in query:
            raise ValueError(
                "the Python transport cannot enforce lg:// certificate fingerprints; "
                "use an HTTPS endpoint with ca_file or the pinned Rust SDK"
            )
        is_tls = "tls" in query
        token_values = query.get("token", [])
        return (
            f"{'https' if is_tls else 'http'}://{host}",
            token_values[0] if token_values else None,
            is_tls,
        )

    def _headers(
        self,
        custom: Optional[Mapping[str, str]] = None,
        *,
        mutating: bool = False,
    ) -> Dict[str, str]:
        headers: Dict[str, str] = {"Accept": "application/json"}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if self._session_cookie:
            headers["Cookie"] = self._session_cookie
        if mutating and self._csrf_token:
            headers["X-CSRF-Token"] = self._csrf_token
        if custom:
            headers.update(custom)
        return headers

    @staticmethod
    def _object_path(name: str) -> str:
        clean = name.lstrip("/")
        if not clean or "\\" in clean:
            raise ValueError("object names must be non-empty and use '/' separators")
        parts = clean.split("/")
        # A proxy may resolve these, and the request would reach something else.
        if "." in parts or ".." in parts:
            raise ValueError("object names may not contain '.' or '..' path segments")
        return "/".join(urllib.parse.quote(part, safe="") for part in parts)

    @staticmethod
    def _component(value: str) -> str:
        return urllib.parse.quote(value, safe="")

    def _request(
        self,
        method: str,
        path: str,
        data: Optional[Any] = None,
        headers: Optional[Mapping[str, str]] = None,
        *,
        mutating: bool = False,
    ) -> urllib.request.Request:
        return urllib.request.Request(
            f"{self.endpoint}{path}",
            data=data,
            headers=self._headers(headers, mutating=mutating),
            method=method,
        )

    def _open(self, request: urllib.request.Request) -> Any:
        parsed = urllib.parse.urlsplit(request.full_url)
        target = parsed.path or "/"
        if parsed.query:
            target = f"{target}?{parsed.query}"
        method = request.get_method()
        headers = dict(request.header_items())
        body = request.data
        replayable_body = body is None or isinstance(body, (bytes, bytearray, memoryview))

        for attempt in range(2):
            # An idle connection may have been closed by the daemon, which shows
            # only when it is used. Without a way to send the body again, that
            # must not happen.
            if replayable_body:
                conn, reused = self._acquire_connection()
            else:
                conn, reused = self._new_connection(), False
            cut_short = False
            try:
                if conn.sock is None:
                    conn.connect()
                    try:
                        conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    except OSError:
                        pass
                try:
                    conn.request(method, target, body=body, headers=headers)
                except (BrokenPipeError, ConnectionResetError):
                    # A daemon that refuses an upload says why and hangs up
                    # without reading the rest. The answer may have arrived.
                    if body is None:
                        raise
                    cut_short = True
                response = conn.getresponse()
                response.will_close = response.will_close or cut_short
            except (
                http.client.RemoteDisconnected,
                http.client.BadStatusLine,
                ConnectionResetError,
                BrokenPipeError,
            ) as error:
                conn.close()
                if reused and replayable_body and attempt == 0:
                    continue
                raise LocalGarageError(str(error), kind="transport_error") from error
            except (http.client.HTTPException, TimeoutError, OSError) as error:
                conn.close()
                raise LocalGarageError(str(error), kind="transport_error") from error

            if response.status >= 400:
                raw = response.read()
                can_reuse = response.isclosed() and not response.will_close and conn.sock is not None
                response.close()
                if can_reuse:
                    self._release_connection(conn)
                else:
                    conn.close()
                message = str(response.reason or f"HTTP {response.status}")
                kind = "http_error"
                durable_through_lsn = None
                try:
                    payload = json.loads(raw.decode("utf-8"))
                    message = str(payload.get("error", message))
                    kind = str(payload.get("kind", kind))
                    lsn = payload.get("durable_through_lsn")
                    durable_through_lsn = lsn if isinstance(lsn, int) else None
                except (UnicodeDecodeError, json.JSONDecodeError, AttributeError):
                    if raw:
                        message = raw.decode("utf-8", errors="replace")
                retry_after = response.headers.get("Retry-After")
                retry = int(retry_after) if retry_after and retry_after.isdigit() else None
                raise LocalGarageError(
                    message,
                    status=response.status,
                    kind=kind,
                    retry_after=retry,
                    durable_through_lsn=durable_through_lsn,
                )

            return _PooledHTTPResponse(self, conn, response)

        raise LocalGarageError("connection closed before receiving a response", kind="transport_error")

    def _json(
        self,
        method: str,
        path: str,
        body: Optional[Mapping[str, Any]] = None,
        *,
        mutating: bool = False,
    ) -> Any:
        data = json.dumps(body).encode("utf-8") if body is not None else None
        request = self._request(
            method,
            path,
            data=data,
            headers={"Content-Type": "application/json"} if body is not None else None,
            mutating=mutating,
        )
        with self._open(request) as response:
            raw = response.read()
            if not raw:
                return None
            try:
                return json.loads(raw.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as error:
                raise LocalGarageError(
                    f"invalid JSON response: {error}", kind="invalid_response"
                ) from error

    def health(self) -> NodeHealth:
        """Return the unauthenticated sanitized node health snapshot."""
        return _known(NodeHealth, self._json("GET", "/v1/health"))

    def metrics(self) -> str:
        """Fetch Prometheus exposition text. Needs an administrator token."""
        with self._open(self._request("GET", "/v1/metrics")) as response:
            return response.read().decode("utf-8")

    def login(self, username: str, password: str) -> LoginResponse:
        """Create a browser session and retain its HttpOnly cookie in this client."""
        request = self._request(
            "POST",
            "/v1/auth/login",
            data=json.dumps({"username": username, "password": password}).encode(),
            headers={"Content-Type": "application/json"},
        )
        with self._open(request) as response:
            cookie = response.headers.get("Set-Cookie")
            if cookie:
                self._session_cookie = cookie.split(";", 1)[0]
            value = json.loads(response.read().decode("utf-8"))
        self._csrf_token = value.get("csrf_token")
        return _known(LoginResponse, value)

    def logout(self) -> None:
        """Revoke the current browser session."""
        request = self._request("POST", "/v1/auth/logout", mutating=True)
        with self._open(request):
            pass
        self._session_cookie = None
        self._csrf_token = None

    def current_user(self) -> LoginResponse:
        value = self._json("GET", "/v1/auth/me")
        if value.get("csrf_token"):
            self._csrf_token = value["csrf_token"]
        return _known(LoginResponse, value)

    def reset_password(self, password: str) -> LoginResponse:
        """Complete the one-time password flow using the browser session."""
        value = self._json(
            "POST", "/v1/auth/password", {"password": password}, mutating=True
        )
        if value.get("csrf_token"):
            self._csrf_token = value["csrf_token"]
        return _known(LoginResponse, value)

    #: Re-sends of a write after a retryable failure (see
    #: ``RETRYABLE_WRITE_KINDS``) before the error is raised to the caller.
    write_retries = 3

    def put(
        self,
        name: str,
        data: Union[bytes, bytearray, memoryview],
        idempotency_key: Optional[str] = None,
    ) -> ObjectMeta:
        """Upload bytes; acknowledgement means the journal commit is durable.

        Every upload carries an idempotency key; one is generated when the
        caller gives none. A write the node reports as committed but not yet
        visible, or refused while its index catches up, is re-sent with the
        same key up to ``write_retries`` times, so it is applied exactly once
        and its original result is returned (``deduplicated`` set).
        """
        key = idempotency_key or uuid.uuid4().hex
        body = data if isinstance(data, (bytes, bytearray, memoryview)) else bytes(data)
        attempt = 0
        while True:
            request = self._request(
                "PUT",
                f"/v1/objects/{self._object_path(name)}",
                data=body,
                headers={
                    "Content-Type": "application/octet-stream",
                    "Content-Length": str(len(body)),
                    "x-lg-idempotency-key": key,
                },
                mutating=True,
            )
            try:
                with self._open(request) as response:
                    return _object_meta(json.loads(response.read().decode("utf-8")))
            except LocalGarageError as error:
                if error.kind not in RETRYABLE_WRITE_KINDS or attempt >= self.write_retries:
                    raise
                time.sleep(_retry_delay(error, attempt))
                attempt += 1

    def put_file(
        self, name: str, path: Union[str, Path], idempotency_key: Optional[str] = None
    ) -> ObjectMeta:
        """Stream a local file with constant memory and a declared Content-Length.

        A pipe or device, which has no length to declare, goes through an upload
        session instead, without an idempotency key.
        """
        file_path = Path(path)
        key = idempotency_key or uuid.uuid4().hex
        attempt = 0
        with file_path.open("rb") as stream:
            status = os.fstat(stream.fileno())
            size = status.st_size
            if not stat.S_ISREG(status.st_mode):
                return self._upload_stream(name, stream, SESSION_CHUNK_MAX, 4)
            while True:
                stream.seek(0)
                request = self._request(
                    "PUT",
                    f"/v1/objects/{self._object_path(name)}",
                    data=_FilePart(stream, size) if size else b"",
                    headers={
                        "Content-Type": "application/octet-stream",
                        "Content-Length": str(size),
                        "x-lg-idempotency-key": key,
                    },
                    mutating=True,
                )
                try:
                    with self._open(request) as response:
                        return _object_meta(json.loads(response.read().decode("utf-8")))
                except LocalGarageError as error:
                    if error.kind not in RETRYABLE_WRITE_KINDS or attempt >= self.write_retries:
                        raise
                    time.sleep(_retry_delay(error, attempt))
                    attempt += 1

    def iter_bytes(
        self,
        name: str,
        *,
        chunk_size: int = 256 * 1024,
        start: Optional[int] = None,
        end: Optional[int] = None,
    ) -> Iterator[bytes]:
        """Yield verified byte chunks from an object without buffering the full payload.

        Verifies total received bytes against ``Content-Length`` before finishing
        and raises ``LocalGarageError(..., kind="truncated_download")`` on short reads.
        """
        if chunk_size < 1:
            raise ValueError("chunk_size must be >= 1")
        with self.get_response(name, start=start, end=end) as response:
            expected_raw = response.headers.get("Content-Length")
            expected = int(expected_raw) if expected_raw is not None else None
            received = 0
            while True:
                chunk = response.read(chunk_size)
                if not chunk:
                    break
                received += len(chunk)
                yield chunk
            if expected is not None and received != expected:
                raise LocalGarageError(
                    f"truncated download: expected {expected} bytes, got {received}",
                    kind="truncated_download",
                )

    def get(self, name: str) -> bytes:
        """Download and length-check a complete object."""
        with self.get_response(name) as response:
            body = response.read()
            expected = response.headers.get("Content-Length")
            if expected is not None and len(body) != int(expected):
                raise LocalGarageError(
                    f"truncated download: expected {expected} bytes, got {len(body)}",
                    kind="truncated_download",
                )
            return body

    def get_response(
        self, name: str, start: Optional[int] = None, end: Optional[int] = None
    ) -> Any:
        """Return an open verified HTTP response for constant-memory reads.

        The caller owns and must close the returned response. When a range is
        requested, the method requires the daemon's ``206 Partial Content``
        response before returning it.
        """
        headers: Dict[str, str] = {}
        if start is not None:
            if start < 0 or (end is not None and end < start):
                raise ValueError("invalid byte range")
            headers["Range"] = f"bytes={start}-{end if end is not None else ''}"
        response = self._open(
            self._request("GET", f"/v1/objects/{self._object_path(name)}", headers=headers)
        )
        if start is not None and response.status != 206:
            response.close()
            raise LocalGarageError(
                f"range request returned HTTP {response.status}",
                status=response.status,
                kind="range_not_partial",
            )
        return response

    def get_range(self, name: str, start: int, end: Optional[int] = None) -> bytes:
        """Download a verified HTTP byte range and require a 206 response."""
        if start < 0 or (end is not None and end < start):
            raise ValueError("invalid byte range")
        value = f"bytes={start}-{end if end is not None else ''}"
        request = self._request(
            "GET",
            f"/v1/objects/{self._object_path(name)}",
            headers={"Range": value},
        )
        with self._open(request) as response:
            if response.status != 206:
                raise LocalGarageError(
                    f"range request returned HTTP {response.status}",
                    status=response.status,
                    kind="range_not_partial",
                )
            body = response.read()
            expected = response.headers.get("Content-Length")
            if expected is not None and len(body) != int(expected):
                raise LocalGarageError(
                    f"truncated range: expected {expected} bytes, got {len(body)}",
                    kind="truncated_download",
                )
            return body

    def head(self, name: str) -> Optional[ObjectMeta]:
        """Read object metadata without downloading its payload."""
        try:
            with self._open(
                self._request("HEAD", f"/v1/objects/{self._object_path(name)}")
            ) as response:
                return ObjectMeta(
                    name=name.lstrip("/"),
                    object_id=response.headers.get("X-Lg-Object-Id", ""),
                    version=int(response.headers.get("X-Lg-Version", "0")),
                    size=int(response.headers.get("Content-Length", "0")),
                    content_hash=response.headers.get("ETag", "").strip('"'),
                    lsn=int(response.headers.get("X-Lg-Lsn", "0")),
                    deduplicated=False,
                    mime_type=response.headers.get(
                        "Content-Type", "application/octet-stream"
                    ),
                    kind=response.headers.get("X-Lg-Media-Kind"),
                )
        except LocalGarageError as error:
            if error.status == 404:
                return None
            raise

    def thumbnail(self, name: str) -> bytes:
        """Fetch a server-generated photo thumbnail."""
        with self._open(
            self._request("GET", f"/v1/thumbnails/{self._object_path(name)}")
        ) as response:
            return response.read()

    def thumbnail_url(self, name: str) -> str:
        return f"{self.endpoint}/v1/thumbnails/{self._object_path(name)}"

    def delete(self, name: str) -> bool:
        """Tombstone an object, returning ``False`` when it is already absent."""
        try:
            request = self._request(
                "DELETE",
                f"/v1/objects/{self._object_path(name)}",
                mutating=True,
            )
            with self._open(request) as response:
                return response.status == 204
        except LocalGarageError as error:
            if error.status == 404:
                return False
            raise

    def list_versions(
        self, name: str, *, before: Optional[int] = None, limit: Optional[int] = None
    ) -> Dict[str, Any]:
        """List an object's current version and the ones it replaced.

        ``versions`` is newest first. Pass the page's ``next_before`` as
        ``before`` for the next page; it is ``None`` on the last one.
        """
        query: Dict[str, Any] = {"name": name}
        if before is not None:
            query["before"] = before
        if limit is not None:
            query["limit"] = limit
        return self._json("GET", f"/v1/versions?{urllib.parse.urlencode(query)}")

    def get_version(self, name: str, version: int) -> bytes:
        """Download and length-check one version of an object."""
        path = f"/v1/objects/{self._object_path(name)}?version={int(version)}"
        with self._open(self._request("GET", path)) as response:
            body = response.read()
            expected = response.headers.get("Content-Length")
        if expected is not None and len(body) != int(expected):
            raise LocalGarageError(
                f"truncated download: expected {expected} bytes, got {len(body)}",
                kind="truncated_download",
            )
        return body

    def restore_version(self, name: str, version: int) -> Dict[str, Any]:
        """Make an older version current again.

        It becomes a new version, so the one it replaces can be brought back
        the same way.
        """
        return self._json(
            "POST",
            "/v1/versions/restore",
            {"name": name, "version": version},
            mutating=True,
        )

    def purge_versions(self, name: str, version: Optional[int] = None) -> bool:
        """Remove one older version for good, or all of them.

        The current version stays. Returns ``False`` if there was none to
        remove.
        """
        try:
            self._json(
                "POST",
                "/v1/versions/purge",
                {"name": name, "version": version},
                mutating=True,
            )
            return True
        except LocalGarageError as error:
            if error.status == 404:
                return False
            raise

    def list_objects(
        self,
        *,
        prefix: str = "",
        after: Optional[str] = None,
        limit: Optional[int] = None,
        kind: Optional[str] = None,
        mime: Optional[str] = None,
        q: Optional[str] = None,
        from_unix_ms: Optional[int] = None,
        to_unix_ms: Optional[int] = None,
        min_size: Optional[int] = None,
        max_size: Optional[int] = None,
    ) -> ListResponse:
        """Query the owner-scoped library with server-side filters and a cursor."""
        values = {
            "prefix": prefix,
            "after": after,
            "limit": limit,
            "kind": kind,
            "mime": mime,
            "q": q,
            "from_unix_ms": from_unix_ms,
            "to_unix_ms": to_unix_ms,
            "min_size": min_size,
            "max_size": max_size,
        }
        query = urllib.parse.urlencode(
            {key: value for key, value in values.items() if value is not None and value != ""}
        )
        value = self._json("GET", f"/v1/objects{'?' + query if query else ''}")
        objects = [_known(ListedObject, item) for item in value.get("objects", [])]
        return ListResponse(value.get("names", []), objects, value.get("next_after"))

    def list(
        self, prefix: str = "", after: Optional[str] = None, limit: Optional[int] = None
    ) -> List[str]:
        """Compatibility helper returning only visible object names."""
        return self.list_objects(prefix=prefix, after=after, limit=limit).names

    def create_upload_session(self, name: str) -> str:
        value = self._json(
            "POST", "/v1/uploads/sessions", {"name": name}, mutating=True
        )
        return str(value["session_id"])

    def get_upload_session(self, session_id: str) -> SessionStatus:
        value = self._json(
            "GET", f"/v1/uploads/sessions/{self._component(session_id)}"
        )
        return _known(SessionStatus, value)

    def stage_chunk(
        self, session_id: str, seq: int, data: Union[bytes, bytearray, memoryview]
    ) -> Dict[str, Any]:
        if len(data) > SESSION_CHUNK_MAX:
            raise ValueError(f"session chunks must be <= {SESSION_CHUNK_MAX} bytes")
        body = data if isinstance(data, (bytes, bytearray, memoryview)) else bytes(data)
        attempt = 0
        while True:
            request = self._request(
                "PUT",
                f"/v1/uploads/sessions/{self._component(session_id)}/chunks/{seq}",
                data=body,
                headers={
                    "Content-Type": "application/octet-stream",
                    "Content-Length": str(len(body)),
                },
                mutating=True,
            )
            try:
                with self._open(request) as response:
                    return json.loads(response.read().decode("utf-8"))
            except LocalGarageError as error:
                # Staging a chunk again replaces it, so it can be repeated
                # without an answer too.
                lost = error.kind == "transport_error"
                if not lost and error.kind not in RETRYABLE_WRITE_KINDS:
                    raise
                if attempt >= self.write_retries:
                    raise
                time.sleep(2.0**attempt if lost else _retry_delay(error, attempt))
                attempt += 1

    def upload_resumable(
        self,
        name: str,
        data: Union[bytes, bytearray, memoryview],
        *,
        chunk_size: int = SESSION_CHUNK_MAX,
        concurrency: int = 4,
        session_id: Optional[str] = None,
        on_session: Optional[Callable[[str], None]] = None,
    ) -> ObjectMeta:
        """Upload a bounded-chunk resumable object and commit it atomically.

        ``on_session`` is called with the id of the upload session before
        anything is sent. With it the session outlives a failed upload, and
        ``session_id`` goes on with it later: only what is missing is sent. Name,
        data and ``chunk_size`` have to be the same as before. The daemon drops
        sessions nobody has touched for a day. Without it a failed upload is
        given up.

        Empty input is sent as a plain PUT: an upload session must stage at
        least one chunk before the daemon will commit it.
        """
        self._check_chunk_size(chunk_size)
        payload = memoryview(data).cast("B")
        if len(payload) == 0:
            return self.put(name, b"")
        session, arrived = self._open_session(
            name, len(payload), chunk_size, session_id, on_session
        )
        chunks = (
            (seq, payload[offset : offset + chunk_size])
            for seq, offset in enumerate(range(0, len(payload), chunk_size))
            if seq not in arrived
        )
        resumable = session_id is not None or on_session is not None
        return self._upload_chunks(session, chunks, concurrency, resumable)

    def upload_file_resumable(
        self,
        name: str,
        path: Union[str, Path],
        *,
        chunk_size: int = SESSION_CHUNK_MAX,
        concurrency: int = 4,
        session_id: Optional[str] = None,
        on_session: Optional[Callable[[str], None]] = None,
    ) -> ObjectMeta:
        """Upload a local file with bounded memory through upload sessions.

        ``session_id`` and ``on_session`` work as in :meth:`upload_resumable`.
        An empty file is sent as a plain PUT: an upload session must stage at
        least one chunk before the daemon will commit it.
        """
        self._check_chunk_size(chunk_size)
        with Path(path).open("rb") as stream:
            status = os.fstat(stream.fileno())
            resumable = session_id is not None or on_session is not None
            if not stat.S_ISREG(status.st_mode) or status.st_size == 0:
                if resumable and not stat.S_ISREG(status.st_mode):
                    raise ValueError("only the upload of an ordinary file can be resumed")
                return self._upload_stream(name, stream, chunk_size, concurrency)
            size = status.st_size
            session, arrived = self._open_session(
                name, size, chunk_size, session_id, on_session
            )

            def chunks() -> Iterator[Tuple[int, bytes]]:
                for seq, offset in enumerate(range(0, size, chunk_size)):
                    if seq in arrived:
                        continue
                    stream.seek(offset)
                    data = stream.read(min(chunk_size, size - offset))
                    if len(data) != min(chunk_size, size - offset):
                        raise OSError("the file became shorter while it was being sent")
                    yield seq, data

            return self._upload_chunks(session, chunks(), concurrency, resumable)

    @staticmethod
    def _check_chunk_size(chunk_size: int) -> None:
        if not 1 <= chunk_size <= SESSION_CHUNK_MAX:
            raise ValueError(f"chunk_size must be between 1 and {SESSION_CHUNK_MAX}")

    def _open_session(
        self,
        name: str,
        size: int,
        chunk_size: int,
        session_id: Optional[str],
        on_session: Optional[Callable[[str], None]],
    ) -> Tuple[str, set]:
        """A new session, or the given one and the positions it has already."""
        arrived = set()
        if session_id is None:
            session_id = self.create_upload_session(name)
        else:
            status = self.get_upload_session(session_id)
            for chunk in status.chunks:
                expected = min(chunk_size, size - chunk["seq"] * chunk_size)
                if chunk["len"] != expected:
                    raise ValueError("the upload session belongs to a different upload")
                arrived.add(chunk["seq"])
            if status.name != name:
                raise ValueError("the upload session belongs to a different upload")
        if on_session is not None:
            on_session(session_id)
        return session_id, arrived

    def _upload_stream(
        self, name: str, stream: BinaryIO, chunk_size: int, concurrency: int
    ) -> ObjectMeta:
        """Upload what ``stream`` gives until it ends."""
        first = stream.read(chunk_size)
        if not first:
            return self.put(name, b"")

        def chunks() -> Iterator[Tuple[int, bytes]]:
            seq, data = 0, first
            while data:
                yield seq, data
                seq, data = seq + 1, stream.read(chunk_size)

        session_id = self.create_upload_session(name)
        return self._upload_chunks(session_id, chunks(), concurrency, False)

    def _upload_chunks(
        self,
        session_id: str,
        chunks: Iterator[Tuple[int, Union[bytes, memoryview]]],
        concurrency: int,
        resumable: bool,
    ) -> ObjectMeta:
        """Stage chunks with at most ``concurrency`` of them in memory, then
        commit."""
        workers = max(1, min(8, int(concurrency)))
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
                in_flight: set = set()
                for seq, data in chunks:
                    in_flight.add(pool.submit(self.stage_chunk, session_id, seq, data))
                    if len(in_flight) >= workers:
                        done, in_flight = concurrent.futures.wait(
                            in_flight,
                            return_when=concurrent.futures.FIRST_COMPLETED,
                        )
                        for staged in done:
                            staged.result()
                for staged in in_flight:
                    staged.result()
            return self.commit_upload_session(session_id)
        except BaseException:
            if not resumable:
                try:
                    self.abort_upload_session(session_id)
                except Exception:
                    pass
            raise

    def commit_upload_session(self, session_id: str) -> ObjectMeta:
        value = self._json(
            "POST",
            f"/v1/uploads/sessions/{self._component(session_id)}/commit",
            mutating=True,
        )
        return _object_meta(value)

    def abort_upload_session(self, session_id: str) -> bool:
        try:
            request = self._request(
                "DELETE",
                f"/v1/uploads/sessions/{self._component(session_id)}",
                mutating=True,
            )
            with self._open(request) as response:
                return response.status == 204
        except LocalGarageError as error:
            if error.status == 404:
                return False
            raise

    def users(self) -> List[AdminUser]:
        return [_known(AdminUser, item) for item in self._json("GET", "/v1/admin/users")]

    def create_user(
        self,
        username: str,
        *,
        password: Optional[str] = None,
        role: str = "member",
        quota_bytes: Optional[int] = None,
    ) -> Dict[str, Any]:
        body: Dict[str, Any] = {
            "username": username,
            "role": role,
            "quota_bytes": quota_bytes,
        }
        if password is not None:
            body["password"] = password
        return self._json("POST", "/v1/admin/users", body, mutating=True)

    def set_user(
        self,
        username: str,
        *,
        enabled: Optional[bool] = None,
        quota_bytes: Any = _UNSET,
    ) -> AdminUser:
        body: Dict[str, Any] = {}
        if enabled is not None:
            body["enabled"] = enabled
        if quota_bytes is not _UNSET:
            body["quota_bytes"] = quota_bytes
        value = self._json(
            "POST",
            f"/v1/admin/users/{self._component(username)}",
            body,
            mutating=True,
        )
        return _known(AdminUser, value)

    def delete_user(self, username: str) -> Dict[str, Any]:
        return self._json(
            "DELETE", f"/v1/admin/users/{self._component(username)}", mutating=True
        )

    def reset_user_password(self, username: str, password: str) -> Dict[str, Any]:
        return self._json(
            "POST",
            f"/v1/admin/users/{self._component(username)}/password",
            {"password": password},
            mutating=True,
        )

    def revoke_user_tokens(self, username: str) -> Dict[str, Any]:
        return self._json(
            "POST",
            f"/v1/admin/users/{self._component(username)}/tokens/revoke",
            mutating=True,
        )

    def audit(self, *, after: Optional[int] = None, limit: int = 100) -> AuditPage:
        if not 1 <= limit <= 200:
            raise ValueError("audit limit must be between 1 and 200")
        query = urllib.parse.urlencode(
            {key: value for key, value in {"after": after, "limit": limit}.items() if value is not None}
        )
        value = self._json("GET", f"/v1/admin/audit?{query}")
        return AuditPage(
            [_known(AuditEvent, item) for item in value["events"]], value.get("next_after")
        )

    def diagnostics(self, *, fresh: bool = False) -> Dict[str, Any]:
        path = "/v1/system/diagnostics?fresh=1" if fresh else "/v1/system/diagnostics"
        return self._json("GET", path)

    def start_backup(self, name: str) -> Dict[str, Any]:
        return self._json("POST", "/v1/system/backups", {"name": name}, mutating=True)

    def backup_status(self, job_id: str) -> BackupJob:
        return _known(
            BackupJob,
            self._json("GET", f"/v1/system/backups/{self._component(job_id)}"),
        )

    def compact(
        self,
        older_than_ms: Optional[int] = None,
        retention_floor_lsn: Optional[int] = None,
    ) -> Dict[str, Any]:
        body = {
            "older_than_ms": older_than_ms,
            "retention_floor_lsn": retention_floor_lsn,
        }
        return self._json("POST", "/v1/system/compact", body, mutating=True)

    def pack(self, max_blob_size: Optional[int] = None) -> Dict[str, Any]:
        return self._json(
            "POST", "/v1/system/pack", {"max_blob_size": max_blob_size}, mutating=True
        )

    def scrub(self) -> Dict[str, Any]:
        return self._json("POST", "/v1/system/scrub", mutating=True)

    def gc(self, *, apply: bool = False) -> Dict[str, Any]:
        """Preview garbage collection, or collect with ``apply=True``.

        A preview (``dry_run`` in the result) reports what a collection would
        remove and changes nothing.
        """
        return self._json(
            "POST",
            "/v1/system/gc",
            {"apply": apply},
            mutating=True,
        )

    def promote(self) -> Dict[str, Any]:
        return self._json("POST", "/v1/system/promote", mutating=True)

    def replication_records(self, from_lsn: int, limit: int = 100) -> Dict[str, Any]:
        """Read a contiguous replication page using a replication-scoped token."""
        if not 1 <= limit <= 500:
            raise ValueError("replication limit must be between 1 and 500")
        query = urllib.parse.urlencode({"from_lsn": from_lsn, "limit": limit})
        return self._json("GET", f"/v1/replication/records?{query}")

    def sync_commit(self, lsn: int, kind: int, payload: bytes) -> None:
        """Push one replication record to a node started with
        ``--accept-sync-replication``, using a push credential
        (``lg token mint --replication-push``). The daemon verifies its LSN and
        payload; every other node refuses pushed records."""
        self._json(
            "POST",
            "/v1/replication/sync-commit",
            {"lsn": lsn, "kind": kind, "payload": list(payload)},
            mutating=True,
        )

    def get_blob(self, content_hash: str) -> bytes:
        """Fetch one verified blob using an ordinary or replication credential."""
        with self._open(
            self._request("GET", f"/v1/blobs/{self._component(content_hash)}")
        ) as response:
            return response.read()

    def put_blob(self, content_hash: str, data: bytes) -> None:
        """Push a blob using a push credential (``lg token mint
        --replication-push``); the daemon verifies the supplied hash."""
        request = self._request(
            "PUT",
            f"/v1/blobs/{self._component(content_hash)}",
            data=bytes(data),
            headers={"Content-Type": "application/octet-stream"},
            mutating=True,
        )
        with self._open(request):
            pass

    def create_drop_token(
        self,
        label: str,
        *,
        prefix: str = "",
        expires_in_secs: int = 86400,
        max_bytes: Optional[int] = None,
    ) -> DropToken:
        value = self._json(
            "POST",
            "/v1/drop-tokens",
            {
                "label": label,
                "prefix": prefix,
                "expires_in_secs": expires_in_secs,
                "max_bytes": max_bytes,
            },
            mutating=True,
        )
        return _known(DropToken, value)

    def list_drop_tokens(self) -> List[DropToken]:
        return [_known(DropToken, item) for item in self._json("GET", "/v1/drop-tokens")]
