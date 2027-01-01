import os
import sys
import time
import subprocess
import tempfile
import unittest
from unittest import mock

# Add sdk/python to path
sys.path.insert(0, os.path.abspath(os.path.join(os.path.dirname(__file__), "..")))

from localgarage import LocalGarageClient, LocalGarageError


class TestLocalGaragePythonSDK(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp_dir = tempfile.TemporaryDirectory()
        cls.storage_path = os.path.join(cls.tmp_dir.name, "data")
        cls.port = 7788
        cls.endpoint = f"http://127.0.0.1:{cls.port}"

        # Find lg executable on every supported host. CI may provide an
        # explicit path so SDK tests do not depend on a particular Cargo profile.
        repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "../../.."))
        executable = "lg.exe" if os.name == "nt" else "lg"
        candidates = [
            os.environ.get("LG_BIN"),
            os.path.join(repo_root, "target", "release", executable),
            os.path.join(repo_root, "target", "debug", executable),
        ]
        lg_bin = next((path for path in candidates if path and os.path.isfile(path)), None)
        if lg_bin is None:
            raise RuntimeError("lg executable not found; build lg-cli or set LG_BIN")

        # 1. Initialize data directory
        subprocess.run(
            [lg_bin, "init", cls.storage_path, "--admin-username", "admin", "--admin-password-stdin"],
            check=True,
            capture_output=True,
            input="admin-password-123\n",
            text=True,
        )

        # 2. Start daemon in background
        cls.daemon_proc = subprocess.Popen(
            [lg_bin, "serve", cls.storage_path, "--bind", f"127.0.0.1:{cls.port}", "--allow-anonymous"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

        # Wait for daemon to be ready
        cls.client = LocalGarageClient(cls.endpoint)
        ready = False
        for _ in range(50):
            try:
                h = cls.client.health()
                if h.status == "ok":
                    ready = True
                    break
            except Exception:
                time.sleep(0.1)

        if not ready:
            cls.daemon_proc.kill()
            raise RuntimeError("LocalGarage daemon failed to start for Python SDK tests")

    @classmethod
    def tearDownClass(cls):
        if hasattr(cls, "daemon_proc"):
            cls.daemon_proc.terminate()
            try:
                cls.daemon_proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                cls.daemon_proc.kill()
        cls.tmp_dir.cleanup()

    def test_01_health_and_metrics(self):
        health = self.client.health()
        self.assertEqual(health.status, "ok")
        self.assertGreater(len(health.node_id), 0)
        self.assertIn("single-node", health.durability)

        metrics = self.client.metrics()
        self.assertIn("lg_requests_total", metrics)

    def test_earlier_versions(self):
        name = "versions/plan & notes.txt"
        self.client.put(name, b"first draft")
        self.client.put(name, b"second")
        page = self.client.list_versions(name)
        self.assertEqual([v["version"] for v in page["versions"]], [2, 1])
        self.assertEqual(self.client.get_version(name, 1), b"first draft")
        self.assertEqual(self.client.restore_version(name, 1)["version"], 3)
        self.assertEqual(self.client.get(name), b"first draft")
        self.assertTrue(self.client.purge_versions(name))
        self.assertFalse(self.client.purge_versions(name, 1))
        self.assertEqual(len(self.client.list_versions(name)["versions"]), 1)

    def test_02_put_get_roundtrip(self):
        data = b"Hello from Python SDK testing suite!"
        meta = self.client.put("docs/test.txt", data)
        self.assertEqual(meta.name, "docs/test.txt")
        self.assertEqual(meta.size, len(data))
        self.assertEqual(meta.version, 1)

        downloaded = self.client.get("docs/test.txt")
        self.assertEqual(downloaded, data)

    def test_03_get_range(self):
        # Full is "Hello from Python SDK testing suite!"
        # Range 0-4 should be "Hello"
        partial = self.client.get_range("docs/test.txt", 0, 4)
        self.assertEqual(partial, b"Hello")

        # Range 11-16 should be "Python"
        partial_py = self.client.get_range("docs/test.txt", 11, 16)
        self.assertEqual(partial_py, b"Python")

    def test_04_list_and_delete(self):
        # Put another object
        self.client.put("docs/sub/item.txt", b"item content")

        # List with prefix
        items = self.client.list(prefix="docs/")
        self.assertIn("docs/test.txt", items)
        self.assertIn("docs/sub/item.txt", items)

        # Delete object
        deleted = self.client.delete("docs/sub/item.txt")
        self.assertTrue(deleted)

        # Verify not in list
        items_after = self.client.list(prefix="docs/")
        self.assertNotIn("docs/sub/item.txt", items_after)

    def test_05_multipart_upload_session(self):
        # 1. Create session
        session_id = self.client.create_upload_session("multipart_dataset.bin")
        self.assertTrue(len(session_id) > 0)

        # 2. Stage chunks (e.g. 2 chunks of 10KB each)
        chunk0 = b"A" * 10240
        chunk1 = b"B" * 10240
        res0 = self.client.stage_chunk(session_id, 0, chunk0)
        self.assertEqual(res0["seq"], 0)
        res1 = self.client.stage_chunk(session_id, 1, chunk1)
        self.assertEqual(res1["seq"], 1)

        # 3. Commit session
        meta = self.client.commit_upload_session(session_id)
        self.assertEqual(meta.name, "multipart_dataset.bin")
        self.assertEqual(meta.size, 20480)

        # 4. Download and verify
        downloaded = self.client.get("multipart_dataset.bin")
        self.assertEqual(downloaded, chunk0 + chunk1)

    def test_06_metadata_filters_and_errors(self):
        head = self.client.head("docs/test.txt")
        self.assertIsNotNone(head)
        self.assertEqual(head.size, len(b"Hello from Python SDK testing suite!"))

        page = self.client.list_objects(prefix="docs/", kind="document", limit=20)
        self.assertIn("docs/test.txt", page.names)
        self.assertTrue(any(item.name == "docs/test.txt" for item in page.objects))

        with self.assertRaises(LocalGarageError) as context:
            self.client.get("missing-object.bin")
        self.assertEqual(context.exception.kind, "not_found")

    def test_06b_listing_accepts_photo_dates_and_unknown_fields(self):
        listed = {
            "name": "a.jpg",
            "size": 1,
            "version": 1,
            "content_hash": "00",
            "mime_type": "image/jpeg",
            "created_at_unix_ms": 2,
            "kind": "photo",
        }
        dated = {**listed, "captured_at": "2019-07-04T18:30:05", "tags": ["pets"]}
        answer = {"names": ["a.jpg", "a.jpg"], "objects": [listed, dated]}
        with mock.patch.object(self.client, "_json", return_value=answer):
            plain, photo = self.client.list_objects().objects
        self.assertIsNone(plain.captured_at)
        self.assertEqual(photo.captured_at, "2019-07-04T18:30:05")

    def test_07_resumable_helper_and_session_status(self):
        data = b"resumable-python" * 1000
        meta = self.client.upload_resumable("resumable-helper.bin", data, chunk_size=4096)
        self.assertEqual(meta.size, len(data))
        self.assertEqual(self.client.get("resumable-helper.bin"), data)

        file_path = os.path.join(self.tmp_dir.name, "streamed.bin")
        with open(file_path, "wb") as stream:
            stream.write(b"file-resumable" * 1000)
        file_meta = self.client.upload_file_resumable("streamed.bin", file_path, chunk_size=4096)
        self.assertEqual(file_meta.size, os.path.getsize(file_path))

    def test_07b_resumable_helpers_accept_empty_input(self):
        meta = self.client.upload_resumable("empty/resumable.bin", b"")
        self.assertEqual(meta.size, 0)
        self.assertEqual(self.client.get("empty/resumable.bin"), b"")

        file_path = os.path.join(self.tmp_dir.name, "empty.bin")
        open(file_path, "wb").close()
        file_meta = self.client.upload_file_resumable("empty/file.bin", file_path)
        self.assertEqual(file_meta.size, 0)
        self.assertEqual(self.client.get("empty/file.bin"), b"")

    def test_07c_special_object_names_round_trip(self):
        self.client.put("report", b"original report")
        names = ["report#2", "a?b=c", "100%", "sp ace", "plus+sign", "ünï/cødé", "dir/sub/file"]
        for name in names:
            payload = f"payload of <{name}>".encode("utf-8")
            meta = self.client.put(name, payload)
            self.assertEqual(meta.name, name)
            self.assertEqual(self.client.get(name), payload)
            self.assertEqual(self.client.list(prefix=name), [name])
        self.assertEqual(self.client.get("report"), b"original report")
        for name in names:
            self.assertTrue(self.client.delete(name))

    def test_08_rejects_unsupported_certificate_pin(self):
        fingerprint = "ab" * 32
        with self.assertRaisesRegex(ValueError, "cannot enforce"):
            LocalGarageClient(f"lg://node@localhost:7700?fp={fingerprint}")


if __name__ == "__main__":
    unittest.main()
