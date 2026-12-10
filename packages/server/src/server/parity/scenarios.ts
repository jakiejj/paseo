import type { ParityDriver } from "./driver.js";

export interface Scenario {
  name: string;
  /** The TS test this scenario mirrors. Parity is measured against TS behaviour. */
  mirrors: string;
  /** Set when the scenario is not yet runnable; the runner skips it and reports why. */
  pending?: string;
  /** RS-only scenarios name the daemon they run on; TS-only ones name no RS fix. */
  only?: "ts" | "rs";
  run: (driver: ParityDriver) => Promise<void>;
}

/** Waits until `check` passes, polling. Throws with `what` when it times out. */
export async function until(what: string, check: () => Promise<boolean>, timeoutMs = 10_000) {
  const deadline = Date.now() + timeoutMs;
  while (!(await check())) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
}

/** For a negative assertion: give a wrong start time to happen. */
export const settle = () => new Promise((resolve) => setTimeout(resolve, 300));

export const SCENARIOS: Scenario[] = [
  {
    name: "a prompt sent during a running turn is queued until the turn ends",
    mirrors: "agent-manager.test.ts: queue behaviour for a running turn",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "first hang", "queue");
      await until("first turn to start", async () => (await d.startedPrompts(id)).length === 1);
      await d.send(id, "second hang", "queue");
      await settle();
      if ((await d.startedPrompts(id)).join() !== "first hang") {
        throw new Error("queued prompt started while the turn was running");
      }
      await d.releaseTurn(id);
      await until("queued prompt to start", async () => (await d.startedPrompts(id)).length === 2);
      await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
    },
  },
  {
    name: "interrupt replaces the running turn with the new prompt",
    mirrors: "agent-manager.test.ts: interrupting send waits behind startup then runs",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "first hang", "queue");
      await until("first turn to start", async () => (await d.startedPrompts(id)).length === 1);
      await d.send(id, "second hang", "interrupt");
      await until(
        "interrupting prompt to start",
        async () => (await d.startedPrompts(id)).length === 2,
      );
      await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
    },
  },
  {
    name: "send now with steer keeps the running turn going",
    mirrors: "composer/index.tsx sendBehavior steer: the running turn is not cut",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "first hang", "queue");
      await until("first turn to start", async () => (await d.startedPrompts(id)).length === 1);
      await d.send(id, "second hang", "steer");
      await settle();
      if ((await d.status(id)) !== "running") throw new Error("a steer cut the running turn");
      if ((await d.startedPrompts(id)).length !== 1) {
        throw new Error("a steer started a second turn while the first was running");
      }
      await d.releaseTurn(id);
      // TS runs the steered prompt next once the turn ends; RS folded it into the turn.
      await until("the turn to end", async () => {
        return (await d.status(id)) !== "running" || (await d.startedPrompts(id)).length === 2;
      });
      if ((await d.startedPrompts(id)).length === 2) await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
    },
  },
  {
    name: "cancel clears a pending permission request",
    mirrors: "agent-manager.ts:5678 resolves pending permissions as Interrupted on cancel",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "rm -f permission.txt", "queue");
      await until("a permission request", async () => (await d.pendingPermissions(id)) === 1);
      await d.cancel(id);
      await until("permission cleared", async () => (await d.pendingPermissions(id)) === 0);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
    },
  },
  {
    name: "a schedule that fires during a running turn is not delivered",
    mirrors: "schedule/service.ts:1026 refuses a fire while the agent has an active run",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "first hang", "queue");
      await until("first turn to start", async () => (await d.startedPrompts(id)).length === 1);
      const schedule = await d.scheduleFor(id, "scheduled hang");
      await d.fireSchedule(schedule);
      await settle();
      if ((await d.startedPrompts(id)).join() !== "first hang") {
        throw new Error("a scheduled prompt reached the provider during a running turn");
      }
      const runs = await d.scheduleRuns(schedule);
      if (runs.length === 0) throw new Error("the fire left no run");
      if (runs.some((run) => run.status === "succeeded")) {
        throw new Error("a fire during a running turn succeeded");
      }
      await d.deleteSchedule(schedule);
      await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
    },
  },
  {
    name: "allow answers the pending permission and the turn completes",
    mirrors:
      "agent-manager.test.ts: respondToPermission emits refreshed state before permission_resolved",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "rm -f permission.txt", "queue");
      await until("a permission request", async () => (await d.pendingPermissions(id)) === 1);
      await d.answerPermission(id, "allow");
      await until("permission cleared", async () => (await d.pendingPermissions(id)) === 0);
      await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
    },
  },
  {
    name: "deny answers the pending permission and the turn still completes",
    mirrors:
      "agent-manager.test.ts: auto-denies permission requests on a root Hub-dispatched agent and lets the turn complete",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "rm -f permission.txt", "queue");
      await until("a permission request", async () => (await d.pendingPermissions(id)) === 1);
      await d.answerPermission(id, "deny");
      await until("permission cleared", async () => (await d.pendingPermissions(id)) === 0);
      await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
    },
  },
  {
    name: "two permission requests can be pending at once",
    mirrors:
      "agent-manager.test.ts: no TypeScript test; the TS fake holds one permission gate per tool call",
    pending:
      "TS turns run their tool calls one after another, so the fake never has two requests pending. Needs a fake that asks in parallel.",
    run: async () => {},
  },
  {
    name: "allow always for the session is accepted as a permission answer",
    mirrors: "agent-manager.test.ts: no TypeScript test covers allow-always",
    pending: "The fake offers only allow_once and reject_once. Needs an allow_always option.",
    run: async () => {},
  },
  {
    name: "answering a permission after the turn was cancelled is rejected",
    mirrors:
      "agent-manager.ts:5678 resolves pending permissions as Interrupted on cancel; no TS test answers after cancel",
    pending: "No TS test pins the answer-after-cancel result. Add one before parity-checking it.",
    run: async () => {},
  },
  {
    name: "a turn's items arrive in order: the prompt is the first item",
    mirrors:
      "docs/timeline-sync.md Owned history: one ordered history per agent; no TS unit test pins item order",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "first hang", "queue");
      await until("first turn to start", async () => (await d.startedPrompts(id)).length === 1);
      await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
      const items = await d.timeline(id);
      const kinds = items.map((item) => item.kind);
      if (kinds[0] !== "user_message" || items[0]?.text !== "first hang") {
        throw new Error(`the first item is not the prompt: ${JSON.stringify(items)}`);
      }
      // The release is a steer on RS (recorded as a user_message "finish"); only a repeat of the
      // prompt text would mean the prompt was recorded twice.
      if (
        items.slice(1).some((item) => item.kind === "user_message" && item.text === "first hang")
      ) {
        throw new Error(`the prompt is recorded twice: ${JSON.stringify(items)}`);
      }
    },
  },
  {
    name: "a timeline fetched after reconnect matches the one before it",
    mirrors:
      "owned-subscriptions.e2e.test.ts: timeline observers for the same agent survive an independent release",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "first hang", "queue");
      await until("first turn to start", async () => (await d.startedPrompts(id)).length === 1);
      await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
      const before = JSON.stringify(await d.timeline(id));
      await d.reconnect();
      const after = JSON.stringify(await d.timeline(id));
      if (before !== after) {
        throw new Error(`the timeline changed across a reconnect: ${before} vs ${after}`);
      }
    },
  },
  {
    name: "paged catch-up returns the whole timeline across pages",
    mirrors:
      "owned-subscriptions-client.e2e.test.ts: a restored public SDK timeline leaves missed history to the consumer",
    pending:
      "The driver reads the timeline in one tail page. Needs a paged read (before cursor and limit) and a long enough timeline to span pages.",
    run: async () => {},
  },
  {
    name: "archiving a running agent stops it and marks it archived",
    // agent-archive.test.ts pins the persisted record (busy becomes idle). The live status is
    // "closed" on both daemons, so only the stop and the archived flag are asserted here.
    mirrors:
      "agent-archive.test.ts: archives busy stored agents (the persisted record, not the live status)",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "first hang", "queue");
      await until("first turn to start", async () => (await d.startedPrompts(id)).length === 1);
      await d.archive(id);
      const info = await d.info(id);
      if (info.status === "running") throw new Error("archiving left the agent running");
      if (!info.archived) throw new Error("archived agent does not report archived");
    },
  },
  {
    name: "a rename is visible on the next read",
    mirrors:
      "agent-manager.test.ts: setTitle bumps updatedAt and persists title in the same snapshot write",
    run: async (d) => {
      const id = await d.createAgent();
      await d.rename(id, "parity renamed");
      const info = await d.info(id);
      if (info.title !== "parity renamed") throw new Error(`title after rename is ${info.title}`);
    },
  },
  {
    name: "voice mode stays off until the speech settings turn it on",
    mirrors:
      "daemon-config-store.test.ts: keeps voice mode off until it is turned on; voice-session.ts refuses set_voice_mode with the readiness reason",
    run: async (d) => {
      const id = await d.createAgent();
      await d.setVoiceModeEnabled(false);
      if (await d.voiceModeEnabled()) throw new Error("voice mode reads on after turning it off");
      const refusal = await d.startVoiceMode(id);
      if (!refusal) throw new Error("voice mode started while it was off");
      if (refusal.reasonCode !== "disabled") {
        throw new Error(`refused with ${refusal.reasonCode}, not disabled`);
      }
      if (refusal.message !== "Voice mode is off. Turn it on in Settings > Voice.") {
        throw new Error(`refused with "${refusal.message}"`);
      }
      await d.setVoiceModeEnabled(true);
      if (!(await d.voiceModeEnabled()))
        throw new Error("voice mode reads off after turning it on");
    },
  },
  {
    name: "a mode switch survives a reconnect",
    mirrors: "agent-manager.test.ts: setAgentMode persists the selected mode across session reload",
    run: async (d) => {
      const id = await d.createAgent();
      const mode = await d.switchMode(id);
      await d.reconnect();
      const info = await d.info(id);
      if (info.mode !== mode) throw new Error(`mode after reconnect is ${info.mode}, not ${mode}`);
    },
  },
];
