#!/usr/bin/env node
// Runs the lazyhub binary that npm installed for this platform.
//
// This launcher is only for commands you type (init, update, status...). `lazyhub init`
// copies the binary to ~/.mcp-lazyhub/bin and registers that copy with your AI tools,
// so no Node.js process sits between them and the hub.
"use strict";
const { spawnSync } = require("node:child_process");
const path = require("node:path");

const pkg = `@mcp-lazyhub/${process.platform}-${process.arch}`;
const exe = process.platform === "win32" ? "lazyhub.exe" : "lazyhub";
let bin;
try {
  bin = path.join(path.dirname(require.resolve(`${pkg}/package.json`)), "bin", exe);
} catch {
  console.error(
    `mcp-lazyhub: no binary for ${process.platform}-${process.arch} (${pkg} is not installed).\n` +
      "Supported: darwin-arm64, darwin-x64, linux-arm64, linux-x64, win32-arm64, win32-x64.\n" +
      "If you installed with --omit=optional or --no-optional, install again without it."
  );
  process.exit(1);
}
const r = spawnSync(bin, process.argv.slice(2), { stdio: "inherit", windowsHide: false });
if (r.error) {
  console.error(`mcp-lazyhub: cannot run ${bin}: ${r.error.message}`);
  process.exit(1);
}
if (r.signal) process.kill(process.pid, r.signal);
process.exit(r.status ?? 1);
