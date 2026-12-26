import { execFile, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { readFile, readdir, realpath, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { killProcessTree } from "./spawn-node";

const execFileAsync = promisify(execFile);

// The supervisor gives its worker 10 s, then up to 8 s to its terminals.
const GRACEFUL_EXIT_MS = 25_000;
const FORCED_EXIT_MS = 5_000;
// A terminal worker without a daemon looks for its record every 10 s.
const LEFTOVER_EXIT_MS = 20_000;

/** Refuses a home outside the temp directory, so no test daemon ever runs on a real one. */
export async function assertTemporaryHome(paseoHome: string): Promise<void> {
  const home = await resolveExistingPath(path.resolve(paseoHome));
  const relative = path.relative(await realpath(tmpdir()), home);
  if (relative === "" || relative.split(path.sep)[0] === ".." || path.isAbsolute(relative)) {
    throw new Error(
      `Refusing to run a test daemon on ${paseoHome}: its home must be inside ${tmpdir()}`,
    );
  }
}

/**
 * Stops the daemon this harness launched and returns once it has exited, so the caller can
 * remove its home. Throws, leaving the home in place, when that cannot be confirmed.
 *
 * Only `child` is ever signaled, through the handle `spawn` returned. Node drops the handle's
 * process when it exits, so a reused pid is never hit. The supervisor closes its own worker and
 * terminals on SIGTERM. The Paseo CLI is not used because it refuses to run in agent shells.
 */
export async function stopLaunchedDaemon(
  child: ChildProcess | null,
  paseoHome: string,
): Promise<void> {
  if (!child) return;
  await assertTemporaryHome(paseoHome);
  await assertHomeBelongsTo(child, paseoHome);

  let descendants: number[] = [];
  if (!hasExited(child)) {
    if (process.platform === "win32") {
      // Windows has no SIGTERM to handle; taskkill walks the tree from the same handle.
      await killProcessTree(child);
    } else if (!(await signalAndWait(child, "SIGTERM", GRACEFUL_EXIT_MS))) {
      // The worker exits by itself once its supervisor is gone. Listed now, while the
      // supervisor still links them, only to wait for them.
      descendants = await listDescendants(child.pid!);
      if (!(await signalAndWait(child, "SIGKILL", FORCED_EXIT_MS))) {
        throw new Error(`Test daemon ${child.pid} in ${paseoHome} did not exit after SIGKILL`);
      }
    }
  }
  await waitForExit(descendants, paseoHome);
  await waitForExit(await releaseTerminalWorkers(paseoHome), paseoHome);
}

function hasExited(child: ChildProcess): boolean {
  return child.pid === undefined || child.exitCode !== null || child.signalCode !== null;
}

async function signalAndWait(
  child: ChildProcess,
  signal: NodeJS.Signals,
  timeoutMs: number,
): Promise<boolean> {
  const exited = once(child, "exit", { signal: AbortSignal.timeout(timeoutMs) });
  child.kill(signal);
  try {
    await exited;
  } catch (error) {
    if ((error as Error).name !== "AbortError") throw error;
  }
  return hasExited(child);
}

/** The home's lock names the supervisor that owns it: another live one is not ours to stop. */
async function assertHomeBelongsTo(child: ChildProcess, paseoHome: string): Promise<void> {
  const lockPath = path.join(paseoHome, "paseo.pid");
  const content = await readIfPresent(lockPath);
  // A daemon that has not started yet, or has exited cleanly, holds no lock.
  if (!content) return;
  let pid: unknown;
  try {
    pid = (JSON.parse(content) as { pid?: unknown }).pid;
  } catch (error) {
    throw new Error(`Cannot confirm which daemon owns ${paseoHome}: ${lockPath} is unreadable`, {
      cause: error,
    });
  }
  if (pid === child.pid) return;
  if (hasExited(child) && typeof pid === "number" && !isRunning(pid)) return;
  throw new Error(
    `Refusing to stop the daemon in ${paseoHome}: this harness launched pid ${child.pid}, but ${lockPath} names pid ${String(pid)}`,
  );
}

/**
 * Terminal workers are detached and outlive a daemon that was killed. One without a daemon
 * closes its terminals and exits when its record is gone, so removing the record from the temp
 * home ends it without signaling it. Returns the processes the records named.
 */
async function releaseTerminalWorkers(paseoHome: string): Promise<number[]> {
  const directory = path.join(paseoHome, "terminal-worker");
  const names = await readdir(directory).catch((error: NodeJS.ErrnoException) => {
    if (error.code === "ENOENT") return [];
    throw error;
  });
  const pids: number[] = [];
  for (const name of names.filter((entry) => /^\d+\.json$/.test(entry))) {
    const recordPath = path.join(directory, name);
    const content = await readIfPresent(recordPath);
    if (!content) continue;
    const record = JSON.parse(content) as { pid: number; terminals: { pid: number }[] };
    pids.push(record.pid, ...record.terminals.map((terminal) => terminal.pid));
    await rm(recordPath, { force: true });
  }
  return pids;
}

async function waitForExit(pids: number[], paseoHome: string): Promise<void> {
  const deadline = Date.now() + LEFTOVER_EXIT_MS;
  let running = pids.filter(isRunning);
  while (running.length > 0) {
    if (Date.now() >= deadline) {
      throw new Error(
        `Test daemon in ${paseoHome} exited but left processes running: ${running.join(", ")}`,
      );
    }
    await delay(100);
    running = running.filter(isRunning);
  }
}

/** Signal 0 checks for the process without sending it anything. */
function isRunning(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code !== "ESRCH";
  }
}

async function listDescendants(rootPid: number): Promise<number[]> {
  const { stdout } = await execFileAsync("ps", ["-A", "-o", "pid=,ppid="]);
  const rows = stdout
    .trim()
    .split("\n")
    .map((line) => line.trim().split(/\s+/).map(Number));
  const found = [rootPid];
  for (const parent of found) {
    found.push(...rows.filter(([, ppid]) => ppid === parent).map(([pid]) => pid));
  }
  return found.slice(1);
}

async function readIfPresent(filePath: string): Promise<string | null> {
  try {
    return await readFile(filePath, "utf8");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null;
    throw error;
  }
}

/** Resolves links in the part of the path that exists; the daemon may still have to create it. */
async function resolveExistingPath(target: string): Promise<string> {
  try {
    return await realpath(target);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    return path.join(await resolveExistingPath(path.dirname(target)), path.basename(target));
  }
}
