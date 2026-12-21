import { execFile, spawn } from "node:child_process";
import { closeSync, existsSync, openSync, readFileSync, statSync } from "node:fs";
import { chmod, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { app } from "electron";
import log from "electron-log/main";
import { stripAppImageRuntimeEnv } from "@getpaseo/server/process";
import { runRustPassthroughCli } from "./cli/rust-passthrough.js";
import { tailFile } from "../diagnostics/tail-file.js";
import type { DesktopCommandHandler } from "../settings/desktop-settings-commands.js";
import { getDesktopSettingsStore } from "../settings/desktop-settings-electron.js";
import { resolveRustDaemonHome } from "./daemon-flavor.js";
import type { DesktopDaemonStatus, DesktopDaemonStopReason } from "./daemon-manager.js";
import { buildVersionLabel } from "@getpaseo/protocol/version-label";

// The Rust daemon (`rust/`, binary `paseo`) managed the way daemon-manager.ts manages the
// TypeScript one: Electron spawns `paseo daemon run` detached, reads status through the bundled
// CLI, and stops it with `paseo daemon stop`. It answers the same IPC commands, so the renderer's
// desktop-managed daemon flow is unchanged.

/** The client token the app connects with; issued once per home and cached in the home dir. */
const TOKEN_NAME = "desktop";
const TOKEN_FILE = "desktop-token";
/** The daemon Desktop launched last for this home: `{ pid, startedAt }`. */
const LAUNCH_FILE = "desktop-launch.json";
/** The launched daemon's stderr: errors from before its own log opens (bad config, lock held). */
const LAUNCH_LOG = "desktop-launch.log";
const DAEMON_LOG = "daemon.log";
const PID_FILE = "daemon.pid";
/** The listen address Desktop picked because the default port was taken; see chooseRustDaemonListen. */
const LISTEN_FILE = "desktop-listen";
/** The daemon's built-in `[server] listen` (rust/crates/core/src/config.rs). */
const DEFAULT_LISTEN = "127.0.0.1:6866";
/** The renderer's origin (`paseo://app`, see main.ts). The daemon refuses unlisted origins. */
const APP_ORIGIN = "paseo://app";
const START_TIMEOUT_MS = 30_000;
/** How long a launched daemon that does not answer yet counts as starting rather than errored. */
const STARTING_GRACE_MS = 120_000;
/** Generous: under load a status call or `token issue` can take well over 15s. */
const CLI_TIMEOUT_MS = 60_000;
const STOP_TIMEOUT_SECS = 15;

interface LaunchRecord {
  pid: number;
  startedAt: string;
}

let ownedLaunch: (LaunchRecord & { home: string }) | null = null;
let cachedToken: { home: string; token: string } | null = null;
let lastListen: { home: string; listen: string } | null = null;
let bundledVersion: Promise<string | null> | null = null;

function logLifecycle(message: string, details?: Record<string, unknown>): void {
  log.info("[desktop rust daemon]", message, details ?? {});
}

// ---------------------------------------------------------------------------
// Paths and processes
// ---------------------------------------------------------------------------

/**
 * The bundled `paseo` binary: `Resources/bin/paseo` when packaged. In dev, `PASEO_RS_BIN` or the
 * copy `npm run build:desktop:rs` stages in `packages/desktop/build-rs/bin`. Never `paseo` from
 * PATH: that is usually the TypeScript CLI.
 */
export function resolveRustDaemonBinary(): string {
  const override = process.env.PASEO_RS_BIN?.trim();
  if (override) return override;
  const exe = process.platform === "win32" ? "paseo.exe" : "paseo";
  if (app.isPackaged) return path.join(process.resourcesPath, "bin", exe);
  const staged = path.join(app.getAppPath(), "build-rs", "bin", exe);
  if (existsSync(staged)) return staged;
  throw new Error(
    `No Rust daemon binary at ${staged}. Run \`npm run build:desktop:rs\` or set PASEO_RS_BIN.`,
  );
}

function daemonEnv(home: string): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = { ...process.env, PASEO_RS_HOME: home };
  stripAppImageRuntimeEnv(env);
  // The CLI must reach this home's daemon, not one named by the user's shell.
  delete env.PASEO_URL;
  delete env.PASEO_TOKEN;
  // The daemon and CLI read PASEO_LISTEN over `[server] listen`. A shell that sets it for the
  // TypeScript daemon (or `npm run dev:desktop`) would put this one on that daemon's port.
  delete env.PASEO_LISTEN;
  // The fallback port Desktop launched this home's daemon on; the CLI must dial it too.
  const fallback = readFallbackListen(home);
  if (fallback) env.PASEO_LISTEN = fallback;
  delete env.PASEO_DESKTOP_DAEMON;
  delete env.ELECTRON_RUN_AS_NODE;
  // With JOURNAL_STREAM the daemon also logs to stderr, which goes to the launch log.
  delete env.JOURNAL_STREAM;
  return env;
}

