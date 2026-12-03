import assert from "assert";
import { test } from "bun:test";

import { LocalGarageClient, LocalGarageError, WRITE_RETRIES } from "../src/index.ts";

const META = {
  name: "a.txt",
  object_id: "o1",
  version: 1,
  size: 1,
  content_hash: "00",
  lsn: 7,
  deduplicated: true,
};

/** A client whose fetch answers from a script and records each request. */
function scripted(replies: Array<{ status: number; body: unknown; retryAfter?: string }>) {
  const sent: Headers[] = [];
  const fetch = (async (_url: string, init: RequestInit) => {
    sent.push(new Headers(init.headers));
    const reply = replies.shift();
    if (!reply) throw new Error("no scripted reply left");
    const headers = new Headers({ "Content-Type": "application/json" });
    if (reply.retryAfter) headers.set("Retry-After", reply.retryAfter);
    return new Response(JSON.stringify(reply.body), { status: reply.status, headers });
  }) as unknown as typeof globalThis.fetch;
  return { client: new LocalGarageClient({ endpoint: "http://127.0.0.1:9", fetch }), sent };
}

const behind = { status: 503, body: { kind: "index_behind", error: "committed", committed: true, durable_through_lsn: 7 }, retryAfter: "0" };

test("a put always carries an idempotency key", async () => {
  const { client, sent } = scripted([{ status: 201, body: META }, { status: 201, body: META }]);
  await client.put("a.txt", "a");
  await client.put("a.txt", "a", "mine");
  assert.ok(sent[0].get("x-lg-idempotency-key"));
  assert.equal(sent[1].get("x-lg-idempotency-key"), "mine");
});

test("a committed write is re-sent with the same key", async () => {
  const stale = { status: 503, body: { kind: "index_stale", error: "x" }, retryAfter: "0" };
  const { client, sent } = scripted([behind, stale, { status: 201, body: META }]);
  const meta = await client.put("a.txt", "a");
  assert.equal(meta.deduplicated, true);
  assert.equal(sent.length, 3);
  assert.equal(new Set(sent.map((h) => h.get("x-lg-idempotency-key"))).size, 1);
});

test("retries are bounded and other errors are not retried", async () => {
  const { client, sent } = scripted(Array.from({ length: WRITE_RETRIES + 1 }, () => behind));
  await assert.rejects(client.put("a.txt", "a"), (error: unknown) => {
    assert.ok(error instanceof LocalGarageError);
    assert.equal(error.committed, true);
    assert.equal(error.durableThroughLsn, 7);
    return true;
  });
  assert.equal(sent.length, WRITE_RETRIES + 1);

  const tooLarge = scripted([{ status: 413, body: { kind: "too_large", error: "full" } }]);
  await assert.rejects(tooLarge.client.put("a.txt", "a"));
  assert.equal(tooLarge.sent.length, 1);
});
