"use strict";

const assert = require("node:assert/strict");
const { spawn, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");

const { isMusl, resolveTarget, unsupportedMessage } = require("./iroute.js");

const hostTarget = resolveTarget(process.platform, process.arch, isMusl());
const skip = hostTarget ? false : "this host is not a supported target";

// A package directory laid out as the published one: the launcher under bin/
// and, when `script` is given, a stand-in binary for this host under vendor/.
function makePackage(script) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "iroute-launcher-"));
  fs.mkdirSync(path.join(root, "bin"));
  fs.copyFileSync(path.join(__dirname, "iroute.js"), path.join(root, "bin", "iroute.js"));
  if (script !== null) {
    const vendor = path.join(root, "vendor", hostTarget);
    fs.mkdirSync(vendor, { recursive: true });
    fs.writeFileSync(path.join(vendor, "iroute"), `#!/bin/sh\n${script}\n`, { mode: 0o755 });
  }
  return path.join(root, "bin", "iroute.js");
}

function run(script, args) {
  return spawnSync(process.execPath, [makePackage(script), ...args], { encoding: "utf8" });
}

test("resolveTarget maps the four supported platforms and nothing else", () => {
  assert.equal(resolveTarget("darwin", "arm64", false), "aarch64-apple-darwin");
  assert.equal(resolveTarget("darwin", "x64", false), "x86_64-apple-darwin");
  assert.equal(resolveTarget("linux", "x64", false), "x86_64-unknown-linux-gnu");
  assert.equal(resolveTarget("linux", "arm64", false), "aarch64-unknown-linux-gnu");
  assert.equal(resolveTarget("linux", "x64", true), null);
  assert.equal(resolveTarget("linux", "arm64", true), null);
  assert.equal(resolveTarget("win32", "x64", false), null);
  assert.equal(resolveTarget("linux", "ia32", false), null);
});

test("the unsupported message says when the reason is musl", () => {
  const supported = "Supported: macOS arm64, macOS x64, Linux arm64 (glibc 2.28+), Linux x64 (glibc 2.28+).";
  assert.equal(
    unsupportedMessage("linux", "arm64", true),
    `iroute: unsupported platform linux-arm64 (musl). ${supported}\n`,
  );
  assert.equal(
    unsupportedMessage("win32", "x64", false),
    `iroute: unsupported platform win32-x64. ${supported}\n`,
  );
});

test("passes arguments unchanged and returns the exit code", { skip }, () => {
  const result = run(`printf '%s\\n' "$@"; exit 7`, ["a b", "", "--name=é"]);
  assert.equal(result.stdout, "a b\n\n--name=é\n");
  assert.equal(result.status, 7);
});

test("a missing binary for this platform explains what is supported", () => {
  const result = run(null, []);
  assert.equal(result.status, 1);
  assert.match(
    result.stderr,
    /^iroute: unsupported platform \S+\. Supported: macOS arm64, macOS x64, Linux arm64 \(glibc 2\.28\+\), Linux x64 \(glibc 2\.28\+\)\.\n$/,
  );
});

test("a binary killed by a signal ends the launcher the same way", { skip }, () => {
  const result = run("kill -TERM $$", []);
  assert.equal(result.signal, "SIGTERM");
});

test("SIGINT is left to the terminal and SIGTERM is forwarded", { skip }, async () => {
  const launcher = makePackage("trap 'exit 42' TERM; echo ready; while :; do sleep 0.1; done");
  const child = spawn(process.execPath, [launcher], { stdio: ["ignore", "pipe", "inherit"] });
  const exited = new Promise((resolve) => child.on("exit", (code, signal) => resolve({ code, signal })));
  await new Promise((resolve) => child.stdout.once("data", resolve));

  child.kill("SIGINT");
  await new Promise((resolve) => setTimeout(resolve, 300));
  assert.equal(child.exitCode, null, "the launcher must outlive a SIGINT the binary did not receive");

  child.kill("SIGTERM");
  assert.deepEqual(await exited, { code: 42, signal: null });
});