interface CliResult {
  code: number | null;
  stdout: string;
  stderr: string;
}

interface CliOptions {
  timeoutMs?: number;
  /** Sent as PASEO_TOKEN: other local users can read a process's argv, not its environment. */
  token?: string;
  /** Sent as PASEO_INVITE, for the same reason. */
  invite?: string;
}

function runCli(home: string, args: string[], options: CliOptions = {}): Promise<CliResult> {
  const binary = resolveRustDaemonBinary();
  const env = daemonEnv(home);
  if (options.token) env.PASEO_TOKEN = options.token;
  if (options.invite) env.PASEO_INVITE = options.invite;
  return new Promise((resolve, reject) => {
    execFile(
      binary,
      args,
      { env, timeout: options.timeoutMs ?? CLI_TIMEOUT_MS, maxBuffer: 8 * 1024 * 1024 },
      (error, stdout, stderr) => {
        if (error && typeof error.code !== "number") {
          reject(error);
          return;
        }
        resolve({ code: error ? (error.code as number) : 0, stdout, stderr });
      },
    );
  });
}

/**
 * `Paseo RS <args>` from a shell: the bundled Rust CLI runs them, with the terminal's stdio. The
 * TypeScript passthrough's CLI is not shipped in this build (no node_modules), so without this
 * every argument the app does not ignore ended in a "passthrough CLI entrypoint is missing" crash.
 */
export function runRustCliPassthrough(args: string[]): Promise<number> {
  return runRustPassthroughCli(resolveRustDaemonBinary(), args);
}

export class RustCliError extends Error {
  constructor(args: string[], result: CliResult) {
    const detail = result.stderr.trim().replace(/^error:\s*/, "") || `exit code ${result.code}`;
    super(`paseo ${args.join(" ")}: ${detail}`);
    this.name = "RustCliError";
  }
}

async function runCliJson(home: string, args: string[], options?: CliOptions): Promise<unknown> {
  const full = ["--json", ...args];
  const result = await runCli(home, full, options);
  if (result.code !== 0) throw new RustCliError(full, result);
  return JSON.parse(result.stdout) as unknown;
}

async function resolveBundledVersion(): Promise<string | null> {
  bundledVersion ??= runCli(os.homedir(), ["--version"])
    .then((r) => parseVersion(r.stdout))
    .catch(() => null);
  return bundledVersion;
}

export function parseVersion(text: string): string | null {
  const match = /(\d+\.\d+\.\d+[^\s]*)/.exec(text);
  return match ? match[1] : null;
}

function isProcessRunning(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return typeof error === "object" && error !== null && "code" in error && error.code === "EPERM";
  }
}

/**
 * The pid in `daemon.pid` when that process is alive, with the file's mtime (the daemon writes the
 * file when it starts). The daemon's lock is authoritative; a reused pid is caught by the CLI
 * status call that follows.
 */
