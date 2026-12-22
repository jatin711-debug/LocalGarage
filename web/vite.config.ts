import { defineConfig } from "vite";

const daemonUrl = (
  process.env.LG_DAEMON_URL || "http://127.0.0.1:7700"
).replace(/\/$/, "");

export default defineConfig({
  root: "desktop",
  build: {
    target: "es2022",
    modulePreload: { polyfill: false },
    outDir: "../desktop-dist",
    emptyOutDir: true,
    sourcemap: false,
  },
  server: {
    host: "127.0.0.1",
    port: Number(process.env.DESKTOP_PORT || 3001),
    proxy: {
      "/v1": {
        target: daemonUrl,
        changeOrigin: true,
      },
    },
  },
});
