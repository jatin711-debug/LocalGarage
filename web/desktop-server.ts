import { join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

const daemonUrl = (Bun.env.LG_DAEMON_URL || "http://127.0.0.1:7700").replace(
  /\/$/,
  "",
);
const port = Number(Bun.env.DESKTOP_PORT || 3001);
const distDir = fileURLToPath(new URL("./desktop-dist/", import.meta.url));
const indexPath = join(distDir, "index.html");

async function proxy(request: Request, url: URL): Promise<Response> {
  try {
    const upstream = await fetch(daemonUrl + url.pathname + url.search, {
      method: request.method,
      headers: request.headers,
      body:
        request.method === "GET" || request.method === "HEAD"
          ? undefined
          : request.body,
    });
    return new Response(upstream.body, {
      status: upstream.status,
      statusText: upstream.statusText,
      headers: upstream.headers,
    });
  } catch (cause) {
    console.error("LocalGarage daemon is unavailable", cause);
    return Response.json(
      {
        code: "daemon_unavailable",
        error: "The LocalGarage daemon is unavailable.",
      },
      { status: 502 },
    );
  }
}

async function staticFile(pathname: string): Promise<Response> {
  const requested = pathname === "/" ? "/index.html" : pathname;
  const filePath = resolve(distDir, `.${requested}`);
  const relativePath = relative(distDir, filePath);
  if (relativePath.startsWith("..") || relativePath.includes(`..${sep}`)) {
    return new Response("Not found", { status: 404 });
  }
  const file = Bun.file(filePath);
  if (await file.exists()) return new Response(file);
  if (pathname.includes(".")) return new Response("Not found", { status: 404 });
  return new Response(Bun.file(indexPath), {
    headers: { "content-type": "text/html; charset=utf-8" },
  });
}

Bun.serve({
  port,
  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname.startsWith("/v1/")) return proxy(request, url);
    return staticFile(url.pathname);
  },
});

console.log(
  `LocalGarage desktop UI: http://127.0.0.1:${port} (daemon: ${daemonUrl})`,
);