function readRunningPid(home: string): { pid: number; since: string } | null {
  const file = path.join(home, PID_FILE);
  try {
    const pid = Number.parseInt(readFileSync(file, "utf8").trim(), 10);
    if (!Number.isInteger(pid) || pid <= 0 || !isProcessRunning(pid)) return null;
    return { pid, since: statSync(file).mtime.toISOString() };
  } catch (error) {
    // Windows file locks are mandatory: the running daemon's lock makes daemon.pid unreadable
    // (EBUSY). Locked means a daemon runs; the one Desktop launched is the pid we can name.
    if (errorCode(error) !== "EBUSY") return null;
    const launch = readLaunchRecord(home);
    if (!launch || !isProcessRunning(launch.pid)) return null;
    return { pid: launch.pid, since: launch.startedAt };
  }
}

function errorCode(error: unknown): unknown {
  return typeof error === "object" && error !== null && "code" in error ? error.code : undefined;
}

function readLaunchRecord(home: string): LaunchRecord | null {
  try {
    const raw = JSON.parse(readFileSync(path.join(home, LAUNCH_FILE), "utf8")) as unknown;
    if (
      typeof raw === "object" &&
      raw !== null &&
      "pid" in raw &&
      typeof raw.pid === "number" &&
      "startedAt" in raw &&
      typeof raw.startedAt === "string"
    ) {
      return { pid: raw.pid, startedAt: raw.startedAt };
    }
  } catch {
    // No launch yet.
  }
  return null;
}

async function ensurePrivateHome(home: string): Promise<void> {
  await mkdir(home, { recursive: true, mode: 0o700 });
}

// ---------------------------------------------------------------------------
// Token
// ---------------------------------------------------------------------------

async function readCachedToken(home: string): Promise<string | null> {
  if (cachedToken?.home === home) return cachedToken.token;
  try {
    const token = (await readFile(path.join(home, TOKEN_FILE), "utf8")).trim();
    if (token) {
      cachedToken = { home, token };
      return token;
    }
  } catch {
    // Not issued yet.
  }
  return null;
}

/** Issues the `desktop` client token through the bundled CLI and caches it (mode 0600). */
async function issueToken(home: string): Promise<string> {
  await ensurePrivateHome(home);
  const result = await runCliJson(home, ["token", "issue", "--name", TOKEN_NAME]);
  const token =
    typeof result === "object" && result !== null && "token" in result ? result.token : null;
  if (typeof token !== "string" || !token) throw new Error("paseo token issue returned no token");
  const file = path.join(home, TOKEN_FILE);
  await writeFile(file, `${token}\n`, { mode: 0o600 });
  await chmod(file, 0o600);
  cachedToken = { home, token };
  logLifecycle("issued desktop token", { home });
  return token;
}

async function ensureToken(home: string): Promise<string> {
  return (await readCachedToken(home)) ?? (await issueToken(home));
}

function isAuthFailure(error: unknown): boolean {
  const message = error instanceof Error ? error.message : String(error);
  return /unauthori[sz]ed|401|invalid token|revoked/i.test(message);
}

