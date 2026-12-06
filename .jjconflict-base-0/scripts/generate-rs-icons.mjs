// Generates the Paseo RS icon set: the current Paseo app icon (white butterfly on black) with the
// black replaced by the RS blue. The butterfly pixels are kept as they are: the source is drawn
// over a blue backdrop with `mix-blend-mode: screen`, which gives white-on-blue and keeps the
// antialiased edges. Output is checked in; rerun after the source icon changes:
//
//   node scripts/generate-rs-icons.mjs
//
// Rasterizing uses headless Chrome, so there is no image npm dependency. Set CHROME_BIN to pick
// the binary. The RS build selects these files in packages/app/app.config.js (APP_VARIANT=rust)
// and packages/desktop/electron-builder.rs.yml. FORK(rs-icon).
import { spawnSync } from "node:child_process";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const SOURCE_PNG = path.join(root, "packages/app/assets/images/icon.png");
const PASEO_ICON_BUNDLE = path.join(root, "packages/app/assets/images/Paseo.icon");
const APP_OUT = path.join(root, "packages/app/assets/images/rs");
const DESKTOP_OUT = path.join(root, "packages/desktop/assets/rs");
const PUBLIC_DIR = path.join(root, "packages/app/public");
const WEB_OUT = path.join(APP_OUT, "web");
// The PWA and apple-touch icons Expo copies from packages/app/public into every web export.
// scripts/apply-rs-web-icons.mjs swaps these in for RS exports.
export const RS_WEB_ICON_FILES = [
  "apple-touch-icon.png",
  "pwa-icon-192.png",
  "pwa-icon-512.png",
  "pwa-icon-maskable-192.png",
  "pwa-icon-maskable-512.png",
];

// The RS accent: the blue of the blue scale in packages/app/src/styles/theme.ts.
export const RS_BLUE = "#2563eb";
// Liquid Glass solid fill takes sRGB components in icon.json (same blue, 0-1 range).
const RS_BLUE_SRGB = "srgb:0.14510,0.38824,0.92157,1.00000";
// The Paseo favicon is a rounded square with radius 156 on a 700 canvas.
const FAVICON_RADIUS = "22.286%";

function findChrome() {
  for (const candidate of [
    process.env.CHROME_BIN,
    "google-chrome",
    "chromium",
    "chromium-browser",
  ]) {
    if (!candidate) continue;
    const probe = spawnSync("sh", ["-c", `command -v ${JSON.stringify(candidate)}`], {
      encoding: "utf8",
    });
    if (probe.status === 0 && probe.stdout.trim()) return probe.stdout.trim();
  }
  throw new Error("No Chrome found. Set CHROME_BIN to a Chrome or Chromium binary.");
}

// Screen blend over the blue backdrop: black becomes blue, white stays white, edges mix.
export function blueIconHtml(sourcePath, size, { radius = "0" } = {}) {
  return `<!doctype html><html><body style="margin:0;background:transparent">
<div style="width:${size}px;height:${size}px;background:${RS_BLUE};border-radius:${radius};overflow:hidden;isolation:isolate;position:relative">
<img src="file://${sourcePath}" style="position:absolute;inset:0;width:100%;height:100%;mix-blend-mode:screen;display:block">
</div></body></html>`;
}

// Black to blue, white stays white, alpha kept (the rounded corners of the 'any' icons). The
// colour matrix maps the red channel, which equals the luminance for these black-and-white icons.
export function recolourHtml(sourcePath, size) {
  return `<!doctype html><html><body style="margin:0;background:transparent">
<svg width="0" height="0" style="position:absolute"><filter id="rs" color-interpolation-filters="sRGB">
<feColorMatrix type="matrix" values="0.8549 0 0 0 0.1451  0.6118 0 0 0 0.3882  0.0784 0 0 0 0.9216  0 0 0 1 0"/>
</filter></svg>
<img src="file://${sourcePath}" style="display:block;width:${size}px;height:${size}px;filter:url(#rs)">
</body></html>`;
}

function pngSize(bytes) {
  return { width: bytes.readUInt32BE(16), height: bytes.readUInt32BE(20) };
}

