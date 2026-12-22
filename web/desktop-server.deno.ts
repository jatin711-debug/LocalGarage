/**
 * Deno production server for the prebuilt React desktop bundle.
 *
 * This is intentionally a small adapter around the same contract as
 * desktop-server.ts: static files stay local, /v1/* is proxied to lgd, and
 * the daemon remains the only component that owns authentication and storage.
 */

function parseDaemonUrl(value: string): string {
  const parsed = new URL(value);
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error("LG_DAEMON_URL must use http:// or https://");
  }
  if (parsed.username || parsed.password) {
    throw new Error("LG_DAEMON_URL must not contain credentials");
  }
  if (parsed.pathname !== "/" || parsed.search || parsed.hash) {
    throw new Error("LG_DAEMON_URL must be an origin without a path or query");
  }
  return parsed.origin;
}

function parsePort(value: string): number {
  const parsed = Number(value);
  if (!Number.isInteger(parsed) || parsed < 1 || parsed > 65_535) {
    throw new Error("DESKTOP_PORT must be an integer between 1 and 65535");
  }
  return parsed;
}

const daemonUrl = parseDaemonUrl(
  Deno.env.get("LG_DAEMON_URL") || "http://127.0.0.1:7700",
);
const port = parsePort(Deno.env.get("DESKTOP_PORT") || "3001");
const bundleRoot = new URL("./desktop-dist/", import.meta.url);
const indexUrl = new URL("./desktop-dist/index.html", import.meta.url);

const hopByHopHeaders = [
  "connection",
  "keep-alive",
  "host",
  "proxy-authenticate",
  "proxy-authorization",
  "te",
  "trailer",
  "transfer-encoding",
  "upgrade",
];

function applySecurityHeaders(
  headers: Headers,
  kind: "app" | "asset" | "api" | "error",
): void {
  headers.set("x-content-type-options", "nosniff");
  headers.set("referrer-policy", "no-referrer");
  headers.set("permissions-policy", "camera=(), geolocation=(), microphone=()");
  headers.set("x-frame-options", "DENY");
  headers.set("cross-origin-resource-policy", "same-origin");
  headers.set("x-robots-tag", "noindex, nofollow, noarchive");

  if (kind === "app") {
    headers.set(
      "content-security-policy",
      "default-src 'self'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'; object-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'",
    );
    headers.set("cache-control", "private, no-cache, must-revalidate");
  } else if (kind === "asset") {
    headers.set("cache-control", "public, max-age=31536000, immutable");
  } else if (kind === "api" && !headers.has("cache-control")) {
    headers.set("cache-control", "private, no-store");
  } else if (kind === "error") {
    headers.set("cache-control", "no-store");
  }
}

function errorResponse(status: number, message: string): Response {
  const headers = new Headers({ "content-type": "text/plain; charset=utf-8" });
  applySecurityHeaders(headers, "error");
  return new Response(message, { status, headers });
}

type CachedAsset = {
  body: Uint8Array;
  contentType: string;
  etag: string;
  kind: "app" | "asset";
};

function etagMatches(request: Request, etag: string): boolean {
  const raw = request.headers.get("if-none-match");
  if (!raw) return false;
  return raw.split(",").some((candidate) => {
    const trimmed = candidate.trim().replace(/^W\//, "");
    return trimmed === "*" || trimmed === etag;
  });
}

async function computeEtag(body: Uint8Array): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", body);
  const hex = Array.from(new Uint8Array(digest).slice(0, 12), (b) =>
    b.toString(16).padStart(2, "0"),
  ).join("");
  return `"${hex}"`;
}

