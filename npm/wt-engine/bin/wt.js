#!/usr/bin/env node

const { spawnSync } = require("node:child_process");
const { constants } = require("node:os");

function main() {
  const { platform, arch } = process;
  if (platform !== "darwin" || (arch !== "arm64" && arch !== "x64")) {
    console.error(`wt requires macOS on arm64 or x64 (got ${platform}/${arch}).`);
    process.exitCode = 1;
    return;
  }

  const packageName = `@wt-engine/darwin-${arch}`;
  let binPath;
  try {
    binPath = require.resolve(`${packageName}/bin/wt`);
  } catch {
    console.error(`Cannot find the wt binary in ${packageName}. Reinstall wt-engine with --include=optional.`);
    process.exitCode = 1;
    return;
  }

  const { error, status, signal } = spawnSync(binPath, process.argv.slice(2), { stdio: "inherit" });
  if (error) {
    console.error(`Could not start wt: ${error.message}`);
    process.exitCode = 1;
  } else if (signal) {
    process.exitCode = 128 + constants.signals[signal];
    process.kill(process.pid, signal);
  } else {
    process.exitCode = status;
  }
}

main();
