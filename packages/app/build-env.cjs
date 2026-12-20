// The label values a build shows (see src/utils/app-version.ts). Metro caches each file's transform
// by its content and not by process.env, so a module that reads EXPO_PUBLIC_* directly keeps the
// values of the first build that transformed it. This module is rewritten with the current values
// on every Metro start, so a build with new values changes its content and is transformed again.
const { mkdirSync, readFileSync, writeFileSync } = require("node:fs");
const path = require("node:path");

const BUILD_ENV_VARS = {
  snapshotRevision: "EXPO_PUBLIC_SNAPSHOT_REVISION",
  snapshotStamp: "EXPO_PUBLIC_SNAPSHOT_STAMP",
  iosSlot: "EXPO_PUBLIC_IOS_SLOT",
};

const BUILD_ENV_TARGET = path.join(__dirname, "src/utils/build-env.generated.ts");

function buildEnvModuleSource(env) {
  const values = {};
  for (const [key, name] of Object.entries(BUILD_ENV_VARS)) {
    values[key] = (env[name] ?? "").trim();
  }
  return `// Written by packages/app/build-env.cjs from the build environment. Do not edit.\nexport const buildEnv = ${JSON.stringify(values, null, 2)};\n`;
}

function writeBuildEnvModule(env = process.env, target = BUILD_ENV_TARGET) {
  const source = buildEnvModuleSource(env);
  try {
    if (readFileSync(target, "utf8") === source) return;
  } catch {
    // Missing: written below.
  }
  mkdirSync(path.dirname(target), { recursive: true });
  writeFileSync(target, source);
}

module.exports = { BUILD_ENV_TARGET, buildEnvModuleSource, writeBuildEnvModule };

// Run by the root postinstall so a fresh checkout typechecks before the first Metro start.
if (require.main === module) writeBuildEnvModule(process.env);
