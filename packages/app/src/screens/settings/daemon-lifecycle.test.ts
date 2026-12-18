import { expect, test, vi } from "vitest";
import {
  restartAgentHolderFromSettings,
  restartDaemonFromSettings,
  updateDaemonFromSettings,
} from "./daemon-lifecycle";

test("settings restart completes when a replacement worker is observed without a sampled disconnect", async () => {
  let pid = 10;
  await restartDaemonFromSettings("daemon", "settings", {
    getStatus: async () => ({ pid, version: "1.0.0", serverId: "daemon" }),
    restartServer: async () => {
      pid = 11;
    },
  });
  expect(pid).toBe(11);
});

test("settings restart keeps terminals by default and closes them only when asked", async () => {
  let pid = 10;
  const requests: Array<{ killTerminals: boolean }> = [];
  const deps = {
    getStatus: async () => ({ pid, version: "1.0.0", serverId: "daemon" }),
    restartServer: async (_reason: string, options: { killTerminals: boolean }) => {
      requests.push(options);
      pid += 1;
    },
  };
  await restartDaemonFromSettings("daemon", "settings", deps);
  await restartDaemonFromSettings("daemon", "settings", deps, { killTerminals: true });
  expect(requests).toEqual([{ killTerminals: false }, { killTerminals: true }]);
});

test("a close-terminals restart completes when the replacement reports every terminal closed", async () => {
  let pid = 10;
  await restartDaemonFromSettings(
    "daemon",
    "settings",
    {
      getStatus: async () => ({
        pid,
        version: "1.0.0",
        serverId: "daemon",
        terminalCleanupUnconfirmed: [],
      }),
      restartServer: async () => {
        pid = 11;
      },
    },
    { killTerminals: true },
  );
  expect(pid).toBe(11);
});

test("a close-terminals restart fails with the processes the replacement could not confirm closed", async () => {
  let pid = 10;
  const leftover = {
    pid: 4242,
    role: "terminal program",
    reason: "still alive",
    detail: "survived SIGKILL",
  };
  const deps = {
    getStatus: async () => ({
      pid,
      version: "1.0.0",
      serverId: "daemon",
      terminalCleanupUnconfirmed: pid === 10 ? [] : [leftover],
    }),
    restartServer: async () => {
      pid += 1;
    },
  };

  await expect(
    restartDaemonFromSettings("daemon", "settings", deps, { killTerminals: true }),
  ).rejects.toThrow("pid 4242 (terminal program): still alive (survived SIGKILL)");
  // Keeping terminals asks nothing of the cleanup, so a leftover does not fail it.
  await restartDaemonFromSettings("daemon", "settings", deps);
});

test("a status permission failure prevents the restart request", async () => {
  let restarted = false;
  await expect(
    restartDaemonFromSettings("daemon", "settings", {
      getStatus: async () => {
        throw new Error("Permission denied");
      },
      restartServer: async () => {
        restarted = true;
      },
    }),
  ).rejects.toThrow("Permission denied");
  expect(restarted).toBe(false);
});

test("a different responder fails confirmation immediately", async () => {
  let serverId = "daemon";
  await expect(
    restartDaemonFromSettings("daemon", "settings", {
      getStatus: async () => ({ pid: 10, version: "1.0.0", serverId }),
      restartServer: async () => {
        serverId = "other";
      },
    }),
  ).rejects.toThrow("identity changed");
});

test("a lost restart acknowledgment can still confirm the replacement", async () => {
  let pid = 10;
  await restartDaemonFromSettings("daemon", "settings", {
    getStatus: async () => ({ pid, version: "1.0.0", serverId: "daemon" }),
    restartServer: async () => {
      pid = 11;
      throw Object.assign(new Error("Connection lost"), { code: "DAEMON_CONNECTION_LOST" });
    },
  });
  expect(pid).toBe(11);
});

test("installation and worker version confirmation are separate outcomes", async () => {
  let pid = 10;
  await expect(
    updateDaemonFromSettings("daemon", {
      getStatus: async () => ({ pid, version: "1.0.0", serverId: "daemon" }),
      updateDaemon: async () => {
        pid = 11;
        return { success: true, error: null, newVersion: "2.0.0" };
      },
    }),
  ).rejects.toThrow("Package installed; replacement worker version was not confirmed");
});

test("an installed version is confirmed only in its replacement worker", async () => {
  let pid = 10,
    version = "1.0.0";
  await expect(
    updateDaemonFromSettings("daemon", {
      getStatus: async () => ({ pid, version, serverId: "daemon" }),
      updateDaemon: async () => {
        pid = 11;
        version = "2.0.0";
        return { success: true, error: null, newVersion: version };
      },
    }),
  ).resolves.toEqual({ workerVersion: "2.0.0" });
});

test("RPC errors mentioning transport are not retried", async () => {
  let requested = false;
  await expect(
    restartDaemonFromSettings("daemon", "settings", {
      getStatus: async () => {
        if (requested)
          throw Object.assign(new Error("Connection policy denied by plugin"), {
            code: "permission_denied",
          });
        return { pid: 10, version: "1.0.0", serverId: "daemon" };
      },
      restartServer: async () => {
        requested = true;
      },
    }),
  ).rejects.toThrow("Connection policy denied by plugin");
});