/** `paseo daemon status` with the desktop token; a token the daemon rejects is replaced once. */
async function cliStatus(home: string): Promise<Record<string, unknown>> {
  const call = async (token: string) =>
    (await runCliJson(home, ["daemon", "status"], { token })) as Record<string, unknown>;
  const token = await ensureToken(home);
  try {
    return await call(token);
  } catch (error) {
    if (!isAuthFailure(error)) throw error;
    logLifecycle("daemon rejected the cached desktop token; issuing a new one", { home });
    cachedToken = null;
    return call(await issueToken(home));
  }
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

/** The first `[server] listen` address; several are reported comma-separated. */
export function primaryListen(listen: unknown): string | null {
  if (typeof listen !== "string") return null;
  const first = listen.split(",")[0]?.trim();
  return first || null;
}

function stoppedStatus(home: string, error: string | null = null): DesktopDaemonStatus {
  return {
    serverId: "",
    status: error ? "errored" : "stopped",
    listen: null,
    hostname: null,
    pid: null,
    home,
    version: null,
    desktopManaged: false,
    ownedByDesktop: false,
    startedAt: null,
    error,
  };
}

export function statusFromRustDaemonStatus(input: {
  payload: Record<string, unknown>;
  home: string;
  pid: number;
  since: string;
  launch: LaunchRecord | null;
  owned: LaunchRecord | null;
}): DesktopDaemonStatus {
  const { payload, home, pid, launch, owned } = input;
  const launchedByDesktop = launch?.pid === pid;
  return {
    serverId: typeof payload.host_id === "string" ? payload.host_id : "",
    status: "running",
    listen: primaryListen(payload.listen),
    hostname: typeof payload.host_name === "string" ? payload.host_name : null,
    pid: typeof payload.pid === "number" ? payload.pid : pid,
    home,
    version: typeof payload.version === "string" ? payload.version : null,
    versionLabel:
      typeof payload.version === "string"
        ? buildVersionLabel(
            payload.version,
            typeof payload.revision === "string" ? payload.revision : null,
          )
        : null,
    desktopManaged: launchedByDesktop,
    ownedByDesktop: owned?.pid === pid,
    startedAt: launchedByDesktop && launch ? launch.startedAt : input.since,
    error: null,
  };
}

export async function resolveRustDaemonStatus(): Promise<DesktopDaemonStatus> {
  const home = resolveRustDaemonHome();
  // The app polls this while no daemon runs; answer that without spawning the CLI.
  const running = readRunningPid(home);
  if (!running) return stoppedStatus(home);
  const launch = readLaunchRecord(home);
  const owned = ownedLaunch?.home === home ? ownedLaunch : null;
  try {
    const payload = await cliStatus(home);
    const status = statusFromRustDaemonStatus({
      payload,
      home,
      pid: running.pid,
      since: running.since,
      launch,
      owned,
    });
    if (status.listen) lastListen = { home, listen: status.listen };
    return status;
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    // The pid in daemon.pid belongs to another process now; the daemon's lock is free.
    if (/no daemon is running/i.test(message)) return stoppedStatus(home);
    const record = owned ?? (launch?.pid === running.pid ? launch : null);
    const age = record ? Date.now() - Date.parse(record.startedAt) : Number.POSITIVE_INFINITY;
    if (record?.pid === running.pid && age < STARTING_GRACE_MS) {
      return {
        ...stoppedStatus(home),
        status: "starting",
        pid: running.pid,
        desktopManaged: true,
        ownedByDesktop: owned?.pid === running.pid,
        startedAt: record.startedAt,
      };
    }
    logLifecycle("status failed", { error: message });
    return { ...stoppedStatus(home, message), pid: running.pid, startedAt: running.since };
  }
}

export function isRustDaemonRunningSync(): boolean {
  if (!ownedLaunch) return false;
  return readRunningPid(ownedLaunch.home)?.pid === ownedLaunch.pid;
}

// ---------------------------------------------------------------------------
// Start / stop
// ---------------------------------------------------------------------------

function allowedOrigins(): string[] {
  const origins = [APP_ORIGIN];
  // An unpackaged app loads the renderer from the Expo dev server (see main.ts).
  if (!app.isPackaged) {
    try {
      origins.push(new URL(process.env.EXPO_DEV_URL ?? "http://localhost:8081").origin);
    } catch {
      // Not a URL; main.ts would fail to load it too.
    }
  }
  return origins;
}

function sameVersion(a: string | null, b: string | null): boolean {
  const norm = (v: string | null) => v?.trim().replace(/^v/i, "") ?? null;
  return !a || !b || norm(a) === norm(b);
}

function readFallbackListen(home: string): string | null {
  try {
    return readFileSync(path.join(home, LISTEN_FILE), "utf8").trim() || null;
  } catch {
    return null;
  }
}

/** Whether config.toml sets `[server] listen` (or `server.listen` at the top level). */
function configSetsListen(home: string): boolean {
  let text: string;
  try {
    text = readFileSync(path.join(home, "config.toml"), "utf8");
  } catch {
    return false;
  }
  let table = "";
  for (const line of text.split(/\r?\n/)) {
    const header = /^\s*\[\s*([^\]]+?)\s*\]/.exec(line);
    if (header) {
      table = header[1];
      continue;
    }
    if (table === "server" && /^\s*listen\s*=/.test(line)) return true;
    if (table === "" && /^\s*server\.listen\s*=/.test(line)) return true;
  }
  return false;
}

