import { describe, expect, it } from "vitest";
import type { StoreApi } from "zustand/vanilla";
import { defaultHostAppearance } from "@/hosts/appearance";
import type { LinkPairing, PairingOutcome } from "@/runtime/host-runtime";
import {
  createAddHostFlow as createFlow,
  openRemoteHostForm,
  parseNativeEtIdentity,
  parseRemoteHostInput,
  type AddHostOptions,
  type AddHostSession,
} from "./model";

type AddHostFlow = ReturnType<typeof createFlow>;

interface Attempt {
  link: string;
  password: string | undefined;
  signal: AbortSignal | undefined;
  settle: (outcome: PairingOutcome) => void;
}

/** A runtime whose attempts stay under way until the test settles them. */
function createAddHostFlow() {
  const attempts: Attempt[] = [];
  const attempt = (link: string, password?: string, signal?: AbortSignal) =>
    new Promise<PairingOutcome>((settle) => attempts.push({ link, password, signal, settle }));
  const expectedHosts: (string | undefined)[] = [];
  const beginLinkPairing = (expectedServerId?: string): LinkPairing => {
    expectedHosts.push(expectedServerId);
    return linkPairing;
  };
  const linkPairing: LinkPairing = {
    submit: attempt,
    submitExternal: (link, signal) => attempt(link, undefined, signal),
    submitDirect: () => Promise.reject(new Error("The flow only pairs links")),
  };
  return {
    ...createFlow({ beginLinkPairing }),
    attempts,
    expectedHosts,
    pairedLinks: () => attempts.map(({ link, signal }) => [link, signal?.aborted]),
  };
}

/** Resolves once the store holds what the model was asked to do. */
function reached<T>(store: StoreApi<T>, holds: (state: T) => boolean): Promise<void> {
  if (holds(store.getState())) return Promise.resolve();
  return new Promise((resolve) => {
    const stop = store.subscribe((state) => {
      if (!holds(state)) return;
      stop();
      resolve();
    });
  });
}

/** An opened link's session, with its attempt still under way. */
function openLink(options: Omit<AddHostOptions, "openedLink"> = {}) {
  const flow = createAddHostFlow();
  flow.open({ ...options, openedLink: "relay://opened" });
  const session = flow.store.getState().session!;
  const step = session.step.getState();
  if (step.method !== "link") throw new Error("An opened link starts on the pairing sheet");
  const sheet = step.pairLink;
  const settle = (outcome: PairingOutcome) => flow.attempts.at(-1)!.settle(outcome);
  const ended = () => reached(flow.store, (state) => state.session === null);
  const answered = () => reached(sheet.state, (state) => !state.isPairing);
  return { flow, session, sheet, settle, ended, answered };
}

const connected: PairingOutcome = {
  status: "connected",
  serverId: "host-1",
  hostname: null,
  profile: {
    serverId: "host-1",
    label: "host-1",
    appearance: defaultHostAppearance(),
    lifecycle: {},
    connections: [],
    preferredConnectionId: null,
    createdAt: "2026-01-01T00:00:00.000Z",
    updatedAt: "2026-01-01T00:00:00.000Z",
  },
};

