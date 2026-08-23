import { readdir, stat } from "node:fs/promises";
import { extname, join } from "node:path";

type Budget = {
  label: string;
  bytes: number;
  maximum: number;
};

async function fileSize(path: string): Promise<number> {
  return (await stat(path)).size;
}

async function assetBytes(directory: string, extension: string): Promise<number> {
  let total = 0;
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    if (entry.isFile() && extname(entry.name) === extension) {
      total += await fileSize(join(directory, entry.name));
    }
  }
  return total;
}

const budgets: Budget[] = [
  {
    label: "embedded JavaScript",
    bytes: await fileSize("../crates/lg-daemon/src/web-dist/app.js"),
    maximum: 80 * 1024,
  },
  {
    label: "embedded CSS",
    bytes: await fileSize("../crates/lg-daemon/src/web-dist/app.css"),
    maximum: 40 * 1024,
  },
  {
    label: "desktop JavaScript",
    bytes: await assetBytes("desktop-dist/assets", ".js"),
    maximum: 260 * 1024,
  },
  {
    label: "desktop CSS",
    bytes: await assetBytes("desktop-dist/assets", ".css"),
    maximum: 40 * 1024,
  },
];

let exceeded = false;
for (const budget of budgets) {
  const kib = (budget.bytes / 1024).toFixed(1);
  const maximumKib = (budget.maximum / 1024).toFixed(0);
  console.log(`${budget.label}: ${kib} KiB / ${maximumKib} KiB`);
  if (budget.bytes > budget.maximum) exceeded = true;
}

if (exceeded) {
  console.error("Frontend bundle-size budget exceeded. Profile the regression before raising a limit.");
  process.exit(1);
}
