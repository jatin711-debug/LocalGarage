import assert from "assert";
import { test } from "bun:test";

import { LocalGarageClient } from "../src/index.ts";

/** A daemon that keeps upload sessions in memory and can lose its connection. */
function daemon() {
  const sessions = new Map<string, { name: string; chunks: Map<number, Uint8Array> }>();
  const objects = new Map<string, Uint8Array>();
  const state = { sessions, objects, staged: 0, failAt: Infinity, requests: [] as string[] };
  const fetch = (async (url: string, init: RequestInit = {}) => {
    // Resolves "..", like every fetch does.
    const path = new URL(url).pathname;
    const method = init.method ?? "GET";
    state.requests.push(`${method} ${path}`);
    const reply = (status: number, body?: unknown) =>
      new Response(body === undefined ? null : JSON.stringify(body), { status });
    if (path === "/v1/uploads/sessions") {
      const id = `s${sessions.size}`;
      sessions.set(id, { name: JSON.parse(String(init.body)).name, chunks: new Map() });
      return reply(201, { session_id: id });
    }
    const [, id, rest = ""] = /^\/v1\/uploads\/sessions\/([^/]+)(.*)$/.exec(path) ?? [];
    const session = sessions.get(id!);
    if (!session) return reply(404, { kind: "not_found", error: "no such session" });
    if (rest.startsWith("/chunks/")) {
      if (state.staged >= state.failAt) throw new TypeError("fetch failed");
      const seq = Number(rest.slice(8));
      const bytes = new Uint8Array(await new Response(init.body).arrayBuffer());
      session.chunks.set(seq, bytes);
      state.staged++;
      return reply(200, { session_id: id, seq, hash: "", len: bytes.length });
    }
    if (rest === "/commit") {
      const parts = [...session.chunks].sort(([a], [b]) => a - b).map(([, bytes]) => bytes);
      objects.set(session.name, new Uint8Array(await new Blob(parts as BlobPart[]).arrayBuffer()));
      sessions.delete(id!);
      return reply(201, { name: session.name, size: objects.get(session.name)!.length });
    }
    if (method === "DELETE") return sessions.delete(id!) ? reply(204) : reply(404, {});
    const chunks = [...session.chunks].map(([seq, bytes]) => ({ seq, hash: "", len: bytes.length }));
    return reply(200, { session_id: id, name: session.name, chunks });
  }) as unknown as typeof globalThis.fetch;
  return { client: new LocalGarageClient({ endpoint: "http://127.0.0.1:9", fetch }), state };
}

const data = Uint8Array.from({ length: 95 }, (_, i) => i);

test("a lost upload goes on where it stopped", async () => {
  const { client, state } = daemon();
  state.failAt = 4;
  let sessionId = "";
  const controller = new AbortController();
  const options = { chunkSize: 10, signal: controller.signal, onSession: (id: string) => { sessionId = id; } };
  const failed = client.uploadResumable("film", data, options);
  setTimeout(() => controller.abort(), 200); // rather than wait for the retries
  await assert.rejects(failed);
  assert.equal(state.sessions.get(sessionId)?.chunks.size, 4, "what arrived is kept");

  state.failAt = Infinity;
  await assert.rejects(client.uploadResumable("other", data, { chunkSize: 10, sessionId }));
  await assert.rejects(client.uploadResumable("film", data, { chunkSize: 20, sessionId }));
  const progress: number[] = [];
  const onProgress = (done: number) => progress.push(done);
  const meta = await client.uploadResumable("film", data, { chunkSize: 10, sessionId, onProgress });
  assert.equal(meta.size, 95);
  assert.deepEqual(state.objects.get("film"), data);
  assert.equal(state.staged, 10, "nothing is sent twice");
  assert.equal(progress[0], 40);
  assert.equal(progress.at(-1), 95);
});

test("a short interruption is not noticed", async () => {
  const { client, state } = daemon();
  state.failAt = 2;
  setTimeout(() => { state.failAt = Infinity; }, 500);
  await client.uploadResumable("film", data, { chunkSize: 10 });
  assert.deepEqual(state.objects.get("film"), data);
});

test("a name cannot lead to another part of the API", async () => {
  const { client, state } = daemon();
  for (const name of ["../trash", "a/../../trash", "./x", "a/.."]) {
    await assert.rejects(client.delete(name));
    await assert.rejects(client.put(name, "x"));
  }
  assert.deepEqual(state.requests, []);
});
