// The RS holder runs this single file outside the checkout on both macOS and Linux.
import { isBuiltin } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const root = fileURLToPath(new URL("..", import.meta.url));
const outfile = process.argv[2]
  ? path.resolve(process.argv[2])
  : path.join(root, "dist/rs-claude-worker.mjs");
const result = await build({
  absWorkingDir: root,
  entryPoints: ["src/server/agent/providers/claude/rs-worker.ts"],
  bundle: true,
  platform: "node",
  format: "esm",
  target: "node22",
  // Direct RS builds don't build the workspace packages first. Protocol
  // has no source export condition, so resolve its modules explicitly.
  conditions: ["source"],
  alias: { "@getpaseo/protocol": path.join(root, "../protocol/src") },
  banner: {
    js: 'import { createRequire as workerRequire } from "node:module"; const require = workerRequire(import.meta.url);',
  },
  outfile,
  metafile: true,
});
for (const output of Object.values(result.metafile.outputs)) {
  for (const entry of output.imports) {
    if (!isBuiltin(entry.path))
      throw new Error(`Unbundled Claude worker dependency: ${entry.path}`);
  }
}
