// Builds Paseo RS (the `rust` app variant, against the Rust daemon) for a physical iPhone,
// signed for development, and installs and launches it when a phone is connected. Run on a Mac
// with Xcode signed in to an Apple ID (Xcode → Settings → Accounts).
//
//   IOS_TEAM_ID       Apple developer team ID (required for signed device builds)
//   PASEO_RS_SLOT     Optional A or B iOS bundle/display-name slot for the Rust app
//   IOS_DEVICE_ID     devicectl identifier or hardware UDID of the target iPhone (optional; default:
//                     the only available paired iPhone, or build-only when there is none)
//   IOS_CONFIGURATION Release (default; bundled JS, no Metro needed) or Debug
//   IOS_UNSIGNED=1    Build for generic iOS with code signing disabled; does not need a device/team
//
// A personal (free) team cannot sign the Push Notifications capability, so IOS_PERSONAL_TEAM=1
// drops aps-environment from the entitlements. The Rust daemon sends notifications through ntfy.
import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";
import path from "node:path";
import { buildRevision, buildStamp } from "./build-revision.mjs";

if (process.platform !== "darwin") {
  throw new Error("The iOS device build needs macOS with Xcode.");
}
const unsigned = process.env.IOS_UNSIGNED === "1";
const teamId = process.env.IOS_TEAM_ID;
if (!unsigned && !teamId) {
  throw new Error("Set IOS_TEAM_ID to your Apple developer team ID.");
}
const configuration = process.env.IOS_CONFIGURATION || "Release";
const slot = process.env.PASEO_RS_SLOT?.toUpperCase();
if (slot && slot !== "A" && slot !== "B") throw new Error("PASEO_RS_SLOT must be A or B");
const bundleId = slot === "B" ? "sh.paseo.rs.b" : "sh.paseo.rs";

const root = fileURLToPath(new URL("..", import.meta.url));
const app = path.join(root, "packages/app");
const ios = path.join(app, "ios");
const revision = buildRevision({ cwd: root });
const stamp = buildStamp({ cwd: root, revision });
const env = {
  ...process.env,
  APP_VARIANT: "rust",
  ...(slot ? { PASEO_RS_SLOT: slot, EXPO_PUBLIC_IOS_SLOT: slot } : {}),
  PASEO_BUILD_REVISION: revision,
  PASEO_BUILD_STAMP: stamp,
  // CocoaPods crashes (Encoding::CompatibilityError) under a non-UTF-8 locale.
  LANG: "en_US.UTF-8",
  LC_ALL: "en_US.UTF-8",
  EXPO_PUBLIC_SNAPSHOT_REVISION: revision,
  EXPO_PUBLIC_SNAPSHOT_STAMP: stamp,
};

function run(command, args, cwd) {
  const result = spawnSync(command, args, { cwd, env, stdio: "inherit" });
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
}

function findDevice() {
  const out = path.join(tmpdir(), `paseo-devices-${process.pid}.json`);
  const result = spawnSync("xcrun", ["devicectl", "list", "devices", "--json-output", out], {
    stdio: "ignore",
  });
  if (result.status !== 0 || !existsSync(out)) return undefined;
  const devices = JSON.parse(readFileSync(out, "utf8")).result.devices.filter(
    (d) =>
      d.hardwareProperties?.platform === "iOS" &&
      d.connectionProperties?.pairingState === "paired" &&
      d.connectionProperties?.tunnelState !== "unavailable",
  );
  const wanted = process.env.IOS_DEVICE_ID;
  if (wanted) {
    return devices.find((d) => d.identifier === wanted || d.hardwareProperties.udid === wanted);
  }
  if (devices.length > 1) {
    throw new Error(
      `Several iPhones are available; set IOS_DEVICE_ID to one of: ${devices
        .map((d) => `${d.identifier} (${d.deviceProperties.name})`)
        .join(", ")}`,
    );
  }
  return devices[0];
}

// expo-modules-jsi is a Swift package with swift-tools-version 6.2, so Xcode 26 or newer.
const swift = execFileSync("xcrun", ["swift", "--version"], {
  encoding: "utf8",
});
const [, major, minor] = swift.match(/Swift version (\d+)\.(\d+)/) ?? [];
if (Number(major) < 6 || (Number(major) === 6 && Number(minor) < 2)) {
  throw new Error(
    `The selected Xcode has Swift ${major}.${minor}; this app needs Swift 6.2 (Xcode 26+). ` +
      "Install Xcode 26 and select it (sudo xcode-select -s, or DEVELOPER_DIR=...).",
  );
}