function canListen(port: number, host: string): Promise<boolean> {
  return new Promise((resolve) => {
    const server = net.createServer();
    server.once("error", () => resolve(false));
    server.listen(port, host, () => server.close(() => resolve(true)));
  });
}

function freeLoopbackPort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

/**
 * Before a launch: when config.toml leaves `[server] listen` at its default and another process
 * holds that port, pick a free loopback port and record it in the home. `daemonEnv` hands it to
 * the daemon and every CLI call as PASEO_LISTEN, so `daemon status` (and the app, which connects
 * to its `listen`) uses the port the daemon is actually on. Returns the fallback, or null.
 */
export async function chooseRustDaemonListen(
  home: string,
  defaultListen: string = DEFAULT_LISTEN,
): Promise<string | null> {
  const file = path.join(home, LISTEN_FILE);
  const defaults = splitHostPort(defaultListen);
  if (configSetsListen(home) || !defaults) {
    await rm(file, { force: true });
    return null;
  }
  const host = defaults.host.replace(/^\[|\]$/g, "");
  if (await canListen(Number(defaults.port), host)) {
    await rm(file, { force: true });
    return null;
  }
  const listen = `127.0.0.1:${await freeLoopbackPort()}`;
  await writeFile(file, `${listen}\n`, { mode: 0o600 });
  logLifecycle("default port is taken; using a fallback", { defaultListen, listen });
  return listen;
}

async function launchDaemon(home: string): Promise<LaunchRecord> {
  const binary = resolveRustDaemonBinary();
  await ensurePrivateHome(home);
  await chooseRustDaemonListen(home);
  const launchLog = openSync(path.join(home, LAUNCH_LOG), "w", 0o600);
  const args = ["daemon", "run", "--allow-origin", allowedOrigins().join(",")];
  let child;
  try {
    child = spawn(binary, args, {
      env: daemonEnv(home),
      cwd: home,
      detached: true,
      stdio: ["ignore", launchLog, launchLog],
    });
  } finally {
    closeSync(launchLog);
  }
  const pid = child.pid;
  if (!pid) {
    const error = await new Promise<Error>((resolve) => child.once("error", resolve));
    throw new Error(`Failed to launch ${binary}: ${error.message}`);
  }
  child.unref();
  const record: LaunchRecord = { pid, startedAt: new Date().toISOString() };
  ownedLaunch = { ...record, home };
  await writeFile(path.join(home, LAUNCH_FILE), JSON.stringify(record), { mode: 0o600 });
  logLifecycle("launched daemon", { pid, home, binary, args });
  return record;
}

async function waitUntilReady(home: string, record: LaunchRecord): Promise<DesktopDaemonStatus> {
  const deadline = Date.now() + START_TIMEOUT_MS;
  for (;;) {
    if (!isProcessRunning(record.pid)) {
      const output = tailFile(path.join(home, LAUNCH_LOG), 20);
      throw new Error(`The Rust daemon exited during startup.${output ? `\n${output}` : ""}`);
    }
    const status = await resolveRustDaemonStatus();
    if (status.status === "running") return status;
    if (Date.now() >= deadline) {
      const output = tailFile(path.join(home, LAUNCH_LOG), 20);
      throw new Error(
        `The Rust daemon did not answer within ${START_TIMEOUT_MS / 1000}s.${output ? `\n${output}` : ""}`,
      );
    }
    await new Promise<void>((resolve) => setTimeout(resolve, 250));
  }
}

