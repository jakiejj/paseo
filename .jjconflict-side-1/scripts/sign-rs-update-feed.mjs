import { createHash, createPrivateKey, createPublicKey, sign } from "node:crypto";
import { copyFileSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import path from "node:path";
import { parseReleaseVersion } from "./release-version-utils.mjs";

function parseArgs(args) {
  const values = new Map();
  for (let index = 0; index < args.length; index += 1) {
    const name = args[index];
    if (!["--version", "--artifacts", "--output"].includes(name)) {
      throw new Error(`Unknown argument: ${name}`);
    }
    const value = args[index + 1];
    if (!value) throw new Error(`Missing value for ${name}`);
    values.set(name, value);
    index += 1;
  }
  const version = values.get("--version");
  const artifacts = values.get("--artifacts");
  const output = values.get("--output");
  if (!version || !artifacts || !output) {
    throw new Error(
      "Usage: node scripts/sign-rs-update-feed.mjs --version <semver> --artifacts <directory> --output <directory>",
    );
  }
  parseReleaseVersion(version);
  return { artifacts, output, version };
}

function signingKeys() {
  const privatePem = process.env.PASEO_RS_UPDATE_SIGNING_KEY;
  const expectedPublicKey = process.env.PASEO_RS_UPDATE_PUBLIC_KEY?.trim();
  if (!privatePem || !expectedPublicKey) {
    throw new Error("PASEO_RS_UPDATE_SIGNING_KEY and PASEO_RS_UPDATE_PUBLIC_KEY are required");
  }
  const privateKey = createPrivateKey(privatePem);
  if (privateKey.asymmetricKeyType !== "ed25519") {
    throw new Error("PASEO_RS_UPDATE_SIGNING_KEY must be an Ed25519 private key in PEM format");
  }
  const publicDer = createPublicKey(privateKey).export({ format: "der", type: "spki" });
  const publicKey = publicDer.subarray(publicDer.length - 32).toString("base64");
  if (publicKey !== expectedPublicKey) {
    throw new Error("The update signing private key does not match PASEO_RS_UPDATE_PUBLIC_KEY");
  }
  return privateKey;
}

function main() {
  const { artifacts, output, version } = parseArgs(process.argv.slice(2));
  const privateKey = signingKeys();
  const repository = process.env.GITHUB_REPOSITORY;
  const releaseTag = process.env.RELEASE_TAG;
  if (!repository || !releaseTag) {
    throw new Error("GITHUB_REPOSITORY and RELEASE_TAG are required to sign release assets");
  }
  mkdirSync(output, { recursive: true });
  const targets = {};
  const targetDirs = readdirSync(artifacts, { withFileTypes: true }).filter((entry) =>
    entry.isDirectory(),
  );
  if (targetDirs.length === 0) throw new Error(`No target directories found in ${artifacts}`);

  for (const entry of targetDirs) {
    const target = entry.name;
    const binaryPath = path.join(artifacts, target, "paseo");
    const binary = readFileSync(binaryPath);
    const sha256 = createHash("sha256").update(binary).digest("hex");
    const message = Buffer.from(`paseo-release\n${version}\n${target}\n${sha256}\n`);
    const signature = sign(null, message, privateKey).toString("base64");
    const assetName = `paseo-rs-update-${target}-${version}`;
    copyFileSync(binaryPath, path.join(output, assetName));
    targets[target] = {
      url: `https://github.com/${repository}/releases/download/${releaseTag}/${assetName}`,
      sha256,
      signature,
    };
  }

  const manifest = { releases: [{ version, targets }] };
  writeFileSync(path.join(output, "manifest.json"), `${JSON.stringify(manifest, null, 2)}\n`);
}

main();
