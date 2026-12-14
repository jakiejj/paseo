// Builds Paseo RS (the `rust` app variant, against the Rust daemon) for the iOS simulator and
// installs it on the booted simulator. Run on a Mac with Xcode. Writes
// artifacts/paseo-rs-simulator.app.zip for other Macs (`xcrun simctl install booted <app>`).
import { spawnSync } from "node:child_process";
import { cpSync, mkdirSync, readdirSync, rmSync } from "node:fs";
import { fileURLToPath } from "node:url";
import path from "node:path";
import { buildRevision, buildStamp } from "./build-revision.mjs";

if (process.platform !== "darwin") {
  throw new Error("The iOS simulator build needs macOS with Xcode.");
}

const root = fileURLToPath(new URL("..", import.meta.url));
const app = path.join(root, "packages/app");
const ios = path.join(app, "ios");
// Snapshot builds show `<stamp>-<revision>` in the app, not in the bundle version: iOS requires a
// numeric CFBundleShortVersionString.
const revision = buildRevision({ cwd: root });
const stamp = buildStamp({ cwd: root, revision });
const env = {
  ...process.env,
  APP_VARIANT: "rust",
  PASEO_BUILD_REVISION: revision,
  PASEO_BUILD_STAMP: stamp,
  EXPO_PUBLIC_SNAPSHOT_REVISION: revision,
  EXPO_PUBLIC_SNAPSHOT_STAMP: stamp,
};

function run(command, args, cwd) {
  const result = spawnSync(command, args, { cwd, env, stdio: "inherit" });
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
}

run("npm", ["run", "build:app-deps"], root);
// ios/ is generated. Regenerate it so the bundle ID and name always match the variant.
// expo prebuild only warns when its `pod install` fails, so install pods ourselves to fail loudly.
run("npx", ["expo", "prebuild", "--platform", "ios", "--clean", "--no-install"], app);
run("pod", ["install", "--repo-update"], ios);

const workspace = readdirSync(ios).find((name) => name.endsWith(".xcworkspace"));
if (!workspace) throw new Error(`No .xcworkspace in ${ios}`);
const scheme = workspace.replace(/\.xcworkspace$/, "");
const derivedData = path.join(ios, "build");
run(
  "xcodebuild",
  [
    "-workspace",
    workspace,
    "-scheme",
    scheme,
    "-configuration",
    "Release",
    "-sdk",
    "iphonesimulator",
    "-destination",
    "generic/platform=iOS Simulator",
    "-derivedDataPath",
    derivedData,
    "build",
  ],
  ios,
);

const products = path.join(derivedData, "Build/Products/Release-iphonesimulator");
const bundle = readdirSync(products).find((name) => name.endsWith(".app"));
if (!bundle) throw new Error(`No .app in ${products}`);
const artifacts = path.join(root, "artifacts");
const appCopy = path.join(artifacts, "paseo-rs-simulator.app");
mkdirSync(artifacts, { recursive: true });
rmSync(appCopy, { recursive: true, force: true });
cpSync(path.join(products, bundle), appCopy, { recursive: true });
run("ditto", ["-c", "-k", "--keepParent", appCopy, `${appCopy}.zip`], artifacts);

// With several simulators booted, "booted" picks one arbitrarily; IOS_SIMULATOR_UDID names the target.
const simulator = process.env.IOS_SIMULATOR_UDID || "booted";
const install = spawnSync("xcrun", ["simctl", "install", simulator, appCopy], { stdio: "inherit" });
if (install.status === 0) {
  spawnSync("xcrun", ["simctl", "launch", simulator, "sh.paseo.rs"], { stdio: "inherit" });
} else {
  console.log(
    `\nCould not install on simulator "${simulator}". Boot one, then: xcrun simctl install ${simulator} ${appCopy}`,
  );
}
console.log(`\nSimulator app: ${appCopy}\nZip: ${appCopy}.zip\n`);
