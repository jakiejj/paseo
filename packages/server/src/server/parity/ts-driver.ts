import { mkdtemp } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { DaemonClient } from "../test-utils/daemon-client.js";
import { createTestPaseoDaemon } from "../test-utils/paseo-daemon.js";
import { createTestAgentClient } from "../test-utils/fake-agent-client.js";
import type { ParityDriver, PermissionDecision, SendBehavior, VoiceRefusal } from "./driver.js";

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
      return result?.agent.pendingPermissions?.length ?? 0;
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
      const payload = await client.fetchAgentTimeline(agentId, { direction: "tail" });
      return payload.entries.map((entry) => ({
        kind: entry.item.type,
        text: "text" in entry.item && typeof entry.item.text === "string" ? entry.item.text : null,
      }));
    },
    async answerPermission(agentId: string, decision: PermissionDecision) {
      const result = await client.fetchAgent(agentId);
      const request = result?.agent.pendingPermissions?.[0];
      if (!request) throw new Error("no pending permission to answer");
      await client.respondToPermission(
        agentId,
        request.id,
        decision === "allow"
          ? { behavior: "allow", selectedActionId: "allow" }
          : { behavior: "deny", selectedActionId: "reject", message: "denied" },
      );
    },
    async reconnect() {
      await client.close();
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
    },
  };
}
