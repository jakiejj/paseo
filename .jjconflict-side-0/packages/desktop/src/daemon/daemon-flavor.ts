import os from "node:os";
import path from "node:path";

/**
 * Which daemon this desktop build bundles and manages. `PASEO_DESKTOP_DAEMON=rust` selects the Rust
 * daemon (`rust/`, binary `paseo`). The Paseo RS build bakes the value into the bundled main
 * process (`scripts/bundle-main-rs.mjs`); in dev it is read from the environment. Unset keeps the
 * TypeScript daemon.
 */
export const isRustDesktopDaemon: boolean = process.env.PASEO_DESKTOP_DAEMON === "rust";

/** The Rust daemon's state directory: `PASEO_RS_HOME`, default `~/.paseo-rs`. */
export function resolveRustDaemonHome(env: NodeJS.ProcessEnv = process.env): string {
  const configured = env.PASEO_RS_HOME?.trim();
  return configured ? path.resolve(configured) : path.join(os.homedir(), ".paseo-rs");
}
