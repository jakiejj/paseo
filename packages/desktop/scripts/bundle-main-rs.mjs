// Bundles the compiled main process (dist/main.js, from `npm run build:main`) into one file for
// Paseo RS, with PASEO_DESKTOP_DAEMON=rust baked in. The bundle inlines the few
// @getpaseo/server helpers main imports, so the package ships without node_modules and without
// the TypeScript daemon. It sits next to main.js so `__dirname`-relative paths (preloads) resolve.
import { build } from "esbuild";
import path from "node:path";
import { fileURLToPath } from "node:url";

const desktopDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

await build({
  entryPoints: [path.join(desktopDir, "dist", "main.js")],
  outfile: path.join(desktopDir, "dist", "main-rs.js"),
  bundle: true,
  platform: "node",
  format: "cjs",
  target: "node22",
  // The bundle is CommonJS, where import.meta is empty. Inlined ESM modules that read
  // import.meta.url at load (@getpaseo/server/source-loader calls createRequire with it) get the
  // bundle's own file URL instead of undefined, which crashed the app at launch.
  define: {
    "process.env.PASEO_DESKTOP_DAEMON": JSON.stringify("rust"),
    "import.meta.url": "__paseoImportMetaUrl",
  },
  banner: { js: 'var __paseoImportMetaUrl = require("node:url").pathToFileURL(__filename).href;' },
  // Node keeps the whole source in memory, and as UTF-16 when any character is outside Latin-1
  // (a handful of dashes and arrows in comments were). Without comments and indentation the file
  // is a third smaller and one byte per character. Identifiers are kept, so stack traces still
  // name functions.
  minifyWhitespace: true,
  // ws loads these native speedups when present; it works without them.
  external: ["electron", "bufferutil", "utf-8-validate", "unzip-crx-3"],
  // Only the TypeScript daemon's terminal-worker code reads import.meta, and Paseo RS never runs it.
  logOverride: { "empty-import-meta": "silent" },
  logLevel: "info",
});
