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
    });
    const responseHeaders = new Headers(upstream.headers);
    applySecurityHeaders(responseHeaders, "api");
    return new Response(upstream.body, {
      status: upstream.status,
      statusText: upstream.statusText,
      headers: responseHeaders,
    });
  } catch (cause) {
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

function resolveStaticUrl(pathname: string): URL | null {
  const requested = pathname === "/" ? "/index.html" : pathname;
  let decoded: string;
  try {
    decoded = decodeURIComponent(requested);
  } catch (_) {
    return null;
  }
  if (!decoded.startsWith("/") || decoded.includes("\\") || decoded.includes("\0")) {
    return null;
  }
  const parts = decoded.split("/").filter(Boolean);
  if (parts.some((part) => part === "." || part === "..")) return null;
  return new URL(
    parts.map((part) => encodeURIComponent(part)).join("/"),
    bundleRoot,
  );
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

async function staticFile(pathname: string): Promise<Response> {
  const fileUrl = resolveStaticUrl(pathname);
  if (!fileUrl) return errorResponse(404, "Not found");
  const responsePath = pathname === "/" ? "/index.html" : pathname;
  try {
    const info = await Deno.stat(fileUrl);
    if (!info.isFile) return errorResponse(404, "Not found");
    const body = await Deno.readFile(fileUrl);
    const headers = new Headers({ "content-type": contentType(responsePath) });
    applySecurityHeaders(
      headers,
      responsePath.startsWith("/assets/") ? "asset" : "app",
    );
    return new Response(body, { headers });
  } catch (cause) {
    if (cause instanceof Deno.errors.NotFound) {
      if (pathname.includes(".")) return errorResponse(404, "Not found");
      try {
        const body = await Deno.readFile(indexUrl);
        const headers = new Headers({ "content-type": "text/html; charset=utf-8" });
        applySecurityHeaders(headers, "app");
        return new Response(body, { headers });
      } catch (_) {
        return errorResponse(500, "The desktop bundle is unavailable");
      }
    }
    console.error("Could not read desktop asset", cause);
    return errorResponse(500, "Could not read desktop asset");
  }
}

try {
  await Deno.stat(indexUrl);
} catch (_) {
  throw new Error(
    'desktop-dist/index.html is missing; run "deno task desktop:build" before starting the Deno server',
  );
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
  return staticFile(url.pathname);
});

console.log(
  `LocalGarage desktop UI (Deno): http://127.0.0.1:${port} (daemon: ${daemonUrl})`,
);
