// Assemble the npm packages from built binaries and pack them.
//
//   node npm/build.mjs <dir with lazyhub-<os>-<cpu>[.exe]> [out dir]
//
// The version comes from Cargo.toml. Platforms whose binary is missing are skipped, so a
// local run can pack just the current platform.
import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const bins = path.resolve(process.argv[2] ?? "dist/bin");
const out = path.resolve(process.argv[3] ?? "dist/npm");
const version = readFileSync(path.join(root, "Cargo.toml"), "utf8").match(/^version = "([^"]+)"/m)[1];
const repository = { type: "git", url: "git+https://github.com/MocA-Love/mcp-lazyhub.git" };
const common = {
  version,
  license: "MIT",
  repository,
  homepage: "https://github.com/MocA-Love/mcp-lazyhub#readme",
  bugs: "https://github.com/MocA-Love/mcp-lazyhub/issues",
};
const platforms = [
  ["darwin", "arm64"], ["darwin", "x64"],
  ["linux", "arm64"], ["linux", "x64"],
  ["win32", "arm64"], ["win32", "x64"],
];

rmSync(out, { recursive: true, force: true });
mkdirSync(path.join(out, "tarballs"), { recursive: true });
const pack = (dir) => execFileSync("npm", ["pack", "--pack-destination", path.join(out, "tarballs")], { cwd: dir, stdio: ["ignore", "pipe", "inherit"], shell: process.platform === "win32" }).toString().trim();

const optional = {};
for (const [os, cpu] of platforms) {
  const exe = os === "win32" ? ".exe" : "";
  const src = path.join(bins, `lazyhub-${os}-${cpu}${exe}`);
  if (!existsSync(src)) {
    console.log(`skip ${os}-${cpu}: ${src} not found`);
    continue;
  }
  const name = `@mcp-lazyhub/${os}-${cpu}`;
  const dir = path.join(out, `${os}-${cpu}`);
  mkdirSync(path.join(dir, "bin"), { recursive: true });
  copyFileSync(src, path.join(dir, "bin", `lazyhub${exe}`));
  chmodSync(path.join(dir, "bin", `lazyhub${exe}`), 0o755);
  copyFileSync(path.join(root, "LICENSE"), path.join(dir, "LICENSE"));
  writeFileSync(path.join(dir, "README.md"), `# ${name}\n\nThe ${os}-${cpu} binary of [mcp-lazyhub](https://github.com/MocA-Love/mcp-lazyhub). Install \`mcp-lazyhub\` instead of this package.\n`);
  writeFileSync(path.join(dir, "package.json"), JSON.stringify({
    name, ...common,
    description: `The ${os}-${cpu} binary of mcp-lazyhub`,
    os: [os], cpu: [cpu],
    files: ["bin", "LICENSE", "README.md"],
    preferUnplugged: true,
  }, null, 2) + "\n");
  optional[name] = version;
  console.log(`packed ${pack(dir)}`);
}

const main = path.join(out, "mcp-lazyhub");
mkdirSync(path.join(main, "bin"), { recursive: true });
copyFileSync(path.join(root, "npm", "mcp-lazyhub", "bin", "lazyhub.js"), path.join(main, "bin", "lazyhub.js"));
for (const f of ["LICENSE", "README.md", "README.en.md"]) copyFileSync(path.join(root, f), path.join(main, f));
writeFileSync(path.join(main, "package.json"), JSON.stringify({
  name: "mcp-lazyhub", ...common,
  description: "Share one lazily started stdio MCP server across every AI coding session",
  keywords: ["mcp", "model-context-protocol", "claude-code", "codex", "proxy", "multiplexer"],
  bin: { lazyhub: "bin/lazyhub.js" },
  files: ["bin", "LICENSE", "README.md", "README.en.md"],
  engines: { node: ">=18" },
  optionalDependencies: optional,
}, null, 2) + "\n");
console.log(`packed ${pack(main)}`);
console.log(`version ${version}, ${Object.keys(optional).length} platform package(s) in ${path.join(out, "tarballs")}`);
