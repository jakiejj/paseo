// Builds Paseo RS for desktop: the Electron app with the Rust daemon (`rust/`, binary `paseo`)
// bundled and managed in place of the TypeScript daemon, and the renderer built against the Rust
// app adapter. Arguments go to electron-builder: the default targets the current platform's
// config in packages/desktop/electron-builder.rs.yml (macOS: unsigned dmg and zip); `--linux dir`
// gives an unpacked Linux app. Output lands in packages/desktop/release-rs.
import { spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const rustDir = path.join(root, "rust");
const appDir = path.join(root, "packages/app");
const desktopDir = path.join(root, "packages/desktop");
const builderArgs = process.argv.slice(2);

const env = {
  ...process.env,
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
  if (result.status !== 0) process.exit(result.status ?? 1);
}

function cargoTargetDir() {
  const result = spawnSync("cargo", ["metadata", "--format-version", "1", "--no-deps"], {
    cwd: rustDir,
    env,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  if (result.status !== 0) throw new Error(`cargo metadata failed:\n${result.stderr}`);
  return JSON.parse(result.stdout).target_directory;
}

// 1. The Rust daemon and CLI, staged where electron-builder.rs.yml picks it up.
run("cargo", ["build", "--release", "-p", "paseo-daemon"], rustDir);
const exe = process.platform === "win32" ? "paseo.exe" : "paseo";
const stagedBin = path.join(desktopDir, "build-rs", "bin", exe);
mkdirSync(path.dirname(stagedBin), { recursive: true });
copyFileSync(path.join(cargoTargetDir(), "release", exe), stagedBin);
chmodSync(stagedBin, 0o755);

// 2. The renderer, with the Rust adapter in place of @getpaseo/client.
run("npm", ["run", "build:app-deps"], root);
run("npx", ["expo", "export", "--platform", "web"], appDir, {
  PASEO_WEB_PLATFORM: "electron",
  PASEO_RS_ADAPTER: "1",
  APP_VARIANT: "rust",
});

// 3. The main process. tsc needs the server's declarations; the bundle inlines the helpers it uses.
run("npm", ["run", "build:server"], root);
run("npm", ["run", "build:main"], desktopDir);
run("node", ["scripts/bundle-main-rs.mjs"], desktopDir);

// 4. The app.
run("npx", ["electron-builder", "--config", "electron-builder.rs.yml", ...builderArgs], desktopDir);
