import { spawn, spawnSync } from "child_process";
import fs from "fs";
import os from "os";
import path from "path";
import assert from "assert";
import { fileURLToPath } from "url";
import { test } from "bun:test";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../../..");

// Import TypeScript SDK
import { LocalGarageClient, LocalGarageError } from "../src/index.ts";

async function runTests() {
  console.log("Starting LocalGarage TypeScript SDK Integration Tests...");

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "lg-ts-test-"));
  const storagePath = path.join(tmpDir, "data");
  const port = 7799;
  const endpoint = `http://127.0.0.1:${port}`;

  const executable = process.platform === "win32" ? "lg.exe" : "lg";
  const lgBin = process.env.LG_BIN ?? path.join(repoRoot, "target", "release", executable);
  assert.ok(fs.existsSync(lgBin), "lg executable not found; build lg-cli or set LG_BIN");

  // 1. Initialize data directory
  const initRes = spawnSync(lgBin, ["init", storagePath, "--admin-username", "admin", "--admin-password-stdin"], {
    encoding: "utf-8",
    input: "admin-password-123\n",
  });
  assert.strictEqual(initRes.status, 0, `lg init failed: ${initRes.stderr}`);

  // 2. Start daemon
  const daemonProc = spawn(lgBin, [
    "serve",
    storagePath,
    "--bind",
    `127.0.0.1:${port}`,
    "--allow-anonymous",
  ]);

  const client = new LocalGarageClient({ endpoint });

  try {
    // Wait for daemon to be ready
    let ready = false;
    for (let i = 0; i < 50; i++) {
      try {
        const h = await client.health();
        if (h.status === "ok") {
          ready = true;
          break;
        }
      } catch (_) {
        await new Promise((r) => setTimeout(r, 100));
      }
    }
    assert.ok(ready, "Daemon failed to start in time");

    // Test 1: Health & Metrics
    console.log("  [1/7] Testing Health and Metrics...");
    const health = await client.health();
    assert.strictEqual(health.status, "ok");
    assert.ok(health.node_id.length > 0);

    const metrics = await client.metrics();
    assert.ok(metrics.includes("lg_requests_total"));

    // Test 2: Put and Get
    console.log("  [2/7] Testing Put, Get, HEAD, and filtered listing...");
    const testData = "Hello from TypeScript SDK!";
    const meta = await client.put("docs/ts_greeting.txt", testData);
    assert.strictEqual(meta.name, "docs/ts_greeting.txt");
    assert.strictEqual(meta.version, 1);

    const downloaded = await client.get("docs/ts_greeting.txt");
    const downloadedStr = new TextDecoder().decode(downloaded);
    assert.strictEqual(downloadedStr, testData);

    const head = await client.head("docs/ts_greeting.txt");
    assert.ok(head);
    assert.strictEqual(head.size, testData.length);

    const filtered = await client.listObjects({ prefix: "docs/", kind: "document", limit: 20 });
    assert.ok(filtered.names.includes("docs/ts_greeting.txt"));
    assert.ok(filtered.objects.some((item) => item.name === "docs/ts_greeting.txt"));

    // Test 3: Range Get
    console.log("  [3/7] Testing HTTP Range Reads...");
    const partial = await client.getRange("docs/ts_greeting.txt", 0, 4);
    assert.strictEqual(new TextDecoder().decode(partial), "Hello");

    // Test 4: List and Delete
    console.log("  [4/7] Testing List and Delete...");
    await client.put("docs/sub/another.txt", "another file");
    const list = await client.list({ prefix: "docs/" });
    assert.ok(list.includes("docs/ts_greeting.txt"));
    assert.ok(list.includes("docs/sub/another.txt"));

    const deleted = await client.delete("docs/sub/another.txt");
    assert.strictEqual(deleted, true);

    const listAfter = await client.list({ prefix: "docs/" });
    assert.ok(!listAfter.includes("docs/sub/another.txt"));

    // Test 5: Multipart Upload Session
    console.log("  [5/7] Testing Multipart Upload Session and status...");
    const sessionId = await client.createUploadSession("big_upload.bin");
    assert.ok(sessionId.length > 0);
    const session = await client.getUploadSession(sessionId);
    assert.strictEqual(session.session_id, sessionId);

    const chunk0 = new Uint8Array(10240).fill(65); // 'A'
    const chunk1 = new Uint8Array(10240).fill(66); // 'B'
    await client.stageChunk(sessionId, 0, chunk0);
    await client.stageChunk(sessionId, 1, chunk1);

    const sessionMeta = await client.commitUploadSession(sessionId);
    assert.strictEqual(sessionMeta.name, "big_upload.bin");
    assert.strictEqual(sessionMeta.size, 20480);

    const fullDownloaded = await client.get("big_upload.bin");
    assert.strictEqual(fullDownloaded.length, 20480);
    assert.strictEqual(fullDownloaded[0], 65);
    assert.strictEqual(fullDownloaded[10240], 66);

    console.log("  [6/7] Testing structured daemon errors...");
    try {
      await client.get("missing-object.bin");
      assert.fail("missing object should fail");
    } catch (error) {
      assert.ok(error instanceof LocalGarageError);
      assert.strictEqual(error.kind, "not_found");
    }

    console.log("  [7/7] Testing high-level resumable upload...");
    const resumableData = new Uint8Array(12000).fill(82);
    const resumableMeta = await client.uploadResumable("helper-upload.bin", resumableData, { chunkSize: 4096 });
    assert.strictEqual(resumableMeta.size, resumableData.length);

    console.log("\n✅ ALL 7 TYPESCRIPT SDK CHECKS PASSED SUCCESSFULLY!\n");
  } finally {
    daemonProc.kill();
    await new Promise((r) => setTimeout(r, 200));
    try {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    } catch (_) {}
  }
}

test("rejects certificate pins that Fetch cannot enforce", () => {
  const fingerprint = "ab".repeat(32);
  assert.throws(
    () => new LocalGarageClient({ endpoint: `lg://node@localhost:7700?fp=${fingerprint}` }),
    /cannot enforce/,
  );
});

test("TypeScript SDK integration", async () => {
  await runTests();
}, 30_000);