// The phone reaches the Rust daemon over ET (et:// hosts), which needs the ET tunnel SDK in the
// paseo-et-tunnel module; without it the app builds but etAvailable() is false. Vendor it from
// $ET_TUNNEL_SDK (default ../et-tunnel-sdk, built with ET_EMBEDDED_SSH=1
// mobile/swift/scripts/build-xcframework.sh) or ET_TUNNEL_SWIFTPM. IOS_WITHOUT_ET=1 skips this.
if (process.env.IOS_WITHOUT_ET !== "1") {
  run("node", [path.join(app, "modules/paseo-et-tunnel/scripts/vendor-et-sdk.mjs"), "--ios"], root);
}

run("bash", [path.join(app, "modules/paseo-et-tunnel/scripts/build-lan.sh")], root);
run("npm", ["run", "build:app-deps"], root);
// ios/ is generated. Regenerate it so the bundle ID and name always match the variant.
// expo prebuild only warns when its `pod install` fails, so install pods ourselves to fail loudly.
run("npx", ["expo", "prebuild", "--platform", "ios", "--clean", "--no-install"], app);
run("pod", ["install", "--repo-update"], ios);
// pod install pins NODE_BINARY to node's resolved Cellar path, which breaks when Homebrew upgrades
// node; point Xcode's script phases at whatever `node` is on PATH now.
const nodeBinary = execFileSync("sh", ["-c", "command -v node"], {
  encoding: "utf8",
}).trim();
writeFileSync(
  path.join(ios, ".xcode.env.local"),
  [
    `export NODE_BINARY=${nodeBinary}`,
    "export APP_VARIANT=rust",
    "export PASEO_RS_ADAPTER=1",
    `export EXPO_PUBLIC_SNAPSHOT_REVISION='${revision.replaceAll("'", "'\\''")}'`,
    `export EXPO_PUBLIC_SNAPSHOT_STAMP='${stamp.replaceAll("'", "'\\''")}'`,
    ...(slot ? [`export EXPO_PUBLIC_IOS_SLOT=${slot}`] : []),
    "",
  ].join("\n"),
);

const workspace = readdirSync(ios).find((name) => name.endsWith(".xcworkspace"));
if (!workspace) throw new Error(`No .xcworkspace in ${ios}`);
const scheme = workspace.replace(/\.xcworkspace$/, "");

if (process.env.IOS_PERSONAL_TEAM === "1") {
  const entitlements = path.join(ios, scheme, `${scheme}.entitlements`);
  if (existsSync(entitlements)) {
    const text = readFileSync(entitlements, "utf8");
    writeFileSync(
      entitlements,
      text.replace(/\s*<key>aps-environment<\/key>\s*<string>[^<]*<\/string>/, ""),
    );
  }
}

// Building for a specific device lets Xcode register it with the team and fold it into the
// development provisioning profile; the generic destination only builds.
const device = unsigned ? undefined : findDevice();
const destination = device
  ? `platform=iOS,id=${device.hardwareProperties.udid}`
  : "generic/platform=iOS";
const derivedData = path.join(ios, "build");
const signingArgs = unsigned
  ? ["CODE_SIGNING_ALLOWED=NO", "CODE_SIGNING_REQUIRED=NO"]
  : [
      "-allowProvisioningUpdates",
      `DEVELOPMENT_TEAM=${teamId}`,
      "CODE_SIGN_STYLE=Automatic",
      "CODE_SIGN_IDENTITY=Apple Development",
    ];
run(
  "xcodebuild",
  [
    "-workspace",
    workspace,
    "-scheme",
    scheme,
    "-configuration",
    configuration,
    "-destination",
    destination,
    "-derivedDataPath",
    derivedData,
    ...signingArgs,
    "build",
  ],
  ios,
);

const products = path.join(derivedData, `Build/Products/${configuration}-iphoneos`);
const bundle = readdirSync(products).find((name) => name.endsWith(".app"));
if (!bundle) throw new Error(`No .app in ${products}`);
const appPath = path.join(products, bundle);
console.log(`\nDevice app: ${appPath}\nWorkspace: ${path.join(ios, workspace)}\n`);

if (unsigned) {
  console.log("Unsigned generic iOS build complete.");
  process.exit(0);
}

if (!device) {
  console.log(
    "No paired iPhone is available. Connect and unlock it, then run this again, or install with:\n" +
      `  xcrun devicectl device install app --device <id> ${appPath}`,
  );
  process.exit(0);
}
run(
  "xcrun",
  ["devicectl", "device", "install", "app", "--device", device.identifier, appPath],
  root,
);
run(
  "xcrun",
  ["devicectl", "device", "process", "launch", "--device", device.identifier, bundleId],
  root,
);
