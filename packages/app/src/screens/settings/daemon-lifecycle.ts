interface UnconfirmedTerminalProcess {
  pid: number;
  role: string;
  reason: string;
  detail: string;
}
interface WorkerStatus {
  instance?: string;
  build?: { sha256: string };
  pid: number;
  serverId: string;
  version: string | null;
  // Absent on daemons without terminalsSurviveRestart, which have no terminal cleanup to report.
  terminalCleanupUnconfirmed?: UnconfirmedTerminalProcess[];
}
interface StatusReader {
  getStatus: () => Promise<WorkerStatus>;
}

export interface SettingsDaemonRestartDeps extends StatusReader {
  restartServer: (reason: string, options: { killTerminals: boolean }) => Promise<unknown>;
}

/**
 * Acknowledgment starts the wait; only a different ready worker completes it. Terminals survive
 * the restart unless `killTerminals` is set (daemons advertising terminalsSurviveRestart); then
 * the replacement must also report every terminal process gone.
 */
export async function restartDaemonFromSettings(
  hostServerId: string,
  reason: string,
  deps: SettingsDaemonRestartDeps,
  options: { killTerminals: boolean } = { killTerminals: false },
): Promise<void> {
  const previous = await readSelectedWorker(hostServerId, deps);
  let acknowledged = false;
  try {
    await deps.restartServer(reason, options);
    acknowledged = true;
  } catch (error) {
    if (!isReconnectFailure(error)) throw error;
  }
  let replacement: WorkerStatus;
  try {
    replacement = await observeReplacement(previous, deps);
  } catch (error) {
    throw new Error(`Restart acknowledged: ${acknowledged}. ${String(error)}`, { cause: error });
  }
  const unconfirmed = replacement.terminalCleanupUnconfirmed ?? [];
  if (options.killTerminals && unconfirmed.length > 0) {
    throw new Error(
      [
        "The daemon restarted, but closing its terminals was not confirmed; these processes may still be running:",
        ...unconfirmed.map(
          (entry) => `pid ${entry.pid} (${entry.role}): ${entry.reason} (${entry.detail})`,
        ),
        "Stopping the daemon retries the cleanup.",
      ].join("\n"),
    );
  }
}

export async function updateDaemonFromSettings(
  hostServerId: string,
  deps: StatusReader & {
    releaseTarget?: string;
    updateDaemon: () => Promise<{
      success: boolean;
      error: string | null;
      newVersion: string | null;
    }>;
  },
): Promise<{ workerVersion: string }> {
  const previous = await readSelectedWorker(hostServerId, deps);
  const target = deps.releaseTarget;
  if (target && previous.version === target) throw new Error("Daemon already runs this release");
  // A signed release can finish installing after the socket drops. Never replay
  // apply. Only this path knows the requested version independently of the reply.
  const installed = await deps.updateDaemon().catch((error: unknown) => {
    if (!target || !isReconnectFailure(error)) throw error;
    return undefined;
  });
  if (installed && !installed.success)
    throw new Error(installed.error ?? "Package installation failed");
  const expected = target ?? installed?.newVersion;
  try {
    const worker = await observeReplacement(previous, deps, target);
    if (!worker.version || worker.version !== expected) {
      throw new Error(
        `Expected installed version ${expected ?? "unknown"}; observed worker ${worker.version}.`,
      );
    }
    return { workerVersion: worker.version };
  } catch (error) {
    const result = installed ? "Package installed" : "Installation not acknowledged";
    throw new Error(`${result}; replacement worker version was not confirmed. ${String(error)}`, {
      cause: error,
    });
  }
}

async function readSelectedWorker(serverId: string, deps: StatusReader): Promise<WorkerStatus> {
  const worker = await deps.getStatus();
  if (worker.serverId !== serverId) throw new Error("Daemon identity changed");
  return worker;
}

async function observeReplacement(
  previous: WorkerStatus,
  deps: StatusReader,
  releaseTarget?: string,
): Promise<WorkerStatus> {
  const deadline = Date.now() + 600_000;
  while (Date.now() < deadline) {
    try {
      const current = await readSelectedWorker(previous.serverId, deps);
      if (
        current.pid !== previous.pid ||
        (previous.instance && current.instance && current.instance !== previous.instance) ||
        replacedLegacyBuild(previous, current, releaseTarget)
      )
        return current;
    } catch (error) {
      if (!isReconnectFailure(error)) throw error;
    }
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
  throw new Error("Replacement worker could not be confirmed. Check daemon status and logs.");
}

// Older RS builds lack instance IDs and exec preserves the PID. Require a
// changed running binary as well as the exact requested release on that host.
function replacedLegacyBuild(previous: WorkerStatus, current: WorkerStatus, target?: string) {
  return (
    target &&
    current.version === target &&
    (!previous.instance || !current.instance) &&
    previous.build?.sha256 &&
    current.build?.sha256 &&
    previous.build.sha256 !== current.build.sha256
  );
}

export interface AgentHolderStatus {
  host_id: string;
  pid: number;
  busy_agents: { id: string; title: string; status: string }[];
}

export async function restartAgentHolderFromSettings(
  previous: AgentHolderStatus,
  deps: {
    restart: (expectedPid: number, waitSeconds: number, force: boolean) => Promise<unknown>;
    getStatus: () => Promise<AgentHolderStatus>;
  },
  force = false,
): Promise<void> {
  try {
    await deps.restart(previous.pid, force ? 0 : 120, force);
  } catch (error) {
    if (!isReconnectFailure(error)) throw error;
  }
  const deadline = Date.now() + 600_000;
  while (Date.now() < deadline) {
    try {
      const current = await deps.getStatus();
      if (current.host_id !== previous.host_id) throw new Error("Host identity changed");
      if (current.pid !== previous.pid) return;
    } catch (error) {
      if (
        !isReconnectFailure(error) &&
        !(error instanceof Error && Reflect.get(error, "code") === "unavailable")
      ) {
        throw error;
      }
    }
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  throw new Error("Replacement agent holder could not be confirmed. Check the host logs.");
}

function isReconnectFailure(error: unknown): boolean {
  return Boolean(
    error &&
    typeof error === "object" &&
    "code" in error &&
    ["DAEMON_CONNECTION_LOST", "DAEMON_REQUEST_TIMEOUT"].includes(String(error.code)),
  );
}
