import { describe, expect, it } from "vitest";
import {
  createAddHostFlow,
  openRemoteHostForm,
  parseNativeEtIdentity,
  parseRemoteHostInput,
  type AddHostSession,
} from "./model";

type AddHostFlow = ReturnType<typeof createAddHostFlow>;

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
    expect(current.step.getState()).toEqual({ method: "link" });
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
