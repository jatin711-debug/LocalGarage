import json
import ssl
import urllib.request
import urllib.error
from dataclasses import dataclass
from typing import Optional, List, Dict, Any, Union


@dataclass
class ObjectMeta:
    name: str
    object_id: str
    version: int
    size: int
    content_hash: str
    lsn: int
    deduplicated: bool


@dataclass
class NodeHealth:
    status: str
    node_id: str
    uptime_seconds: int
    next_lsn: int
    uploads_in_flight: int
    durability: str


class LocalGarageClient:
    """Client for interacting with a LocalGarage storage node."""

    def __init__(
        self,
        endpoint: str,
        token: Optional[str] = None,
        verify_tls: bool = True,
    ):
        if endpoint.startswith("lg://"):
            rest = endpoint[5:]
            main_part, *q = rest.split("?", 1)
            host_port = main_part.split("@", 1)[1] if "@" in main_part else main_part
            is_tls = False
            if q:
                for param in q[0].split("&"):
                    if "=" in param:
                        k, v = param.split("=", 1)
                        if k == "token" and not token:
                            token = v
                        if k in ("fp", "tls"):
                            is_tls = True
            proto = "https" if is_tls else "http"
            endpoint = f"{proto}://{host_port}"

        self.endpoint = endpoint.rstrip("/")
        self.token = token
        self.verify_tls = verify_tls

        if not verify_tls:
            self.ssl_context = ssl._create_unverified_context()
        else:
            self.ssl_context = ssl.create_default_context()

    def _headers(self, custom: Optional[Dict[str, str]] = None) -> Dict[str, str]:
        headers = {}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if custom:
            headers.update(custom)
        return headers

    def _request(
        self,
        method: str,
        path: str,
        data: Optional[bytes] = None,
        headers: Optional[Dict[str, str]] = None,
    ) -> urllib.request.Request:
        url = f"{self.endpoint}{path}"
        req = urllib.request.Request(
            url,
            data=data,
            headers=self._headers(headers),
            method=method,
        )
        return req

    def health(self) -> NodeHealth:
        """Query node health and status."""
        req = self._request("GET", "/v1/health")
        with urllib.request.urlopen(req, context=self.ssl_context) as resp:
            data = json.loads(resp.read().decode("utf-8"))
            return NodeHealth(**data)

    def metrics(self) -> str:
        """Fetch Prometheus metrics."""
        req = self._request("GET", "/v1/metrics")
        with urllib.request.urlopen(req, context=self.ssl_context) as resp:
            return resp.read().decode("utf-8")

    def put(
        self,
        name: str,
        data: Union[bytes, bytearray],
        idempotency_key: Optional[str] = None,
    ) -> ObjectMeta:
        """Upload a binary payload."""
        headers = {}
        if idempotency_key:
            headers["x-lg-idempotency-key"] = idempotency_key

        name_path = name.lstrip("/")
        req = self._request("PUT", f"/v1/objects/{name_path}", data=bytes(data), headers=headers)
        with urllib.request.urlopen(req, context=self.ssl_context) as resp:
            res_data = json.loads(resp.read().decode("utf-8"))
            return ObjectMeta(**res_data)

    def get(self, name: str) -> bytes:
        """Download full object payload."""
        name_path = name.lstrip("/")
        req = self._request("GET", f"/v1/objects/{name_path}")
        with urllib.request.urlopen(req, context=self.ssl_context) as resp:
            body = resp.read()
            expected_len = resp.headers.get("Content-Length")
            if expected_len and len(body) != int(expected_len):
                raise IOError(f"Truncated download: expected {expected_len} bytes, got {len(body)}")
            return body

    def get_range(self, name: str, start: int, end: Optional[int] = None) -> bytes:
        """Download partial byte subrange [start, end]."""
        name_path = name.lstrip("/")
        range_header = f"bytes={start}-{end}" if end is not None else f"bytes={start}-"
        req = self._request(
            "GET",
            f"/v1/objects/{name_path}",
            headers={"Range": range_header},
        )
        with urllib.request.urlopen(req, context=self.ssl_context) as resp:
            return resp.read()

    def delete(self, name: str) -> bool:
        """Tombstone an object."""
        name_path = name.lstrip("/")
        req = self._request("DELETE", f"/v1/objects/{name_path}")
        try:
            with urllib.request.urlopen(req, context=self.ssl_context) as resp:
                return resp.status == 204
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return False
            raise

    def list(
        self,
        prefix: str = "",
        after: Optional[str] = None,
        limit: Optional[int] = None,
    ) -> List[str]:
        """List live object names."""
        params = []
        if prefix:
            params.append(f"prefix={urllib.parse.quote(prefix)}")
        if after:
            params.append(f"after={urllib.parse.quote(after)}")
        if limit is not None:
            params.append(f"limit={limit}")

        query = f"?{'&'.join(params)}" if params else ""
        req = self._request("GET", f"/v1/objects{query}")
        with urllib.request.urlopen(req, context=self.ssl_context) as resp:
            data = json.loads(resp.read().decode("utf-8"))
            if isinstance(data, dict):
                return data.get("names", [])
            return data

    # Multipart Session Operations

    def create_upload_session(self, name: str) -> str:
        """Open a new resumable upload session."""
        req = self._request(
            "POST",
            "/v1/uploads/sessions",
            data=json.dumps({"name": name}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        with urllib.request.urlopen(req, context=self.ssl_context) as resp:
            data = json.loads(resp.read().decode("utf-8"))
            return data["session_id"]

    def stage_chunk(self, session_id: str, seq: int, data: bytes) -> Dict[str, Any]:
        """Stage an ordered chunk in an upload session."""
        req = self._request(
            "PUT",
            f"/v1/uploads/sessions/{session_id}/chunks/{seq}",
            data=data,
        )
        with urllib.request.urlopen(req, context=self.ssl_context) as resp:
            return json.loads(resp.read().decode("utf-8"))

    def commit_upload_session(self, session_id: str) -> ObjectMeta:
        """Commit an upload session into a durable object."""
        req = self._request(
            "POST",
            f"/v1/uploads/sessions/{session_id}/commit",
        )
        with urllib.request.urlopen(req, context=self.ssl_context) as resp:
            data = json.loads(resp.read().decode("utf-8"))
            return ObjectMeta(**data)

    def abort_upload_session(self, session_id: str) -> bool:
        """Abort an upload session and purge staged chunks."""
        req = self._request(
            "DELETE",
            f"/v1/uploads/sessions/{session_id}",
        )
        with urllib.request.urlopen(req, context=self.ssl_context) as resp:
            return resp.status == 204