async function startRustDaemon(): Promise<DesktopDaemonStatus> {
  if (!(await getDesktopSettingsStore().get()).daemon.manageBuiltInDaemon) {
    throw new Error("Built-in daemon management is disabled.");
  }
  const home = resolveRustDaemonHome();
  const current = await resolveRustDaemonStatus();
  if (current.status === "running" || current.status === "starting") {
    const bundled = await resolveBundledVersion();
    // Both sides are build labels (`--version` and daemon.status): a rebuilt binary with the same
    // semver is a different build and restarts too.
    if (!current.desktopManaged || sameVersion(bundled, current.versionLabel ?? current.version)) {
      return current;
    }
    logLifecycle("daemon version differs from the bundled one, restarting", {
      daemonVersion: current.versionLabel ?? current.version,
      bundledVersion: bundled,
    });
    await stopRustDaemon("version_mismatch");
  } else if (current.status === "errored" && current.pid) {
    // The daemon's process is alive but does not answer. A second one would only fail on the
    // home's lock (and overwrite the launch record), so report this one instead.
    return current;
  }
  // Issued before the launch: `token issue` writes to the database when no daemon runs.
  await ensureToken(home);
  const record = await launchDaemon(home);
  return waitUntilReady(home, record);
}

function isReplacement(reason: DesktopDaemonStopReason): boolean {
  return reason === "app_update" || reason === "version_mismatch";
}

/**
 * `paseo daemon stop` arguments. Quitting (only asked for with "Keep daemon running after quit"
 * off) also ends the terminals the pty-holder keeps; every other stop leaves them running for the
 * next daemon.
 */
export function rustDaemonStopArgs(reason: DesktopDaemonStopReason): string[] {
  const args = ["daemon", "stop", "--timeout", String(STOP_TIMEOUT_SECS)];
  if (reason === "quit") args.push("--kill-terminals");
  return args;
}

export async function stopRustDaemon(
  reason: DesktopDaemonStopReason = "manual_ipc",
  confirmed?: { pid: number; startedAt: string },
): Promise<DesktopDaemonStatus> {
  const home = resolveRustDaemonHome();
  const current = await resolveRustDaemonStatus();
  const pid = current.pid;
  const launchedThisSession = Boolean(pid && ownedLaunch?.home === home && ownedLaunch.pid === pid);
  const replaces =
    isReplacement(reason) &&
    current.desktopManaged &&
    (await getDesktopSettingsStore().get()).daemon.manageBuiltInDaemon;
  const explicit =
    reason === "manual_ipc" &&
    confirmed !== undefined &&
    pid === confirmed.pid &&
    current.startedAt === confirmed.startedAt;
  if (confirmed && !explicit) {
    throw new Error(
      "Daemon changed since confirmation; inspect its current home and PID before stopping it.",
    );
  }
  const forced = reason === "restart";
  if (!pid || (!launchedThisSession && !replaces && !explicit && !forced)) return current;
  logLifecycle("stopping daemon", { reason, pid, launchedThisSession });
  if (process.platform === "win32") {
    await killProcessTreeOnWindows(pid);
  } else {
    await runCliJson(home, rustDaemonStopArgs(reason), {
      timeoutMs: (STOP_TIMEOUT_SECS + 5) * 1000,
    });
  }
  if (launchedThisSession) ownedLaunch = null;
  return resolveRustDaemonStatus();
}

/**
 * `paseo daemon stop` has no Windows implementation (no signals, no shutdown RPC; see
 * rust/crates/daemon/src/pidfile.rs), so end the daemon and its agents and terminals with
 * `taskkill /T /F` and wait for it to exit.
 */
export function windowsStopCommand(pid: number): { file: string; args: string[] } {
  return { file: "taskkill", args: ["/PID", String(pid), "/T", "/F"] };
}

async function killProcessTreeOnWindows(pid: number): Promise<void> {
  const { file, args } = windowsStopCommand(pid);
  await new Promise<void>((resolve) => {
    execFile(file, args, { timeout: CLI_TIMEOUT_MS, windowsHide: true }, (error) => {
      if (error) logLifecycle("taskkill failed", { pid, error: error.message });
      resolve();
    });
  });
  const deadline = Date.now() + STOP_TIMEOUT_SECS * 1000;
  while (isProcessRunning(pid)) {
    if (Date.now() >= deadline) {
      throw new Error(`The Rust daemon (pid ${pid}) did not stop within ${STOP_TIMEOUT_SECS}s.`);
    }
    await new Promise<void>((resolve) => setTimeout(resolve, 100));
  }
}

const MANAGEMENT_DISABLED =
  "Built-in daemon management is disabled. Turn it on in Settings to restart the daemon from the app.";

