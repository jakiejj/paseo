import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import path from "node:path";
import { buildRevision, buildStamp } from "./build-revision.mjs";

const cliArgs = process.argv.slice(2);
// --rust builds the `rust` app variant (Paseo RS, against the Rust daemon) instead of Paseo.
const rust = cliArgs.includes("--rust");
const target = cliArgs.find((arg) => !arg.startsWith("--")) ?? "universal";
const appVariant = rust ? "rust" : "production";
const architectures = {
  universal: "armeabi-v7a,arm64-v8a,x86,x86_64",
  arm64: "arm64-v8a",
}[target];
if (!architectures) {
  throw new Error(`Unknown APK target: ${target}. Use universal or arm64.`);
}

const root = fileURLToPath(new URL("..", import.meta.url));
const app = path.join(root, "packages/app");
const revision = buildRevision({ cwd: root });
const env = {
  ...process.env,
  APP_VARIANT: appVariant,
  PASEO_BUILD_REVISION: revision,
  PASEO_BUILD_STAMP: buildStamp({ cwd: root, revision }),
  PASEO_WATCHDOG_BUILD: "1",
  PASEO_DIAGNOSTIC_BUILD_TIME: new Date().toISOString(),
  PASEO_DIAGNOSTIC_REVISION: revision,
};
// Snapshot builds show the short commit hash after the version.
env.EXPO_PUBLIC_SNAPSHOT_REVISION = env.PASEO_DIAGNOSTIC_REVISION;
env.EXPO_PUBLIC_SNAPSHOT_STAMP = env.PASEO_BUILD_STAMP;
env.PASEO_VERSION_NAME_SUFFIX = `-${env.PASEO_DIAGNOSTIC_REVISION}`;
function run(command, args, cwd) {
  const result = spawnSync(command, args, { cwd, env, stdio: "inherit" });
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
}
run("npm", ["run", "build:app-deps"], root);
// Prebuild does not rename an existing project's Android package, so regenerate it when the
// variant changes. The marker records which variant the generated project belongs to; a project
// without one came from an earlier production build.
const variantMarker = path.join(app, "android/.paseo-app-variant");
const builtVariant = existsSync(variantMarker)
  ? readFileSync(variantMarker, "utf8").trim()
  : "production";
const clean = existsSync(path.join(app, "android")) && builtVariant !== appVariant;
run(
  "npx",
  ["expo", "prebuild", "--platform", "android", "--no-install", ...(clean ? ["--clean"] : [])],
  app,
);
writeFileSync(variantMarker, `${appVariant}\n`);
// Gradle does not track Metro's environment flags. Always regenerate the JS artifact
// so a previous build cannot leave behind a bundle with a different React renderer.
rmSync(path.join(app, "android/app/build/generated/assets"), { recursive: true, force: true });
run(
  "./gradlew",
  [
    "assembleRelease",
    "--no-daemon",
    "--max-workers=2",
    "-Dorg.gradle.parallel=false",
    `-PreactNativeArchitectures=${architectures}`,
  ],
  path.join(app, "android"),
);
const destination = path.join(
  root,
  rust ? `artifacts/paseo-rs-${target}.apk` : `artifacts/paseo-dogfood-${target}.apk`,
);
mkdirSync(path.dirname(destination), { recursive: true });
copyFileSync(path.join(app, "android/app/build/outputs/apk/release/app-release.apk"), destination);
console.log(`\nDiagnostic release APK: ${destination}\nLogs: Downloads/Paseo diagnostics\n`);
