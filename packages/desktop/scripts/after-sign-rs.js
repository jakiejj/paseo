const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

exports.default = async function afterSign(context) {
  const artifactDir = process.env.PASEO_RS_UPDATE_ARTIFACT_DIR;
  if (context.electronPlatformName !== "darwin" || !artifactDir) return;

  const appPath = path.join(context.appOutDir, `${context.packager.appInfo.productFilename}.app`);
  const binary = path.join(appPath, "Contents", "Resources", "bin", "paseo");
  execFileSync("codesign", ["--verify", "--strict", binary], { stdio: "inherit" });
  fs.mkdirSync(artifactDir, { recursive: true });
  fs.copyFileSync(binary, path.join(artifactDir, "paseo"));
};
