// The app edits `paseo.json` (`PaseoConfigRaw`); the Rust daemon reads `.paseo/config.toml`.
// Both have worktree setup/teardown and scripts. Writing replaces those and keeps the rest of
// the TOML (`mcp`, anything else the app has no field for). Only Rust builds use this.

import type { PaseoConfigRaw } from "@getpaseo/protocol/paseo-config-schema";
import { parse, stringify } from "smol-toml";

export const PROJECT_CONFIG_PATH = ".paseo/config.toml";

type Table = Record<string, unknown>;

function commands(value: unknown): string[] {
  if (typeof value === "string") return value.trim() ? [value] : [];
  return Array.isArray(value) ? value.filter((c): c is string => typeof c === "string") : [];
}

/** `.paseo/config.toml` text as the app's config. */
export function tomlToPaseoConfig(text: string): PaseoConfigRaw {
  const toml = parse(text) as Table;
  const worktree = (toml.worktree ?? {}) as Table;
  const scripts = (toml.scripts ?? {}) as Record<string, string | Table>;
  return {
    worktree: { setup: commands(worktree.setup), teardown: commands(worktree.teardown) },
    scripts: Object.fromEntries(
      Object.entries(scripts).map(([name, s]) => [
        name,
        typeof s === "string" ? { command: s } : s,
      ]),
    ),
  };
}

/** The app's config written over the `existing` TOML text. */
export function paseoConfigToToml(config: PaseoConfigRaw, existing: string): string {
  const toml = (existing ? parse(existing) : {}) as Table;
  const worktree = (toml.worktree ?? {}) as Table;
  worktree.setup = commands(config.worktree?.setup);
  worktree.teardown = commands(config.worktree?.teardown);
  toml.worktree = worktree;
  toml.scripts = Object.fromEntries(
    Object.entries(config.scripts ?? {}).flatMap(([name, entry]) => {
      if (typeof entry.command !== "string" || !entry.command.trim()) return [];
      const { type: _type, port: _port, ...rest } = entry;
      return [[name, Object.keys(rest).length === 1 ? entry.command : rest]];
    }),
  );
  return stringify(toml);
}
