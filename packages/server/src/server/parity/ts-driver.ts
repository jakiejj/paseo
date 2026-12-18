import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { z } from "zod";
import { ownerRequest } from "../test-utils/owner-request.js";
import { workspaceTools } from "./workspace-mcp.js";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import type { FetchAgentTimelinePayload } from "@getpaseo/client/internal/daemon-client";
import { DaemonClient } from "../test-utils/daemon-client.js";
import { createTestPaseoDaemon } from "../test-utils/paseo-daemon.js";
import { createTestAgentClient } from "../test-utils/fake-agent-client.js";
import type { ParityDriver, PermissionDecision, SendBehavior, VoiceRefusal } from "./driver.js";

function timelineItems(payload: FetchAgentTimelinePayload) {
  return payload.entries.map((entry) => ({
    position: entry.seqStart,
    kind: entry.item.type,
    text: "text" in entry.item && typeof entry.item.text === "string" ? entry.item.text : null,
  }));
}

interface Turn {
  prompt: string;
  /** Resolved by `releaseTurn`; the provider waits on it before completing the turn. */
  released: Promise<void>;
  release: () => void;
  isReleased: boolean;
  completing: boolean;
}

/** The TS daemon in process, with the scripted fake provider. One agent per driver. */
export async function createTsDriver(): Promise<ParityDriver> {
  const started: string[] = [];
  const turns: Turn[] = [];
  const fake = createTestAgentClient("claude", {
    onStartTurn: (prompt) => {
      const text = typeof prompt === "string" ? prompt : JSON.stringify(prompt);
      let release!: () => void;
      const released = new Promise<void>((resolve) => {
        release = resolve;
      });
      started.push(text);
      turns.push({ prompt: text, released, release, isReleased: false, completing: false });
    },
    // An interrupt ends the running turn, as a provider's interrupt does, so release it here.
    onInterrupt: () => {
      const turn = turns.find((t) => !t.isReleased);
      if (turn) {
        turn.isReleased = true;
        turn.release();
      }
    },
    // A provider that can steer: a steer enters the running turn instead of replacing it. The
    // RS fake steers too, so both daemons see the same provider.
    steerActiveTurn: async () => ({ status: "accepted" }),
    beforeTurnComplete: async () => {
      // Turns complete in start order, so the first one not yet completing is this one.
      const turn = turns.find((t) => !t.completing);
      if (turn) {
        turn.completing = true;
        await turn.released;
      }
    },
  });

  const daemon = await createTestPaseoDaemon({ agentClients: { claude: fake } });
  const workdir = await mkdtemp(path.join(tmpdir(), "parity-cwd-"));
  const clientConfig = {
    url: `ws://127.0.0.1:${daemon.port}/ws`,
    appVersion: "0.19.2",
  };
  let client = new DaemonClient(clientConfig);
  await client.connect();

  return {
    daemon: "ts",
    async createAgent() {
      const agent = await client.createAgent({
        provider: "claude",
        cwd: workdir,
        modeId: "default",
        title: "parity",
      });
      return agent.id;
    },
    async workspaceTools(agentId) {
      const git = (args: string[]) => promisify(execFile)("git", args, { cwd: workdir });
      await git(["init", "-q", "-b", "main"]);
      await git([
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "-qm",
        "init",
        "--allow-empty",
      ]);
      const url = new URL("/_internal/mcp/agents", `http://127.0.0.1:${daemon.port}`);
      url.searchParams.set("callerAgentId", agentId);
      if (!daemon.ownerEndpoint) throw new Error("Missing test owner endpoint");
      const tools = await workspaceTools(url, ownerRequest(daemon.ownerEndpoint));
      return {
        async create() {
          const w = await tools.call("create_workspace", {
            isolation: "worktree",
            path: workdir,
            baseBranch: "main",
            branchName: "parity-cleanup",
          });
          return { id: z.string().parse(w.workspaceId), path: z.string().parse(w.cwd) };
        },
        async archive(id) {
          const w = await tools.call("archive_workspace", { workspaceId: id });
          z.literal(true).parse(w.removedDirectory);
        },
        close: tools.close,
      };
    },
    async send(agentId: string, text: string, behavior: SendBehavior) {
      await client.sendAgentMessage(agentId, text, { activeTurnBehavior: behavior });
    },
    async startedPrompts() {
      return [...started];
    },
    async releaseTurn() {
      const turn = turns.find((t) => !t.isReleased);
      if (turn) {
        turn.isReleased = true;
        turn.release();
      }
    },
    async pendingPermissions(agentId: string) {
      const result = await client.fetchAgent(agentId);
      if (!result) throw new Error("agent not found");
      return result.agent.pendingPermissions.map((request) => ({
        id: request.id,
        actions: (request.actions ?? []).map((action) => action.id),
      }));
    },
    async cancel(agentId: string) {
      await client.cancelAgent(agentId);
    },
    async scheduleFor(agentId: string, prompt: string) {
      // A cron that never comes round: only `fireSchedule` runs it.
      const { schedule } = await client.scheduleCreate({
        prompt,
        name: "parity",
        cadence: { type: "cron", expression: "0 0 1 1 *" },
        target: { type: "agent", agentId },
      });
      if (!schedule) throw new Error("schedule/create returned no schedule");
      return schedule.id;
    },
    async fireSchedule(scheduleId: string) {
      await client.scheduleRunOnce({ id: scheduleId });
    },
    async scheduleRuns(scheduleId: string) {
      const { runs } = await client.scheduleLogs({ id: scheduleId });
      return runs.map((run) => ({ status: run.status, error: run.error }));
    },
    async deleteSchedule(scheduleId: string) {
      await client.scheduleDelete({ id: scheduleId });
    },
    async timeline(agentId: string) {
      return timelineItems(await client.fetchAgentTimeline(agentId, { direction: "tail" }));
    },
    async *timelinePages(id, limit) {
      const stream = client.subscribeAgentTimeline(id, () => {});
      try {
        await stream.ready;
        let page = await client.fetchAgentTimeline(id, { direction: "tail", limit });
        yield timelineItems(page);
        while (page.hasOlder) {
          if (!page.startCursor) throw new Error("older timeline rows without a start cursor");
          page = await client.fetchAgentTimeline(id, {
            direction: "before",
            cursor: page.startCursor,
            limit,
          });
          yield timelineItems(page);
        }
      } finally {
        await stream.release();
      }
    },
    async answerPermission(agentId: string, requestId: string, decision: PermissionDecision) {
      // respondToPermission only sends the frame. Wait for the daemon's correlated response
      // so a missing request is distinguishable from a lost connection or a timeout.
      type Outcome = "accepted" | "expired";
      let resolveReply!: (outcome: Outcome) => void;
      let rejectReply!: (error: Error) => void;
      const reply = new Promise<Outcome>((resolve, reject) => {
        resolveReply = resolve;
        rejectReply = reject;
      });
      const offResolved = client.on("agent_permission_resolved", (message) => {
        if (
          message.type === "agent_permission_resolved" &&
          message.payload.agentId === agentId &&
          message.payload.requestId === requestId
        ) {
          resolveReply("accepted");
        }
      });
      const offError = client.on("rpc_error", (message) => {
        if (message.type !== "rpc_error" || message.payload.requestId !== requestId) return;
        if (/no pending permission/i.test(message.payload.error)) resolveReply("expired");
        else rejectReply(new Error(message.payload.error));
      });
      const timer = setTimeout(() => rejectReply(new Error("no permission response")), 10_000);
      try {
        await client.respondToPermission(
          agentId,
          requestId,
          decision === "deny"
            ? { behavior: "deny", selectedActionId: "reject", message: "denied" }
            : { behavior: "allow", selectedActionId: decision },
        );
        return await reply;
      } finally {
        clearTimeout(timer);
        offError();
        offResolved();
      }
    },
    async reconnect(whileDisconnected) {
      await client.close();
      if (whileDisconnected) {
        // A second client advances the agent while the original reader is offline.
        client = new DaemonClient(clientConfig);
        await client.connect();
        try {
          await whileDisconnected();
        } finally {
          await client.close();
        }
      }
      client = new DaemonClient(clientConfig);
      await client.connect();
    },
    async status(agentId: string) {
      const result = await client.fetchAgent(agentId);
      return result?.agent.status ?? "missing";
    },
    async info(agentId: string) {
      const agent = (await client.fetchAgent(agentId))?.agent;
      return {
        status: agent?.status ?? "missing",
        title: agent?.title ?? null,
        mode: agent?.currentModeId ?? null,
        archived: Boolean(agent?.archivedAt),
      };
    },
    async archive(agentId: string) {
      await client.archiveAgent(agentId);
    },
    async rename(agentId: string, title: string) {
      await client.updateAgent(agentId, { name: title });
    },
    async switchMode(agentId: string) {
      // The fake's second mode; RS's is "plan" in rs-driver.ts.
      await client.setAgentMode(agentId, "always-ask");
      return "always-ask";
    },
    async idleSettings() {
      const { config } = await client.getDaemonConfig();
      return {
        enabled: config.idleRuntimeCleanup !== false,
        force: config.forceIdleRuntimeCleanup === true,
        hook: config.idleRuntimeCleanupHook ?? "",
      };
    },
    async patchIdleSettings({ enabled, force, hook }) {
      await client.patchDaemonConfig({
        idleRuntimeCleanup: enabled,
        forceIdleRuntimeCleanup: force,
        idleRuntimeCleanupHook: hook,
      });
    },
    async voiceModeEnabled() {
      const { config } = await client.getDaemonConfig();
      return config.features?.voiceMode.enabled === true;
    },
    async setVoiceModeEnabled(enabled: boolean) {
      await client.patchDaemonConfig({ features: { voiceMode: { enabled } } });
    },
    async startVoiceMode(agentId: string): Promise<VoiceRefusal | null> {
      try {
        await client.setVoiceMode(true, agentId);
      } catch (error) {
        // The client throws "<message> (<reasonCode>)".
        const text = error instanceof Error ? error.message : String(error);
        const match = /^(.*) \(([a-z_]+)\)$/s.exec(text);
        return match
          ? { message: match[1], reasonCode: match[2] }
          : { message: text, reasonCode: null };
      }
      await client.setVoiceMode(false);
      return null;
    },
    async close() {
      await client.close();
      await daemon.close();
      await rm(workdir, { recursive: true, force: true });
    },
  };
}
