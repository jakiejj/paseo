import { createRequire } from "node:module";
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { parseReleaseVersion } from "./release-version-utils.mjs";

const require = createRequire(import.meta.url);
const yaml = require("yaml");

function parseArgs(args) {
  const values = new Map();
  for (let index = 0; index < args.length; index += 1) {
    const name = args[index];
    if (!["--directory", "--version", "--tag", "--repository", "--channel"].includes(name)) {
      throw new Error(`Unknown argument: ${name}`);
    }
    const value = args[index + 1];
    if (!value) throw new Error(`Missing value for ${name}`);
    values.set(name, value);
    index += 1;
  }
  const directory = values.get("--directory");
  const version = values.get("--version");
  const tag = values.get("--tag");
  const repository = values.get("--repository");
  const channel = values.get("--channel");
  if (!directory || !version || !tag || !repository || !channel) {
    throw new Error(
      "Usage: node scripts/rewrite-rs-desktop-update-manifests.mjs --directory <dir> --version <semver> --tag <tag> --repository <owner/repo> --channel <latest|beta>",
    );
  }
  if (channel !== "latest" && channel !== "beta")
    throw new Error(`Unsupported channel: ${channel}`);
  parseReleaseVersion(version);
  return { channel, directory, repository, tag };
}

function main() {
  const { channel, directory, repository, tag } = parseArgs(process.argv.slice(2));
  const base = `https://github.com/${repository}/releases/download/${tag}/`;
  const allowed = new Set([`${channel}-linux.yml`, `${channel}-mac.yml`, `${channel}.yml`]);
  const files = readdirSync(directory).filter((name) => allowed.has(name));
  if (files.length === 0) throw new Error(`No electron update manifests found in ${directory}`);

  for (const name of files) {
    const filePath = path.join(directory, name);
    const manifest = yaml.parse(readFileSync(filePath, "utf8"));
    if (!Array.isArray(manifest.files) || manifest.files.length === 0) {
      throw new Error(`${name} has no update files`);
    }
    manifest.files = manifest.files.map((file) => ({
      ...file,
      url: new URL(file.url, base).href,
    }));
    if (typeof manifest.path === "string") manifest.path = new URL(manifest.path, base).href;
    writeFileSync(filePath, yaml.stringify(manifest, { lineWidth: 120 }));
  }
}

main();
