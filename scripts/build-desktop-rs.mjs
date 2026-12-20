// Builds Paseo RS for desktop: the Electron app with the Rust daemon (`rust/`, binary `paseo`)
// bundled and managed in place of the TypeScript daemon, and the renderer built against the Rust
// app adapter. Arguments go to electron-builder: the default targets the current platform's
// config in packages/desktop/electron-builder.rs.yml (macOS: dmg and zip; Linux: AppImage
// and deb). Pass `--linux dir` for an unpacked development build. Output lands in
// packages/desktop/release-rs.
import { spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { buildRevision, buildStamp } from "./build-revision.mjs";
import { stampWebBuildLabel } from "../packages/app/build-env.cjs";

const root = fileURLToPath(new URL("..", import.meta.url));
const rustDir = path.join(root, "rust");
const appDir = path.join(root, "packages/app");
const desktopDir = path.join(root, "packages/desktop");
const builderArgs = process.argv.slice(2);

// One revision and stamp per build: the app shows them, and cargo embeds them in the daemon
// (build.rs), so both show the same label.
const revision = buildRevision({ cwd: fileURLToPath(new URL("..", import.meta.url)) });
const stamp = buildStamp({ cwd: root, revision });
const env = {
  ...process.env,
  PASEO_BUILD_REVISION: revision,
  PASEO_BUILD_STAMP: stamp,
  // rustup installs cargo here; it is often missing from non-login shells.
  PATH: [path.join(os.homedir(), ".cargo", "bin"), process.env.PATH].join(path.delimiter),
};

function run(command, args, cwd, extraEnv = {}) {
  const result = spawnSync(command, args, {
    cwd,
    env: { ...env, ...extraEnv },
    stdio: "inherit",
    shell: process.platform === "win32",
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(`${command} exited with ${result.status ?? result.signal ?? "unknown status"}`);
  }
}

function cargoTargetDir(sdkDir) {
  const args = ["metadata", "--format-version", "1", "--no-deps"];
  if (sdkDir) {
    args.push(
      "--config",
      `patch."https://github.com/jakiejj/et-tunnel-sdk".et-tunnel.path=${JSON.stringify(sdkDir)}`,
    );
  }
  const result = spawnSync("cargo", args, {
    cwd: rustDir,
    env,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  if (result.status !== 0) throw new Error(`cargo metadata failed:\n${result.stderr}`);
  return JSON.parse(result.stdout).target_directory;
}

// 1. The Rust daemon and CLI, staged where electron-builder.rs.yml picks it up.
// Release runners can checkout the private SDK and pass its directory to avoid Git credentials in
// Cargo. Restore Cargo.lock after the local patch so packaging never dirties the release source.
const sdkDir = process.env.PASEO_ET_TUNNEL_SDK_DIR;
const lockPath = path.join(rustDir, "Cargo.lock");
const originalLock = sdkDir ? readFileSync(lockPath) : null;
// PASEO_RS_CARGO_PROFILE=deploy builds a quick snapshot (see the profile in rust/Cargo.toml).
const cargoProfile = process.env.PASEO_RS_CARGO_PROFILE || "release";
const cargoArgs = ["build", "--profile", cargoProfile, "-p", "paseo-daemon"];
if (sdkDir) {
  cargoArgs.push(
    "--config",
    `patch."https://github.com/jakiejj/et-tunnel-sdk".et-tunnel.path=${JSON.stringify(sdkDir)}`,
  );
}
// Phase timings go to stdout, so a deploy log shows where the time went.
const phase = (name, fn) => {
  const t0 = Date.now();
  fn();
  console.log(`timing: ${name} ${Math.round((Date.now() - t0) / 1000)}s`);
};
try {
  // The M2 deployment wrapper prepares dependencies before calling this script.
  if (cargoProfile === "deploy" && process.env.PASEO_RS_SKIP_APP_DEPS === "1") {
    phase("provider parity", () => run("bash", ["scripts/ci/provider-parity.sh", "deploy"], root));
  }
  // Cargo embeds the provider code. It changes independently of the cached renderer.
  phase("Claude worker", () =>
    run("npm", ["run", "build:claude-worker", "--workspace=@getpaseo/server"], root),
  );
  phase("cargo", () =>
    run("cargo", cargoArgs, rustDir, {
      PASEO_BUNDLED_CLAUDE_WORKER: path.join(root, "packages/server/dist/rs-claude-worker.mjs"),
    }),
  );
} finally {
  if (originalLock) writeFileSync(lockPath, originalLock);
}
const exe = process.platform === "win32" ? "paseo.exe" : "paseo";
const stagedBin = path.join(desktopDir, "build-rs", "bin", exe);
mkdirSync(path.dirname(stagedBin), { recursive: true });
// Cargo writes the dev profile to target/debug, others to target/<profile>.
const profileDir = cargoProfile === "dev" ? "debug" : cargoProfile;
copyFileSync(path.join(cargoTargetDir(sdkDir), profileDir, exe), stagedBin);
chmodSync(stagedBin, 0o755);

// 2. The renderer, with the Rust adapter in place of @getpaseo/client.
// The deploy wrapper builds the app deps up to date before this runs (PASEO_RS_SKIP_APP_DEPS=1), and
// reuses the web export of unchanged inputs (PASEO_RS_SKIP_WEB=1, packages/app/dist already in place).
if (process.env.PASEO_RS_SKIP_APP_DEPS !== "1") {
  phase("app deps", () => run("npm", ["run", "build:app-deps"], root));
}
// Snapshot builds (not the release config) show `<stamp>-<revision>` instead of the version.
const snapshotRevision = process.env.PASEO_RS_ELECTRON_BUILDER_CONFIG ? "" : revision;
const snapshotLabel = {
  EXPO_PUBLIC_SNAPSHOT_REVISION: snapshotRevision,
  EXPO_PUBLIC_SNAPSHOT_STAMP: snapshotRevision ? stamp : "",
};
if (process.env.PASEO_RS_SKIP_WEB !== "1") {
  phase("web export", () => {
    run("npx", ["expo", "export", "--platform", "web"], appDir, {
      PASEO_WEB_PLATFORM: "electron",
      APP_VARIANT: "rust",
      ...snapshotLabel,
    });
    // FORK(rs-icon): the export copies the black PWA icons from packages/app/public; swap in the blue ones.
    run("node", ["scripts/apply-rs-web-icons.mjs", path.join(appDir, "dist")], root);
  });
}
// A reused export (PASEO_RS_SKIP_WEB=1) carries the label of the build that made it: stamp this build's.
stampWebBuildLabel(path.join(appDir, "dist"), snapshotLabel);

// 3. The main process. tsc needs the server's declarations; the bundle inlines the helpers it uses.
run("npm", ["run", "build:server"], root);
run("npm", ["run", "build:main"], desktopDir);
run("node", ["scripts/bundle-main-rs.mjs"], desktopDir);

// 4. The app.
phase("desktop package", () =>
  run(
    "npx",
    [
      "electron-builder",
      "--config",
      process.env.PASEO_RS_ELECTRON_BUILDER_CONFIG ?? "electron-builder.rs.yml",
      ...builderArgs,
    ],
    desktopDir,
  ),
);
