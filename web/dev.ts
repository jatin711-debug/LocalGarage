const daemonUrl = (Bun.env.LG_DAEMON_URL || "http://127.0.0.1:7700").replace(/\/$/, "");
const port = Number(Bun.env.PORT || 3000);

const build = await Bun.build({
  entrypoints: ["./src/main.tsx"],
  minify: false,
  target: "browser",
});

if (!build.success) {
  for (const log of build.logs) console.error(log);
  process.exit(1);
}

let appJs = "";
let appCss = "";
for (const output of build.outputs) {
  if (output.path.endsWith(".css")) appCss = await output.text();
  if (output.path.endsWith(".js")) appJs = await output.text();
}

const index = await Bun.file("./index.html").text();

Bun.serve({
  port,
  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname.startsWith("/v1/")) {
      const upstream = await fetch(daemonUrl + url.pathname + url.search, {
        method: request.method,
        headers: request.headers,
        body: request.method === "GET" || request.method === "HEAD" ? undefined : request.body,
      });
      return new Response(upstream.body, {
        status: upstream.status,
        headers: upstream.headers,
      });
    }
    if (url.pathname === "/app/app.js") {
      return new Response(appJs, { headers: { "content-type": "text/javascript; charset=utf-8" } });
    }
    if (url.pathname === "/app/app.css") {
      return new Response(appCss, { headers: { "content-type": "text/css; charset=utf-8" } });
    }
    return new Response(index, { headers: { "content-type": "text/html; charset=utf-8" } });
  },
});

console.log(`LocalGarage frontend: http://127.0.0.1:${port}/app (daemon: ${daemonUrl})`);