async function restartRustDaemon(): Promise<DesktopDaemonStatus> {
  if (!(await getDesktopSettingsStore().get()).daemon.manageBuiltInDaemon) {
    // Leave the daemon alone: stopping it and then refusing to start would take it down.
    return { ...(await resolveRustDaemonStatus()), error: MANAGEMENT_DISABLED };
  }
  await stopRustDaemon("restart");
  return startRustDaemon();
}

// ---------------------------------------------------------------------------
// Credential
// ---------------------------------------------------------------------------

// The wildcard addresses count too: the app turns a `0.0.0.0` or `[::]` listen into `localhost`
// (`normalizeLoopbackToLocalhost`), so that is the target it asks with.
const LOOPBACK_HOSTS = new Set(["localhost", "127.0.0.1", "::1", "[::1]", "0.0.0.0", "::", "[::]"]);

function splitHostPort(address: string): { host: string; port: string } | null {
  const trimmed = address
    .trim()
    .replace(/^[a-z]+:\/\//i, "")
    .replace(/\/.*$/, "");
  const match = /^(\[[^\]]+\]|[^:]+):(\d+)$/.exec(trimmed);
  if (!match) return null;
  return { host: match[1].toLowerCase(), port: match[2] };
}

function isLoopbackHost(host: string): boolean {
  return LOOPBACK_HOSTS.has(host) || /^127\.\d+\.\d+\.\d+$/.test(host);
}

/**
 * Whether the app's target (`localhost:6866`; the app rewrites loopback IPs to `localhost`) is the
 * daemon's listen address (`127.0.0.1:6866`). Loopback names on the same port are one server.
 */
export function isSameDaemonEndpoint(target: string, listen: string): boolean {
  const a = splitHostPort(target);
  const b = splitHostPort(listen);
  if (!a || !b || a.port !== b.port) return false;
  return a.host === b.host || (isLoopbackHost(a.host) && isLoopbackHost(b.host));
}

/** The desktop token, when `listen` is this home's running daemon. */
async function readRustLocalCredential(listen: unknown): Promise<string | null> {
  if (typeof listen !== "string") return null;
  const home = resolveRustDaemonHome();
  if (!readRunningPid(home)) return null;
  let known = lastListen?.home === home ? lastListen.listen : null;
  if (!known || !isSameDaemonEndpoint(listen, known)) {
    known = (await resolveRustDaemonStatus()).listen;
  }
  if (!known || !isSameDaemonEndpoint(listen, known)) return null;
  return ensureToken(home);
}

// ---------------------------------------------------------------------------
// IPC
// ---------------------------------------------------------------------------

async function cliDaemonStatusText(): Promise<string> {
  const home = resolveRustDaemonHome();
  const args = ["daemon", "status"];
  const result = await runCli(home, args, { token: await ensureToken(home) });
  if (result.code !== 0) throw new RustCliError(args, result);
  return result.stdout;
}

function daemonLogs(): { logPath: string; contents: string } {
  const home = resolveRustDaemonHome();
  const logPath = path.join(home, DAEMON_LOG);
  const contents = tailFile(logPath, 100);
  if (contents) return { logPath, contents };
  const launchLogPath = path.join(home, LAUNCH_LOG);
  return { logPath: launchLogPath, contents: tailFile(launchLogPath, 100) };
}

function parseStopReason(args: Record<string, unknown> | undefined): DesktopDaemonStopReason {
  const reason = args?.reason;
  const known: DesktopDaemonStopReason[] = [
    "manual_ipc",
    "settings",
    "host_remove",
    "quit",
    "app_update",
    "version_mismatch",
    "restart",
  ];
  return known.find((r) => r === reason) ?? "manual_ipc";
}

const NO_UPDATES = "Paseo RS does not update itself; install a newer build.";

/**
 * The commands that differ from the TypeScript daemon's. They replace those entries in
 * `createDaemonCommandHandlers()`; the rest (settings, attachments, diagnostics) are shared.
 */