describe("add host flow", () => {
  it("closes before notifying the consumer and ignores duplicate completion", () => {
    const flow = createAddHostFlow();
    const added: string[] = [];
    flow.open({
      onAdded: (serverId) => {
        expect(flow.store.getState().session).toBeNull();
        added.push(serverId);
      },
    });
    const session = flow.store.getState().session!;
    session.choose("direct");
    session.complete({ serverId: "new-host" });
    session.complete({ serverId: "new-host" });
    expect(added).toEqual(["new-host"]);
  });

  it("carries an et:// address into the ET tunnel step", () => {
    const flow = createAddHostFlow();
    flow.open({ method: "etTunnel", etAddress: "et://jakie@bakery.entercontinuum.ai" });
    const session = flow.store.getState().session!;
    expect(session.step.getState()).toEqual({ method: "etTunnel" });
    expect(session.etAddress).toBe("et://jakie@bakery.entercontinuum.ai");
    flow.open({ method: "etTunnel" });
    expect(flow.store.getState().session!.etAddress).toBeNull();
  });

  it("cancels without a success action and accepts a fresh request", () => {
    const flow = createAddHostFlow();
    const added: string[] = [];
    flow.open({ onAdded: (id) => added.push(id) });
    const cancelled = flow.store.getState().session!;
    cancelled.choose("scan");
    cancelled.close();
    expect(flow.store.getState().session).toBeNull();
    flow.open({ method: "link" });
    const current = flow.store.getState().session!;
    cancelled.complete({ serverId: "late-result" });
    cancelled.close();
    expect(flow.store.getState().session).toBe(current);
    expect(current.step.getState()).toMatchObject({ method: "link" });
    expect(added).toEqual([]);
    current.complete({ serverId: "new-host" });
    expect(flow.store.getState().session).toBeNull();
  });

  it("returns to method selection within the same request", () => {
    const flow = createAddHostFlow();
    flow.open();
    const session = flow.store.getState().session!;
    session.choose("ssh");
    session.choose(null);
    expect(flow.store.getState().session).toBe(session);
    expect(session.step.getState()).toEqual({ method: null });
  });

  it.each([
    ["is closed", (session: AddHostSession) => session.close()],
    ["completes", (session: AddHostSession) => session.complete({ serverId: "host-1" })],
    ["is replaced by a new one", (_: AddHostSession, flow: AddHostFlow) => flow.open()],
    ["goes away with its flow", (_: AddHostSession, flow: AddHostFlow) => flow.dispose()],
  ])("ends its pairing attempt when the session %s", async (_end, end) => {
    const flow = createAddHostFlow();
    flow.open({ method: "link" });
    const session = flow.store.getState().session!;
    const signal = await session.attempt(async (attempt) => attempt);
    session.choose("direct");
    expect(signal.aborted).toBe(false);

    end(session, flow);

    expect(signal.aborted).toBe(true);
  });

  it("ends the previous pairing attempt when another starts, and starts none once over", async () => {
    const flow = createAddHostFlow();
    flow.open({ method: "link" });
    const session = flow.store.getState().session!;

    const first = await session.attempt(async (signal) => signal);
    const second = await session.attempt(async (signal) => signal);
    expect([first.aborted, second.aborted]).toEqual([true, false]);

    flow.open();
    const late = await session.attempt(async (signal) => signal);
    expect(late.aborted).toBe(true);
  });

  it("starts an opened link's request on the pairing sheet, already pairing it", () => {
    const { flow, sheet } = openLink();

    expect(sheet.initialLink).toBe("relay://opened");
    expect(sheet.state.getState()).toEqual({
      isPairing: true,
      needsPassword: false,
      problem: null,
    });
    expect(flow.pairedLinks()).toEqual([["relay://opened", false]]);
  });

  it("pairs a link only with the host the request was opened for", () => {
    const flow = createAddHostFlow();
    flow.open({ expectedServerId: "srv_saved" });
    flow.store.getState().session!.choose("link");
    flow.open({ method: "link" });

    expect(flow.expectedHosts).toEqual(["srv_saved", undefined]);
  });

  it("completes an opened link's request once its host connects", async () => {
    const added: string[] = [];
    const { settle, ended } = openLink({ onAdded: (serverId) => added.push(serverId) });

    settle(connected);
    await ended();

    expect(added).toEqual(["host-1"]);
  });

  it("closes an opened link's request when its host is declined", async () => {
    let dismissed = 0;
    const { settle, ended } = openLink({ onDismiss: () => dismissed++ });

    settle({ status: "cancelled" });
    await ended();

    expect(dismissed).toBe(1);
  });

  it("asks an opened link's host password and pairs again with it", async () => {
    const added: string[] = [];
    const rejection = { reason: "password_required" as const, accepts: [] };
    const { flow, sheet, settle, answered } = openLink({
      onAdded: (serverId) => added.push(serverId),
    });

    settle({ status: "password_required", rejection });
    await answered();
    expect(sheet.state.getState()).toEqual({
      isPairing: false,
      needsPassword: true,
      problem: { kind: "rejected", link: "relay://opened", rejection },
    });

    const retry = sheet.submit("relay://opened", "secret");
    expect(flow.attempts.at(-1)).toMatchObject({ link: "relay://opened", password: "secret" });
    settle(connected);
    await retry;
    expect(added).toEqual(["host-1"]);
  });

  it.each<[string, PairingOutcome, object]>([
    [
      "refused",
      { status: "refused", rejection: { reason: "invalid_invite", accepts: [] } },
      {
        kind: "rejected",
        link: "relay://opened",
        rejection: { reason: "invalid_invite", accepts: [] },
      },
    ],
    ["unreachable", { status: "failed", error: "offline" }, { kind: "failed", error: "offline" }],
  ])("keeps the sheet open when an opened link's host is %s", async (_case, outcome, problem) => {
    const { flow, session, sheet, settle, answered } = openLink();

    settle(outcome);
    await answered();

    expect(flow.store.getState().session).toBe(session);
    expect(sheet.state.getState()).toEqual({ isPairing: false, needsPassword: false, problem });
  });

  it("goes back to the method list from a chosen method, but closes an opened link", () => {
    const chosen = createAddHostFlow();
    chosen.open();
    const session = chosen.store.getState().session!;
    session.choose("link");
    session.back();
    expect(chosen.store.getState().session).toBe(session);
    expect(session.step.getState()).toEqual({ method: null });

    const opened = openLink();
    opened.session.back();
    expect(opened.flow.store.getState().session).toBeNull();
  });

  it("cancels an opened link's attempt when another link is opened or the sheet closes", () => {
    const flow = createAddHostFlow();
    flow.open({ openedLink: "relay://first" });
    flow.open({ openedLink: "relay://second" });
    expect(flow.pairedLinks()).toEqual([
      ["relay://first", true],
      ["relay://second", false],
    ]);

    flow.store.getState().session!.close();

    expect(flow.pairedLinks()).toEqual([
      ["relay://first", true],
      ["relay://second", true],
    ]);
  });

  it("notifies onDismiss once on close and does not notify it on completion", () => {
    const flow = createAddHostFlow();
    let dismissCount = 0;
    const added: string[] = [];

    flow.open({
      onAdded: (id) => added.push(id),
      onDismiss: () => {
        expect(flow.store.getState().session).toBeNull();
        dismissCount += 1;
      },
    });
    const dismissed = flow.store.getState().session!;
    dismissed.close();
    dismissed.close();
    expect(dismissCount).toBe(1);
    expect(added).toEqual([]);

    flow.open({
      onAdded: (id) => added.push(id),
      onDismiss: () => {
        dismissCount += 1;
      },
    });
    const completed = flow.store.getState().session!;
    completed.complete({ serverId: "host-1" });
    completed.close();
    expect(added).toEqual(["host-1"]);
    expect(dismissCount).toBe(1);
  });
});

