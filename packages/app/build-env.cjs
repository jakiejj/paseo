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

function buildEnvValues(env) {
  const values = {};
  for (const [key, name] of Object.entries(BUILD_ENV_VARS)) {
    values[key] = (env[name] ?? "").trim();
  }
  return values;
}

function buildEnvModuleSource(env) {
  return `// Written by packages/app/build-env.cjs from the build environment. Do not edit.\nexport const buildEnv = ${JSON.stringify(buildEnvValues(env), null, 2)};\n`;
}

// A reused web export keeps the label of the build that made it, because Metro's cache and the
// export cache both key on inputs that do not include the label. Each deploy stamps its copy of the
// export: a script sets window.__PASEO_BUILD__, which the app prefers over the compiled value.
const WEB_LABEL_SCRIPT = "build-label.js";

function stampWebBuildLabel(distDir, env) {
  const indexPath = path.join(distDir, "index.html");
  const html = readFileSync(indexPath, "utf8");
  if (!html.includes("</head>")) throw new Error(`${indexPath} has no </head> to stamp`);
  writeFileSync(
    path.join(distDir, WEB_LABEL_SCRIPT),
    `window.__PASEO_BUILD__=${JSON.stringify(buildEnvValues(env))};\n`,
  );
  const tag = `<script src="/${WEB_LABEL_SCRIPT}"></script>`;
  if (!html.includes(tag)) {
    writeFileSync(indexPath, html.replace("</head>", `    ${tag}\n  </head>`));
  }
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

module.exports = {
  BUILD_ENV_TARGET,
  buildEnvModuleSource,
  stampWebBuildLabel,
  writeBuildEnvModule,
};

// `node build-env.cjs <dist>` stamps an export with the EXPO_PUBLIC_SNAPSHOT_* values in the env.
if (require.main === module && process.argv[2]) stampWebBuildLabel(process.argv[2], process.env);