test("holder restart waits for a different holder on the selected host", async () => {
  const previous = { host_id: "selected", pid: 10, busy_agents: [] };
  const getStatus = vi
    .fn()
    .mockResolvedValueOnce(previous)
    .mockResolvedValueOnce({ ...previous, pid: 11 });
  const restart = vi.fn().mockRejectedValue(
    Object.assign(new Error("Connection closed"), {
      code: "DAEMON_CONNECTION_LOST",
    }),
  );
  vi.useFakeTimers();
  try {
    const result = restartAgentHolderFromSettings(previous, { restart, getStatus });
    await vi.advanceTimersByTimeAsync(0);
    expect(restart).toHaveBeenCalledWith(10, 120, false);
    expect(getStatus).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(500);
    await result;
    expect(getStatus).toHaveBeenCalledTimes(2);
  } finally {
    vi.useRealTimers();
  }
});

test("holder restart surfaces a refusal without waiting for a replacement", async () => {
  const previous = { host_id: "selected", pid: 10, busy_agents: [] };
  const refusal = Object.assign(new Error("agent busy: agt_1"), { code: "conflict" });
  const restart = vi.fn().mockRejectedValue(refusal);
  const getStatus = vi.fn();
  await expect(restartAgentHolderFromSettings(previous, { restart, getStatus })).rejects.toBe(
    refusal,
  );
  expect(getStatus).not.toHaveBeenCalled();
});

test("forced holder restart skips the wait and verifies a new holder", async () => {
  const previous = { host_id: "selected", pid: 10, busy_agents: [] };
  const restart = vi.fn().mockResolvedValue({});
  const getStatus = vi.fn().mockResolvedValue({ ...previous, pid: 11 });
  await restartAgentHolderFromSettings(previous, { restart, getStatus }, true);
  expect(restart).toHaveBeenCalledWith(10, 0, true);
  expect(getStatus).toHaveBeenCalledTimes(1);
});

test("a Rust exec must replace the instance even if its PID is unchanged", async () => {
  let instance = "old";
  await expect(
    updateDaemonFromSettings("peer", {
      getStatus: async () => ({ serverId: "peer", pid: 42, instance, version: instance }),
      updateDaemon: async () => {
        instance = "new";
        return { success: true, error: null, newVersion: "new" };
      },
    }),
  ).resolves.toEqual({ workerVersion: "new" });
});
test("a different destination cannot confirm an update", async () => {
  let serverId = "peer";
  await expect(
    updateDaemonFromSettings(serverId, {
      getStatus: async () => ({ serverId, pid: 1, version: "new" }),
      updateDaemon: async () => {
        serverId = "origin";
        return { success: true, error: null, newVersion: "new" };
      },
    }),
  ).rejects.toThrow("identity changed");
});

const originalWorker = {
  serverId: "peer",
  pid: 42,
  version: "0.0.9",
  instance: "original",
  build: { sha256: "old" },
};
const newWorker = {
  ...originalWorker,
  version: "0.1.0",
  instance: "replacement",
  build: { sha256: "new" },
};
const lostReply = Object.assign(new Error("Socket is not connected"), {
  code: "DAEMON_CONNECTION_LOST",
});

test.each([
  ["instance", newWorker],
  ["legacy digest", { ...newWorker, instance: undefined }],
] as const)(
  "a lost release acknowledgment waits for the replacement by %s without reapplying",
  async (_, replacement) => {
    const updateDaemon = vi.fn().mockRejectedValue(lostReply);
    const getStatus = vi
      .fn()
      .mockResolvedValueOnce(originalWorker)
      .mockRejectedValueOnce(lostReply)
      .mockResolvedValueOnce(originalWorker)
      .mockResolvedValueOnce(replacement);
    vi.useFakeTimers();
    try {
      const result = updateDaemonFromSettings("peer", {
        releaseTarget: "0.1.0",
        getStatus,
        updateDaemon,
      });
      await vi.advanceTimersByTimeAsync(500);
      await expect(result).resolves.toEqual({ workerVersion: "0.1.0" });
      expect(updateDaemon).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  },
);

test.each([
  [{ ...newWorker, serverId: "other" }, "identity changed"],
  [{ ...newWorker, version: "0.1.1" }, "observed worker 0.1.1"],
] as const)(
  "a lost release acknowledgment rejects a mismatched replacement %o",
  async (worker, reason) => {
    const getStatus = vi.fn().mockResolvedValueOnce(originalWorker).mockResolvedValueOnce(worker);
    await expect(
      updateDaemonFromSettings("peer", {
        releaseTarget: "0.1.0",
        getStatus,
        updateDaemon: vi.fn().mockRejectedValue(lostReply),
      }),
    ).rejects.toThrow(reason);
  },
);

test("the requested version alone cannot confirm a legacy release", async () => {
  const getStatus = vi
    .fn()
    .mockResolvedValueOnce(originalWorker)
    .mockResolvedValueOnce({ ...newWorker, instance: undefined, build: originalWorker.build })
    .mockRejectedValueOnce(new Error("Status permission denied"));
  vi.useFakeTimers();
  try {
    const result = expect(
      updateDaemonFromSettings("peer", {
        releaseTarget: "0.1.0",
        getStatus,
        updateDaemon: vi.fn().mockRejectedValue(lostReply),
      }),
    ).rejects.toThrow("Status permission denied");
    await vi.advanceTimersByTimeAsync(250);
    await result;
  } finally {
    vi.useRealTimers();
  }
});

test("a rejected release request is final even when the error mentions a socket", async () => {
  const refusal = Object.assign(new Error("Socket is not connected"), {
    code: "permission_denied",
  });
  const getStatus = vi.fn().mockResolvedValue(originalWorker);
  await expect(
    updateDaemonFromSettings("peer", {
      releaseTarget: "0.1.0",
      getStatus,
      updateDaemon: vi.fn().mockRejectedValue(refusal),
    }),
  ).rejects.toBe(refusal);
  expect(getStatus).toHaveBeenCalledTimes(1);
});