describe("remote host form input", () => {
  it("reads ET ports from the target and its Paseo password from the password field", () => {
    expect(
      parseRemoteHostInput(
        "et",
        " et://deploy@build-box:2023?sshPort=2222&daemonPort=7777 ",
        " s3cret ",
      ),
    ).toEqual({
      method: "et",
      target: {
        host: "deploy@build-box",
        etPort: 2023,
        sshPort: 2222,
        daemonPort: 7777,
        password: " s3cret ",
      },
    });
  });

  it("keeps the ET password field separate from the address", () => {
    expect(() => parseRemoteHostInput("et", "et://build-box?password=secret", "")).toThrow();
  });
});

describe("native ET authentication", () => {
  const hostKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI" + "A".repeat(43);
  it("requires an explicit SSH user and returns only the imported key reference and pin", () => {
    expect(parseNativeEtIdentity("deploy@build-box", "identity", hostKey)).toEqual({
      sshKeyId: "identity",
      hostKey,
    });
    expect(() => parseNativeEtIdentity("build-box", "identity", hostKey)).toThrow();
    expect(() => parseNativeEtIdentity("deploy@build-box", null, hostKey)).toThrow();
    expect(() =>
      parseNativeEtIdentity("deploy@build-box", "identity", "ssh-rsa not-ed25519"),
    ).toThrow();
  });

  it("discards an SSH key when its picker finishes after the form closes", async () => {
    const removed: string[] = [];
    let complete!: (id: string) => void;
    const form = openRemoteHostForm({
      method: "et",
      nativeEt: true,
      pickIdentity: () =>
        new Promise((resolve) => {
          complete = resolve;
        }),
      deleteIdentity: async (id) => {
        removed.push(id);
      },
    });
    form.mount();
    const pending = form.chooseIdentity();
    form.close();
    complete("unused-key");
    await pending;
    expect(removed).toEqual(["unused-key"]);
  });

  it("retains the selected identity for a saved host and discards a replaced identity", async () => {
    const removed: string[] = [];
    const identities = ["replaced-key", "saved-key"];
    const form = openRemoteHostForm({
      method: "et",
      nativeEt: true,
      pickIdentity: async () => identities.shift() ?? null,
      deleteIdentity: async (id) => {
        removed.push(id);
      },
    });
    form.mount();
    await form.chooseIdentity();
    await form.chooseIdentity();
    form.setTarget("et://deploy@build-box");
    form.setHostKey(hostKey);
    const save = form.submit(async (input) => input);
    form.close();
    await save;
    expect(removed).toEqual(["replaced-key"]);
  });
});
