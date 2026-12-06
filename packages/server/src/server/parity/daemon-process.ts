import { spawn, type ChildProcess } from "node:child_process";
import { mkdir, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

// Every RS daemon a parity run starts is recorded here, so a run that is killed before its
// teardown (vitest killed, the job cancelled) leaves nothing behind for the next run. The
// record names the daemon's process group and its home; the sweep only kills a process whose
// home still matches, so a reused pid is not touched.
const REGISTRY = path.join(tmpdir(), "paseo-parity-daemons");

interface StartedDaemon {
  pid: number;
  home: string;
}

/** Starts an RS daemon in its own process group, recorded for the sweep. */
export async function startDaemon(
  bin: string,
  args: string[],
  env: NodeJS.ProcessEnv,
  home: string,
  stdio: { out: NodeJS.WritableStream },
): Promise<ChildProcess> {
  const child = spawn(bin, args, { env, detached: true, stdio: ["ignore", "pipe", "pipe"] });
  child.stdout?.pipe(stdio.out);
  child.stderr?.pipe(stdio.out);
  await mkdir(REGISTRY, { recursive: true });
  const record: StartedDaemon = { pid: child.pid ?? 0, home };
  await writeFile(path.join(REGISTRY, `${record.pid}.json`), JSON.stringify(record));
  // The lock inside the home: a run owns its home until it stops the daemon.
  await writeFile(path.join(home, "parity.lock"), String(record.pid));
  return child;
}

/** Stops the daemon's whole process group and waits for it to exit (SIGKILL after a grace). */
export async function stopDaemon(child: ChildProcess, home: string): Promise<void> {
  const pid = child.pid;
  if (pid === undefined || child.exitCode !== null || child.signalCode !== null) {
    await forget(pid, home);
    return;
  }
  const exited = new Promise<void>((resolve) => child.once("exit", () => resolve()));
  signalGroup(pid, "SIGTERM");
  const grace = setTimeout(() => signalGroup(pid, "SIGKILL"), 5_000);
  await exited;
  clearTimeout(grace);
  await forget(pid, home);
}

/**
 * Kills daemons a previous run left behind: a recorded process still alive whose home is the
 * recorded one. Called before a new run starts, so its daemon never shares a port or home with
 * an old one.
 */
export async function sweepStaleDaemons(): Promise<number> {
  const entries = await readdir(REGISTRY).catch(() => [] as string[]);
  let killed = 0;
  for (const entry of entries) {
    const file = path.join(REGISTRY, entry);
    const record = JSON.parse(
      await readFile(file, "utf8").catch(() => "null"),
    ) as StartedDaemon | null;
    if (record && record.pid > 0 && (await isOurDaemon(record))) {
      signalGroup(record.pid, "SIGKILL");
      killed += 1;
    }
    await rm(file, { force: true });
  }
  return killed;
}

async function forget(pid: number | undefined, home: string): Promise<void> {
  if (pid !== undefined) await rm(path.join(REGISTRY, `${pid}.json`), { force: true });
  await rm(path.join(home, "parity.lock"), { force: true });
}

function signalGroup(pid: number, signal: NodeJS.Signals): void {
  try {
    process.kill(-pid, signal);
  } catch {
    // The group is already gone.
  }
}

/** True when `record.pid` is alive and its environment still names `record.home`. */
async function isOurDaemon(record: StartedDaemon): Promise<boolean> {
  try {
    process.kill(record.pid, 0);
  } catch {
    return false;
  }
  const environ = await readFile(`/proc/${record.pid}/environ`, "utf8").catch(() => "");
  return environ.split("\0").includes(`PASEO_RS_HOME=${record.home}`);
}
