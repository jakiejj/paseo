import { stat } from "node:fs/promises";
import assert from "node:assert/strict";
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

async function waitForPermissions(d: ParityDriver, id: string, count: number) {
  let requests: Awaited<ReturnType<ParityDriver["pendingPermissions"]>> = [];
  await until(`${count} pending permissions`, async () => {
    requests = await d.pendingPermissions(id);
    return requests.length === count;
  });
  return requests;
}

export const SCENARIOS: Scenario[] = [
  {
    name: "a remote child watching a PR holds its parent until the watch clears",
    mirrors: "agent-subscriptions.test.ts: active PR watch and cross-host mutual subscriptions",
    pending: "The shared driver has no second host, agent caller or change-request source.",
    async run() {
      throw new Error("Requires a routed agent subscription and a controllable PR watch");
    },
  },
  {
    name: "voice queues two sentences and releases both on interruption",
    mirrors: "tts-manager.test.ts: cancelPendingPlaybacks releases both outstanding segments",
    pending: "The shared driver can check voice readiness but cannot acknowledge audio groups.",
    async run() {
      throw new Error("Requires scripted speech and playback confirmations");
    },
  },
  {
    name: "an agent creates and archives its own clean workspace",
    mirrors: "mcp-parity.e2e.test.ts: Suite E workspace tools",
    run: async (d) => {
      const agent = await d.createAgent();
      const tools = await d.workspaceTools(agent);
      try {
        const workspace = await tools.create();
        assert.ok((await stat(workspace.path)).isDirectory());
        await tools.archive(workspace.id);
        await assert.rejects(stat(workspace.path), { code: "ENOENT" });
        assert.equal((await d.info(agent)).archived, false);
      } finally {
        await tools.close();
      }
    },
  },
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
    name: "Stop holds queued messages until a new prompt runs first",
    mirrors: "agent-messages/delivery.test.ts: a direct prompt reopens a stopped queue",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "first hang", "queue");
      await until("first turn to start", async () => (await d.startedPrompts(id)).length === 1);
      await d.send(id, "waiting hang", "queue");
      await d.cancel(id);
      await until("Stop to settle", async () => (await d.status(id)) === "idle");
      assert.deepEqual(await d.startedPrompts(id), ["first hang"]);
      await d.send(id, "resume hang", "interrupt");
      await until("direct prompt", async () => (await d.startedPrompts(id)).length >= 2);
      assert.deepEqual(await d.startedPrompts(id), ["first hang", "resume hang"]);
      await d.releaseTurn(id);
      await until("held prompt", async () => (await d.startedPrompts(id)).length >= 3);
      assert.deepEqual(await d.startedPrompts(id), ["first hang", "resume hang", "waiting hang"]);
      await d.releaseTurn(id);
      await until("queue to drain", async () => (await d.status(id)) === "idle");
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
      await waitForPermissions(d, id, 1);
      await d.cancel(id);
      await waitForPermissions(d, id, 0);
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
      const [request] = await waitForPermissions(d, id, 1);
      assert.equal(await d.answerPermission(id, request.id, "allow"), "accepted");
      await waitForPermissions(d, id, 0);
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
      const [request] = await waitForPermissions(d, id, 1);
      assert.equal(await d.answerPermission(id, request.id, "deny"), "accepted");
      await waitForPermissions(d, id, 0);
      await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
    },
  },
  {
    name: "two permission requests can be pending at once",
    mirrors:
      "agent-manager.test.ts: respondToPermission emits refreshed state before permission_resolved",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "parallel permission: rm -f permission.txt", "queue");
      const [first, second] = await waitForPermissions(d, id, 2);
      assert.notEqual(first.id, second.id);
      assert.equal(await d.answerPermission(id, second.id, "allow"), "accepted");
      const [remaining] = await waitForPermissions(d, id, 1);
      assert.equal(remaining.id, first.id);
      assert.equal(await d.answerPermission(id, first.id, "allow"), "accepted");
      await waitForPermissions(d, id, 0);
      await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
    },
  },
  {
    name: "allow always for the session is accepted as a permission answer",
    mirrors:
      "acp-agent.test.ts: starts auto-accepting permissions when the shared feature is toggled on",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "session permission: rm -f permission.txt", "queue");
      const [request] = await waitForPermissions(d, id, 1);
      assert.ok(request.actions.includes("allow_always"));
      assert.equal(await d.answerPermission(id, request.id, "allow_always"), "accepted");
      await waitForPermissions(d, id, 0);
      await d.releaseTurn(id);
      await until("agent to go idle", async () => (await d.status(id)) === "idle");
      // Only the provider can confirm the choice survived the wire.
      const reply = (await d.timeline(id))
        .filter((item) => item.kind === "assistant_message")
        .map((item) => item.text)
        .join("");
      assert.match(reply, /granted for session/);
    },
  },
  {
    name: "answering a permission after the turn was cancelled is rejected",
    mirrors:
      "claude/agent.ts: respondToPermission rejects a request no longer in pendingPermissions",
    run: async (d) => {
      const id = await d.createAgent();
      await d.send(id, "rm -f permission.txt", "queue");
      const [request] = await waitForPermissions(d, id, 1);
      await d.cancel(id);
      await waitForPermissions(d, id, 0);
      assert.equal(await d.answerPermission(id, request.id, "allow"), "expired");
      await waitForPermissions(d, id, 0);
    },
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
    mirrors: "timeline-window.e2e.test.ts: before fetch does not re-fetch full plain chat history",
    run: async (d) => {
      const id = await d.createAgent();
      const prompts = ["first hang", "second hang", "third hang"];
      const complete = async (prompt: string) => {
        await d.send(id, prompt, "queue");
        await until(prompt, async () => (await d.startedPrompts(id)).includes(prompt));
        await d.releaseTurn(id);
        await until("turn to finish", async () => (await d.status(id)) === "idle");
      };
      for (const prompt of prompts) await complete(prompt);
      const before = await d.timeline(id);
      const limit = 2;
      const recovered: typeof before = [];
      const offline = ["fourth hang", "fifth hang"];
      for await (const page of d.timelinePages(id, limit)) {
        if (!page.length || page.length > limit || recovered.length + page.length > before.length) {
          throw new Error(
            `invalid or repeated page at ${recovered.length}: ${JSON.stringify(page)}`,
          );
        }
        if (!recovered.length) {
          await d.reconnect(async () => {
            for (const prompt of offline) await complete(prompt);
          });
        }
        recovered.unshift(...page);
      }
      assert.ok(before.length > limit);
      assert.deepEqual(recovered, before);
      // Recover the gap from the new tail up to the saved boundary, without
      // using the authoritative read to decide which rows to retain.
      const boundary = recovered.at(-1)?.position;
      const gap: typeof before = [];
      for await (const page of d.timelinePages(id, limit)) {
        if (!page.length || (gap.length && page.at(-1)!.position >= gap[0]!.position)) {
          throw new Error(`${d.daemon} catch-up did not advance at ${gap.length}`);
        }
        const index = page.findIndex((row) => row.position === boundary);
        gap.unshift(...page.slice(index + 1));
        if (index >= 0) break;
      }
      recovered.push(...gap);
      const expected = await d.timeline(id);
      for (let i = 0; i < Math.max(expected.length, recovered.length); i++) {
        assert.deepEqual(
          recovered[i],
          expected[i],
          `destination ${d.daemon}/${id} first divergent timeline row ${i}`,
        );
      }
      const all = [...prompts, ...offline];
      assert.deepEqual(
        recovered
          .filter((row) => row.kind === "user_message" && row.text !== "finish")
          .map((row) => row.text),
        all,
      );
      // TS broadcasts completion on the stream. RS also persists a turn_end row.
      assert.equal(await d.status(id), "idle");
      if (d.daemon === "rs") {
        assert.equal(recovered.filter((row) => row.kind === "turn_completed").length, all.length);
      }
      assert.deepEqual(await d.pendingPermissions(id), []);
    },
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
    name: "idle cleanup preserves force and hook settings while disabled",
    mirrors: "daemon-config-store.test.ts: persists idle cleanup, force and hook settings",
    run: async (d) => {
      const defaults = { enabled: true, force: false, hook: "" };
      assert.deepEqual(await d.idleSettings(), defaults);
      const hook = 'echo "released"\necho "done"';
      await d.patchIdleSettings({ force: true, hook });
      await d.patchIdleSettings({ enabled: false });
      assert.deepEqual(await d.idleSettings(), { enabled: false, force: true, hook });
      await d.patchIdleSettings({ enabled: true, hook: "  " });
      assert.deepEqual(await d.idleSettings(), { ...defaults, force: true });
      await d.patchIdleSettings({ force: false });
      assert.deepEqual(await d.idleSettings(), defaults);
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
