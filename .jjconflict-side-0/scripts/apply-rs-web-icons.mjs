// Copies the Paseo RS PWA and apple-touch icons over an exported web app's copies. Run after
// `expo export --platform web` for every RS web build: Expo copies packages/app/public into the
// export, and that copy is the black Paseo icon. FORK(rs-icon).
//
//   node scripts/apply-rs-web-icons.mjs <export-dir>
import { copyFileSync, existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { RS_WEB_ICON_FILES } from "./generate-rs-icons.mjs";

const root = fileURLToPath(new URL("..", import.meta.url));
const RS_WEB_DIR = path.join(root, "packages/app/assets/images/rs/web");

export function applyRsWebIcons(exportDir) {
  for (const name of RS_WEB_ICON_FILES) {
    const source = path.join(RS_WEB_DIR, name);
    if (!existsSync(source)) {
      throw new Error(`Missing RS web icon ${source}; run node scripts/generate-rs-icons.mjs`);
    }
    copyFileSync(source, path.join(exportDir, name));
  }
  return RS_WEB_ICON_FILES;
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  if (!process.argv[2]) throw new Error("usage: apply-rs-web-icons.mjs <export-dir>");
  applyRsWebIcons(process.argv[2]);
}
