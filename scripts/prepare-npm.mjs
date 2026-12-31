import { chmodSync, copyFileSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const root = fileURLToPath(new URL("../", import.meta.url));
const templates = join(root, "npm");
const architectures = ["arm64", "x64"];

function workspaceVersion() {
  const manifest = readFileSync(join(root, "Cargo.toml"), "utf8");
  const workspacePackage = manifest.split(/(?=^[ \t]*\[)/m)
    .find((section) => section.trimStart().startsWith("[workspace.package]"));
  return workspacePackage?.match(/^[ \t]*version[ \t]*=[ \t]*"([^"]+)"/m)?.[1];
}

function prepare() {
  const { values } = parseArgs({
    options: {
      version: { type: "string" },
      arm64: { type: "string" },
      x64: { type: "string" },
      "out-dir": { type: "string" },
    },
  });
  for (const [option, value] of Object.entries(values)) {
    if (value === "") {
      throw new Error(`--${option} requires a non-empty value`);
    }
  }

  const version = values.version ?? workspaceVersion();
  const semver = /^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)(?:-(?<prerelease>[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;
  const match = semver.exec(version ?? "");
  if (!match || match.groups.prerelease?.split(".").some((part) => /^0\d+$/.test(part))) {
    throw new Error("Expected a package version in --version or Cargo.toml [workspace.package]");
  }
  const outDir = resolve(values["out-dir"] ?? templates);

  for (const arch of architectures) {
    if (values[arch] && !statSync(values[arch]).isFile()) {
      throw new Error(`--${arch} must point to a file`);
    }
  }

  for (const arch of architectures) {
    if (values[arch]) {
      const destination = join(outDir, `darwin-${arch}`, "bin", "wt");
      mkdirSync(dirname(destination), { recursive: true });
      if (resolve(values[arch]) !== destination) {
        copyFileSync(values[arch], destination);
      }
      chmodSync(destination, 0o755);
    }
  }

  for (const name of ["wt-engine", ...architectures.map((arch) => `darwin-${arch}`)]) {
    const source = join(templates, name);
    const destination = join(outDir, name);
    const manifest = JSON.parse(readFileSync(join(source, "package.json"), "utf8"));
    manifest.version = version;
    if (name === "wt-engine") {
      for (const arch of architectures) {
        manifest.optionalDependencies[`@wt-engine/darwin-${arch}`] = version;
      }
      if (source !== destination) {
        mkdirSync(join(destination, "bin"), { recursive: true });
        copyFileSync(join(source, "bin", "wt.js"), join(destination, "bin", "wt.js"));
      }
    }

    mkdirSync(destination, { recursive: true });
    copyFileSync(join(root, "LICENSE"), join(destination, "LICENSE"));
    writeFileSync(join(destination, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);
  }
}

try {
  prepare();
} catch (error) {
  console.error(`Could not prepare npm packages: ${error.message}`);
  process.exitCode = 1;
}
