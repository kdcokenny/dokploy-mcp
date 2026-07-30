import { spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, readFileSync } from "node:fs";
import { resolve } from "node:path";

const ROOT = resolve(import.meta.dirname, "..");
const MANIFEST = resolve(ROOT, "native/Cargo.toml");
const PACKAGE_VERSION = (
  JSON.parse(readFileSync(resolve(ROOT, "package.json"), "utf8")) as { version: string }
).version;
const TARGET = process.env.DOKPLOY_NATIVE_TARGET;

function targetIdentity(target: string | undefined): {
  arch: NodeJS.Architecture;
  extension: "" | ".exe";
  platform: NodeJS.Platform;
} {
  if (!target) {
    return {
      arch: process.arch,
      extension: process.platform === "win32" ? ".exe" : "",
      platform: process.platform,
    };
  }
  const arch = target.startsWith("x86_64-")
    ? "x64"
    : target.startsWith("aarch64-")
      ? "arm64"
      : undefined;
  const platform = target.includes("-windows-")
    ? "win32"
    : target.includes("-apple-darwin")
      ? "darwin"
      : target.includes("-linux-")
        ? "linux"
        : undefined;
  if (!arch || !platform) {
    throw new Error(`Unsupported DOKPLOY_NATIVE_TARGET: ${target}`);
  }
  return { arch, extension: platform === "win32" ? ".exe" : "", platform };
}

const identity = targetIdentity(TARGET);
const SOURCE_NAME = `dokploy-mcp-native${identity.extension}`;
const OUTPUT_NAME = `dokploy-mcp-${identity.platform}-${identity.arch}${identity.extension}`;
const SOURCE = resolve(
  ROOT,
  "native/target",
  ...(TARGET ? [TARGET, "release", SOURCE_NAME] : ["release", SOURCE_NAME]),
);
const OUTPUT_DIRECTORY = resolve(ROOT, "build/native");
const OUTPUT = resolve(OUTPUT_DIRECTORY, OUTPUT_NAME);

const cargoArguments = ["build", "--locked", "--release", "--manifest-path", MANIFEST];
if (TARGET) {
  cargoArguments.push("--target", TARGET);
}
const result = spawnSync("cargo", cargoArguments, { cwd: ROOT, stdio: "inherit" });

if (result.error) {
  throw result.error;
}
if (result.status !== 0) {
  throw new Error(`Native build failed with exit code ${result.status ?? "unknown"}`);
}

mkdirSync(OUTPUT_DIRECTORY, { recursive: true });
copyFileSync(SOURCE, OUTPUT);
if (identity.platform !== "win32") {
  chmodSync(OUTPUT, 0o755);
}
if (identity.platform === process.platform && identity.arch === process.arch) {
  const smokeTest = spawnSync(OUTPUT, ["--version"], { encoding: "utf8" });
  if (smokeTest.error) {
    throw smokeTest.error;
  }
  if (smokeTest.status !== 0 || smokeTest.stdout.trim() !== PACKAGE_VERSION) {
    throw new Error(
      `Native version smoke test failed: expected ${PACKAGE_VERSION}, received ${smokeTest.stdout.trim() || smokeTest.stderr.trim() || `exit ${smokeTest.status}`}`,
    );
  }
}
console.log(`Built native stdio server -> ${OUTPUT}`);
