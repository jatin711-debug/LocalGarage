import { unlink } from "node:fs/promises";

const outputDir = "../crates/lg-daemon/src/web-dist";
const result = await Bun.build({
  entrypoints: ["./src/main.tsx"],
  outdir: outputDir,
  minify: true,
  target: "browser",
});

if (!result.success) {
  for (const log of result.logs) console.error(log);
  process.exit(1);
}

for (const output of result.outputs) {
  const extension = output.path.endsWith(".css") ? "css" : "js";
  await Bun.write(outputDir + "/app." + extension, output);
}

for (const stale of ["main.js", "main.css"]) {
  try {
    await unlink(outputDir + "/" + stale);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
  }
}
