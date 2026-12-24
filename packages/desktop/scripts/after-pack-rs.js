const fs = require("fs");
const path = require("path");
const { setStableUuid } = require("./stable-uuid-rs.js");

// Paseo RS ships no node_modules (see electron-builder.rs.yml), so there is nothing to prune.
// Make sure the bundled daemon is executable: extraResources copies keep modes, but a checkout
// or copy without them would leave the app unable to start its daemon.
exports.default = async function afterPack(context) {
  const resources =
    context.electronPlatformName === "darwin"
      ? path.join(
          context.appOutDir,
          `${context.packager.appInfo.productFilename}.app`,
          "Contents",
          "Resources",
        )
      : path.join(context.appOutDir, "resources");
  const exe = context.electronPlatformName === "win32" ? "paseo.exe" : "paseo";
  const binary = path.join(resources, "bin", exe);
  if (!fs.existsSync(binary)) {
    throw new Error(`Paseo RS: no daemon binary at ${binary}. Run npm run build:desktop:rs.`);
  }
  fs.chmodSync(binary, 0o755);
  if (context.electronPlatformName === "darwin") setStableUuid(binary);
};
