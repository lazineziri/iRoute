#!/usr/bin/env node
"use strict";

// Starts the iroute binary that this package ships for the current platform.

const { spawn } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const TARGETS = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-arm64": "aarch64-unknown-linux-gnu",
  "linux-x64": "x86_64-unknown-linux-gnu",
};
const SUPPORTED = "macOS arm64, macOS x64, Linux arm64 (glibc 2.28+), Linux x64 (glibc 2.28+)";

// The shipped Linux binaries link against glibc. Node reports the glibc it
// runs on; a Linux Node without one is a musl build, as on Alpine.
function isMusl() {
  if (process.platform !== "linux") {
    return false;
  }
  process.report.excludeNetwork = true;
  return !process.report.getReport().header.glibcVersionRuntime;
}

function resolveTarget(platform, arch, musl) {
  return (!musl && TARGETS[`${platform}-${arch}`]) || null;
}

function unsupportedMessage(platform, arch, musl) {
  const libc = musl ? " (musl)" : "";
  return `iroute: unsupported platform ${platform}-${arch}${libc}. Supported: ${SUPPORTED}.\n`;
}

function main() {
  const musl = isMusl();
  const target = resolveTarget(process.platform, process.arch, musl);
  const binary = target && path.join(__dirname, "..", "vendor", target, "iroute");
  if (!binary || !fs.existsSync(binary)) {
    process.stderr.write(unsupportedMessage(process.platform, process.arch, musl));
    process.exit(1);
  }

  const child = spawn(binary, process.argv.slice(2), { stdio: "inherit" });
  for (const signal of ["SIGTERM", "SIGHUP"]) {
    process.on(signal, () => child.kill(signal));
  }
  // A terminal sends Ctrl-C to the binary as well as to this process, so
  // forwarding it would deliver it twice. Stay alive until the binary exits.
  process.on("SIGINT", () => {});

  child.on("error", (error) => {
    process.stderr.write(`iroute: ${error.message}\n`);
    process.exit(1);
  });
  child.on("exit", (code, signal) => {
    if (signal) {
      process.removeAllListeners(signal);
      process.kill(process.pid, signal);
    } else {
      process.exit(code);
    }
  });
}

module.exports = { isMusl, resolveTarget, unsupportedMessage };

if (require.main === module) {
  main();
}
