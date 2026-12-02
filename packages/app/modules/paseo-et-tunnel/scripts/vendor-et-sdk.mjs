#!/usr/bin/env node
// Copies built ET tunnel SDK artifacts into this module. Reads the SDK checkout; never writes to it.
//
//   node scripts/vendor-et-sdk.mjs [--ios] [--android] [--clean]
//
// ET_TUNNEL_SDK      SDK checkout (default: ../../../../../et-tunnel-sdk from the module root)
// ET_TUNNEL_SWIFTPM  extracted ETTunnel-SwiftPM-ssh.zip package dir (default: $ET_TUNNEL_SDK/mobile/swift)
// ET_TUNNEL_AAR      SDK AAR (default: $ET_TUNNEL_SDK/mobile/android/sdk/build/outputs/aar/sdk-release.aar)
//
// With no platform flag both platforms are vendored. --clean removes vendored artifacts,
// which returns the module to the stub build (etAvailable() === false).

import { cpSync, existsSync, mkdirSync, readdirSync, rmSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const moduleRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const args = new Set(process.argv.slice(2));
for (const arg of args) {
  if (!["--ios", "--android", "--clean"].includes(arg)) fail(`unknown argument ${arg}`);
}
const both = !args.has("--ios") && !args.has("--android");
const doIos = both || args.has("--ios");
const doAndroid = both || args.has("--android");

const iosVendor = join(moduleRoot, "ios/vendor/ETTunnel");
const androidAar = join(moduleRoot, "android/vendor/et-tunnel-sdk.aar");

if (args.has("--clean")) {
  if (doIos) rmSync(join(moduleRoot, "ios/vendor"), { recursive: true, force: true });
  if (doAndroid) rmSync(join(moduleRoot, "android/vendor"), { recursive: true, force: true });
  console.log("Removed vendored ET SDK artifacts.");
  process.exit(0);
}

const sdkRoot = resolve(
  process.env.ET_TUNNEL_SDK ?? join(moduleRoot, "../../../../../et-tunnel-sdk"),
);

function fail(message) {
  console.error(`vendor-et-sdk: ${message}`);
  process.exit(1);
}

function need(path, hint) {
  if (!existsSync(path)) fail(`missing ${path}\n  ${hint}`);
  return path;
}

if (doIos) {
  const pkg = resolve(process.env.ET_TUNNEL_SWIFTPM ?? join(sdkRoot, "mobile/swift"));
  const build =
    "build it on macOS with mobile/swift/scripts/build-xcframework.sh (SSH feature on), " +
    "or set ET_TUNNEL_SWIFTPM to an extracted ETTunnel-SwiftPM-ssh.zip";
  const xcframework = need(join(pkg, "Artifacts/CETTunnel.xcframework"), build);
  const notices = need(join(pkg, "Sources/ETTunnel/Resources/mobile-third-party.zip"), build);
  const sources = join(pkg, "Sources/ETTunnel");
  const swiftFiles = readdirSync(need(sources, build)).filter((name) => name.endsWith(".swift"));
  if (swiftFiles.length === 0) fail(`no Swift sources in ${sources}`);
  // The extracted SwiftPM zip has no include/; the headers are inside each xcframework slice.
  let include = join(pkg, "include");
  if (!existsSync(join(include, "module.modulemap"))) {
    const slice = readdirSync(xcframework).find((name) =>
      existsSync(join(xcframework, name, "Headers/module.modulemap")),
    );
    if (!slice) fail(`no module.modulemap in ${pkg}/include or in ${xcframework}`);
    include = join(xcframework, slice, "Headers");
  }
  need(join(include, "et_tunnel.h"), "the SDK headers are incomplete");

  rmSync(iosVendor, { recursive: true, force: true });
  mkdirSync(join(iosVendor, "Sources"), { recursive: true });
  cpSync(xcframework, join(iosVendor, "CETTunnel.xcframework"), { recursive: true });
  cpSync(include, join(iosVendor, "include"), { recursive: true });
  for (const name of swiftFiles) cpSync(join(sources, name), join(iosVendor, "Sources", name));
  cpSync(notices, join(iosVendor, "mobile-third-party.zip"));
  console.log(`iOS: vendored ${xcframework} and ${swiftFiles.join(", ")} into ${iosVendor}`);
}

if (doAndroid) {
  const aar = need(
    resolve(
      process.env.ET_TUNNEL_AAR ??
        join(sdkRoot, "mobile/android/sdk/build/outputs/aar/sdk-release.aar"),
    ),
    "build it with `./gradlew :sdk:assembleRelease` in mobile/android (SSH feature on), or set ET_TUNNEL_AAR",
  );
  if (!statSync(aar).isFile()) fail(`${aar} is not a file`);
  mkdirSync(dirname(androidAar), { recursive: true });
  cpSync(aar, androidAar);
  console.log(`Android: vendored ${aar} into ${androidAar}`);
}

console.log("Rebuild the native app (pod install / gradle sync) to pick up the change.");
