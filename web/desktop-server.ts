import { join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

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
  Bun.env.LG_DAEMON_URL || "http://127.0.0.1:7700",
);
const port = parsePort(Bun.env.DESKTOP_PORT || "3001");
const distDir = fileURLToPath(new URL("./desktop-dist/", import.meta.url));
const indexPath = join(distDir, "index.html");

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

async function staticFile(pathname: string): Promise<Response> {
  const requested = pathname === "/" ? "/index.html" : pathname;
  const filePath = resolve(distDir, `.${requested}`);
  const relativePath = relative(distDir, filePath);
  if (relativePath.startsWith("..") || relativePath.includes(`..${sep}`)) {
    const headers = new Headers({ "content-type": "text/plain; charset=utf-8" });
    applySecurityHeaders(headers, "error");
    return new Response("Not found", { status: 404, headers });
  }
  const file = Bun.file(filePath);
  if (await file.exists()) {
    const headers = new Headers();
    applySecurityHeaders(headers, pathname.startsWith("/assets/") ? "asset" : "app");
    return new Response(file, { headers });
  }
  if (pathname.includes(".")) {
    const headers = new Headers({ "content-type": "text/plain; charset=utf-8" });
    applySecurityHeaders(headers, "error");
    return new Response("Not found", { status: 404, headers });
  }
  const headers = new Headers({ "content-type": "text/html; charset=utf-8" });
  applySecurityHeaders(headers, "app");
  return new Response(Bun.file(indexPath), { headers });
}

if (!(await Bun.file(indexPath).exists())) {
  throw new Error(
    `desktop-dist/index.html is missing; run \"bun run desktop:build\" before starting the production server`,
  );
}

Bun.serve({
  hostname: "127.0.0.1",
  port,
  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/v1" || url.pathname.startsWith("/v1/")) {
      return proxy(request, url);
    }
    if (request.method !== "GET" && request.method !== "HEAD") {
      const headers = new Headers({
        allow: "GET, HEAD",
        "content-type": "text/plain; charset=utf-8",
      });
      applySecurityHeaders(headers, "error");
      return new Response("Method not allowed", { status: 405, headers });
    }
    return staticFile(url.pathname);
  },
});

console.log(
  `LocalGarage desktop UI: http://127.0.0.1:${port} (daemon: ${daemonUrl})`,
);