function rasterize(chrome, html, size, outFile) {
  const work = path.join(os.tmpdir(), `paseo-rs-icon-${process.pid}-${size}`);
  mkdirSync(work, { recursive: true });
  try {
    const htmlPath = path.join(work, "icon.html");
    writeFileSync(htmlPath, html);
    const result = spawnSync(
      chrome,
      [
        "--headless=new",
        "--no-sandbox",
        "--disable-gpu",
        "--hide-scrollbars",
        "--default-background-color=00000000",
        `--window-size=${size},${size}`,
        `--screenshot=${outFile}`,
        `file://${htmlPath}`,
      ],
      { encoding: "utf8", timeout: 120_000 },
    );
    if (result.status !== 0)
      throw new Error(`Chrome failed rendering ${outFile}: ${result.stderr}`);
    const dims = pngSize(readFileSync(outFile));
    if (dims.width !== size || dims.height !== size) {
      throw new Error(`${outFile} is ${dims.width}x${dims.height}, expected ${size}x${size}`);
    }
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}

// .icns with PNG payloads. Each chunk is a 4-char type, a big-endian length that counts the
// 8-byte header, then the data.
const ICNS_TYPES = [
  [16, "icp4"],
  [32, "icp5"],
  [64, "icp6"],
  [128, "ic07"],
  [256, "ic08"],
  [512, "ic09"],
  [1024, "ic10"],
];

export function buildIcns(entries) {
  const chunks = entries.map(({ type, png }) => {
    const header = Buffer.alloc(8);
    header.write(type, 0, 4, "latin1");
    header.writeUInt32BE(png.length + 8, 4);
    return Buffer.concat([header, png]);
  });
  const header = Buffer.alloc(8);
  header.write("icns", 0, 4, "latin1");
  header.writeUInt32BE(8 + chunks.reduce((sum, chunk) => sum + chunk.length, 0), 4);
  return Buffer.concat([header, ...chunks]);
}

function writeLiquidGlassBundle(outDir) {
  const bundle = path.join(outDir, "Paseo-rs.icon");
  rmSync(bundle, { recursive: true, force: true });
  mkdirSync(path.join(bundle, "Assets"), { recursive: true });
  for (const name of readdirSync(path.join(PASEO_ICON_BUNDLE, "Assets"))) {
    copyFileSync(path.join(PASEO_ICON_BUNDLE, "Assets", name), path.join(bundle, "Assets", name));
  }
  const iconJson = JSON.parse(readFileSync(path.join(PASEO_ICON_BUNDLE, "icon.json"), "utf8"));
  iconJson.fill = { solid: RS_BLUE_SRGB };
  writeFileSync(path.join(bundle, "icon.json"), `${JSON.stringify(iconJson, null, 2)}\n`);
}

function main() {
  if (!existsSync(SOURCE_PNG)) throw new Error(`Missing ${SOURCE_PNG}`);
  const chrome = findChrome();
  mkdirSync(APP_OUT, { recursive: true });
  mkdirSync(path.join(DESKTOP_OUT, "icons"), { recursive: true });

  // App: Expo icon and iOS app icon (1024, full bleed), web favicon (48, rounded).
  rasterize(chrome, blueIconHtml(SOURCE_PNG, 1024), 1024, path.join(APP_OUT, "icon.png"));
  rasterize(
    chrome,
    blueIconHtml(SOURCE_PNG, 48, { radius: FAVICON_RADIUS }),
    48,
    path.join(APP_OUT, "favicon.png"),
  );
  writeLiquidGlassBundle(APP_OUT);

  // Web: the PWA and apple-touch icons, recoloured from the originals at their own sizes.
  mkdirSync(WEB_OUT, { recursive: true });
  for (const name of RS_WEB_ICON_FILES) {
    const source = path.join(PUBLIC_DIR, name);
    const { width } = pngSize(readFileSync(source));
    rasterize(chrome, recolourHtml(source, width), width, path.join(WEB_OUT, name));
  }

  // Desktop: window and dock icon (also the packaged resource), .icns for macOS, PNG sizes.
  rasterize(chrome, blueIconHtml(SOURCE_PNG, 512), 512, path.join(DESKTOP_OUT, "icon.png"));
  const icnsEntries = [];
  for (const [size, type] of ICNS_TYPES) {
    const file = path.join(DESKTOP_OUT, "icons", `${size}x${size}.png`);
    rasterize(chrome, blueIconHtml(SOURCE_PNG, size), size, file);
    icnsEntries.push({ type, png: readFileSync(file) });
  }
  writeFileSync(path.join(DESKTOP_OUT, "icon.icns"), buildIcns(icnsEntries));
  console.log(
    `Wrote RS icons (${RS_BLUE}) to packages/app/assets/images/rs and packages/desktop/assets/rs`,
  );
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) main();
