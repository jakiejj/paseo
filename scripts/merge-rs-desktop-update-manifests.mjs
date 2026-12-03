import { createRequire } from "node:module";
import { readdirSync, readFileSync, mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";

const require = createRequire(import.meta.url);
const yaml = require("yaml");

function parseArgs(args) {
  const values = new Map();
  for (let index = 0; index < args.length; index += 1) {
    const name = args[index];
    if (!["--input", "--output", "--channel"].includes(name)) {
      throw new Error(`Unknown argument: ${name}`);
    }
    const value = args[index + 1];
    if (!value) throw new Error(`Missing value for ${name}`);
    values.set(name, value);
    index += 1;
  }
  const input = values.get("--input");
  const output = values.get("--output");
  const channel = values.get("--channel");
  if (!input || !output || !channel) {
    throw new Error(
      "Usage: node scripts/merge-rs-desktop-update-manifests.mjs --input <dir> --output <dir> --channel <latest|beta>",
    );
  }
  if (channel !== "latest" && channel !== "beta")
    throw new Error(`Unsupported channel: ${channel}`);
  return { channel, input, output };
}

function main() {
  const { channel, input, output } = parseArgs(process.argv.slice(2));
  const names = new Set([`${channel}-linux.yml`, `${channel}-mac.yml`, `${channel}.yml`]);
  const manifests = new Map();
  for (const artifact of readdirSync(input, { withFileTypes: true })) {
    if (!artifact.isDirectory()) continue;
    const artifactDir = path.join(input, artifact.name);
    for (const name of readdirSync(artifactDir)) {
      if (!names.has(name)) continue;
      const parsed = yaml.parse(readFileSync(path.join(artifactDir, name), "utf8"));
      if (!Array.isArray(parsed.files) || parsed.files.length === 0) {
        throw new Error(`${artifact.name}/${name} has no update files`);
      }
      const current = manifests.get(name);
      if (!current) {
        manifests.set(name, parsed);
        continue;
      }
      if (current.version !== parsed.version) {
        throw new Error(`${name} has inconsistent versions across platform builds`);
      }
      const files = new Map(current.files.map((file) => [file.url, file]));
      for (const file of parsed.files) files.set(file.url, file);
      current.files = [...files.values()].sort((left, right) => left.url.localeCompare(right.url));
    }
  }
  if (manifests.size === 0)
    throw new Error(`No ${channel} desktop update manifests found in ${input}`);
  mkdirSync(output, { recursive: true });
  for (const [name, manifest] of manifests) {
    writeFileSync(path.join(output, name), yaml.stringify(manifest, { lineWidth: 120 }));
  }
}

main();
