"""Uploads and downloads that do not go as planned."""

import http.server
import json
import os
import sys
import tempfile
import threading
import unittest

sys.path.insert(0, os.path.abspath(os.path.join(os.path.dirname(__file__), "..")))

import localgarage.client as client_module
from localgarage import LocalGarageClient, LocalGarageError


class _Daemon(http.server.BaseHTTPRequestHandler):
    """Keeps objects and upload sessions in memory."""

    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def body(self):
        return self.rfile.read(int(self.headers.get("Content-Length") or 0))

    def do_GET(self):
        state = self.server.state
        if self.path == "/v1/health":
            health = dict.fromkeys(
                ["status", "node_id", "durability", "something_new"], "ok"
            )
            health.update(uptime_seconds=1, next_lsn=1, uploads_in_flight=0)
            return self.reply(200, health)
        if self.path == "/v1/objects/cut":
            self.send_response(200)
            self.send_header("Content-Length", "100")
            self.end_headers()
            self.wfile.write(b"only this")
            self.close_connection = True
            return None
        chunks = [
            {"seq": seq, "hash": "", "len": len(data)}
            for seq, data in sorted(state["chunks"].items())
        ]
        return self.reply(
            200,
            {
                "session_id": "s",
                "name": state["name"],
                "bytes": 0,
                "chunk_count": len(chunks),
                "chunks": chunks,
                "created_at_unix_ms": 0,
                "updated_at_unix_ms": 0,
            },
        )

    def do_POST(self):
        state = self.server.state
        body = self.body()
        if self.path.endswith("/commit"):
            data = b"".join(data for _, data in sorted(state["chunks"].items()))
            state["objects"][state["name"]] = data
            return self.reply(201, {"name": state["name"], "size": len(data)})
        state["name"] = json.loads(body)["name"]
        state["chunks"] = {}
        return self.reply(201, {"session_id": "s"})

    def do_DELETE(self):
        self.server.state["aborted"] = True
        self.reply(404, {"kind": "not_found", "error": "gone"})

    def do_PUT(self):
        state = self.server.state
        if self.path == "/v1/objects/refused":
            # Without reading the body, like a daemon that is full.
            self.reply(413, {"kind": "too_large", "error": "quota exceeded"})
            self.close_connection = True
            return
        body = self.body()
        if "/chunks/" in self.path:
            seq = int(self.path.rsplit("/", 1)[1])
            if seq in state["refuse"]:
                return self.reply(500, {"kind": "internal", "error": "no"})
            state["staged"].append(seq)
            state["chunks"][seq] = body
            return self.reply(200, {"seq": seq})
        state["objects"][self.path[len("/v1/objects/") :]] = body
        return self.reply(201, {"name": self.path, "size": len(body)})


class TransferTests(unittest.TestCase):
    def setUp(self):
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Daemon)
        self.server.daemon_threads = True
        self.server.state = self.state = {
            "objects": {}, "chunks": {}, "staged": [], "refuse": set(), "name": ""
        }
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.client = LocalGarageClient(f"http://127.0.0.1:{self.server.server_port}")
        self.dir = tempfile.TemporaryDirectory()

    def tearDown(self):
        self.client.close()
        self.server.shutdown()
        self.server.server_close()
        self.dir.cleanup()

    def file(self, data):
        path = os.path.join(self.dir.name, "file")
        with open(path, "wb") as out:
            out.write(data)
        return path

    def test_a_refused_upload_says_why(self):
        big = b"x" * (32 << 20)
        for send in (self.client.put, lambda name, _: self.client.put_file(name, self.file(big))):
            with self.assertRaises(LocalGarageError) as caught:
                send("refused", big)
            self.assertEqual(caught.exception.kind, "too_large")
        self.assertEqual(self.client.health().status, "ok")

    def test_a_growing_file_is_sent_up_to_its_declared_size(self):
        path = self.file(b"a" * 100_000)
        fstat = os.fstat

        def grow_after(fd):
            status = fstat(fd)
            with open(path, "ab") as out:
                out.write(b"PUT /v1/objects/smuggled HTTP/1.1\r\n\r\n")
            return status

        client_module.os.fstat = grow_after
        try:
            self.client.put_file("log", path)
        finally:
            client_module.os.fstat = fstat
        self.client.put("next", b"b")
        self.assertEqual(self.state["objects"], {"log": b"a" * 100_000, "next": b"b"})

    def test_a_pipe_is_stored_whole(self):
        for upload in (self.client.put_file, self.client.upload_file_resumable):
            data = os.urandom(5 << 20)
            read, write = os.pipe()
            writer = threading.Thread(
                target=lambda: (os.write(write, b""), _write_all(write, data))
            )
            writer.start()
            upload("piped", f"/dev/fd/{read}")
            writer.join()
            os.close(read)
            self.assertTrue(self.state["objects"]["piped"] == data)

    def test_a_lost_upload_goes_on_where_it_stopped(self):
        data = os.urandom(95)
        path = self.file(data)
        uploads = [
            lambda **kw: self.client.upload_resumable("f", data, chunk_size=10, **kw),
            lambda **kw: self.client.upload_file_resumable("f", path, chunk_size=10, **kw),
        ]
        for upload in uploads:
            sessions = []
            self.state["staged"].clear()
            self.state["refuse"] = {7}
            with self.assertRaises(LocalGarageError):
                upload(on_session=sessions.append, concurrency=1)
            self.assertNotIn("aborted", self.state)
            self.state["refuse"] = set()
            with self.assertRaises(ValueError):
                self.client.upload_resumable("other", data, chunk_size=10, session_id="s")
            self.assertEqual(upload(session_id=sessions[0]).size, 95)
            self.assertEqual(self.state["objects"].pop("f"), data)
            self.assertEqual(sorted(self.state["staged"]), list(range(10)))

        self.state["refuse"] = {7}
        with self.assertRaises(LocalGarageError):
            uploads[0]()
        self.assertTrue(self.state["aborted"], "nobody could go on with it")

    def test_fields_of_a_newer_daemon_are_left_out(self):
        self.assertEqual(self.client.health().status, "ok")

    def test_a_download_cut_short_is_an_error_of_this_library(self):
        with self.assertRaises(LocalGarageError) as caught:
            self.client.get("cut")
        self.assertEqual(caught.exception.kind, "truncated_download")

    def test_a_name_cannot_lead_to_another_part_of_the_api(self):
        for name in ("../trash", "a/../../trash", "./x", "a/.."):
            with self.assertRaises(ValueError):
                self.client.delete(name)


def _write_all(fd, data):
    view = memoryview(data)
    while view:
        view = view[os.write(fd, view) :]
    os.close(fd)


if os.name == "nt":
    del TransferTests.test_a_pipe_is_stored_whole

if __name__ == "__main__":
    unittest.main()