async function proxy(request: Request, url: URL): Promise<Response> {
  try {
    const headers = new Headers(request.headers);
    for (const name of hopByHopHeaders) headers.delete(name);

    const upstream = await fetch(daemonUrl + url.pathname + url.search, {
      method: request.method,
      headers,
      body:
        request.method === "GET" || request.method === "HEAD"
          ? undefined
          : request.body,
      redirect: "manual",
      signal: request.signal,
    });
    const responseHeaders = new Headers(upstream.headers);
    for (const name of hopByHopHeaders) responseHeaders.delete(name);
    applySecurityHeaders(responseHeaders, "api");
    return new Response(request.method === "HEAD" ? null : upstream.body, {
      status: upstream.status,
      statusText: upstream.statusText,
      headers: responseHeaders,
    });
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === "AbortError") {
      return new Response(null, { status: 499 });
    }
    console.error("LocalGarage daemon is unavailable", cause);
    const headers = new Headers({ "content-type": "application/json" });
    applySecurityHeaders(headers, "error");
    return Response.json(
      {
        code: "daemon_unavailable",
        error: "The LocalGarage daemon is unavailable.",
      },
      { status: 502, headers },
    );
  }
}

function contentType(pathname: string): string {
  if (pathname.endsWith(".html")) return "text/html; charset=utf-8";
  if (pathname.endsWith(".js")) return "text/javascript; charset=utf-8";
  if (pathname.endsWith(".css")) return "text/css; charset=utf-8";
  if (pathname.endsWith(".json")) return "application/json; charset=utf-8";
  if (pathname.endsWith(".svg")) return "image/svg+xml";
  if (pathname.endsWith(".png")) return "image/png";
  if (pathname.endsWith(".ico")) return "image/x-icon";
  return "application/octet-stream";
}

const assetCache = new Map<string, CachedAsset>();

async function preloadDirectory(dirUrl: URL, prefix: string): Promise<void> {
  for await (const entry of Deno.readDir(dirUrl)) {
    const rel = `${prefix}/${entry.name}`;
    const entryUrl = new URL(entry.isDirectory ? `${entry.name}/` : entry.name, dirUrl);
    if (entry.isDirectory) {
      await preloadDirectory(entryUrl, rel);
    } else if (entry.isFile) {
      const body = await Deno.readFile(entryUrl);
      assetCache.set(rel, {
        body,
        contentType: contentType(rel),
        etag: await computeEtag(body),
        kind: rel.startsWith("/assets/") ? "asset" : "app",
      });
    }
  }
}

try {
  await Deno.stat(indexUrl);
  await preloadDirectory(bundleRoot, "");
} catch (_) {
  throw new Error(
    'desktop-dist/index.html is missing; run "deno task desktop:build" before starting the Deno server',
  );
}

const indexAsset = assetCache.get("/index.html");
if (!indexAsset) {
  throw new Error("desktop-dist/index.html could not be cached");
}

function serveCached(request: Request, asset: CachedAsset): Response {
  const headers = new Headers({
    "content-type": asset.contentType,
    etag: asset.etag,
  });
  applySecurityHeaders(headers, asset.kind);
  if (etagMatches(request, asset.etag)) {
    return new Response(null, { status: 304, headers });
  }
  return new Response(request.method === "HEAD" ? null : asset.body, { headers });
}

function staticFile(request: Request, pathname: string): Response {
  let decoded: string;
  try {
    decoded = decodeURIComponent(pathname === "/" ? "/index.html" : pathname);
  } catch (_) {
    return errorResponse(404, "Not found");
  }
  if (!decoded.startsWith("/") || decoded.includes("\\") || decoded.includes("\0")) {
    return errorResponse(404, "Not found");
  }
  const parts = decoded.split("/").filter(Boolean);
  if (parts.some((part) => part === "." || part === "..")) {
    return errorResponse(404, "Not found");
  }
  const normalized = `/${parts.join("/")}`;
  const hit = assetCache.get(normalized);
  if (hit) return serveCached(request, hit);
  if (pathname.includes(".")) return errorResponse(404, "Not found");
  return serveCached(request, indexAsset);
}

Deno.serve({ hostname: "127.0.0.1", port }, async (request) => {
  const url = new URL(request.url);
  if (url.pathname === "/v1" || url.pathname.startsWith("/v1/")) {
    return proxy(request, url);
  }
  if (request.method !== "GET" && request.method !== "HEAD") {
    const headers = new Headers({ allow: "GET, HEAD" });
    applySecurityHeaders(headers, "error");
    return new Response("Method not allowed", { status: 405, headers });
  }
  return staticFile(request, url.pathname);
});

console.log(
  `LocalGarage desktop UI (Deno): http://127.0.0.1:${port} (daemon: ${daemonUrl})`,
);
