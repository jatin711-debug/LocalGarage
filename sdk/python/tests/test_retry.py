import json
import os
import sys
import unittest

sys.path.insert(0, os.path.abspath(os.path.join(os.path.dirname(__file__), "..")))

import localgarage.client as client_module
from localgarage import LocalGarageClient, LocalGarageError


class _Response:
    def __init__(self, body):
        self._body = json.dumps(body).encode("utf-8")
        self.status = 201

    def read(self):
        return self._body

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False


META = {
    "name": "a.txt",
    "object_id": "o1",
    "version": 1,
    "size": 1,
    "content_hash": "00",
    "lsn": 7,
    "deduplicated": True,
}


class WriteRetryTests(unittest.TestCase):
    """No daemon: ``_open`` is replaced so each test scripts the replies."""

    def setUp(self):
        self.client = LocalGarageClient("http://127.0.0.1:9")
        self.sent = []
        self._sleep = client_module.time.sleep
        client_module.time.sleep = lambda seconds: None

    def tearDown(self):
        client_module.time.sleep = self._sleep

    def script(self, *replies):
        replies = list(replies)

        def fake_open(request):
            self.sent.append(request)
            reply = replies.pop(0)
            if isinstance(reply, Exception):
                raise reply
            return _Response(reply)

        self.client._open = fake_open

    def key_of(self, request):
        return request.get_header("X-lg-idempotency-key")

    def test_a_put_always_carries_an_idempotency_key(self):
        self.script(META, META)
        self.client.put("a.txt", b"a")
        self.client.put("a.txt", b"a", idempotency_key="mine")
        generated = self.key_of(self.sent[0])
        self.assertTrue(generated)
        self.assertEqual(self.key_of(self.sent[1]), "mine")

    def test_a_committed_write_is_resent_with_the_same_key(self):
        behind = LocalGarageError(
            "committed", status=503, kind="index_behind", durable_through_lsn=7
        )
        self.assertTrue(behind.committed)
        self.script(behind, LocalGarageError("x", status=503, kind="index_stale"), META)
        meta = self.client.put("a.txt", b"a")
        self.assertTrue(meta.deduplicated)
        self.assertEqual(len(self.sent), 3)
        self.assertEqual(len({self.key_of(r) for r in self.sent}), 1)

    def test_retries_are_bounded_and_other_errors_are_not_retried(self):
        behind = LocalGarageError("committed", status=503, kind="index_behind")
        self.script(*([behind] * (self.client.write_retries + 1)))
        with self.assertRaises(LocalGarageError) as raised:
            self.client.put("a.txt", b"a")
        self.assertTrue(raised.exception.committed)
        self.assertEqual(len(self.sent), self.client.write_retries + 1)

        self.sent.clear()
        self.script(LocalGarageError("full", status=413, kind="too_large"))
        with self.assertRaises(LocalGarageError):
            self.client.put("a.txt", b"a")
        self.assertEqual(len(self.sent), 1)


if __name__ == "__main__":
    unittest.main()