export function createRustDaemonCommandHandlers(): Record<string, DesktopCommandHandler> {
  return {
    desktop_daemon_status: () => resolveRustDaemonStatus(),
    desktop_local_credential: (args) => readRustLocalCredential(args?.listen),
    start_desktop_daemon: () => startRustDaemon(),
    stop_desktop_daemon: (args) =>
      stopRustDaemon(
        parseStopReason(args),
        typeof args?.pid === "number" && typeof args.startedAt === "string"
          ? { pid: args.pid, startedAt: args.startedAt }
          : undefined,
      ),
    restart_desktop_daemon: () => restartRustDaemon(),
    desktop_daemon_logs: () => daemonLogs(),
    cli_daemon_status: () => cliDaemonStatusText(),
    get_local_daemon_version: async () => {
      const status = await resolveRustDaemonStatus();
      if (status.status !== "running") return { version: null, error: "Daemon is not running." };
      return {
        version: status.version,
        error: status.version ? null : "Running daemon did not report a version.",
      };
    },
    // The release feed is the TypeScript app's; following it would replace Paseo RS.
    check_app_update: () => ({
      hasUpdate: false,
      readyToInstall: false,
      downloading: false,
      currentVersion: app.getVersion(),
      latestVersion: app.getVersion(),
      body: null,
      date: null,
      errorMessage: null,
    }),
    install_app_update: () => ({
      installed: false,
      version: null,
      message: NO_UPDATES,
      errorMessage: NO_UPDATES,
    }),
    // The bundled `paseo` is the Rust CLI; installing it would shadow the TypeScript `paseo`.
    get_cli_install_status: () => ({ installed: false }),
    install_cli: () => {
      throw new Error("Paseo RS does not install a CLI. Use the bundled binary directly.");
    },
    uninstall_cli: () => ({ installed: false }),
  };
}

/** Who a LAN-paired iPhone acts as: the owner, or a new account from a preset. */
export type LanGrant = { preset: "owner" } | { preset: "operator" | "viewer"; label: string };

/** The operator and viewer presets, expanded as `paseo_core::permissions::preset` does. */
const LAN_PRESET_PERMISSIONS = {
  operator: [
    "daemon.read",
    "workspace.read",
    "workspace.write",
    "workspace.manage",
    "automation.manage",
    "hub.execute",
  ],
  viewer: ["daemon.read", "workspace.read"],
} as const;

export const lanDaemon = {
  async port() {
    const listen = primaryListen((await cliStatus(resolveRustDaemonHome())).listen);
    const match = /^(?:127\.0\.0\.1|localhost):(\d+)$/.exec(listen ?? "");
    if (!match) throw new Error("LAN pairing requires a loopback daemon");
    return Number(match[1]);
  },
  /** A single-use invitation for `grant` that expires with the pairing window. */
  async invite(grant: LanGrant, expiresInMs: number) {
    const params =
      grant.preset === "owner"
        ? { targetKind: "existing_account", targetAccountId: "owner" }
        : {
            targetKind: "new_account",
            targetLabel: grant.label,
            targetPermissions: LAN_PRESET_PERMISSIONS[grant.preset],
          };
    const result = await runCliJson(resolveRustDaemonHome(), [
      "call",
      "access.invitation.create",
      JSON.stringify({ ...params, expiresInMs }),
    ]);
    if (
      !result ||
      typeof result !== "object" ||
      !("token" in result) ||
      typeof result.token !== "string" ||
      !result.token.startsWith("paseo_inv_")
    )
      throw new Error("Could not create invitation");
    return result.token;
  },
  /** Redeem `invite` for a fresh device token named `name`; the token goes to the phone. */
  async redeem(invite: string, name: string) {
    const result = await runCliJson(resolveRustDaemonHome(), ["token", "redeem", "--name", name], {
      invite,
    });
    if (
      !result ||
      typeof result !== "object" ||
      !("token" in result) ||
      typeof result.token !== "string" ||
      !/^psk_[a-f0-9]{48}$/.test(result.token)
    )
      throw new Error("Could not redeem invitation");
    return result.token;
  },
  async revoke(name: string) {
    await runCliJson(resolveRustDaemonHome(), ["token", "revoke", name]);
  },
};
