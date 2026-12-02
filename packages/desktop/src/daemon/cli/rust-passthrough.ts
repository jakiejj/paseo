import { spawn } from "node:child_process";
import { stripAppImageRuntimeEnv } from "@getpaseo/server/process";
import { resolveRustDaemonHome } from "../daemon-flavor.js";
import { parsePassthroughCliArgs } from "./passthrough.js";

const DESKTOP_CLI_ENV = "PASEO_DESKTOP_CLI";

// The Rust CLI's global flags (`rust/crates/daemon/src/main.rs`, `struct Cli`) and clap's help and
// version. Any other leading flag is Chromium's or Electron's (`--user-data-dir=…`, `--enable-…`).
const CLI_LEADING_FLAGS = [
  "--json",
  "--url",
  "--token",
  "--host",
  "--help",
  "-h",
  "--version",
  "-V",
];
const SUBCOMMAND = /^[a-z][a-z0-9-]*$/;

function looksLikeCli(arg: string): boolean {
  if (SUBCOMMAND.test(arg)) return true;
  return CLI_LEADING_FLAGS.some((flag) => arg === flag || arg.startsWith(`${flag}=`));
}

/**
 * The Paseo RS build has no TypeScript CLI: argv that reads as a `paseo` command (a subcommand word
 * or one of the CLI's global flags first) goes to the bundled Rust binary. Anything else starts the
 * app, so unknown Chromium/Electron switches, project paths and deep links never reach the CLI.
 * `PASEO_DESKTOP_CLI=1` forces the CLI.
 */
export function parseRustPassthroughCliArgs(input: {
  argv: string[];
  isDefaultApp: boolean;
  forceCli: boolean;
}): string[] | null {
  const effective = parsePassthroughCliArgs({ ...input, forceCli: true }) ?? [];
  if (input.forceCli) return effective;
  const first = effective[0];
  return first !== undefined && looksLikeCli(first) ? effective : null;
}

export function parseRustPassthroughCliArgsFromArgv(argv: string[]): string[] | null {
  return parseRustPassthroughCliArgs({
    argv,
    isDefaultApp: process.defaultApp,
    forceCli: process.env[DESKTOP_CLI_ENV] === "1",
  });
}

/** Run the bundled Rust `paseo` with `args` on this terminal; resolves to its exit code. */
export function runRustPassthroughCli(binary: string, args: string[]): Promise<number> {
  const env: NodeJS.ProcessEnv = { ...process.env, PASEO_RS_HOME: resolveRustDaemonHome() };
  stripAppImageRuntimeEnv(env);
  delete env.ELECTRON_RUN_AS_NODE;
  delete env.PASEO_DESKTOP_DAEMON;
  delete env[DESKTOP_CLI_ENV];
  return new Promise((resolve, reject) => {
    const child = spawn(binary, args, { env, stdio: "inherit" });
    child.once("error", reject);
    child.once("exit", (code, signal) => resolve(code ?? (signal ? 1 : 0)));
  });
}
