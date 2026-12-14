// Publish the packed npm tarballs from your own machine (you must be logged in: `npm login`).
//
//   node npm/publish.mjs <dir with the .tgz files and SHA256SUMS> [--dry-run]
//
// Download the "npm-packages" artifact of the release workflow and point this at it. The
// checksums are verified first, then the six platform packages are published before the main
// package, so `mcp-lazyhub` never points at versions that do not exist yet.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";

const dir = path.resolve(process.argv[2] ?? "");
const dryRun = process.argv.includes("--dry-run");
const files = readdirSync(dir).filter((f) => f.endsWith(".tgz")).sort();
if (files.length !== 7) {
  console.error(`expected 7 tarballs in ${dir}, found ${files.length}`);
  process.exit(1);
}
const sums = new Map(
  readFileSync(path.join(dir, "SHA256SUMS"), "utf8")
    .trim()
    .split("\n")
    .map((line) => line.trim().split(/\s+\*?/).reverse())
);
for (const f of files) {
  const got = createHash("sha256").update(readFileSync(path.join(dir, f))).digest("hex");
  if (sums.get(f) !== got) {
    console.error(`checksum mismatch: ${f}`);
    process.exit(1);
  }
}
const main = files.filter((f) => /^mcp-lazyhub-\d/.test(f));
const order = [...files.filter((f) => !main.includes(f)), ...main];
const npm = process.platform === "win32" ? "npm.cmd" : "npm";
for (const f of order) {
  const args = ["publish", path.join(dir, f), "--access", "public", ...(dryRun ? ["--dry-run"] : [])];
  console.log(`npm ${args.join(" ")}`);
  execFileSync(npm, args, { stdio: "inherit", shell: process.platform === "win32" });
}
console.log(dryRun ? "dry run finished; nothing was published" : "published");
